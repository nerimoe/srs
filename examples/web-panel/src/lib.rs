//! A web page with what the cabinet is doing, and live controls enumerated from the bus Graph.
//! Uses whatever is there and goes without the rest, so it works with any game or device layout.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use srs_plugin::builtin::{Card, Io4, Led15070, Nfc, Vfd};
use srs_plugin::control::{ControlKind, Level};
use srs_plugin::graph::MemberKind;
use srs_plugin::{config, export, Ctx, Event, Interface, Plugin, Result, State, When};

config! {
    #[name(en = "Web panel", zh = "网页面板", ja = "Web パネル")]
    #[doc(
        en = "A web page that shows lights, texts and cards, and has live controls to press.",
        zh = "显示灯光、文字和卡片，并按总线控件动态生成操作按钮的网页。",
        ja = "ライト、文字、カードを表示し、バス上の操作ボタンを動的に表示する Web ページ。",
    )]
    struct Settings {
        #[name(en = "Address", zh = "地址", ja = "アドレス")]
        #[doc(
            en = "0.0.0.0:8080 lets others on your network in, too. There is no password.",
            zh = "填 0.0.0.0:8080 时，同一网络里的其他设备也能打开。没有密码保护。",
            ja = "0.0.0.0:8080 にすると同じネットワークの他の機器からも開けます。パスワードはありません。",
        )]
        listen: String = "127.0.0.1:8080",
    }
}

const PAGE: &str = include_str!("index.html");
const LOG_LINES: usize = 50;

#[derive(Clone)]
enum ControlHandle {
    State { state: State, down_byte: u8 },
    Pulse { event: Event },
}

#[derive(Clone)]
struct LiveControl {
    id: String,
    service: String,
    order: u16,
    label: String,
    group: String,
    kind: &'static str,
    svc_gen: u64,
    handle: ControlHandle,
}

#[derive(Default)]
struct ControlsState {
    next_gen: AtomicU64,
    dirty: AtomicBool,
    watched_services: Mutex<BTreeSet<String>>,
    live_services: Mutex<HashMap<String, (u64, Interface)>>,
    controls: Mutex<BTreeMap<String, LiveControl>>,
}

/// What the page shows and controls. Anything may be missing, and come back later.
type LedBoards = Arc<Mutex<BTreeMap<u8, Vec<[u8; 4]>>>>;
struct Cabinet {
    ctx: Ctx,
    state: Arc<ControlsState>,
    /// Color of the card reader
    reader: When<Arc<Mutex<[u8; 3]>>>,
    display: When<Arc<Mutex<String>>>,
    boards: When<LedBoards>,
    log: Log,
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<VecDeque<String>>>);

impl Log {
    fn add(&self, line: impl Into<String>) {
        let mut lines = self.0.lock().unwrap();
        lines.push_back(line.into());
        if lines.len() > LOG_LINES {
            lines.pop_front();
        }
    }
}

impl Cabinet {
    fn new(ctx: Ctx) -> Result<Self> {
        let log = Log::default();

        let lines = log.clone();
        let _io4 = ctx.when(move |_, io4: Io4| {
            let lines = lines.clone();
            io4.on_coin_inserted(move |_, _, total| lines.add(format!("coin {total}")))?;
            Ok(io4)
        })?;

        let lines = log.clone();
        let reader = ctx.when(move |_, nfc: Nfc| {
            let color = Arc::new(Mutex::new([0; 3]));
            let (new, detected, removed) = (color.clone(), lines.clone(), lines.clone());
            nfc.on_led_changed(move |r, g, b| *new.lock().unwrap() = [r, g, b])?;
            nfc.on_card_detected(move |event| {
                let kind = match event.card {
                    Card::Mifare { .. } => "Aime or other MIFARE",
                    Card::Felica { .. } => "FeliCa",
                };
                detected.add(format!("card on the reader: {kind}"));
            })?;
            nfc.on_card_removed(move || removed.add("card removed"))?;
            Ok(color)
        })?;
        let display = ctx.when(|_, vfd: Vfd| {
            let text = Arc::new(Mutex::new(String::new()));
            let (written, changed) = (text.clone(), text.clone());
            vfd.on_text_written(move |_, more| written.lock().unwrap().push_str(more))?;
            // Anything but text means that the next one goes elsewhere.
            vfd.on_state_changed(move |_| changed.lock().unwrap().clear())?;
            Ok(text)
        })?;
        let boards = ctx.when(|_, led15070: Led15070| {
            let boards = Arc::new(Mutex::new(BTreeMap::new()));
            let new = boards.clone();
            led15070.on_gs_updated(move |board, leds| {
                new.lock().unwrap().insert(board, leds.to_vec());
            })?;
            Ok(boards)
        })?;

        // Another plugin, see network-card. No type needed for a single event.
        let lines = log.clone();
        ctx.when_service("network_card", move |_, card| {
            let lines = lines.clone();
            card.subscribe("scanned", move |_| lines.add("card sent over the network"))
        })?;

        let cabinet = Self { ctx, state: Arc::default(), reader, display, boards, log };
        cabinet.sync_controls();
        Ok(cabinet)
    }

    fn sync_controls(&self) {
        let graph = self.ctx.graph();
        let members = graph.members(None);

        let mut want = Vec::new();
        for m in members {
            let Some(ctrl) = m.control() else { continue };
            if ctrl.level != Level::Normal {
                continue;
            }
            let kind_str = match (m.kind, ctrl.kind) {
                (MemberKind::State, ControlKind::Button) => "button",
                (MemberKind::State, ControlKind::Pressure) => "pressure",
                (MemberKind::Event, ControlKind::Pulse) => "pulse",
                _ => continue,
            };
            want.push((m, ctrl, kind_str));
        }

        // Watch each service providing at least one Normal control.
        let needed_services: BTreeSet<String> =
            want.iter().map(|(m, _, _)| m.service.clone()).collect();
        for svc in &needed_services {
            if self.state.watched_services.lock().unwrap().insert(svc.clone()) {
                let state = Arc::clone(&self.state);
                let svc_name = svc.clone();
                let _ = self.ctx.when_service(svc, move |scope_ctx, iface| {
                    let gen = state.next_gen.fetch_add(1, Ordering::Relaxed) + 1;
                    state.live_services.lock().unwrap().insert(svc_name.clone(), (gen, iface));
                    state.dirty.store(true, Ordering::Release);

                    let stop_state = Arc::clone(&state);
                    let stop_svc = svc_name.clone();
                    scope_ctx.on_stop(move || {
                        let mut live = stop_state.live_services.lock().unwrap();
                        if live.get(&stop_svc).is_some_and(|&(g, _)| g == gen) {
                            live.remove(&stop_svc);
                        }
                        drop(live);
                        stop_state
                            .controls
                            .lock()
                            .unwrap()
                            .retain(|_, c| !(c.service == stop_svc && c.svc_gen == gen));
                        stop_state.dirty.store(true, Ordering::Release);
                    });
                    Ok(())
                });
            }
        }

        let live = self.state.live_services.lock().unwrap().clone();
        let mut controls = self.state.controls.lock().unwrap();
        let mut keep_ids = BTreeSet::new();

        for (m, ctrl, kind_str) in want {
            let Some(&(svc_gen, iface)) = live.get(&m.service) else {
                continue;
            };
            let id = m.id();
            keep_ids.insert(id.clone());

            let already = controls.get(&id).is_some_and(|c| c.svc_gen == svc_gen);
            if already {
                continue;
            }
            let handle = match kind_str {
                "button" => match iface.writer(&m.name, "web-panel") {
                    Ok(state) => ControlHandle::State { state, down_byte: 1 },
                    Err(_) => continue,
                },
                "pressure" => match iface.writer(&m.name, "web-panel") {
                    Ok(state) => ControlHandle::State { state, down_byte: 128 },
                    Err(_) => continue,
                },
                "pulse" => match iface.publisher(&m.name, "web-panel") {
                    Ok(event) => ControlHandle::Pulse { event },
                    Err(_) => continue,
                },
                _ => continue,
            };
            let label =
                ctrl.pick_text("en").map(|t| t.name.clone()).unwrap_or_else(|| m.name.clone());
            controls.insert(
                id.clone(),
                LiveControl {
                    id,
                    service: m.service,
                    order: ctrl.order,
                    label,
                    group: ctrl.group,
                    kind: kind_str,
                    svc_gen,
                    handle,
                },
            );
        }
        controls.retain(|id, _| keep_ids.contains(id));
    }

    fn ordered_controls(&self) -> Vec<LiveControl> {
        let mut items: Vec<LiveControl> =
            self.state.controls.lock().unwrap().values().cloned().collect();
        items.sort_by(|a, b| {
            a.service.cmp(&b.service).then(a.order.cmp(&b.order)).then(a.id.cmp(&b.id))
        });
        items
    }

    fn json(&self) -> String {
        let list = |items: &mut dyn Iterator<Item = String>| {
            format!("[{}]", items.collect::<Vec<_>>().join(","))
        };
        let rgb = |[r, g, b]: [u8; 3]| format!("\"rgb({r},{g},{b})\"");
        let optional = |value: Option<String>| value.unwrap_or("null".into());
        let boards = self.boards.get().unwrap_or_default();
        let controls = self.ordered_controls();
        format!(
            "{{\"controls\":{},\"reader\":{},\"display\":{},\"boards\":{},\"log\":{}}}",
            list(&mut controls.into_iter().map(|c| {
                format!(
                    "{{\"id\":{},\"label\":{},\"group\":{},\"kind\":{}}}",
                    quote(&c.id),
                    quote(&c.label),
                    quote(&c.group),
                    quote(c.kind),
                )
            })),
            optional(self.reader.get().map(|color| rgb(*color.lock().unwrap()))),
            optional(self.display.get().map(|text| quote(&text.lock().unwrap()))),
            list(
                &mut boards
                    .lock()
                    .unwrap()
                    .values()
                    .map(|leds| { list(&mut leds.iter().map(|&[r, g, b, _]| rgb([r, g, b]))) })
            ),
            list(&mut self.log.0.lock().unwrap().iter().map(|line| quote(line))),
        )
    }

    /// `POST /press/<id>`, `/release/<id>`, `/pulse/<id>`. False if there is no such control.
    fn control(&self, path: &str) -> bool {
        let Some((action, id)) = path.trim_start_matches('/').split_once('/') else {
            return false;
        };
        let controls = self.state.controls.lock().unwrap();
        let Some(ctrl) = controls.get(id) else {
            return false;
        };
        match (action, &ctrl.handle) {
            ("press", ControlHandle::State { state, down_byte }) => {
                state.set(&[*down_byte]);
                true
            }
            ("release", ControlHandle::State { state, .. }) => {
                state.set(&[0]);
                true
            }
            ("pulse", ControlHandle::Pulse { event }) => {
                event.publish(&[]);
                true
            }
            _ => false,
        }
    }
}

fn quote(text: &str) -> String {
    let mut out = String::from('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c < ' ' => write!(out, "\\u{:04x}", c as u32).unwrap(),
            c => out.push(c),
        }
    }
    out + "\""
}

fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// Serves everybody from one thread, so nothing in here may wait for long.
struct Server {
    listener: TcpListener,
    cabinet: Cabinet,
    topo_seq: u64,
    /// Their requests have not arrived completely yet.
    waiting: Vec<(TcpStream, Vec<u8>)>,
    /// Pages that want to know what changes
    watching: Vec<TcpStream>,
    /// What they know
    shown: String,
    looked: Instant,
}

impl Server {
    fn step(&mut self) {
        let seq = self.cabinet.ctx.graph().topology_seq();
        let dirty = self.cabinet.state.dirty.swap(false, Ordering::AcqRel);
        if seq != self.topo_seq || dirty {
            self.topo_seq = seq;
            self.cabinet.sync_controls();
        }
        while let Ok((stream, _)) = self.listener.accept() {
            if stream.set_nonblocking(true).is_ok() && self.waiting.len() < 64 {
                self.waiting.push((stream, Vec::new()));
            }
        }
        for (mut stream, mut request) in std::mem::take(&mut self.waiting) {
            let mut part = [0; 2048];
            match stream.read(&mut part) {
                Ok(1..) if request.len() > 16384 => continue,
                Ok(n @ 1..) => request.extend(&part[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                _ => continue,
            }
            if request.windows(4).any(|end| end == b"\r\n\r\n") {
                let _ = self.answer(stream, &String::from_utf8_lossy(&request));
            } else {
                self.waiting.push((stream, request));
            }
        }
        self.notify();
    }

    fn answer(&mut self, mut stream: TcpStream, request: &str) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_write_timeout(Some(Duration::from_millis(200)))?;
        let mut line = request.split(' ');
        let (status, kind, body) = match (line.next(), line.next()) {
            (Some("GET"), Some("/")) => ("200 OK", "text/html; charset=utf-8", PAGE),
            (Some("GET"), Some("/events")) => {
                stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                      Cache-Control: no-store\r\n\r\n",
                )?;
                self.watching.push(stream);
                self.shown.clear();
                return Ok(());
            }
            (Some("POST"), Some(path)) => {
                // Other web sites could send this as well.
                let origin = header(request, "origin").and_then(|o| o.split_once("://"));
                let allowed = origin.is_none_or(|(_, o)| Some(o) == header(request, "host"));
                match allowed && self.cabinet.control(path) {
                    true => ("200 OK", "text/plain", ""),
                    false => ("404 Not Found", "text/plain", ""),
                }
            }
            _ => ("404 Not Found", "text/plain", ""),
        };
        let length = body.len();
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\n\
             Connection: close\r\n\r\n{body}"
        )
    }

    fn notify(&mut self) {
        if self.watching.is_empty() || self.looked.elapsed() < Duration::from_millis(50) {
            return;
        }
        self.looked = Instant::now();
        let now = self.cabinet.json();
        if now != self.shown {
            let message = format!("data: {now}\n\n");
            self.watching.retain_mut(|page| page.write_all(message.as_bytes()).is_ok());
            self.shown = now;
        }
    }
}

struct WebPanel;
export!(WebPanel);

impl Plugin for WebPanel {
    const NAME: &'static str = "web_panel";
    type Config = Settings;
    type Uses = ();

    fn start(ctx: Ctx, config: Settings, (): ()) -> Result<Self> {
        let listener = TcpListener::bind(&config.listen)?;
        listener.set_nonblocking(true)?;

        let mut server = Server {
            listener,
            topo_seq: ctx.graph().topology_seq(),
            cabinet: Cabinet::new(ctx)?,
            waiting: Vec::new(),
            watching: Vec::new(),
            shown: String::new(),
            looked: Instant::now(),
        };
        ctx.log(format!("http://{}", config.listen));
        ctx.spawn("http", move |stop| {
            while stop.sleep(Duration::from_millis(5)) {
                server.step();
            }
        })?;
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_json() {
        assert_eq!(quote("a \"b\"\\\n中"), r#""a \"b\"\\\u000a中""#);
    }

    #[test]
    fn finds_headers() {
        let request = "POST /pulse/mai2.coin HTTP/1.1\r\nHost: a:1\r\norigin:http://a:1\r\n\r\n";
        assert_eq!(header(request, "host"), Some("a:1"));
        assert_eq!(header(request, "Origin"), Some("http://a:1"));
        assert_eq!(header(request, "x"), None);
    }
}
