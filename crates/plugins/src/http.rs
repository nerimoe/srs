//! Built-in `http` plugin (off by default): exposes a std-only HTTP + SSE API on top of the
//! public [`srs_plugin`] SDK for inspecting the live bus graph, streaming state and topology
//! changes, sending bounded/leased inputs to described controls, and delegating custom HTTP routes
//! via `Hook("request")`.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use srs_plugin::control::{Control, ControlKind, Level};
use srs_plugin::graph::{Graph, MemberInfo, MemberKind};
use srs_plugin::plugin::register;
use srs_plugin::{
    config, Ctx, Error, Hook, Interface, MergeMode, Plugin, RefTransform, Registrar, Result, State,
    Stop, Update,
};

pub const ALL: [fn(&mut Registrar<'_>); 1] = [register::<Http>];

/// Default lease TTL applied when control input is sent without a live SSE stream.
const DEFAULT_LEASE_MS: u64 = 5_000;
const MAX_LEASE_MS: u64 = 60_000;
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;
const REAP_INTERVAL: Duration = Duration::from_millis(25);

config! {
    #[name(en = "HTTP API", zh = "HTTP 接口", ja = "HTTP API")]
    #[doc(
        en = "Exposes a local HTTP and Server-Sent Events API for inspecting the bus and driving described controls.",
        zh = "提供本地 HTTP 与 SSE 接口，用于查看总线拓扑并向已描述控件发送输入。",
        ja = "バスの確認と定義済みコントロールへの入力用のローカル HTTP / SSE API を公開します。",
    )]
    pub struct Settings {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Start the HTTP API server.",
            zh = "启动 HTTP API 服务。",
            ja = "HTTP API サーバーを起動します。",
        )]
        enable: bool = false,
        #[name(en = "Listen address", zh = "监听地址", ja = "待ち受けアドレス")]
        #[doc(
            en = "TCP socket address to bind. Use port 0 for an ephemeral port.",
            zh = "绑定的 TCP 地址和端口；端口设为 0 可由系统自动分配。",
            ja = "バインドする TCP アドレスとポート。0 を指定すると自動割り当てになります。",
        )]
        listen: String = "127.0.0.1:48080",
        #[name(en = "Allow non-loopback bind", zh = "允许非回环地址", ja = "ループバック外へのバインド許可")]
        #[doc(
            en = "Explicitly allow binding a non-loopback IP address such as 0.0.0.0.",
            zh = "允许绑定非回环 IP（例如 0.0.0.0）时必须显式开启。",
            ja = "0.0.0.0 などのループバック以外のアドレスにバインドする場合に明示的に有効化します。",
        )]
        #[advanced]
        allow_remote: bool = false,
    }
}

pub struct Http {
    settings: Settings,
    _listen_state: State,
}

impl Plugin for Http {
    const NAME: &'static str = "http";
    const PROVIDES: &'static [&'static str] = &["http"];
    type Config = Settings;
    type Uses = ();

    fn start(ctx: Ctx, settings: Settings, (): ()) -> Result<Self> {
        let addr: SocketAddr = settings.listen.trim().parse().map_err(|e| {
            Error(format!("http: invalid listen address '{}': {e}", settings.listen))
        })?;
        if !addr.ip().is_loopback() && !settings.allow_remote {
            return Err(Error(format!(
                "http: refusing non-loopback listen address {addr} without [http] allow_remote = true"
            )));
        }

        let listener = TcpListener::bind(addr)
            .map_err(|e| Error(format!("http: failed to bind {addr}: {e}")))?;
        let bound_addr =
            listener.local_addr().map_err(|e| Error(format!("http: local_addr failed: {e}")))?;

        let export = ctx.provide("http")?;
        let listen_state = export.state("listen", MergeMode::Highest)?;
        listen_state.set(bound_addr.to_string().as_bytes());
        let request_hook = export.hook("request")?;

        let engine = Arc::new(Engine::new(ctx, bound_addr, settings.allow_remote, request_hook));
        engine.sync_topology();

        let stop_engine = Arc::clone(&engine);
        ctx.on_stop(move || stop_engine.shutdown());

        let topo_engine = Arc::clone(&engine);
        let topo_ctx = ctx;
        ctx.spawn("http-topology", move |stop| run_topology_loop(topo_ctx, stop, topo_engine))?;

        let accept_engine = Arc::clone(&engine);
        ctx.spawn("http-accept", move |stop| run_accept_loop(stop, accept_engine, listener))?;

        Ok(Self { settings, _listen_state: listen_state })
    }

    fn update(&mut self, _: Ctx, settings: Settings) -> Result<Update> {
        if settings.listen != self.settings.listen
            || settings.allow_remote != self.settings.allow_remote
        {
            return Ok(Update::Restart);
        }
        Ok(Update::Applied)
    }
}

struct LiveService {
    generation: u64,
    iface: Interface,
    states: HashMap<String, State>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct HeldKey {
    session: String,
    service: String,
    member: String,
    label: String,
}

struct HeldEntry {
    state: State,
    expires_at: Option<Instant>,
}

struct SseClient {
    id: u64,
    session: String,
    filters: Vec<String>,
    tx: mpsc::SyncSender<String>,
    stream: TcpStream,
}

struct Engine {
    ctx: Ctx,
    bound_addr: SocketAddr,
    /// Whether other hosts may reach it; otherwise only requests addressed to this PC count.
    allow_remote: bool,
    request_hook: Hook,
    stopping: AtomicBool,
    next_id: AtomicU64,
    service_gen: AtomicU64,
    watched_services: Mutex<BTreeSet<String>>,
    services: Mutex<HashMap<String, LiveService>>,
    sse_clients: Mutex<Vec<SseClient>>,
    held: Mutex<HashMap<HeldKey, HeldEntry>>,
}

impl Engine {
    fn new(ctx: Ctx, bound_addr: SocketAddr, allow_remote: bool, request_hook: Hook) -> Self {
        Self {
            ctx,
            bound_addr,
            allow_remote,
            request_hook,
            stopping: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            service_gen: AtomicU64::new(1),
            watched_services: Mutex::default(),
            services: Mutex::default(),
            sse_clients: Mutex::default(),
            held: Mutex::default(),
        }
    }

    fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        // Release all held control connections first so physical devices return to idle promptly.
        for (_, entry) in std::mem::take(&mut *self.held.lock().unwrap()) {
            entry.state.release();
            drop(entry.state);
        }
        // Wake every active SSE socket reader and writer thread.
        for client in self.sse_clients.lock().unwrap().drain(..) {
            let _ = client.stream.shutdown(Shutdown::Both);
        }
        // Wake blocking `TcpListener::accept` cleanly.
        let wake_addr = match self.bound_addr {
            SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                SocketAddr::from(([127, 0, 0, 1], v4.port()))
            }
            SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], v6.port()))
            }
            other => other,
        };
        let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(100));
    }

    fn sync_topology(self: &Arc<Self>) {
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let graph = self.ctx.graph();
        let services = graph.services();
        for svc in &services {
            self.watch_service(&svc.name);
        }
        let members = graph.members(None);
        let mut live = self.services.lock().unwrap();
        for (svc_name, entry) in live.iter_mut() {
            for m in
                members.iter().filter(|m| &m.service == svc_name && m.kind == MemberKind::State)
            {
                if !entry.states.contains_key(&m.name) {
                    if let Ok(state) = entry.iface.state(&m.name) {
                        subscribe_state(self, svc_name, &m.name, &state);
                        entry.states.insert(m.name.clone(), state);
                    }
                }
            }
        }
    }

    fn watch_service(self: &Arc<Self>, service: &str) {
        if !self.watched_services.lock().unwrap().insert(service.to_string()) {
            return;
        }
        let engine = Arc::clone(self);
        let svc_name = service.to_string();
        let _ = self.ctx.when_service(service, move |scope_ctx, iface| {
            let gen = engine.service_gen.fetch_add(1, Ordering::Relaxed);
            let mut states = HashMap::new();
            for m in scope_ctx.graph().members(Some(&svc_name)) {
                if m.kind != MemberKind::State {
                    continue;
                }
                if let Ok(state) = iface.state(&m.name) {
                    subscribe_state(&engine, &svc_name, &m.name, &state);
                    states.insert(m.name, state);
                }
            }
            engine
                .services
                .lock()
                .unwrap()
                .insert(svc_name.clone(), LiveService { generation: gen, iface, states });

            let stop_engine = Arc::clone(&engine);
            let stop_name = svc_name.clone();
            scope_ctx.on_stop(move || {
                let mut services = stop_engine.services.lock().unwrap();
                if services.get(&stop_name).is_some_and(|s| s.generation == gen) {
                    services.remove(&stop_name);
                }
                drop(services);
                // Held labelled connections for this service are also torn down.
                let mut held = stop_engine.held.lock().unwrap();
                held.retain(|k, entry| {
                    if k.service == stop_name {
                        entry.state.release();
                        false
                    } else {
                        true
                    }
                });
            });
            Ok(())
        });
    }

    fn broadcast_sse(&self, event: &str, data: &str, target_id: Option<&str>) {
        let frame = format!("event: {event}\ndata: {data}\n\n");
        let mut clients = self.sse_clients.lock().unwrap();
        let mut dead_sessions = Vec::new();
        clients.retain(|c| {
            if let Some(id) = target_id {
                if !matches_filter(&c.filters, id) {
                    return true;
                }
            }
            match c.tx.try_send(frame.clone()) {
                Ok(()) => true,
                Err(mpsc::TrySendError::Full(_)) => true,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    dead_sessions.push(c.session.clone());
                    false
                }
            }
        });
        drop(clients);
        for session in dead_sessions {
            self.release_session(&session);
        }
    }

    fn register_sse(
        &self,
        session: String,
        filters: Vec<String>,
        tx: mpsc::SyncSender<String>,
        stream: TcpStream,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.sse_clients.lock().unwrap().push(SseClient { id, session, filters, tx, stream });
        id
    }

    fn unregister_sse(&self, id: u64, session: &str) {
        let still_has_session = {
            let mut clients = self.sse_clients.lock().unwrap();
            clients.retain(|c| c.id != id);
            clients.iter().any(|c| c.session == session)
        };
        if !still_has_session {
            self.release_session(session);
        }
    }

    fn has_live_sse(&self, session: &str) -> bool {
        self.sse_clients.lock().unwrap().iter().any(|c| c.session == session)
    }

    fn release_session(&self, session: &str) {
        let removed: Vec<HeldEntry> = {
            let mut held = self.held.lock().unwrap();
            let keys: Vec<HeldKey> =
                held.keys().filter(|k| k.session == session).cloned().collect();
            keys.into_iter().filter_map(|k| held.remove(&k)).collect()
        };
        for entry in removed {
            entry.state.release();
            drop(entry.state);
        }
    }

    fn reap_expired_leases(&self) {
        let now = Instant::now();
        let expired: Vec<HeldEntry> = {
            let mut held = self.held.lock().unwrap();
            let keys: Vec<HeldKey> = held
                .iter()
                .filter_map(|(k, v)| v.expires_at.filter(|exp| *exp <= now).map(|_| k.clone()))
                .collect();
            keys.into_iter().filter_map(|k| held.remove(&k)).collect()
        };
        for entry in expired {
            entry.state.release();
            drop(entry.state);
        }
    }

    fn state_handle(&self, service: &str, member: &str) -> Option<State> {
        let services = self.services.lock().unwrap();
        let svc = services.get(service)?;
        if let Some(st) = svc.states.get(member) {
            return Some(st.clone());
        }
        svc.iface.state(member).ok()
    }

    fn read_state_json(&self, info: &MemberInfo) -> Value {
        let control = info.control();
        let state = self.state_handle(&info.service, &info.name);
        let value = state
            .as_ref()
            .map(|st| {
                st.value(|v| match v {
                    Some(bytes) => encode_payload(bytes, control.as_ref()),
                    None => Value::Null,
                })
            })
            .unwrap_or(Value::Null);
        let mut sources = Vec::new();
        if let Some(st) = state.as_ref() {
            st.sources(|src| {
                sources.push(json!({
                    "plugin_id": src.plugin_id,
                    "plugin_name": src.plugin_name,
                    "conn": src.conn,
                    "label": src.label,
                    "rev": src.rev,
                    "changed_rev": src.changed_rev,
                    "data": encode_payload(src.data, control.as_ref()),
                }));
            });
        }
        member_json_with_state(info, control.as_ref(), value, sources)
    }

    fn write_control(
        &self,
        service: &str,
        member: &str,
        body: &Value,
    ) -> std::result::Result<(u16, Value), (u16, String)> {
        let graph = self.ctx.graph();
        let info = graph
            .members(Some(service))
            .into_iter()
            .find(|m| m.name == member)
            .ok_or((404, format!("member '{service}.{member}' not found")))?;
        if info.kind != MemberKind::State {
            return Err((403, format!("member '{service}.{member}' is not a state")));
        }
        let control = info
            .control()
            .ok_or((403, format!("member '{service}.{member}' is not a described control")))?;

        let session = body
            .get("session")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| "rest".to_string());
        let label = body
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("http:{session}"));

        if body.get("release").and_then(Value::as_bool) == Some(true) {
            let released = self.release_control(Some(&session), Some(&label), service, member);
            return Ok((200, json!({ "released": released })));
        }

        let payload = decode_control_input(&control, body).map_err(|msg| (400, msg))?;

        let iface = {
            let services = self.services.lock().unwrap();
            services
                .get(service)
                .map(|s| s.iface)
                .ok_or((503, format!("service '{service}' is not yet mirrored; try again")))?
        };

        if control.kind == ControlKind::Pulse {
            let state = iface
                .state_as(member, &label)
                .map_err(|e| (500, format!("failed to open control '{service}.{member}': {e}")))?;
            let rev = state.set(&payload);
            state.release();
            drop(state);
            return Ok((
                200,
                json!({ "service": service, "member": member, "label": label, "rev": rev, "pulsed": true }),
            ));
        }

        let lease_ms = body.get("lease_ms").and_then(Value::as_u64);
        let expires_at = if self.has_live_sse(&session) && lease_ms.is_none() {
            None
        } else {
            let ttl = lease_ms.unwrap_or(DEFAULT_LEASE_MS).clamp(10, MAX_LEASE_MS);
            Some(Instant::now() + Duration::from_millis(ttl))
        };

        let key = HeldKey {
            session: session.clone(),
            service: service.to_string(),
            member: member.to_string(),
            label: label.clone(),
        };
        let mut held = self.held.lock().unwrap();
        let rev = if let Some(existing) = held.get_mut(&key) {
            existing.expires_at = expires_at;
            existing.state.set(&payload)
        } else {
            let state = iface
                .state_as(member, &label)
                .map_err(|e| (500, format!("failed to open control '{service}.{member}': {e}")))?;
            let rev = state.set(&payload);
            held.insert(key, HeldEntry { state, expires_at });
            rev
        };
        Ok((
            200,
            json!({
                "service": service,
                "member": member,
                "session": session,
                "label": label,
                "rev": rev,
                "leased": expires_at.is_some(),
            }),
        ))
    }

    fn release_control(
        &self,
        session: Option<&str>,
        label: Option<&str>,
        service: &str,
        member: &str,
    ) -> usize {
        let removed: Vec<HeldEntry> = {
            let mut held = self.held.lock().unwrap();
            let keys: Vec<HeldKey> = held
                .keys()
                .filter(|k| {
                    k.service == service
                        && k.member == member
                        && session.is_none_or(|s| k.session == s)
                        && label.is_none_or(|l| k.label == l)
                })
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| held.remove(&k)).collect()
        };
        let count = removed.len();
        for entry in removed {
            entry.state.release();
            drop(entry.state);
        }
        count
    }
}

fn subscribe_state(engine: &Arc<Engine>, service: &str, member: &str, state: &State) {
    let eng = Arc::clone(engine);
    let svc = service.to_string();
    let mem = member.to_string();
    let id = format!("{svc}.{mem}");
    let control = engine
        .ctx
        .graph()
        .members(Some(service))
        .into_iter()
        .find(|m| m.name == member)
        .and_then(|m| m.control());
    let _ = state.subscribe(false, move |u| {
        if eng.stopping.load(Ordering::Acquire) {
            return;
        }
        let payload = json!({
            "service": svc,
            "member": mem,
            "id": id,
            "source": {
                "plugin_id": u.source.0,
                "plugin_name": u.source.1,
                "label": u.source.2,
            },
            "data": u.data.map(|b| encode_payload(b, control.as_ref())),
            "value": u.value.map(|b| encode_payload(b, control.as_ref())),
            "changed": u.changed,
        });
        eng.broadcast_sse("state", &payload.to_string(), Some(&id));
    });
}

fn run_topology_loop(ctx: Ctx, stop: Stop, engine: Arc<Engine>) {
    let mut seen = ctx.graph().topology_seq();
    let mut next_reap = Instant::now() + REAP_INTERVAL;
    while !stop.is_set() && !engine.stopping.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= next_reap {
            engine.reap_expired_leases();
            next_reap = now + REAP_INTERVAL;
        }
        let has_leases = !engine.held.lock().unwrap().is_empty();
        let wait = if has_leases { REAP_INTERVAL } else { Duration::from_millis(250) };
        let next = ctx.graph().wait_changed(seen, wait);
        if next != seen && !stop.is_set() && !engine.stopping.load(Ordering::Acquire) {
            seen = next;
            engine.sync_topology();
            if !engine.sse_clients.lock().unwrap().is_empty() {
                let payload = json!({ "seq": seen });
                engine.broadcast_sse("topology", &payload.to_string(), None);
            }
        }
    }
}

fn run_accept_loop(stop: Stop, engine: Arc<Engine>, listener: TcpListener) {
    for incoming in listener.incoming() {
        if stop.is_set() || engine.stopping.load(Ordering::Acquire) {
            break;
        }
        let Ok(stream) = incoming else { continue };
        let conn_engine = Arc::clone(&engine);
        std::thread::spawn(move || handle_connection(conn_engine, stream));
    }
}

struct HttpRequest {
    method: String,
    target: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn handle_connection(engine: Arc<Engine>, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Some(req) = read_http_request(&stream) else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };

    if let Err(why) = check_origin(&req, engine.allow_remote) {
        write_json(&mut stream, 403, &json!({ "error": why }));
        return;
    }

    if req.path == "/api/events" && req.method == "GET" {
        serve_sse(engine, stream, &req.query);
        return;
    }

    if req.path == "/api/graph" && req.method == "GET" {
        engine.sync_topology();
        let json = graph_json(&engine.ctx.graph());
        write_json(&mut stream, 200, &json);
        return;
    }

    if req.path == "/api/states" && req.method == "GET" {
        engine.sync_topology();
        let filter_svc = query_param(&req.query, "service");
        let members = engine.ctx.graph().members(filter_svc.as_deref());
        let states: Vec<Value> = members
            .into_iter()
            .filter(|m| m.kind == MemberKind::State)
            .map(|m| engine.read_state_json(&m))
            .collect();
        write_json(&mut stream, 200, &json!({ "states": states }));
        return;
    }

    if let Some(rest) = req.path.strip_prefix("/api/states/") {
        if req.method == "GET" {
            if let Some((service, member)) = split_two(rest) {
                engine.sync_topology();
                let found = engine
                    .ctx
                    .graph()
                    .members(Some(&service))
                    .into_iter()
                    .find(|m| m.name == member && m.kind == MemberKind::State);
                match found {
                    Some(info) => write_json(&mut stream, 200, &engine.read_state_json(&info)),
                    None => write_json(
                        &mut stream,
                        404,
                        &json!({ "error": format!("state '{service}.{member}' not found") }),
                    ),
                }
                return;
            }
        }
    }

    if let Some(rest) = req.path.strip_prefix("/api/controls/") {
        if let Some((service, member)) = split_two(rest) {
            match req.method.as_str() {
                "POST" | "PUT" => {
                    let body: Value = if req.body.is_empty() {
                        json!({})
                    } else {
                        match serde_json::from_slice(&req.body) {
                            Ok(v) => v,
                            Err(e) => {
                                write_json(
                                    &mut stream,
                                    400,
                                    &json!({ "error": format!("invalid JSON body: {e}") }),
                                );
                                return;
                            }
                        }
                    };
                    match engine.write_control(&service, &member, &body) {
                        Ok((code, payload)) => write_json(&mut stream, code, &payload),
                        Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })),
                    }
                    return;
                }
                "DELETE" => {
                    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                    let session = query_param(&req.query, "session")
                        .or_else(|| body.get("session").and_then(Value::as_str).map(String::from));
                    let label = query_param(&req.query, "label")
                        .or_else(|| body.get("label").and_then(Value::as_str).map(String::from));
                    let released = engine.release_control(
                        session.as_deref(),
                        label.as_deref(),
                        &service,
                        &member,
                    );
                    write_json(&mut stream, 200, &json!({ "released": released }));
                    return;
                }
                _ => {}
            }
        }
    }

    // Dispatch non-/api/* routes (such as webui) through `Hook("request")`.
    let raw_req = format_hook_request(&req);
    let (outcome, reply) = engine.request_hook.run(&raw_req);
    if outcome.stopped_by.is_some() && !reply.is_empty() {
        let _ = stream.write_all(&reply);
        let _ = stream.flush();
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    write_json(&mut stream, 404, &json!({ "error": format!("not found: {}", req.path) }));
}

/// Web pages of other sites must neither read the bus (card numbers are on it) nor press buttons,
/// whether through CORS or by DNS rebinding a name of theirs to this PC. So the API grants no
/// CORS at all, browsers may only call it from its own pages, and unless other hosts are allowed,
/// requests must be addressed to this PC by name. Clients that are not browsers send no `Origin`.
fn check_origin(req: &HttpRequest, allow_remote: bool) -> std::result::Result<(), &'static str> {
    let header = |name: &str| req.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let host = header("host").unwrap_or("");
    if !allow_remote && !is_local_host(host) {
        return Err("requests must be addressed to localhost");
    }
    if let Some(site) = header("sec-fetch-site") {
        if site != "same-origin" && site != "none" {
            return Err("cross-site requests are not allowed");
        }
    }
    if let Some(origin) = header("origin") {
        let same = origin
            .strip_prefix("http://")
            .is_some_and(|authority| authority.eq_ignore_ascii_case(host));
        if !same {
            return Err("cross-origin requests are not allowed");
        }
    }
    Ok(())
}

/// Whether `host` (a `Host` header: name or address, maybe with a port) names this PC.
fn is_local_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn serve_sse(engine: Arc<Engine>, mut stream: TcpStream, query: &str) {
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let session = query_param(query, "session")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("s-{}", engine.next_id.fetch_add(1, Ordering::Relaxed)));
    let filters = parse_filters(query);
    let replay = query_param(query, "replay").as_deref() != Some("0");

    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let Ok(reader_stream) = stream.try_clone() else { return };
    let Ok(stored_stream) = stream.try_clone() else { return };
    let (tx, rx) = mpsc::sync_channel::<String>(256);
    let client_id =
        engine.register_sse(session.clone(), filters.clone(), tx.clone(), stored_stream);

    // Send initial `session` and `snapshot` frames before live events start flowing.
    let session_msg = json!({ "session": session, "default_label": format!("http:{session}") });
    if write_sse_frame(&mut stream, "session", &session_msg.to_string()).is_err() {
        engine.unregister_sse(client_id, &session);
        return;
    }

    if replay {
        engine.sync_topology();
        let graph = engine.ctx.graph();
        let g = graph_json(&graph);
        let states: Vec<Value> = graph
            .members(None)
            .into_iter()
            .filter(|m| m.kind == MemberKind::State && matches_filter(&filters, &m.id()))
            .map(|m| engine.read_state_json(&m))
            .collect();
        let snap = json!({ "graph": g, "states": states });
        if write_sse_frame(&mut stream, "snapshot", &snap.to_string()).is_err() {
            engine.unregister_sse(client_id, &session);
            return;
        }
    }

    // Blocking FIN/RST detector: wakes immediately when client closes the socket even if idle.
    let reader_engine = Arc::clone(&engine);
    let reader_session = session.clone();
    std::thread::spawn(move || {
        let mut s = reader_stream;
        let mut buf = [0u8; 64];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        reader_engine.unregister_sse(client_id, &reader_session);
        drop(tx);
    });

    while !engine.stopping.load(Ordering::Acquire) {
        match rx.recv_timeout(SSE_KEEPALIVE) {
            Ok(frame) => {
                if stream.write_all(frame.as_bytes()).is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    engine.unregister_sse(client_id, &session);
    let _ = stream.shutdown(Shutdown::Both);
}

fn write_sse_frame(stream: &mut TcpStream, event: &str, data: &str) -> std::io::Result<()> {
    write!(stream, "event: {event}\ndata: {data}\n\n")?;
    stream.flush()
}

fn read_http_request(stream: &TcpStream) -> Option<HttpRequest> {
    let cloned = stream.try_clone().ok()?;
    let mut reader = BufReader::new(cloned);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 || request_line.len() > MAX_HEADER_BYTES {
        return None;
    }
    let mut parts = request_line.trim_end_matches(['\r', '\n']).splitn(3, ' ');
    let method = parts.next()?.to_ascii_uppercase();
    let target = parts.next()?.to_string();
    let (raw_path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q.to_string()),
        None => (target.as_str(), String::new()),
    };
    let path = percent_decode(raw_path);

    let mut headers = Vec::new();
    let mut content_length: usize = 0;
    let mut total = request_line.len();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        total += n;
        if total > MAX_HEADER_BYTES {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            let name_lc = name.trim().to_ascii_lowercase();
            let val_tr = val.trim().to_string();
            if name_lc == "content-length" {
                content_length = val_tr.parse().ok()?;
                if content_length > MAX_BODY_BYTES {
                    return None;
                }
            }
            headers.push((name_lc, val_tr));
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return None;
    }
    Some(HttpRequest { method, target, path, query, headers, body })
}

fn format_hook_request(req: &HttpRequest) -> Vec<u8> {
    let mut out = format!("{} {} HTTP/1.1\r\n", req.method, req.target);
    for (k, v) in &req.headers {
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(&req.body);
    bytes
}

fn write_json(stream: &mut TcpStream, status: u16, value: &Value) {
    let reason = status_reason(status);
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_response(stream, status, reason, "application/json; charset=utf-8", &body);
}

fn write_response(stream: &mut TcpStream, status: u16, reason: &str, ctype: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

fn split_two(rest: &str) -> Option<(String, String)> {
    let (svc, mem) = rest.split_once('/')?;
    if svc.is_empty() || mem.is_empty() || mem.contains('/') {
        return None;
    }
    Some((svc.to_string(), mem.to_string()))
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(k) == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn parse_filters(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = percent_decode(k);
        if k == "filter" || k == "member" {
            for item in percent_decode(v).split(',') {
                let item = item.trim();
                if !item.is_empty() {
                    out.push(item.to_string());
                }
            }
        }
    }
    out
}

fn matches_filter(filters: &[String], id: &str) -> bool {
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|f| {
        if let Some(prefix) = f.strip_suffix('*') {
            id.starts_with(prefix)
        } else if f.ends_with('.') {
            id.starts_with(f.as_str())
        } else {
            id == f || id.strip_prefix(f.as_str()).is_some_and(|rest| rest.starts_with('.'))
        }
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(b) = u8::from_str_radix(hex, 16) {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn merge_mode_str(mode: MergeMode) -> &'static str {
    match mode {
        MergeMode::Highest => "highest",
        MergeMode::Or => "or",
        MergeMode::Max => "max",
        MergeMode::Latest => "latest",
        MergeMode::Keyed => "keyed",
    }
}

fn control_kind_str(kind: ControlKind) -> &'static str {
    match kind {
        ControlKind::Button => "button",
        ControlKind::Pressure => "pressure",
        ControlKind::Axis => "axis",
        ControlKind::Analog => "analog",
        ControlKind::Pulse => "pulse",
    }
}

fn level_str(level: Level) -> &'static str {
    match level {
        Level::Normal => "normal",
        Level::Advanced => "advanced",
        Level::Hidden => "hidden",
    }
}

fn transform_json(t: &RefTransform) -> Value {
    match t {
        RefTransform::Identity => json!({ "kind": "identity" }),
        RefTransform::BitRemap { src_len, dst_len, pairs } => json!({
            "kind": "bit_remap",
            "src_len": src_len,
            "dst_len": dst_len,
            "pairs": pairs.iter().map(|p| json!({ "src": p.src_bit, "dst": p.dst_bit })).collect::<Vec<_>>(),
        }),
        RefTransform::IntConvert { offset, invert } => json!({
            "kind": "int_convert",
            "offset": offset,
            "invert": invert,
        }),
    }
}

fn texts_json(texts: &[srs_plugin::settings::Text]) -> Value {
    let mut map = serde_json::Map::new();
    for t in texts {
        map.insert(t.lang.clone(), json!({ "name": t.name, "doc": t.doc }));
    }
    Value::Object(map)
}

fn control_json(ctrl: &Control) -> Value {
    json!({
        "kind": control_kind_str(ctrl.kind),
        "level": level_str(ctrl.level),
        "group": ctrl.group,
        "group_texts": texts_json(&ctrl.group_texts),
        "order": ctrl.order,
        "texts": texts_json(&ctrl.texts),
    })
}

fn member_json(info: &MemberInfo) -> Value {
    let control = info.control();
    json!({
        "service": info.service,
        "name": info.name,
        "id": info.id(),
        "kind": match info.kind {
            MemberKind::State => "state",
            MemberKind::Hook => "hook",
        },
        "merge_mode": info.merge_mode.map(merge_mode_str),
        "ref_target": info.ref_target.as_ref().map(|(s, m)| json!({ "service": s, "member": m })),
        "transform": info.transform.as_ref().map(transform_json),
        "descriptor_len": info.descriptor.len(),
        "control": control.as_ref().map(control_json),
    })
}

fn member_json_with_state(
    info: &MemberInfo,
    control: Option<&Control>,
    value: Value,
    sources: Vec<Value>,
) -> Value {
    json!({
        "service": info.service,
        "name": info.name,
        "id": info.id(),
        "kind": "state",
        "merge_mode": info.merge_mode.map(merge_mode_str),
        "ref_target": info.ref_target.as_ref().map(|(s, m)| json!({ "service": s, "member": m })),
        "transform": info.transform.as_ref().map(transform_json),
        "control": control.map(control_json),
        "value": value,
        "sources": sources,
    })
}

fn graph_json(graph: &Graph) -> Value {
    let services: Vec<Value> = graph
        .services()
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "provider_id": s.provider_id,
                "provider_name": s.provider_name,
            })
        })
        .collect();
    let members: Vec<Value> = graph.members(None).iter().map(member_json).collect();
    let connections: Vec<Value> = graph
        .connections()
        .into_iter()
        .map(|c| {
            json!({
                "id": c.id,
                "plugin_id": c.plugin_id,
                "plugin_name": c.plugin_name,
                "via_service": c.via_service,
                "via_member": c.via_member,
                "label": c.label,
            })
        })
        .collect();
    json!({
        "seq": graph.topology_seq(),
        "services": services,
        "members": members,
        "connections": connections,
    })
}

fn encode_payload(bytes: &[u8], control: Option<&Control>) -> Value {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let text = if bytes.is_empty() {
        None
    } else {
        std::str::from_utf8(bytes)
            .ok()
            .filter(|s| !s.chars().any(|c| c.is_control() && c != '\n' && c != '\t'))
            .map(ToString::to_string)
    };
    let control_value = control.and_then(|c| match c.kind {
        ControlKind::Button => bytes.first().map(|&b| json!(u8::from(b != 0))),
        ControlKind::Pressure => bytes.first().map(|&b| json!(b)),
        ControlKind::Axis => bytes.get(..2).map(|b| json!(i16::from_le_bytes([b[0], b[1]]))),
        ControlKind::Analog => bytes.get(..2).map(|b| json!(u16::from_le_bytes([b[0], b[1]]))),
        ControlKind::Pulse => Some(Value::Null),
    });
    let mut map = serde_json::Map::new();
    map.insert("hex".into(), json!(hex));
    map.insert("bytes".into(), json!(bytes));
    if let Some(text) = text {
        map.insert("text".into(), json!(text));
    }
    if let Some(cv) = control_value {
        map.insert("control_value".into(), cv);
    }
    Value::Object(map)
}

fn decode_control_input(control: &Control, body: &Value) -> std::result::Result<Vec<u8>, String> {
    if let Some(hex_str) = body.get("hex").and_then(Value::as_str) {
        let bytes = parse_hex(hex_str)?;
        let ok = match control.kind {
            ControlKind::Button => bytes.len() == 1 && (bytes[0] == 0 || bytes[0] == 1),
            ControlKind::Pressure => bytes.len() == 1,
            ControlKind::Axis | ControlKind::Analog => bytes.len() == 2,
            ControlKind::Pulse => bytes.is_empty(),
        };
        if !ok {
            return Err(format!("hex payload length/value invalid for {:?}", control.kind));
        }
        return Ok(bytes);
    }

    let val = body.get("value");
    match control.kind {
        ControlKind::Button => match val {
            Some(Value::Bool(b)) => Ok(vec![u8::from(*b)]),
            Some(Value::Number(n)) => match n.as_u64() {
                Some(0) => Ok(vec![0]),
                Some(1) => Ok(vec![1]),
                _ => Err("button value must be 0, 1, or boolean".into()),
            },
            None if body.get("pressed").and_then(Value::as_bool).is_some() => {
                Ok(vec![u8::from(body["pressed"].as_bool().unwrap())])
            }
            _ => Err("button expects boolean or 0/1 'value'".into()),
        },
        ControlKind::Pressure => match val.and_then(Value::as_u64) {
            Some(n) if n <= 255 => Ok(vec![n as u8]),
            _ => Err("pressure expects integer 'value' in 0..=255".into()),
        },
        ControlKind::Axis => match val.and_then(Value::as_i64) {
            Some(n) if (i16::MIN as i64..=i16::MAX as i64).contains(&n) => {
                Ok((n as i16).to_le_bytes().to_vec())
            }
            _ => Err("axis expects integer 'value' in -32768..=32767".into()),
        },
        ControlKind::Analog => match val.and_then(Value::as_u64) {
            Some(n) if n <= u16::MAX as u64 => Ok((n as u16).to_le_bytes().to_vec()),
            _ => Err("analog expects integer 'value' in 0..=65535".into()),
        },
        ControlKind::Pulse => Ok(Vec::new()),
    }
}

fn parse_hex(s: &str) -> std::result::Result<Vec<u8>, String> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return Err("hex string must have even length".into());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().as_chunks::<2>().0 {
        let pair = std::str::from_utf8(chunk).map_err(|_| "invalid hex".to_string())?;
        let byte = u8::from_str_radix(pair, 16).map_err(|_| format!("invalid hex '{pair}'"))?;
        out.push(byte);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use srs_plugin::control::Control;
    use srs_plugin::{BitMap, Flow, MergeMode, RefTransform};
    use winhook::toml::TomlDoc;

    use crate::host::Context;
    use crate::loader::{builtin_spec, collect_builtin};
    use bus::PluginOrder;

    #[test]
    fn only_its_own_pages_and_local_names_get_through() {
        let req = |headers: &[(&str, &str)]| super::HttpRequest {
            method: "POST".into(),
            target: "/api/controls/io4/coin".into(),
            path: "/api/controls/io4/coin".into(),
            query: String::new(),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: Vec::new(),
        };
        let ok =
            |headers: &[(&str, &str)], remote| super::check_origin(&req(headers), remote).is_ok();
        // Clients that are not browsers, and the API's own pages.
        assert!(ok(&[("host", "127.0.0.1:48080")], false));
        assert!(ok(&[("host", "localhost:48080"), ("origin", "http://localhost:48080")], false));
        assert!(ok(&[("host", "[::1]:48080"), ("sec-fetch-site", "same-origin")], false));
        // Other sites, directly or by rebinding a name of theirs to this PC.
        assert!(!ok(&[("host", "127.0.0.1:48080"), ("origin", "https://evil.example")], false));
        assert!(!ok(&[("host", "127.0.0.1:48080"), ("sec-fetch-site", "cross-site")], false));
        assert!(!ok(&[("host", "evil.example:48080")], false));
        assert!(!ok(&[], false));
        // Opened up to other hosts on purpose: any name, still no other sites.
        assert!(ok(&[("host", "cabinet.lan:48080")], true));
        assert!(!ok(&[("host", "cabinet.lan:48080"), ("origin", "http://evil.example")], true));
    }

    use super::*;

    fn http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let body_bytes = body.map(|v| serde_json::to_vec(v).unwrap()).unwrap_or_default();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body_bytes.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.write_all(&body_bytes).unwrap();
        stream.flush().unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw);
        let (head, payload) = text.split_once("\r\n\r\n").unwrap();
        let code: u16 =
            head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let json: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
        (code, json)
    }

    fn read_sse_event(reader: &mut BufReader<TcpStream>) -> (String, Value) {
        let mut event = String::new();
        let mut data = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0, "unexpected EOF on SSE stream");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if !event.is_empty() || !data.is_empty() {
                    let parsed = serde_json::from_str(&data).unwrap_or(Value::Null);
                    return (event, parsed);
                }
                continue;
            }
            if let Some(ev) = trimmed.strip_prefix("event:") {
                event = ev.trim().to_string();
            } else if let Some(d) = trimmed.strip_prefix("data:") {
                data.push_str(d.trim());
            }
        }
    }

    fn setup(
        extra_toml: &str,
    ) -> (&'static bus::Bus, &'static Context, SocketAddr, Arc<Mutex<Vec<u64>>>) {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let toml = format!("[http]\nenable = true\nlisten = \"127.0.0.1:0\"\n{extra_toml}");
        let doc = TomlDoc::parse(&toml);
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDEZ")));

        let pulses = Arc::new(Mutex::new(Vec::new()));
        let pulse_log = Arc::clone(&pulses);
        let io4 = builtin_spec(|reg| {
            reg.name("mock.io4").provides("io4").on_init(|ctx| {
                let exp = ctx.provide("io4")?;
                let sw = exp.state("switches", MergeMode::Or)?;
                exp.describe("switches", &Control::analog())?;
                let adc = exp.state("adc.0", MergeMode::Highest)?;
                let coin = exp.state("coin", MergeMode::Latest)?;
                let internal = exp.state("secret", MergeMode::Highest)?;
                ctx.on_stop(move || drop((sw, adc, coin, internal)));
                Ok(())
            });
        });
        let game = builtin_spec(move |reg| {
            let pulse_log = Arc::clone(&pulse_log);
            reg.name("mock.game").provides("game").uses("io4").on_init(move |ctx| {
                let io4 = ctx.service("io4")?;
                let exp = ctx.provide("game")?;
                exp.control(
                    "btn",
                    io4.target("switches"),
                    RefTransform::BitRemap {
                        src_len: 1,
                        dst_len: 2,
                        pairs: vec![BitMap { src_bit: 0, dst_bit: 2 }],
                    },
                    Control::button()
                        .group("1P")
                        .group_text("en", "Player 1")
                        .group_text("zh", "1P 玩家")
                        .order(1)
                        .text("en", "Button", "Main button"),
                )?;
                exp.control(
                    "lever",
                    io4.target("adc.0"),
                    RefTransform::IntConvert { offset: 32768, invert: true },
                    Control::axis().group("1P").order(2).text("ja", "レバー", ""),
                )?;
                exp.control(
                    "coin",
                    io4.target("coin"),
                    RefTransform::Identity,
                    Control::pulse().group("cabinet").order(3).text("en", "Coin", ""),
                )?;
                let counter = Arc::clone(&pulse_log);
                io4.state("coin")?.subscribe(false, move |u| {
                    if let Some(d) = u.data {
                        counter.lock().unwrap().push(d.len() as u64);
                    }
                })?;
                Ok(())
            });
        });
        let http_spec = collect_builtin(PluginOrder::builtin(0, 10), register::<Http>);
        context.instances.add([io4, game, http_spec]);
        context.instances.configure_quietly(context);

        let listen_bytes = bus
            .service("http")
            .unwrap()
            .member("listen")
            .and_then(|m| match m {
                bus::Member::State(s) => s.value_bytes(),
                bus::Member::Hook(_) => None,
            })
            .unwrap();
        let addr: SocketAddr = String::from_utf8(listen_bytes).unwrap().parse().unwrap();
        (bus, context, addr, pulses)
    }

    #[test]
    fn non_loopback_bind_requires_explicit_opt_in() {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::parse("[http]\nenable = true\nlisten = \"0.0.0.0:48080\"\n");
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDEZ")));
        let http_spec = collect_builtin(PluginOrder::builtin(0, 0), register::<Http>);
        context.instances.add([http_spec]);
        context.instances.configure_quietly(context);
        assert!(bus.service("http").is_none(), "non-loopback bind must fail without allow_remote");
        context.instances.stop_all(context);
    }

    #[test]
    fn graph_states_sse_disconnect_leases_and_non_control_refusal() {
        let (bus, context, addr, pulses) = setup("");

        // 1. Graph endpoint decodes services, members, refs, transforms, and controls.
        let (code, graph) = http_request(addr, "GET", "/api/graph", None);
        assert_eq!(code, 200);
        let members = graph["members"].as_array().unwrap();
        let btn = members.iter().find(|m| m["id"] == "game.btn").unwrap();
        assert_eq!(btn["control"]["kind"], "button");
        assert_eq!(btn["control"]["group"], "1P");
        assert_eq!(btn["control"]["group_texts"]["zh"]["name"], "1P 玩家");
        assert_eq!(btn["control"]["texts"]["en"]["name"], "Button");
        assert_eq!(btn["ref_target"]["service"], "io4");
        assert_eq!(btn["ref_target"]["member"], "switches");
        assert_eq!(btn["transform"]["kind"], "bit_remap");
        assert!(graph["seq"].as_u64().is_some());

        // 2. Non-control state and hook are refused with 403 Forbidden.
        let (code, _) =
            http_request(addr, "POST", "/api/controls/io4/secret", Some(&json!({ "value": 1 })));
        assert_eq!(code, 403);
        let (code, _) =
            http_request(addr, "POST", "/api/controls/http/request", Some(&json!({ "value": 1 })));
        assert_eq!(code, 403);
        let (code, _) =
            http_request(addr, "POST", "/api/controls/io4/missing", Some(&json!({ "value": 1 })));
        assert_eq!(code, 404);

        // 3. Connect SSE stream, read session + initial snapshot, then drive a button through ref.
        let sse = TcpStream::connect(addr).unwrap();
        sse.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut sse_w = sse.try_clone().unwrap();
        sse_w
            .write_all(b"GET /api/events?session=client1&filter=game.,io4. HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut sse_r = BufReader::new(sse);
        let (ev1, session_msg) = read_sse_event(&mut sse_r);
        assert_eq!(ev1, "session");
        assert_eq!(session_msg["session"], "client1");
        let (ev2, snap_msg) = read_sse_event(&mut sse_r);
        assert_eq!(ev2, "snapshot");
        assert!(snap_msg["states"].as_array().unwrap().iter().any(|s| s["id"] == "game.btn"));

        // Press button via SSE-linked session with explicit label; check encoded ref & SSE event.
        let (code, post_res) = http_request(
            addr,
            "POST",
            "/api/controls/game/btn",
            Some(&json!({ "session": "client1", "label": "pad-A", "value": 1 })),
        );
        assert_eq!(code, 200);
        assert_eq!(post_res["leased"], false);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_btn_update = false;
        while Instant::now() < deadline {
            let (ev, payload) = read_sse_event(&mut sse_r);
            if ev == "state" && payload["id"] == "game.btn" && payload["source"]["label"] == "pad-A"
            {
                assert_eq!(payload["value"]["control_value"], 1);
                assert_eq!(payload["changed"], true);
                saw_btn_update = true;
                break;
            }
        }
        assert!(saw_btn_update);

        // `io4.switches` received encoded bit 2 (= 0x04) under `http [pad-A]`.
        let (code, sw_state) = http_request(addr, "GET", "/api/states/io4/switches", None);
        assert_eq!(code, 200);
        assert_eq!(sw_state["value"]["bytes"], json!([4, 0]));
        assert_eq!(sw_state["sources"][0]["label"], "pad-A");
        assert_eq!(sw_state["sources"][0]["plugin_name"], "http");

        // Closing the SSE TCP stream immediately releases held controls!
        drop(sse_r);
        drop(sse_w);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let (_, btn_state) = http_request(addr, "GET", "/api/states/game/btn", None);
            if btn_state["value"].is_null() && btn_state["sources"].as_array().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (_, btn_state) = http_request(addr, "GET", "/api/states/game/btn", None);
        assert!(btn_state["value"].is_null(), "held input leaked after SSE disconnect");

        // 4. Short-leased REST input expires cleanly without SSE.
        let (code, lease_res) = http_request(
            addr,
            "POST",
            "/api/controls/game/lever",
            Some(&json!({ "session": "oneoff", "label": "curl", "value": -1000, "lease_ms": 60 })),
        );
        assert_eq!(code, 200);
        assert_eq!(lease_res["leased"], true);
        let (_, lever_now) = http_request(addr, "GET", "/api/states/game/lever", None);
        assert_eq!(lever_now["value"]["control_value"], -1000);
        std::thread::sleep(Duration::from_millis(140));
        let (_, lever_after) = http_request(addr, "GET", "/api/states/game/lever", None);
        assert!(lever_after["value"].is_null(), "leased control did not auto-release");

        // 5. Pulse input triggers subscriber once and leaves zero held connection.
        let (code, pulse_res) = http_request(
            addr,
            "POST",
            "/api/controls/game/coin",
            Some(&json!({ "label": "touch" })),
        );
        assert_eq!(code, 200);
        assert_eq!(pulse_res["pulsed"], true);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && pulses.lock().unwrap().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*pulses.lock().unwrap(), vec![0]);
        assert!(bus.connections().iter().all(|c| c.via_member != "coin"));

        context.instances.stop_all(context);
    }

    #[test]
    fn hook_request_serves_custom_routes() {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::parse("[http]\nenable = true\nlisten = \"127.0.0.1:0\"\n");
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDEZ")));
        let http_spec = collect_builtin(PluginOrder::builtin(0, 0), register::<Http>);
        let ext = builtin_spec(|reg| {
            reg.name("ext").uses("http").on_init(|ctx| {
                ctx.service("http")?.hook("request")?.attach(move |hook| {
                    let first = String::from_utf8_lossy(hook.data())
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_string();
                    if first.starts_with("GET /hello ") {
                        hook.set(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld",
                        );
                        return Flow::Stop;
                    }
                    Flow::Continue
                })
            });
        });
        context.instances.add([http_spec, ext]);
        context.instances.configure_quietly(context);

        let listen_bytes = bus
            .service("http")
            .unwrap()
            .member("listen")
            .and_then(|m| match m {
                bus::Member::State(s) => s.value_bytes(),
                bus::Member::Hook(_) => None,
            })
            .unwrap();
        let addr: SocketAddr = String::from_utf8(listen_bytes).unwrap().parse().unwrap();
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.ends_with("world"));
        context.instances.stop_all(context);
    }

    #[test]
    fn sse_receives_topology_changes() {
        let (_bus, context, addr, _pulses) = setup("");
        let sse = TcpStream::connect(addr).unwrap();
        sse.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut sse_w = sse.try_clone().unwrap();
        sse_w
            .write_all(b"GET /api/events?session=topo HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut sse_r = BufReader::new(sse);
        assert_eq!(read_sse_event(&mut sse_r).0, "session");
        assert_eq!(read_sse_event(&mut sse_r).0, "snapshot");

        let late = builtin_spec(|reg| {
            reg.name("late.svc").provides("late").on_init(|ctx| {
                let exp = ctx.provide("late")?;
                let btn = exp.state("go", MergeMode::Or)?;
                exp.describe("go", &Control::button().text("en", "Go", ""))?;
                ctx.on_stop(move || drop(btn));
                Ok(())
            });
        });
        context.instances.add([late]);
        context.instances.settle(context);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_seq = None;
        while Instant::now() < deadline {
            let (ev, payload) = read_sse_event(&mut sse_r);
            if ev == "topology" {
                assert!(
                    payload.get("connections").is_none(),
                    "topology event must be lean: {payload}"
                );
                assert!(
                    payload.get("services").is_none(),
                    "topology event must be lean: {payload}"
                );
                let seq = payload["seq"].as_u64().expect("topology event must carry seq");
                let (code, graph) = http_request(addr, "GET", "/api/graph", None);
                assert_eq!(code, 200);
                if graph["services"].as_array().unwrap().iter().any(|s| s["name"] == "late") {
                    assert!(graph["seq"].as_u64().unwrap() >= seq);
                    saw_seq = Some(seq);
                    break;
                }
            }
        }
        assert!(saw_seq.is_some());
        drop(sse_r);
        drop(sse_w);
        context.instances.stop_all(context);
    }

    #[test]
    fn graph_exposes_idle_connections_through_refs_to_root() {
        let (_bus, context, addr, _pulses) = setup("");
        // Open an idle labelled connection on `game.btn` (which refs `io4.switches`).
        let binder = builtin_spec(|reg| {
            reg.name("binder").uses("game").on_init(|ctx| {
                let conn = ctx.service("game")?.state_as("btn", "KeyW")?;
                ctx.on_stop(move || drop(conn));
                Ok(())
            });
        });
        context.instances.add([binder]);
        context.instances.settle(context);

        let (code, graph) = http_request(addr, "GET", "/api/graph", None);
        assert_eq!(code, 200);
        let conns = graph["connections"].as_array().unwrap();
        assert!(conns.iter().any(|c| {
            c["plugin_name"] == "binder"
                && c["via_service"] == "game"
                && c["via_member"] == "btn"
                && c["label"] == "KeyW"
        }));

        // No value has been set yet, so live sources remain empty.
        let (code, st) = http_request(addr, "GET", "/api/states/io4/switches", None);
        assert_eq!(code, 200);
        assert!(st["sources"].as_array().unwrap().is_empty());

        context.instances.stop_all(context);
    }
}
