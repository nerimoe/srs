//! Built-in `http` plugin: exposes a std-only HTTP + RFC 6455 WebSocket API on
//! top of the public [`srs_plugin`] SDK for inspecting the live bus graph, subscribing on demand
//! to state and topology changes, driving described controls for the lifetime of a socket, and
//! delegating custom HTTP routes via `Hook("request")`.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use srs_plugin::control::{Control, ControlKind, Level};
use srs_plugin::graph::{Graph, MemberInfo, MemberKind};
use srs_plugin::plugin::register;
use srs_plugin::web::PEER_HEADER;
use srs_plugin::{
    config, Ctx, Error, Hook, Interface, MergeMode, Plugin, RefTransform, Registrar, Result, State,
    Stop, Subscription, Update,
};

pub const ALL: [fn(&mut Registrar<'_>); 1] = [register::<Http>];

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_WS_MESSAGE_BYTES: usize = 256 * 1024;
const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(15);
const DEFAULT_PING_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CLIENT_QUEUE: usize = 1024;
/// How long stopping waits for connection threads to return from the calls into the plugin that
/// they are making.
const CONNECTIONS_STOP: Duration = Duration::from_secs(2);
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

config! {
    #[name(en = "HTTP API", zh = "HTTP 接口", ja = "HTTP API")]
    #[doc(
        en = "The HTTP and WebSocket API of this PC, for the web pages and for other programs.",
        zh = "本机的 HTTP 与 WebSocket 接口，供网页界面和其他程序使用。",
        ja = "この PC の HTTP / WebSocket API。Web 画面やほかのプログラムが使います。",
    )]
    pub struct Settings {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "",
            zh = "",
            ja = "",
        )]
        enable: bool = true,
        #[name(en = "Listen address", zh = "监听地址", ja = "待ち受けアドレス")]
        #[doc(
            en = "The address and port to listen on. With port 0, the system picks one.",
            zh = "监听的地址和端口。端口为 0 时由系统分配。",
            ja = "待ち受けるアドレスとポート。ポートが 0 の場合はシステムが割り当てます。",
        )]
        listen: String = "127.0.0.1:48080",
        #[name(en = "Let other devices in", zh = "允许其他设备访问", ja = "ほかの機器からのアクセスを許可")]
        #[doc(
            en = "Needed to listen on an address other than a loopback one, such as 0.0.0.0.",
            zh = "监听地址不是本机回环地址（例如 0.0.0.0）时须开启。",
            ja = "0.0.0.0 などループバック以外のアドレスで待ち受ける場合に必要です。",
        )]
        #[advanced]
        allow_remote: bool = false,
        #[name(en = "Names of this PC", zh = "本机名称", ja = "この PC の名前")]
        #[doc(
            en = "Names that other devices reach this PC by, such as cabinet.lan. Requests under a name that is not listed are refused.",
            zh = "其他设备访问本机时使用的主机名，例如 cabinet.lan。用未列出的主机名发来的请求会被拒绝。",
            ja = "ほかの機器がこの PC にアクセスするときの名前（cabinet.lan など）。ここにない名前宛てのリクエストは拒否されます。",
        )]
        #[advanced]
        names: Vec<String> = [] as [&str; 0],
    }
}

/// Which `Host` a request may be addressed to, see [`check_origin`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Hosts {
    /// Other hosts may reach this PC, by any of its addresses.
    remote: bool,
    /// `[http] names`, which other hosts reach it by.
    names: Vec<String>,
}

impl Hosts {
    fn new(settings: &Settings) -> Self {
        let names = settings.names.iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        Self { remote: settings.allow_remote, names: names.collect() }
    }

    /// Whether `host` (a `Host` header: name or address, maybe with a port) names this PC:
    /// `localhost`, one of `names` or an address, which must be a loopback one unless other hosts
    /// may reach it. Any other name may be one that a web page of another site points at this
    /// PC (DNS rebinding), and its requests then pass as its own.
    fn allow(&self, host: &str) -> bool {
        let name = match host.strip_prefix('[') {
            Some(rest) => rest.split(']').next().unwrap_or(""),
            None => host.rsplit_once(':').map_or(host, |(name, _)| name),
        };
        name.eq_ignore_ascii_case("localhost")
            || self.names.iter().any(|n| n.eq_ignore_ascii_case(name))
            || name.parse::<std::net::IpAddr>().is_ok_and(|ip| self.remote || ip.is_loopback())
    }
}

pub struct Http {
    settings: Settings,
    _listen_state: State,
}

impl Plugin for Http {
    const NAME: &'static str = "http";
    const CATEGORY: srs_plugin::Category = srs_sega::category::SRS;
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

        let engine = Arc::new(Engine::new(ctx, bound_addr, Hosts::new(&settings), request_hook));
        engine.sync_topology();

        let topo_engine = Arc::clone(&engine);
        ctx.on_topology(move |seq| {
            if !topo_engine.stopping.load(Ordering::Acquire) {
                topo_engine.topology_seq.store(seq, Ordering::Release);
                topo_engine.sync_topology();
                topo_engine.broadcast_topology(seq);
            }
        })?;

        let accept_engine = Arc::clone(&engine);
        ctx.spawn("http-accept", move |stop| run_accept_loop(stop, accept_engine, listener))?;

        // Register shutdown last so LIFO `on_stop` wakes `accept` and sockets before thread joins.
        let stop_engine = Arc::clone(&engine);
        ctx.on_stop(move || stop_engine.shutdown());

        Ok(Self { settings, _listen_state: listen_state })
    }

    fn update(&mut self, _: Ctx, settings: Settings) -> Result<Update> {
        if settings.listen != self.settings.listen
            || Hosts::new(&settings) != Hosts::new(&self.settings)
        {
            return Ok(Update::Restart);
        }
        Ok(Update::Applied)
    }
}

struct LiveService {
    generation: u64,
    iface: Interface,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct HeldKey {
    client_id: u64,
    service: String,
    member: String,
    label: String,
}

enum WsOut {
    Text(String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(u16),
}

struct WsClient {
    sub_ids: BTreeSet<String>,
    sub_prefixes: BTreeSet<String>,
    suppressed_ids: BTreeSet<String>,
    resolved_ids: BTreeSet<String>,
    tx: mpsc::SyncSender<WsOut>,
    stream: TcpStream,
}

struct BusSubscription {
    service: String,
    generation: u64,
    sub: Option<Subscription>,
    clients: BTreeSet<u64>,
}

impl Drop for BusSubscription {
    fn drop(&mut self) {
        if let Some(sub) = self.sub.take() {
            sub.cancel();
        }
    }
}

/// The connections being served, each on a thread of its own, which is not the plugin's: it may
/// wait for a client for as long as its socket lets it, also once the plugin has stopped, so what
/// it does with the plugin goes through [`Engine::enter`].
#[derive(Default)]
struct Connections {
    next_id: u64,
    open: HashMap<u64, TcpStream>,
    /// Connection threads that are calling into the plugin right now.
    busy: usize,
    /// The plugin is stopping: no connection is taken on, and none calls into it any more.
    closed: bool,
}

/// One connection being served, until dropped, see [`Engine::serve`].
struct Serving {
    engine: Arc<Engine>,
    id: u64,
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.engine.connections.lock().unwrap().open.remove(&self.id);
    }
}

/// A connection thread calling into the plugin, see [`Engine::enter`].
struct Busy<'a>(&'a Engine);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.connections.lock().unwrap().busy -= 1;
        self.0.connections_done.notify_all();
    }
}

#[derive(Default)]
struct WsState {
    clients: HashMap<u64, WsClient>,
    subs: HashMap<String, BusSubscription>,
    held: HashMap<HeldKey, State>,
}

struct Engine {
    ctx: Ctx,
    bound_addr: SocketAddr,
    /// What requests may be addressed to.
    hosts: Hosts,
    request_hook: Hook,
    stopping: AtomicBool,
    /// Of the topology, as it was last told.
    topology_seq: AtomicU64,
    next_id: AtomicU64,
    service_gen: AtomicU64,
    ping_interval: Duration,
    ping_timeout: Duration,
    watched_services: Mutex<BTreeSet<String>>,
    services: Mutex<HashMap<String, LiveService>>,
    ws: Mutex<WsState>,
    connections: Mutex<Connections>,
    connections_done: Condvar,
}

impl Engine {
    fn new(ctx: Ctx, bound_addr: SocketAddr, hosts: Hosts, request_hook: Hook) -> Self {
        Self {
            ctx,
            bound_addr,
            hosts,
            request_hook,
            stopping: AtomicBool::new(false),
            topology_seq: AtomicU64::new(0),
            next_id: AtomicU64::new(1),
            service_gen: AtomicU64::new(1),
            ping_interval: DEFAULT_PING_INTERVAL,
            ping_timeout: DEFAULT_PING_TIMEOUT,
            watched_services: Mutex::default(),
            services: Mutex::default(),
            ws: Mutex::default(),
            connections: Mutex::default(),
            connections_done: Condvar::new(),
        }
    }

    /// Takes on `stream`, served on a thread of its own until the returned [`Serving`] is dropped,
    /// unless the plugin is stopping.
    fn serve(self: &Arc<Self>, stream: &TcpStream) -> Option<Serving> {
        let stream = stream.try_clone().ok()?;
        let mut connections = self.connections.lock().unwrap();
        if connections.closed {
            return None;
        }
        connections.next_id += 1;
        let id = connections.next_id;
        connections.open.insert(id, stream);
        Some(Serving { engine: Arc::clone(self), id })
    }

    /// Lets a connection thread call into the plugin until the returned [`Busy`] is dropped, unless
    /// the plugin is stopping: then the thread has to leave the plugin alone.
    fn enter(&self) -> Option<Busy<'_>> {
        let mut connections = self.connections.lock().unwrap();
        if connections.closed {
            return None;
        }
        connections.busy += 1;
        Some(Busy(self))
    }

    /// Ends serving: no connection is taken on or calls into the plugin from now on, the calls
    /// under way are waited for, and the sockets are shut down, so that clients see them closed.
    /// A thread that waits for its client may go on doing so (Windows does not wake a blocked
    /// `recv` for a shutdown), and leaves once it is done waiting.
    fn end_connections(&self) {
        let mut connections = self.connections.lock().unwrap();
        connections.closed = true;
        for stream in connections.open.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let (connections, waited) = self
            .connections_done
            .wait_timeout_while(connections, CONNECTIONS_STOP, |c| c.busy > 0)
            .unwrap();
        if waited.timed_out() {
            let busy = connections.busy;
            self.ctx.log(format!("{busy} connection(s) still call into http after it stopped"));
        }
    }

    fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        // First, so that no connection adds anything to what is released below.
        self.end_connections();
        let (held, subs, streams) = {
            let mut ws = self.ws.lock().unwrap();
            let held: Vec<State> = ws.held.drain().map(|(_, s)| s).collect();
            let subs: Vec<BusSubscription> = ws.subs.drain().map(|(_, s)| s).collect();
            let streams: Vec<TcpStream> = ws.clients.drain().map(|(_, c)| c.stream).collect();
            (held, subs, streams)
        };
        // Release held controls and shut down streams before dropping bus subscriptions.
        for state in held {
            state.release();
            drop(state);
        }
        for stream in streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
        drop(subs);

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
        for svc in graph.services() {
            self.watch_service(&svc.name);
        }
        self.refresh_subscriptions(&graph);
    }

    fn watch_service(self: &Arc<Self>, service: &str) {
        if !self.watched_services.lock().unwrap().insert(service.to_string()) {
            return;
        }
        let engine = Arc::clone(self);
        let svc_name = service.to_string();
        let _ = self.ctx.when_service(service, move |scope_ctx, iface| {
            let gen = engine.service_gen.fetch_add(1, Ordering::Relaxed);
            engine
                .services
                .lock()
                .unwrap()
                .insert(svc_name.clone(), LiveService { generation: gen, iface });
            engine.refresh_subscriptions(&scope_ctx.graph());

            let stop_engine = Arc::clone(&engine);
            let stop_name = svc_name.clone();
            scope_ctx.on_stop(move || {
                let mut services = stop_engine.services.lock().unwrap();
                let removed_service =
                    if services.get(&stop_name).is_some_and(|s| s.generation == gen) {
                        services.remove(&stop_name);
                        true
                    } else {
                        false
                    };
                drop(services);

                let (dropped_subs, released_held) = {
                    let mut ws = stop_engine.ws.lock().unwrap();
                    let WsState { clients, subs, held } = &mut *ws;
                    let sub_keys: Vec<String> = subs
                        .iter()
                        .filter(|(_, s)| s.service == stop_name && s.generation == gen)
                        .map(|(k, _)| k.clone())
                        .collect();
                    let dropped_subs: Vec<BusSubscription> =
                        sub_keys.into_iter().filter_map(|k| subs.remove(&k)).collect();
                    if removed_service {
                        for client in clients.values_mut() {
                            client.resolved_ids.retain(|id| subs.contains_key(id));
                        }
                    }
                    let held_keys: Vec<HeldKey> =
                        held.keys().filter(|k| k.service == stop_name).cloned().collect();
                    let released_held: Vec<State> =
                        held_keys.into_iter().filter_map(|k| held.remove(&k)).collect();
                    (dropped_subs, released_held)
                };
                for state in released_held {
                    state.release();
                    drop(state);
                }
                drop(dropped_subs);
            });
            Ok(())
        });
    }

    fn state_handle(&self, service: &str, member: &str) -> Option<State> {
        let iface = self.services.lock().unwrap().get(service).map(|s| s.iface)?;
        iface.state(member).ok()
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

    fn register_ws(&self, tx: mpsc::SyncSender<WsOut>, stream: TcpStream) -> (u64, String) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let default_label = format!("ws:{id}");
        self.ws.lock().unwrap().clients.insert(
            id,
            WsClient {
                sub_ids: BTreeSet::new(),
                sub_prefixes: BTreeSet::new(),
                suppressed_ids: BTreeSet::new(),
                resolved_ids: BTreeSet::new(),
                tx,
                stream,
            },
        );
        (id, default_label)
    }

    fn unregister_ws(&self, client_id: u64) {
        let (dropped_subs, released_held) = {
            let mut ws = self.ws.lock().unwrap();
            let Some(client) = ws.clients.remove(&client_id) else { return };
            let mut dropped_subs = Vec::new();
            for id in client.resolved_ids {
                if let Some(sub) = ws.subs.get_mut(&id) {
                    sub.clients.remove(&client_id);
                    if sub.clients.is_empty() {
                        if let Some(removed) = ws.subs.remove(&id) {
                            dropped_subs.push(removed);
                        }
                    }
                }
            }
            let held_keys: Vec<HeldKey> =
                ws.held.keys().filter(|k| k.client_id == client_id).cloned().collect();
            let released_held: Vec<State> =
                held_keys.into_iter().filter_map(|k| ws.held.remove(&k)).collect();
            (dropped_subs, released_held)
        };
        for state in released_held {
            state.release();
            drop(state);
        }
        drop(dropped_subs);
    }

    fn broadcast_topology(&self, seq: u64) {
        let text = json!({ "type": "topology", "seq": seq }).to_string();
        let ws = self.ws.lock().unwrap();
        for client in ws.clients.values() {
            let _ = client.tx.try_send(WsOut::Text(text.clone()));
        }
    }

    fn broadcast_state(&self, id: &str, text: String) {
        let ws = self.ws.lock().unwrap();
        let Some(sub) = ws.subs.get(id) else { return };
        for client_id in &sub.clients {
            if let Some(client) = ws.clients.get(client_id) {
                let _ = client.tx.try_send(WsOut::Text(text.clone()));
            }
        }
    }

    /// Ensures every member ID in `want_ids` has a live bus subscription if its service is active.
    fn ensure_bus_subs(self: &Arc<Self>, graph: &Graph, want_ids: &BTreeSet<String>) {
        if want_ids.is_empty() || self.stopping.load(Ordering::Acquire) {
            return;
        }
        let missing: Vec<String> = {
            let ws = self.ws.lock().unwrap();
            want_ids.iter().filter(|id| !ws.subs.contains_key(*id)).cloned().collect()
        };
        if missing.is_empty() {
            return;
        }
        let members = graph.members(None);
        let mut created = Vec::new();
        for id in missing {
            let Some(info) = members.iter().find(|m| m.kind == MemberKind::State && m.id() == id)
            else {
                continue;
            };
            let svc_info =
                self.services.lock().unwrap().get(&info.service).map(|s| (s.generation, s.iface));
            let Some((generation, iface)) = svc_info else { continue };
            let Ok(state) = iface.state(&info.name) else { continue };
            let Some(sub) = subscribe_state(self, info, &state) else { continue };
            created.push((id, info.service.clone(), generation, sub));
        }
        if created.is_empty() {
            return;
        }
        let mut extras = Vec::new();
        {
            let mut ws = self.ws.lock().unwrap();
            for (id, service, generation, sub) in created {
                if ws.subs.contains_key(&id) || self.stopping.load(Ordering::Acquire) {
                    extras.push(sub);
                } else {
                    ws.subs.insert(
                        id,
                        BusSubscription {
                            service,
                            generation,
                            sub: Some(sub),
                            clients: BTreeSet::new(),
                        },
                    );
                }
            }
        }
        for sub in extras {
            sub.cancel();
        }
    }

    /// Reconciles active client subscriptions whenever services or members change.
    fn refresh_subscriptions(self: &Arc<Self>, graph: &Graph) {
        let state_members: Vec<MemberInfo> =
            graph.members(None).into_iter().filter(|m| m.kind == MemberKind::State).collect();
        let live_services: HashMap<String, u64> =
            self.services.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.generation)).collect();

        let mut want_all = BTreeSet::new();
        {
            let ws = self.ws.lock().unwrap();
            if ws.clients.is_empty() {
                return;
            }
            for client in ws.clients.values() {
                for m in &state_members {
                    if !live_services.contains_key(&m.service) {
                        continue;
                    }
                    let id = m.id();
                    if client_matches_member(client, &id) {
                        want_all.insert(id);
                    }
                }
            }
        }

        self.ensure_bus_subs(graph, &want_all);

        let dropped_subs = {
            let mut ws = self.ws.lock().unwrap();
            let WsState { clients, subs, .. } = &mut *ws;
            let mut dropped_subs = Vec::new();
            let client_ids: Vec<u64> = clients.keys().copied().collect();
            for cid in client_ids {
                let Some(client) = clients.get_mut(&cid) else { continue };
                let mut next = BTreeSet::new();
                for m in &state_members {
                    let id = m.id();
                    if subs.contains_key(&id) && client_matches_member(client, &id) {
                        next.insert(id);
                    }
                }
                let added: Vec<String> = next.difference(&client.resolved_ids).cloned().collect();
                let removed: Vec<String> = client.resolved_ids.difference(&next).cloned().collect();
                client.resolved_ids = next;
                for id in added {
                    if let Some(sub) = subs.get_mut(&id) {
                        sub.clients.insert(cid);
                    }
                }
                for id in removed {
                    if let Some(sub) = subs.get_mut(&id) {
                        sub.clients.remove(&cid);
                        if sub.clients.is_empty() {
                            if let Some(s) = subs.remove(&id) {
                                dropped_subs.push(s);
                            }
                        }
                    }
                }
            }
            dropped_subs
        };
        drop(dropped_subs);
    }

    /// Adds to what a client is told of. With `replay`, the client is told what each state that
    /// this asks for has now: whether it was told of that state before does not matter, as others
    /// (`refresh_subscriptions`, when plugins come and go) may have begun to tell it just now.
    fn ws_subscribe(
        self: &Arc<Self>,
        client_id: u64,
        ids: &[String],
        prefixes: &[String],
        replay: bool,
    ) {
        let graph = self.ctx.graph();
        let state_members: Vec<MemberInfo> =
            graph.members(None).into_iter().filter(|m| m.kind == MemberKind::State).collect();
        let live_services: BTreeSet<String> =
            self.services.lock().unwrap().keys().cloned().collect();

        let want: BTreeSet<String> = {
            let mut ws = self.ws.lock().unwrap();
            let Some(client) = ws.clients.get_mut(&client_id) else { return };
            for id in ids {
                if !id.is_empty() {
                    client.suppressed_ids.remove(id);
                    client.sub_ids.insert(id.clone());
                }
            }
            for prefix in prefixes {
                client.sub_prefixes.insert(prefix.clone());
                client.suppressed_ids.retain(|id| !id.starts_with(prefix));
            }
            state_members
                .iter()
                .filter(|m| live_services.contains(&m.service))
                .filter_map(|m| {
                    let id = m.id();
                    client_matches_member(client, &id).then_some(id)
                })
                .collect()
        };

        self.ensure_bus_subs(&graph, &want);

        let (asked, tx) = {
            let mut ws = self.ws.lock().unwrap();
            let WsState { clients, subs, .. } = &mut *ws;
            let Some(client) = clients.get_mut(&client_id) else { return };
            let mut asked = Vec::new();
            for id in &want {
                let Some(sub) = subs.get_mut(id) else { continue };
                sub.clients.insert(client_id);
                client.resolved_ids.insert(id.clone());
                if ids.contains(id) || prefixes.iter().any(|prefix| id.starts_with(prefix)) {
                    asked.push(id.clone());
                }
            }
            (asked, client.tx.clone())
        };

        if replay {
            for id in asked {
                let Some(info) = state_members.iter().find(|m| m.id() == id) else { continue };
                let Some(state) = self.state_handle(&info.service, &info.name) else { continue };
                let control = info.control();
                let value = state.value(|v| v.map(|b| encode_payload(b, control.as_ref())));
                let mut frames = Vec::new();
                state.sources(|src| {
                    let changed = frames.is_empty();
                    frames.push(
                        json!({
                            "type": "state",
                            "id": id,
                            "service": info.service,
                            "member": info.name,
                            "source": {
                                "plugin_id": src.plugin_id,
                                "plugin_name": src.plugin_name,
                                "conn": src.conn,
                                "label": src.label,
                            },
                            "data": encode_payload(src.data, control.as_ref()),
                            "value": value,
                            "changed": changed,
                        })
                        .to_string(),
                    );
                });
                for frame in frames {
                    let _ = tx.try_send(WsOut::Text(frame));
                }
            }
        }
    }

    fn ws_unsubscribe(&self, client_id: u64, ids: &[String], prefixes: &[String]) {
        let dropped_subs = {
            let mut ws = self.ws.lock().unwrap();
            let Some(client) = ws.clients.get_mut(&client_id) else { return };
            for id in ids {
                client.sub_ids.remove(id);
                if client.sub_prefixes.iter().any(|p| id.starts_with(p)) {
                    client.suppressed_ids.insert(id.clone());
                }
            }
            for prefix in prefixes {
                client.sub_prefixes.remove(prefix);
                client.suppressed_ids.retain(|id| !id.starts_with(prefix));
            }
            let removed: Vec<String> = client
                .resolved_ids
                .iter()
                .filter(|id| {
                    ids.iter().any(|x| x == *id)
                        || prefixes.iter().any(|p| {
                            id.starts_with(p)
                                && !client.sub_ids.contains(*id)
                                && !client.sub_prefixes.iter().any(|sp| id.starts_with(sp))
                        })
                })
                .cloned()
                .collect();
            for id in &removed {
                client.resolved_ids.remove(id);
            }
            let mut dropped = Vec::new();
            for id in removed {
                if let Some(sub) = ws.subs.get_mut(&id) {
                    sub.clients.remove(&client_id);
                    if sub.clients.is_empty() {
                        if let Some(s) = ws.subs.remove(&id) {
                            dropped.push(s);
                        }
                    }
                }
            }
            dropped
        };
        drop(dropped_subs);
    }

    fn ws_set(
        &self,
        client_id: u64,
        default_label: &str,
        msg: &Value,
    ) -> std::result::Result<u64, String> {
        let id = msg
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing or empty 'id'".to_string())?;
        let graph = self.ctx.graph();
        let info = graph
            .members(None)
            .into_iter()
            .find(|m| m.id() == id)
            .ok_or_else(|| format!("member '{id}' not found"))?;
        if info.kind != MemberKind::State {
            return Err(format!("member '{id}' is not a state"));
        }
        let control =
            info.control().ok_or_else(|| format!("member '{id}' is not a described control"))?;
        let label = msg
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_label);
        let payload = decode_control_input(&control, msg)?;

        let iface = self
            .services
            .lock()
            .unwrap()
            .get(&info.service)
            .map(|s| s.iface)
            .ok_or_else(|| format!("service '{}' is not available", info.service))?;

        if control.kind == ControlKind::Pulse {
            let state = iface
                .state_as(&info.name, label)
                .map_err(|e| format!("failed to open control '{id}': {e}"))?;
            let rev = state.set(&payload);
            state.release();
            drop(state);
            return Ok(rev);
        }

        let key = HeldKey {
            client_id,
            service: info.service.clone(),
            member: info.name.clone(),
            label: label.to_string(),
        };
        let mut ws = self.ws.lock().unwrap();
        let rev = if let Some(existing) = ws.held.get(&key) {
            existing.set(&payload)
        } else {
            let state = iface
                .state_as(&info.name, label)
                .map_err(|e| format!("failed to open control '{id}': {e}"))?;
            let rev = state.set(&payload);
            ws.held.insert(key, state);
            rev
        };
        Ok(rev)
    }

    fn ws_release(
        &self,
        client_id: u64,
        default_label: &str,
        msg: &Value,
    ) -> std::result::Result<usize, String> {
        let id = msg
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing or empty 'id'".to_string())?;
        let label = msg
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_label);

        let graph = self.ctx.graph();
        let matched_member =
            graph.members(None).into_iter().find(|m| m.id() == id).map(|m| (m.service, m.name));

        let removed: Vec<State> = {
            let mut ws = self.ws.lock().unwrap();
            let keys: Vec<HeldKey> = ws
                .held
                .keys()
                .filter(|k| {
                    k.client_id == client_id
                        && k.label == label
                        && match &matched_member {
                            Some((svc, mem)) => k.service == *svc && k.member == *mem,
                            None => format!("{}.{}", k.service, k.member) == id,
                        }
                })
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| ws.held.remove(&k)).collect()
        };
        let count = removed.len();
        for state in removed {
            state.release();
            drop(state);
        }
        Ok(count)
    }
}

fn client_matches_member(client: &WsClient, id: &str) -> bool {
    if client.sub_ids.contains(id) {
        return true;
    }
    if client.suppressed_ids.contains(id) {
        return false;
    }
    client.sub_prefixes.iter().any(|p| id.starts_with(p))
}

fn subscribe_state(engine: &Arc<Engine>, info: &MemberInfo, state: &State) -> Option<Subscription> {
    let eng = Arc::clone(engine);
    let svc = info.service.clone();
    let mem = info.name.clone();
    let id = info.id();
    let control = info.control();
    state
        .subscribe(false, move |u| {
            if eng.stopping.load(Ordering::Acquire) {
                return;
            }
            let payload = json!({
                "type": "state",
                "id": id,
                "service": svc,
                "member": mem,
                "source": {
                    "plugin_id": u.plugin_id,
                    "plugin_name": u.plugin_name,
                    "conn": u.conn,
                    "label": u.label,
                },
                "data": u.data.map(|b| encode_payload(b, control.as_ref())),
                "value": u.value.map(|b| encode_payload(b, control.as_ref())),
                "changed": u.changed,
            });
            eng.broadcast_state(&id, payload.to_string());
        })
        .ok()
}

fn run_accept_loop(stop: Stop, engine: Arc<Engine>, listener: TcpListener) {
    for incoming in listener.incoming() {
        if stop.is_set() || engine.stopping.load(Ordering::Acquire) {
            break;
        }
        let Ok(stream) = incoming else { continue };
        let Some(serving) = engine.serve(&stream) else { break };
        let conn_engine = Arc::clone(&engine);
        std::thread::spawn(move || {
            handle_connection(conn_engine, stream);
            drop(serving);
        });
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

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

fn handle_connection(engine: Arc<Engine>, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Some((req, reader)) = read_http_request(&stream) else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };
    let engine = &engine;
    let Some(busy) = engine.enter() else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };

    if let Err(why) = check_origin(&req, &engine.hosts) {
        write_json(&mut stream, 403, &json!({ "error": why }));
        return;
    }

    if req.path == "/api/ws" && req.method == "GET" {
        serve_ws(engine, busy, stream, reader, &req);
        return;
    }

    if req.path == "/api/graph" && req.method == "GET" {
        engine.sync_topology();
        let json = graph_json(&engine.ctx.graph(), engine.topology_seq.load(Ordering::Acquire));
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

    // Everything else is up to other plugins, such as `webui`, through `Hook("request")`.
    let local = stream.peer_addr().is_ok_and(|peer| peer.ip().to_canonical().is_loopback());
    let raw_req = format_hook_request(&req, local);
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
/// CORS at all, browsers may only call it from its own pages, and requests must be addressed to
/// this PC, see [`Hosts::allow`], also where other hosts may reach it. Clients that are not
/// browsers send no `Origin`.
fn check_origin(req: &HttpRequest, hosts: &Hosts) -> std::result::Result<(), &'static str> {
    let host = req.header("host").unwrap_or("");
    if !hosts.allow(host) {
        return Err("requests must be addressed to this PC: localhost, an address or [http] names");
    }
    if let Some(site) = req.header("sec-fetch-site") {
        if site != "same-origin" && site != "none" {
            return Err("cross-site requests are not allowed");
        }
    }
    if let Some(origin) = req.header("origin") {
        // Over TLS too, as when something before srs speaks it to the browser.
        let same = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
            .is_some_and(|authority| authority.eq_ignore_ascii_case(host));
        if !same {
            return Err("cross-origin requests are not allowed");
        }
    }
    Ok(())
}

/// Serves a WebSocket, set up within `busy`. Waiting for the client's next frame is outside, see
/// [`Connections`].
fn serve_ws(
    engine: &Arc<Engine>,
    busy: Busy<'_>,
    mut stream: TcpStream,
    mut reader: BufReader<TcpStream>,
    req: &HttpRequest,
) {
    let has_upgrade =
        req.header("upgrade").is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"));
    let has_conn_upgrade = req
        .header("connection")
        .is_some_and(|v| v.split(',').any(|tok| tok.trim().eq_ignore_ascii_case("upgrade")));
    let version_ok = req.header("sec-websocket-version").is_some_and(|v| v.trim() == "13");
    let Some(ws_key) = req.header("sec-websocket-key").map(str::trim).filter(|k| !k.is_empty())
    else {
        write_json(&mut stream, 400, &json!({ "error": "missing Sec-WebSocket-Key" }));
        return;
    };
    if !has_upgrade || !has_conn_upgrade || !version_ok {
        write_json(&mut stream, 400, &json!({ "error": "invalid WebSocket upgrade headers" }));
        return;
    }

    let accept = ws_accept(ws_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if stream.write_all(handshake.as_bytes()).is_err() || stream.flush().is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    engine.sync_topology();
    let seq = engine.topology_seq.load(Ordering::Acquire);
    let Ok(mut write_stream) = stream.try_clone() else { return };
    let Ok(stored_stream) = stream.try_clone() else { return };
    let (tx, rx) = mpsc::sync_channel::<WsOut>(WS_CLIENT_QUEUE);
    let (client_id, default_label) = engine.register_ws(tx.clone(), stored_stream);

    let hello = json!({ "type": "hello", "label": default_label, "seq": seq }).to_string();
    if tx.try_send(WsOut::Text(hello)).is_err() {
        engine.unregister_ws(client_id);
        return;
    }

    let writer_handle = std::thread::spawn(move || {
        while let Ok(msg) = rx.recv() {
            let res = match msg {
                WsOut::Text(text) => write_ws_frame(&mut write_stream, 0x1, text.as_bytes()),
                WsOut::Ping(data) => write_ws_frame(&mut write_stream, 0x9, &data),
                WsOut::Pong(data) => write_ws_frame(&mut write_stream, 0xA, &data),
                WsOut::Close(code) => {
                    let _ = write_ws_frame(&mut write_stream, 0x8, &code.to_be_bytes());
                    break;
                }
            };
            if res.is_err() {
                break;
            }
        }
        let _ = write_stream.shutdown(Shutdown::Both);
    });
    drop(busy);

    let _ = reader.get_ref().set_read_timeout(Some(engine.ping_interval));
    let mut awaiting_pong: Option<Instant> = None;
    let mut frag_buf: Option<Vec<u8>> = None;

    while !engine.stopping.load(Ordering::Acquire) {
        let frame = match read_ws_frame(&mut reader, MAX_WS_MESSAGE_BYTES) {
            Ok(frame) => frame,
            Err(WsReadError::Timeout) => {
                if let Some(sent_at) = awaiting_pong {
                    if sent_at.elapsed() >= engine.ping_timeout {
                        let _ = tx.try_send(WsOut::Close(1001));
                        break;
                    }
                    continue;
                }
                awaiting_pong = Some(Instant::now());
                let _ = reader.get_ref().set_read_timeout(Some(engine.ping_timeout));
                if tx.try_send(WsOut::Ping(Vec::new())).is_err() {
                    break;
                }
                continue;
            }
            Err(WsReadError::Protocol(code)) => {
                let _ = tx.try_send(WsOut::Close(code));
                break;
            }
            Err(WsReadError::Io) => break,
        };

        match frame.opcode {
            0x8 => {
                let code = if frame.payload.len() >= 2 {
                    u16::from_be_bytes([frame.payload[0], frame.payload[1]])
                } else {
                    1000
                };
                let _ = tx.try_send(WsOut::Close(code));
                break;
            }
            0x9 => {
                if tx.try_send(WsOut::Pong(frame.payload)).is_err() {
                    break;
                }
            }
            0xA => {
                awaiting_pong = None;
                let _ = reader.get_ref().set_read_timeout(Some(engine.ping_interval));
            }
            0x1 => {
                if frag_buf.is_some() {
                    let _ = tx.try_send(WsOut::Close(1002));
                    break;
                }
                if frame.fin {
                    match String::from_utf8(frame.payload) {
                        Ok(text) => {
                            if !handle_ws_message(engine, client_id, &default_label, &tx, &text) {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.try_send(WsOut::Close(1007));
                            break;
                        }
                    }
                } else {
                    frag_buf = Some(frame.payload);
                }
            }
            0x0 => {
                let Some(buf) = frag_buf.as_mut() else {
                    let _ = tx.try_send(WsOut::Close(1002));
                    break;
                };
                if buf.len() + frame.payload.len() > MAX_WS_MESSAGE_BYTES {
                    let _ = tx.try_send(WsOut::Close(1009));
                    break;
                }
                buf.extend_from_slice(&frame.payload);
                if frame.fin {
                    let complete = frag_buf.take().unwrap();
                    match String::from_utf8(complete) {
                        Ok(text) => {
                            if !handle_ws_message(engine, client_id, &default_label, &tx, &text) {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.try_send(WsOut::Close(1007));
                            break;
                        }
                    }
                }
            }
            0x2 => {
                let _ = tx.try_send(WsOut::Close(1003));
                break;
            }
            _ => {
                let _ = tx.try_send(WsOut::Close(1002));
                break;
            }
        }
    }

    // Once the plugin is stopping, `Engine::shutdown` takes care of what the client had.
    if let Some(_busy) = engine.enter() {
        engine.unregister_ws(client_id);
    }
    drop(tx);
    let _ = writer_handle.join();
    let _ = stream.shutdown(Shutdown::Both);
}

/// [`handle_ws_text`] within [`Engine::enter`]. False if the plugin is stopping.
fn handle_ws_message(
    engine: &Arc<Engine>,
    client_id: u64,
    default_label: &str,
    tx: &mpsc::SyncSender<WsOut>,
    text: &str,
) -> bool {
    let Some(_busy) = engine.enter() else {
        return false;
    };
    handle_ws_text(engine, client_id, default_label, tx, text);
    true
}

fn handle_ws_text(
    engine: &Arc<Engine>,
    client_id: u64,
    default_label: &str,
    tx: &mpsc::SyncSender<WsOut>,
    text: &str,
) {
    let msg: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            send_ws_error(tx, None, format!("invalid JSON: {e}"));
            return;
        }
    };
    let req = msg.get("req").cloned();
    let Some(op) = msg.get("op").and_then(Value::as_str) else {
        send_ws_error(tx, req.as_ref(), "missing 'op'".to_string());
        return;
    };

    match op {
        "subscribe" => {
            let ids = match parse_str_list(msg.get("ids"), "ids") {
                Ok(v) => v,
                Err(e) => return send_ws_error(tx, req.as_ref(), e),
            };
            let prefixes = match parse_str_list(msg.get("prefixes"), "prefixes") {
                Ok(v) => v,
                Err(e) => return send_ws_error(tx, req.as_ref(), e),
            };
            let replay = match msg.get("replay") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => {
                    return send_ws_error(tx, req.as_ref(), "'replay' must be boolean".into())
                }
            };
            engine.ws_subscribe(client_id, &ids, &prefixes, replay);
            send_ws_result(tx, req.as_ref(), None, None);
        }
        "unsubscribe" => {
            let ids = match parse_str_list(msg.get("ids"), "ids") {
                Ok(v) => v,
                Err(e) => return send_ws_error(tx, req.as_ref(), e),
            };
            let prefixes = match parse_str_list(msg.get("prefixes"), "prefixes") {
                Ok(v) => v,
                Err(e) => return send_ws_error(tx, req.as_ref(), e),
            };
            engine.ws_unsubscribe(client_id, &ids, &prefixes);
            send_ws_result(tx, req.as_ref(), None, None);
        }
        "set" => match engine.ws_set(client_id, default_label, &msg) {
            Ok(rev) => send_ws_result(tx, req.as_ref(), Some(rev), None),
            Err(e) => send_ws_error(tx, req.as_ref(), e),
        },
        "release" => match engine.ws_release(client_id, default_label, &msg) {
            Ok(released) => send_ws_result(tx, req.as_ref(), None, Some(released)),
            Err(e) => send_ws_error(tx, req.as_ref(), e),
        },
        other => send_ws_error(tx, req.as_ref(), format!("unknown op '{other}'")),
    }
}

fn parse_str_list(val: Option<&Value>, field: &str) -> std::result::Result<Vec<String>, String> {
    match val {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| {
                v.as_str()
                    .map(ToString::to_string)
                    .ok_or_else(|| format!("'{field}' items must be strings"))
            })
            .collect(),
        Some(_) => Err(format!("'{field}' must be an array of strings")),
    }
}

fn send_ws_result(
    tx: &mpsc::SyncSender<WsOut>,
    req: Option<&Value>,
    rev: Option<u64>,
    released: Option<usize>,
) {
    let mut map = serde_json::Map::new();
    map.insert("type".into(), json!("result"));
    if let Some(r) = req {
        map.insert("req".into(), r.clone());
    }
    map.insert("ok".into(), json!(true));
    if let Some(r) = rev {
        map.insert("rev".into(), json!(r));
    }
    if let Some(c) = released {
        map.insert("released".into(), json!(c));
    }
    let _ = tx.try_send(WsOut::Text(Value::Object(map).to_string()));
}

fn send_ws_error(tx: &mpsc::SyncSender<WsOut>, req: Option<&Value>, error: String) {
    let mut map = serde_json::Map::new();
    map.insert("type".into(), json!("error"));
    if let Some(r) = req {
        map.insert("req".into(), r.clone());
    }
    map.insert("error".into(), json!(error));
    let _ = tx.try_send(WsOut::Text(Value::Object(map).to_string()));
}

struct WsFrame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

enum WsReadError {
    Timeout,
    Protocol(u16),
    Io,
}

fn read_ws_exact(
    reader: &mut BufReader<TcpStream>,
    buf: &mut [u8],
) -> std::result::Result<(), WsReadError> {
    match reader.read_exact(buf) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            Err(WsReadError::Timeout)
        }
        Err(_) => Err(WsReadError::Io),
    }
}

/// [`read_ws_exact`] for the rest of a frame that has begun: a timeout here is no idle connection,
/// as what was read of the frame is gone, and the stream can only be closed.
fn read_ws_rest(
    reader: &mut BufReader<TcpStream>,
    buf: &mut [u8],
) -> std::result::Result<(), WsReadError> {
    read_ws_exact(reader, buf).map_err(|e| match e {
        WsReadError::Timeout => WsReadError::Protocol(1002),
        e => e,
    })
}

/// Reads one frame. Only waiting for its first byte may time out, see [`read_ws_rest`].
fn read_ws_frame(
    reader: &mut BufReader<TcpStream>,
    max_len: usize,
) -> std::result::Result<WsFrame, WsReadError> {
    let mut hdr = [0u8; 2];
    read_ws_exact(reader, &mut hdr[..1])?;
    read_ws_rest(reader, &mut hdr[1..])?;
    let fin = (hdr[0] & 0x80) != 0;
    let rsv = hdr[0] & 0x70;
    let opcode = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    let len7 = hdr[1] & 0x7F;

    if rsv != 0 || !masked {
        return Err(WsReadError::Protocol(1002));
    }
    let is_control = (opcode & 0x08) != 0;
    if is_control && (!fin || len7 > 125) {
        return Err(WsReadError::Protocol(1002));
    }

    let len: u64 = match len7 {
        0..=125 => u64::from(len7),
        126 => {
            let mut b = [0u8; 2];
            read_ws_rest(reader, &mut b)?;
            u64::from(u16::from_be_bytes(b))
        }
        _ => {
            let mut b = [0u8; 8];
            read_ws_rest(reader, &mut b)?;
            let n = u64::from_be_bytes(b);
            if n > i64::MAX as u64 {
                return Err(WsReadError::Protocol(1002));
            }
            n
        }
    };
    if len > max_len as u64 {
        return Err(WsReadError::Protocol(1009));
    }

    let mut mask = [0u8; 4];
    read_ws_rest(reader, &mut mask)?;

    let mut payload = vec![0u8; len as usize];
    if !payload.is_empty() {
        read_ws_rest(reader, &mut payload)?;
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i & 3];
        }
    }

    Ok(WsFrame { fin, opcode, payload })
}

fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut header = Vec::with_capacity(10);
    header.push(0x80 | (opcode & 0x0F));
    match payload.len() {
        0..=125 => header.push(payload.len() as u8),
        126..=65535 => {
            header.push(126);
            header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        len => {
            header.push(127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    stream.write_all(&header)?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    stream.flush()
}

fn ws_accept(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    base64_encode(&sha1(&input))
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp =
                a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = *chunk.get(1).unwrap_or(&0) as usize;
        let b2 = *chunk.get(2).unwrap_or(&0) as usize;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) & 0x3F] as char);
        out.push(TABLE[(n >> 12) & 0x3F] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) & 0x3F] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n & 0x3F] as char } else { '=' });
    }
    out
}

fn read_http_request(stream: &TcpStream) -> Option<(HttpRequest, BufReader<TcpStream>)> {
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
    Some((HttpRequest { method, target, path, query, headers, body }, reader))
}

/// `local` is whether it comes from this PC, which is told as [`PEER_HEADER`].
fn format_hook_request(req: &HttpRequest, local: bool) -> Vec<u8> {
    let peer = if local { "local" } else { "remote" };
    let mut out = format!("{} {} HTTP/1.1\r\n{PEER_HEADER}: {peer}\r\n", req.method, req.target);
    for (k, v) in req.headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case(PEER_HEADER)) {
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

fn graph_json(graph: &Graph, seq: u64) -> Value {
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
    let listeners: Vec<Value> = graph
        .listeners()
        .into_iter()
        .map(|l| {
            json!({
                "plugin_id": l.plugin_id,
                "plugin_name": l.plugin_name,
                "service": l.service,
                "member": l.member,
            })
        })
        .collect();
    json!({
        "seq": seq,
        "services": services,
        "members": members,
        "connections": connections,
        "listeners": listeners,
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
        ControlKind::Pulse => {
            if val.is_some_and(|v| !v.is_null()) {
                return Err("pulse takes no 'value'".into());
            }
            Ok(Vec::new())
        }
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
    use crate::host::test::TestDevices as _;
    use std::io::{BufReader, Read, Write};
    use std::net::TcpStream;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use srs_plugin::command::{serve_mux, Commands, Dispatcher};
    use srs_plugin::control::Control;
    use srs_plugin::{BitMap, Flow, MergeMode, RefTransform};
    use winhook::toml::TomlDoc;

    use crate::host::Context;
    use crate::loader::{builtin_spec, collect_builtin};
    use bus::PluginOrder;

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

    struct TestWs {
        reader: BufReader<TcpStream>,
        writer: TcpStream,
    }

    impl TestWs {
        fn connect(
            addr: SocketAddr,
            extra_headers: &[(&str, &str)],
        ) -> std::result::Result<Self, (u16, Value)> {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut req =
                "GET /api/ws HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n".to_string();
            let mut has_host = false;
            for (k, v) in extra_headers {
                if k.eq_ignore_ascii_case("host") {
                    has_host = true;
                }
                req.push_str(&format!("{k}: {v}\r\n"));
            }
            if !has_host {
                req.push_str(&format!("Host: {addr}\r\n"));
            }
            req.push_str("\r\n");
            stream.write_all(req.as_bytes()).unwrap();
            stream.flush().unwrap();

            let writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap();
                assert!(n > 0, "EOF during handshake");
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let code: u16 =
                head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
            if code != 101 {
                let mut body = String::new();
                let _ = reader.read_to_string(&mut body);
                let val: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                return Err((code, val));
            }
            assert!(
                head.lines().any(|l| l
                    .eq_ignore_ascii_case("sec-websocket-accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")),
                "bad accept header:\n{head}"
            );
            Ok(Self { reader, writer })
        }

        fn send_masked(&mut self, fin: bool, opcode: u8, payload: &[u8]) {
            let mask = [0x12, 0x34, 0x56, 0x78];
            let mut frame = Vec::new();
            frame.push((if fin { 0x80 } else { 0 }) | (opcode & 0x0F));
            match payload.len() {
                0..=125 => frame.push(0x80 | payload.len() as u8),
                126..=65535 => {
                    frame.push(0x80 | 126);
                    frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
                }
                len => {
                    frame.push(0x80 | 127);
                    frame.extend_from_slice(&(len as u64).to_be_bytes());
                }
            }
            frame.extend_from_slice(&mask);
            for (i, &b) in payload.iter().enumerate() {
                frame.push(b ^ mask[i & 3]);
            }
            self.writer.write_all(&frame).unwrap();
            self.writer.flush().unwrap();
        }

        fn send_json(&mut self, val: &Value) {
            self.send_masked(true, 0x1, val.to_string().as_bytes());
        }

        fn read_frame(&mut self) -> (bool, u8, Vec<u8>) {
            let mut hdr = [0u8; 2];
            self.reader.read_exact(&mut hdr).unwrap();
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            assert_eq!(hdr[1] & 0x80, 0, "server frames must be unmasked");
            let len: usize = match hdr[1] & 0x7F {
                n @ 0..=125 => n as usize,
                126 => {
                    let mut b = [0u8; 2];
                    self.reader.read_exact(&mut b).unwrap();
                    u16::from_be_bytes(b) as usize
                }
                _ => {
                    let mut b = [0u8; 8];
                    self.reader.read_exact(&mut b).unwrap();
                    u64::from_be_bytes(b) as usize
                }
            };
            let mut payload = vec![0u8; len];
            if len > 0 {
                self.reader.read_exact(&mut payload).unwrap();
            }
            (fin, opcode, payload)
        }

        fn read_json(&mut self) -> Value {
            loop {
                let (_, opcode, payload) = self.read_frame();
                if opcode == 0x9 {
                    self.send_masked(true, 0xA, &payload);
                    continue;
                }
                assert_eq!(opcode, 0x1, "expected text frame, got opcode {opcode}");
                return serde_json::from_slice(&payload).unwrap();
            }
        }

        fn read_until(&mut self, mut pred: impl FnMut(&Value) -> bool) -> Value {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let msg = self.read_json();
                if pred(&msg) {
                    return msg;
                }
            }
            panic!("timed out waiting for matching WS message");
        }

        fn close(mut self) {
            self.send_masked(true, 0x8, &1000u16.to_be_bytes());
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let (_, op, _) = self.read_frame();
                if op == 0x8 {
                    break;
                }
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
    fn rfc6455_sha1_and_accept_vector() {
        assert_eq!(ws_accept("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn only_its_own_pages_and_local_names_get_through() {
        let req = |headers: &[(&str, &str)]| super::HttpRequest {
            method: "GET".into(),
            target: "/api/ws".into(),
            path: "/api/ws".into(),
            query: String::new(),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: Vec::new(),
        };
        let local = Hosts::default();
        let remote = Hosts { remote: true, names: vec!["Cabinet.lan".into()] };
        let ok = |headers: &[(&str, &str)], hosts: &Hosts| {
            super::check_origin(&req(headers), hosts).is_ok()
        };
        assert!(ok(&[("host", "127.0.0.1:48080")], &local));
        assert!(ok(&[("host", "localhost:48080"), ("origin", "http://localhost:48080")], &local));
        assert!(ok(&[("host", "localhost"), ("origin", "https://localhost")], &local));
        assert!(ok(&[("host", "[::1]:48080"), ("sec-fetch-site", "same-origin")], &local));
        assert!(!ok(&[("host", "127.0.0.1:48080"), ("origin", "https://evil.example")], &local));
        assert!(!ok(&[("host", "127.0.0.1:48080"), ("sec-fetch-site", "cross-site")], &local));
        assert!(!ok(&[("host", "evil.example:48080")], &local));
        assert!(!ok(&[("host", "192.168.1.5:48080")], &local));
        assert!(!ok(&[], &local));
        // Other hosts: by an address of this PC or one of its names.
        assert!(ok(&[("host", "192.168.1.5:48080")], &remote));
        assert!(ok(&[("host", "[fe80::1]:48080")], &remote));
        assert!(ok(&[("host", "cabinet.lan:48080")], &remote));
        assert!(!ok(&[("host", "cabinet.lan:48080"), ("origin", "http://evil.example")], &remote));
        // A page of another site whose name now points at this PC, asking from its own origin.
        let rebound = [("host", "evil.example:48080"), ("origin", "http://evil.example:48080")];
        assert!(!ok(&rebound, &remote));
        assert!(!ok(&rebound[..1], &remote));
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
    fn ws_handshake_security_and_frame_parsing() {
        let (_bus, context, addr, _pulses) = setup("");

        // Cross-origin and non-local Host handshakes are refused with 403.
        let (code, _) = TestWs::connect(addr, &[("Origin", "https://evil.example")]).err().unwrap();
        assert_eq!(code, 403);
        let (code, _) = TestWs::connect(addr, &[("Sec-Fetch-Site", "cross-site")]).err().unwrap();
        assert_eq!(code, 403);
        let (code, _) = TestWs::connect(addr, &[("Host", "evil.example:48080")]).err().unwrap();
        assert_eq!(code, 403);

        // Non-browser client without Origin is accepted; same-origin is accepted.
        let mut ws = TestWs::connect(addr, &[]).unwrap();
        let hello = ws.read_json();
        assert_eq!(hello["type"], "hello");
        assert!(hello["label"].as_str().unwrap().starts_with("ws:"));
        assert!(hello["seq"].as_u64().is_some());

        // Ping -> Pong echo with identical payload.
        ws.send_masked(true, 0x9, b"hi-ping");
        let (fin, op, payload) = ws.read_frame();
        assert_eq!((fin, op, payload.as_slice()), (true, 0xA, b"hi-ping".as_slice()));

        // Fragmented continuation text frame (>125 bytes exercises 16-bit length too).
        let big_id = format!("game.{}", "x".repeat(160));
        let full = json!({ "op": "set", "id": big_id, "value": 1, "req": 11 }).to_string();
        let mid = full.len() / 2;
        ws.send_masked(false, 0x1, &full.as_bytes()[..mid]);
        ws.send_masked(true, 0x0, &full.as_bytes()[mid..]);
        let err = ws.read_json();
        assert_eq!(err["type"], "error");
        assert_eq!(err["req"], 11);

        // 64-bit length frame parsing (using opcode 0x1 with 127 length tag).
        let msg = json!({ "op": "unsubscribe", "req": 12 }).to_string();
        let bytes = msg.as_bytes();
        let mask = [1, 2, 3, 4];
        let mut raw_64 = vec![0x81, 0x80 | 127];
        raw_64.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        raw_64.extend_from_slice(&mask);
        for (i, &b) in bytes.iter().enumerate() {
            raw_64.push(b ^ mask[i & 3]);
        }
        ws.writer.write_all(&raw_64).unwrap();
        ws.writer.flush().unwrap();
        let res = ws.read_json();
        assert_eq!(res, json!({ "type": "result", "req": 12, "ok": true }));
        ws.close();

        // Unmasked frame is rejected with Close(1002).
        let mut ws2 = TestWs::connect(addr, &[("Origin", &format!("http://{addr}"))]).unwrap();
        let _ = ws2.read_json();
        ws2.writer.write_all(&[0x81, 0x02, b'{', b'}']).unwrap();
        ws2.writer.flush().unwrap();
        let (_, op, payload) = ws2.read_frame();
        assert_eq!(op, 0x8);
        assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), 1002);

        // Oversize frame (> MAX_WS_MESSAGE_BYTES) is rejected with Close(1009).
        let mut ws3 = TestWs::connect(addr, &[]).unwrap();
        let _ = ws3.read_json();
        let mut hdr = vec![0x81, 0x80 | 127];
        hdr.extend_from_slice(&((MAX_WS_MESSAGE_BYTES as u64) + 1).to_be_bytes());
        hdr.extend_from_slice(&[0, 0, 0, 0]);
        ws3.writer.write_all(&hdr).unwrap();
        ws3.writer.flush().unwrap();
        let (_, op, payload) = ws3.read_frame();
        assert_eq!(op, 0x8);
        assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), 1009);

        context.instances.stop_all(context);
    }

    #[test]
    fn no_clients_means_zero_subscriptions_and_refcount_tracks_clients() {
        let (bus, context, addr, _pulses) = setup("");

        let state_of = |svc: &str, mem: &str| -> Arc<bus::State> {
            match bus.service(svc).unwrap().member(mem).unwrap() {
                bus::Member::State(s) => s,
                bus::Member::Hook(_) => panic!("not state"),
            }
        };
        let io4_switches = state_of("io4", "switches");
        let io4_secret = state_of("io4", "secret");
        let io4_adc = state_of("io4", "adc.0");

        // No client connected => zero subscriptions on every bus state.
        assert!(!io4_switches.has_subscribers());
        assert!(!io4_secret.has_subscribers());
        assert!(!io4_adc.has_subscribers());

        // REST stays read-only; old write/SSE endpoints are gone.
        assert_eq!(http_request(addr, "GET", "/api/events", None).0, 404);
        assert_eq!(http_request(addr, "POST", "/api/controls/game/btn", Some(&json!({}))).0, 404);

        // Client 1 subscribes to `game.btn` (ref -> io4.switches) with replay=false.
        let mut ws1 = TestWs::connect(addr, &[]).unwrap();
        let _ = ws1.read_json();
        ws1.send_json(&json!({ "op": "subscribe", "ids": ["game.btn"], "req": 1 }));
        assert_eq!(ws1.read_json(), json!({ "type": "result", "req": 1, "ok": true }));
        assert!(io4_switches.has_subscribers());
        assert!(!io4_secret.has_subscribers());
        assert!(!io4_adc.has_subscribers());

        // Client 2 also subscribes to `game.btn` and `game.lever`.
        let mut ws2 = TestWs::connect(addr, &[]).unwrap();
        let _ = ws2.read_json();
        ws2.send_json(&json!({ "op": "subscribe", "ids": ["game.btn", "game.lever"], "req": 2 }));
        assert_eq!(ws2.read_json(), json!({ "type": "result", "req": 2, "ok": true }));
        assert!(io4_switches.has_subscribers());
        assert!(io4_adc.has_subscribers());

        // Client 1 unsubscribes `game.btn`; `io4.switches` stays subscribed for Client 2.
        ws1.send_json(&json!({ "op": "unsubscribe", "ids": ["game.btn"], "req": 3 }));
        assert_eq!(ws1.read_json(), json!({ "type": "result", "req": 3, "ok": true }));
        assert!(io4_switches.has_subscribers());

        // Client 2 drops TCP connection => refcount hits 0 and bus unsubscribes both!
        drop(ws2);
        let deadline = Instant::now() + Duration::from_secs(2);
        while (io4_switches.has_subscribers() || io4_adc.has_subscribers())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!io4_switches.has_subscribers());
        assert!(!io4_adc.has_subscribers());
        ws1.close();

        context.instances.stop_all(context);
    }

    #[test]
    fn ws_replay_set_release_pulse_disconnect_and_non_control_refusal() {
        let (bus, context, addr, pulses) = setup("");

        let mut ws = TestWs::connect(addr, &[]).unwrap();
        let hello = ws.read_json();
        let default_label = hello["label"].as_str().unwrap().to_string();

        // Refuses non-control state, hook, and missing member.
        ws.send_json(&json!({ "op": "set", "id": "io4.secret", "value": 1, "req": 1 }));
        assert_eq!(ws.read_json()["type"], "error");
        ws.send_json(&json!({ "op": "set", "id": "http.request", "value": 1, "req": 2 }));
        assert_eq!(ws.read_json()["type"], "error");
        ws.send_json(&json!({ "op": "set", "id": "io4.missing", "value": 1, "req": 3 }));
        assert_eq!(ws.read_json()["type"], "error");

        // Set `game.lever` with default socket label first, then subscribe with replay=true.
        ws.send_json(&json!({ "op": "set", "id": "game.lever", "value": -1000, "req": 4 }));
        let res = ws.read_json();
        assert_eq!(res["type"], "result");
        assert_eq!(res["req"], 4);
        assert_eq!(res["ok"], true);
        assert!(res["rev"].as_u64().unwrap() >= 1);

        ws.send_json(&json!({ "op": "subscribe", "ids": ["game.lever", "game.btn"], "replay": true, "req": 5 }));
        let replayed = ws.read_until(|v| v["type"] == "state" && v["id"] == "game.lever");
        assert_eq!(replayed["source"]["label"], default_label);
        assert_eq!(replayed["value"]["control_value"], -1000);
        assert_eq!(
            ws.read_until(|v| v["type"] == "result" && v["req"] == 5),
            json!({ "type": "result", "req": 5, "ok": true })
        );

        // Set `game.btn` with explicit label; observe state event and encoded `io4.switches`.
        ws.send_json(
            &json!({ "op": "set", "id": "game.btn", "value": 1, "label": "my-pad", "req": 6 }),
        );
        let ev = ws.read_until(|v| v["type"] == "state" && v["id"] == "game.btn");
        assert_eq!(ev["source"]["label"], "my-pad");
        assert_eq!(ev["value"]["control_value"], 1);
        assert_eq!(ev["changed"], true);
        let (_, graph) = http_request(addr, "GET", "/api/graph", None);
        let pad = graph["connections"].as_array().unwrap().iter().find(|c| c["label"] == "my-pad");
        assert_eq!(ev["source"]["conn"], pad.unwrap()["id"], "the connection, as in the graph");

        let (code, sw_state) = http_request(addr, "GET", "/api/states/io4/switches", None);
        assert_eq!(code, 200);
        assert_eq!(sw_state["value"]["bytes"], json!([4, 0]));

        // Asked again, it is told again what the lever has: whether it was told before is nothing
        // to go by, as it may have been `refresh_subscriptions` that began to tell it.
        ws.send_json(
            &json!({ "op": "subscribe", "ids": ["game.lever"], "replay": true, "req": 60 }),
        );
        let again = ws.read_until(|v| v["type"] == "state" && v["id"] == "game.lever");
        assert_eq!(again["value"]["control_value"], -1000);
        ws.read_until(|v| v["type"] == "result" && v["req"] == 60);

        // Explicit release removes `my-pad` while `game.lever` remains held.
        ws.send_json(&json!({ "op": "release", "id": "game.btn", "label": "my-pad", "req": 7 }));
        let rel_res = ws.read_until(|v| v["type"] == "result" && v["req"] == 7);
        assert_eq!(rel_res["released"], 1);
        let (_, btn_after) = http_request(addr, "GET", "/api/states/game/btn", None);
        assert!(btn_after["value"].is_null());

        // Pulse (`set` with no value) triggers subscriber once and leaves zero connections.
        ws.send_json(&json!({ "op": "set", "id": "game.coin", "label": "touch", "req": 8 }));
        let pulse_res = ws.read_until(|v| v["type"] == "result" && v["req"] == 8);
        assert_eq!(pulse_res["ok"], true);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && pulses.lock().unwrap().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*pulses.lock().unwrap(), vec![0]);
        assert!(bus.connections().iter().all(|c| c.via_member != "coin"));

        // Closing the WS releases all remaining held inputs (`game.lever`).
        ws.close();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let (_, lever_after) = http_request(addr, "GET", "/api/states/game/lever", None);
            if lever_after["value"].is_null() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let (_, lever_after) = http_request(addr, "GET", "/api/states/game/lever", None);
        assert!(lever_after["value"].is_null(), "lever leaked after close");

        context.instances.stop_all(context);
    }

    /// An `http` whose WebSocket pings come every 40 ms and time out after as long, on a bus with
    /// the button `io4.btn`.
    fn quick_pings() -> (&'static bus::Bus, &'static Context, SocketAddr) {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::parse("");
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDEZ")));
        let io4 = builtin_spec(|reg| {
            reg.name("mock.io4").provides("io4").on_init(|ctx| {
                let exp = ctx.provide("io4")?;
                let sw = exp.state("btn", MergeMode::Or)?;
                exp.describe("btn", &Control::button().text("en", "Btn", ""))?;
                ctx.on_stop(move || drop(sw));
                Ok(())
            });
        });
        let http_test = builtin_spec(|reg| {
            reg.name("http.pingtest").provides("http").on_init(|ctx| {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let exp = ctx.provide("http")?;
                let listen = exp.state("listen", MergeMode::Highest)?;
                listen.set(addr.to_string().as_bytes());
                let hook = exp.hook("request")?;
                let mut eng = Engine::new(ctx, addr, Hosts::default(), hook);
                eng.ping_interval = Duration::from_millis(40);
                eng.ping_timeout = Duration::from_millis(40);
                let engine = Arc::new(eng);
                engine.sync_topology();
                let accept_eng = Arc::clone(&engine);
                ctx.spawn("ping-accept", move |stop| {
                    run_accept_loop(stop, accept_eng, listener);
                })?;
                let stop_eng = Arc::clone(&engine);
                ctx.on_stop(move || {
                    stop_eng.shutdown();
                    drop(listen);
                });
                Ok(())
            });
        });
        context.instances.add([io4, http_test]);
        context.instances.configure_quietly(context);

        let listen_bytes = bus
            .service("http")
            .unwrap()
            .member("listen")
            .and_then(|m| match m {
                bus::Member::State(s) => s.value_bytes(),
                _ => None,
            })
            .unwrap();
        let addr: SocketAddr = String::from_utf8(listen_bytes).unwrap().parse().unwrap();
        (bus, context, addr)
    }

    #[test]
    fn ws_ping_timeout_releases_held_inputs() {
        let (bus, context, addr) = quick_pings();
        let mut ws = TestWs::connect(addr, &[]).unwrap();
        let _ = ws.read_json();
        ws.send_json(&json!({ "op": "set", "id": "io4.btn", "value": 1, "req": 1 }));
        assert_eq!(ws.read_json()["ok"], true);
        assert_eq!(
            bus.service("io4").unwrap().member("btn").and_then(|m| match m {
                bus::Member::State(s) => s.value_bytes(),
                _ => None,
            }),
            Some(vec![1])
        );

        // Expect server Ping, then intentionally never send Pong.
        let (_, op, _) = ws.read_frame();
        assert_eq!(op, 0x9);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let val = bus.service("io4").unwrap().member("btn").and_then(|m| match m {
                bus::Member::State(s) => s.value_bytes(),
                _ => None,
            });
            if val.is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "input still held after ping timeout");
            std::thread::sleep(Duration::from_millis(10));
        }

        context.instances.stop_all(context);
    }

    #[test]
    fn a_frame_that_stalls_half_way_closes_the_socket() {
        let (_bus, context, addr) = quick_pings();
        let mut ws = TestWs::connect(addr, &[]).unwrap();
        let _ = ws.read_json();
        // The header of a masked text frame of 5 bytes, and then nothing for longer than a ping
        // interval: what comes next could not be told from a frame of its own.
        ws.writer.write_all(&[0x81, 0x85]).unwrap();
        // Pings that came before are no matter. Taken as idle, it would be pinged and then closed
        // for the pong that does not come (1001).
        let (op, payload) = loop {
            match ws.read_frame() {
                (_, 0x9, _) => continue,
                (_, op, payload) => break (op, payload),
            }
        };
        assert_eq!(op, 0x8);
        assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), 1002, "closed for the frame");
        context.instances.stop_all(context);
    }

    #[test]
    fn a_connection_left_waiting_does_not_call_in_once_http_has_stopped() {
        let (_bus, context, addr, _pulses) = setup("");
        let mut slow = TcpStream::connect(addr).unwrap();
        slow.write_all(b"GET /api/graph HTTP/1.1\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        context.instances.stop_all(context);
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());

        // The rest of the request comes once http has stopped, to the thread still waiting for it.
        let _ = slow.write_all(format!("Host: {addr}\r\n\r\n").as_bytes());
        slow.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
        let mut answer = Vec::new();
        let _ = slow.read_to_end(&mut answer);
        assert!(answer.is_empty(), "{}", String::from_utf8_lossy(&answer));
    }

    #[test]
    fn ws_receives_topology_changes_and_late_prefix_subscriptions() {
        let (_bus, context, addr, _pulses) = setup("");
        let mut ws = TestWs::connect(addr, &[]).unwrap();
        let _ = ws.read_json();
        ws.send_json(&json!({ "op": "subscribe", "prefixes": ["late."], "req": 1 }));
        assert_eq!(ws.read_json()["ok"], true);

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

        let topo = ws.read_until(|v| v["type"] == "topology");
        let seq = topo["seq"].as_u64().unwrap();
        // Settle the `when_service("late")` scope queued when the topology changed.
        context.instances.settle(context);
        let (code, graph) = http_request(addr, "GET", "/api/graph", None);
        assert_eq!(code, 200);
        assert!(graph["seq"].as_u64().unwrap() >= seq);
        assert!(graph["services"].as_array().unwrap().iter().any(|s| s["name"] == "late"));

        ws.send_json(&json!({ "op": "set", "id": "late.go", "value": 1, "req": 2 }));
        let ev = ws.read_until(|v| v["type"] == "state" && v["id"] == "late.go");
        assert_eq!(ev["value"]["control_value"], 1);

        ws.close();
        context.instances.stop_all(context);
    }

    #[test]
    fn io4_snapshot_stays_enabled_with_http_webui_and_game_view_client() {
        #[derive(Default)]
        struct TestSink(Mutex<(bool, [Option<Vec<u8>>; bus::MAX_MIRROR_SLOTS])>);
        impl bus::MirrorSink for TestSink {
            fn set_active(&self, active: bool) {
                self.0.lock().unwrap().0 = active;
            }
            fn set_slot(
                &self,
                slot: usize,
                spec: Option<&bus::ShmMirrorSpec>,
                data: Option<&[u8]>,
            ) {
                self.0.lock().unwrap().1[slot] = spec.and(data).map(<[u8]>::to_vec);
            }
        }

        fn wait_snapshot(sink: &TestSink, pred: impl Fn(Option<&[u8]>) -> bool) -> Option<Vec<u8>> {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let cur = sink.0.lock().unwrap().1.iter().find_map(|s| s.clone());
                if pred(cur.as_deref()) {
                    return cur;
                }
                assert!(Instant::now() < deadline, "timed out waiting for snapshot, last={cur:?}");
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::parse(
            "[http]\nenable = true\nlisten = \"127.0.0.1:0\"\n[webui]\nenable = true\n",
        );
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDEZ")));
        let sink = Arc::new(TestSink::default());
        let sink_attach = Arc::clone(&sink);

        let frame_spec = builtin_spec(move |reg| {
            let sink_attach = Arc::clone(&sink_attach);
            reg.name("frame.io4").provides("frame.io4").on_init(move |ctx| {
                let sdk_dev = ctx
                    .register_transport(
                        "io4",
                        &srs_plugin::device::Transport::Hid {
                            path: r"\\?\hid#io4".into(),
                            report_len: 64,
                            period_us: 1000,
                        },
                    )
                    .unwrap();
                let bus_dev = bus.find_device("io4").unwrap();
                bus_dev.attach_mirror_sink(
                    Arc::downgrade(&sink_attach) as std::sync::Weak<dyn bus::MirrorSink>
                );
                let disp = Dispatcher::provide(ctx, "frame.io4", &[])?;
                let raw_board = crate::frame::Io4Board::attach(disp, sdk_dev)?;
                sdk_dev.claim(raw_board)?;
                Ok(())
            });
        });
        let mux_spec = builtin_spec(|reg| {
            reg.name("mux.io4").provides("mux.io4").uses("frame.io4").on_init(|ctx| {
                serve_mux(ctx, "mux.io4", Commands::new(ctx.service("frame.io4")?)?)
            });
        });
        let emu_spec = collect_builtin(PluginOrder::builtin(0, 2), crate::emulate::ALL[1]);
        let game_spec = builtin_spec(|reg| {
            reg.name("game.mai2").provides("mai2").uses("io4").on_init(|ctx| {
                let io4 = ctx.service("io4")?;
                let exp = ctx.provide("mai2")?;
                exp.control(
                    "p1_button1",
                    io4.target("switch.0.2"),
                    RefTransform::Identity,
                    Control::button().group("1P").order(1).text("en", "1P Button 1", ""),
                )?;
                Ok(())
            });
        });
        let http_spec = collect_builtin(PluginOrder::builtin(0, 10), register::<Http>);
        let webui_spec =
            collect_builtin(PluginOrder::builtin(0, 11), register::<crate::webui::WebUi>);

        context.instances.add([frame_spec, mux_spec, emu_spec, game_spec, http_spec, webui_spec]);
        context.instances.configure_quietly(context);

        let listen_bytes = bus
            .service("http")
            .unwrap()
            .member("listen")
            .and_then(|m| match m {
                bus::Member::State(s) => s.value_bytes(),
                _ => None,
            })
            .unwrap();
        let addr: SocketAddr = String::from_utf8(listen_bytes).unwrap().parse().unwrap();

        // 1. With no client connected, snapshot is active and `mux.io4.commands` has 0 subscribers.
        let snap = wait_snapshot(&sink, |s| s.is_some()).unwrap();
        assert_eq!((snap.len(), snap[0]), (64, 1));
        let (_, snap_state) = http_request(addr, "GET", "/api/states/frame.io4/answer.poll", None);
        assert_eq!(snap_state["value"]["bytes"].as_array().unwrap().len(), 64);

        // 2. Connect WS client viewing Game View (subscribing to game controls + ref roots, plus a
        //    broad `mux.` prefix that includes `mux.io4.commands`: observing is not a signal).
        let mut ws = TestWs::connect(addr, &[]).unwrap();
        let _ = ws.read_json();
        ws.send_json(&json!({
            "op": "subscribe",
            "ids": ["mai2.p1_button1", "io4.switch.0.2"],
            "prefixes": ["mux."],
            "replay": true,
            "req": 1
        }));
        assert_eq!(ws.read_until(|v| v["type"] == "result" && v["req"] == 1)["ok"], true);

        let (_, snap_state) = http_request(addr, "GET", "/api/states/frame.io4/snapshot", None);
        assert_eq!(snap_state["value"]["bytes"], json!([1]), "snapshot must remain enabled");
        let commands = match bus.service("mux.io4").unwrap().member("commands").unwrap() {
            bus::Member::State(s) => s,
            bus::Member::Hook(_) => panic!("not state"),
        };
        assert!(commands.has_subscribers(), "the prefix reaches the command log, too");

        // Pressing button via WS updates the shared-memory snapshot live!
        ws.send_json(&json!({ "op": "set", "id": "mai2.p1_button1", "value": 1, "req": 2 }));
        let _ = ws.read_until(|v| v["type"] == "result" && v["req"] == 2);
        let snap = wait_snapshot(&sink, |s| {
            s.is_some_and(|b| u16::from_le_bytes([b[29], b[30]]) == (1 << 2))
        })
        .unwrap();
        assert_eq!(u16::from_le_bytes([snap[29], snap[30]]), 1 << 2);

        // 3. Subscribing to `mux.io4.commands` keeps snapshots enabled (served asynchronously via ring).
        ws.send_json(&json!({ "op": "subscribe", "ids": ["mux.io4.commands"], "req": 3 }));
        let _ = ws.read_until(|v| v["type"] == "result" && v["req"] == 3);
        let (_, snap_state) = http_request(addr, "GET", "/api/states/frame.io4/snapshot", None);
        assert_eq!(snap_state["value"]["bytes"], json!([1]), "snapshot must remain enabled");

        ws.send_json(&json!({ "op": "set", "id": "mai2.p1_button1", "value": 0, "req": 4 }));
        let _ = ws.read_until(|v| v["type"] == "result" && v["req"] == 4);
        let snap =
            wait_snapshot(&sink, |s| s.is_some_and(|b| u16::from_le_bytes([b[29], b[30]]) == 0))
                .unwrap();
        assert_eq!(u16::from_le_bytes([snap[29], snap[30]]), 0);
        ws.close();
        let (_, snap_state) = http_request(addr, "GET", "/api/states/frame.io4/answer.poll", None);
        assert_eq!(snap_state["value"]["bytes"].as_array().unwrap().len(), 64);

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
    fn graph_exposes_idle_connections_through_refs_to_root() {
        let (_bus, context, addr, _pulses) = setup("");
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

        let (code, st) = http_request(addr, "GET", "/api/states/io4/switches", None);
        assert_eq!(code, 200);
        assert!(st["sources"].as_array().unwrap().is_empty());

        context.instances.stop_all(context);
    }
}
