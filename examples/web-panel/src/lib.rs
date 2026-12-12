//! A web page with what the cabinet is doing, and buttons to press. Uses whatever is there and
//! goes without the rest, so it also works if a device is off or belongs to another plugin.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use srs_plugin::builtin::{Button, Card, Io4, Led15070, Nfc, Vfd};
use srs_plugin::games::{Mai2, Mu3};
use srs_plugin::{config, export, Ctx, Plugin, Result, When};

config! {
    #[name(en = "Web panel", zh = "网页面板", ja = "Web パネル")]
    #[doc(
        en = "A web page that shows lights, texts and cards, and has buttons to press.",
        zh = "显示灯光、文字和卡片，并能按按钮的网页。",
        ja = "ライト、文字、カードを表示し、ボタンも押せる Web ページ。",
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

type Buttons = Vec<(&'static str, Button)>;

/// What the page shows and controls. Anything may be missing, and come back later.
struct Cabinet {
    io4: When<Io4>,
    buttons: Vec<When<Buttons>>,
    /// Color of the card reader
    reader: When<Arc<Mutex<[u8; 3]>>>,
    display: When<Arc<Mutex<String>>>,
    boards: When<Arc<Mutex<BTreeMap<u8, Vec<[u8; 4]>>>>>,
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

fn all_buttons(names: &[&'static str], get: impl Fn(&str) -> Result<Button>) -> Result<Buttons> {
    names.iter().map(|name| Ok((*name, get(name)?))).collect()
}

impl Cabinet {
    fn new(ctx: Ctx) -> Result<Self> {
        let log = Log::default();

        let lines = log.clone();
        let io4 = ctx.when(move |_, io4: Io4| {
            let lines = lines.clone();
            io4.on_coin_inserted(move |_, _, total| lines.add(format!("coin {total}")))?;
            Ok(io4)
        })?;
        let buttons = vec![
            ctx.when(|_, io4: Io4| Ok(vec![("test", io4.test()?), ("service", io4.service()?)]))?,
            // Only one of these games is there.
            ctx.when(|_, game: Mai2| all_buttons(Mai2::BUTTONS, |name| game.button(name)))?,
            ctx.when(|_, game: Mu3| all_buttons(Mu3::BUTTONS, |name| game.button(name)))?,
        ];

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
        Ok(Self { io4, buttons, reader, display, boards, log })
    }

    fn json(&self) -> String {
        let list = |items: &mut dyn Iterator<Item = String>| {
            format!("[{}]", items.collect::<Vec<_>>().join(","))
        };
        let rgb = |[r, g, b]: [u8; 3]| format!("\"rgb({r},{g},{b})\"");
        let optional = |value: Option<String>| value.unwrap_or("null".into());
        let boards = self.boards.get().unwrap_or_default();
        format!(
            "{{\"buttons\":{},\"coin\":{},\"reader\":{},\"display\":{},\"boards\":{},\"log\":{}}}",
            list(&mut self.all_buttons().map(|(name, _)| quote(name))),
            self.io4.get().is_some(),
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

    fn all_buttons(&self) -> impl Iterator<Item = (&'static str, Button)> + '_ {
        self.buttons.iter().filter_map(When::get).flatten()
    }

    /// `POST /press/<button>`, `/release/<button>`, `/coin`. False if there is no such thing.
    fn control(&self, path: &str) -> bool {
        let button = |name, pressed| {
            let found = self.all_buttons().find(|(n, _)| *n == name);
            found.map(|(_, button)| button.set(pressed)).is_some()
        };
        match path.trim_start_matches('/').split_once('/') {
            Some(("press", name)) => button(name, true),
            Some(("release", name)) => button(name, false),
            None if path == "/coin" => {
                self.io4.get().is_some_and(|io4| io4.insert_coin(0, 1).is_ok())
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
        let request = "POST /coin HTTP/1.1\r\nHost: a:1\r\norigin:http://a:1\r\n\r\n";
        assert_eq!(header(request, "host"), Some("a:1"));
        assert_eq!(header(request, "Origin"), Some("http://a:1"));
        assert_eq!(header(request, "x"), None);
    }
}
