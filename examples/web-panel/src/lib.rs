//! A web page with what the cabinet is doing, and buttons to press. Uses whatever is there and
//! goes without the rest, so it also works if a device is off or belongs to another plugin.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use srs_plugin::builtin::{Button, Card, Io4, Led15070, Nfc, Vfd};
use srs_plugin::games::{Mai2, Mu3};
use srs_plugin::{config, export, Ctx, Plugin, Result};

config! {
    struct Settings {
        /// 0.0.0.0:8080 lets others on your network in, too. There is no password.
        listen: String = "127.0.0.1:8080",
    }
}

const PAGE: &str = include_str!("index.html");
const LOG_LINES: usize = 50;

/// What the page shows and controls. Everything that is not there right now is missing or empty.
#[derive(Default)]
struct Cabinet {
    buttons: BTreeMap<String, Button>,
    io4: Option<Io4>,
    reader: Option<[u8; 3]>,
    display: Option<String>,
    boards: BTreeMap<u8, Vec<[u8; 4]>>,
    log: VecDeque<String>,
    /// Counts the changes.
    version: u64,
}

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Cabinet>>);

impl Shared {
    fn change<R>(&self, f: impl FnOnce(&mut Cabinet) -> R) -> R {
        let mut cabinet = self.0.lock().unwrap();
        cabinet.version += 1;
        f(&mut cabinet)
    }

    fn log(&self, line: impl Into<String>) {
        self.change(|c| {
            c.log.push_back(line.into());
            if c.log.len() > LOG_LINES {
                c.log.pop_front();
            }
        });
    }

    // One function per service. What they set is taken back in `on_stop` once the service is gone.

    fn nfc(&self, ctx: Ctx, nfc: Nfc) -> Result<()> {
        let shared = self.clone();
        nfc.on_led_changed(move |r, g, b| shared.change(|c| c.reader = Some([r, g, b])))?;
        let shared = self.clone();
        nfc.on_card_detected(move |event| {
            let kind = match event.card {
                Card::Mifare { .. } => "Aime or other MIFARE",
                Card::Felica { .. } => "FeliCa",
            };
            shared.log(format!("card on the reader: {kind}"));
        })?;
        let shared = self.clone();
        nfc.on_card_removed(move || shared.log("card removed"))?;

        self.change(|c| c.reader = Some([0; 3]));
        let shared = self.clone();
        ctx.on_stop(move || shared.change(|c| c.reader = None));
        Ok(())
    }

    fn vfd(&self, ctx: Ctx, vfd: Vfd) -> Result<()> {
        let shared = self.clone();
        vfd.on_text_written(move |_, text| {
            shared.change(|c| c.display.get_or_insert_default().push_str(text))
        })?;
        // Anything but text means that the next one goes elsewhere.
        let shared = self.clone();
        vfd.on_state_changed(move |_| shared.change(|c| c.display = Some(String::new())))?;

        self.change(|c| c.display = Some(String::new()));
        let shared = self.clone();
        ctx.on_stop(move || shared.change(|c| c.display = None));
        Ok(())
    }

    fn leds(&self, ctx: Ctx, led15070: Led15070) -> Result<()> {
        let shared = self.clone();
        led15070.on_gs_updated(move |board, leds| {
            shared.change(|c| c.boards.insert(board, leds.to_vec()));
        })?;
        let shared = self.clone();
        ctx.on_stop(move || shared.change(|c| c.boards.clear()));
        Ok(())
    }

    fn io4(&self, ctx: Ctx, io4: Io4) -> Result<()> {
        let shared = self.clone();
        io4.on_coin_inserted(move |_, _, total| shared.log(format!("coin {total}")))?;
        let service = [("test", io4.test()?), ("service", io4.service()?)];
        self.change(|c| c.io4 = Some(io4));
        let shared = self.clone();
        ctx.on_stop(move || shared.change(|c| c.io4 = None));
        self.buttons(ctx, service)
    }

    fn buttons(
        &self,
        ctx: Ctx,
        buttons: impl IntoIterator<Item = (&'static str, Button)>,
    ) -> Result<()> {
        let buttons: Vec<_> = buttons.into_iter().map(|(name, b)| (name.to_string(), b)).collect();
        let names: Vec<_> = buttons.iter().map(|(name, _)| name.clone()).collect();
        self.change(|c| c.buttons.extend(buttons));
        let shared = self.clone();
        ctx.on_stop(move || shared.change(|c| c.buttons.retain(|name, _| !names.contains(name))));
        Ok(())
    }
}

impl Cabinet {
    fn json(&self) -> String {
        let list = |items: &mut dyn Iterator<Item = String>| {
            format!("[{}]", items.collect::<Vec<_>>().join(","))
        };
        let rgb = |[r, g, b]: [u8; 3]| format!("\"rgb({r},{g},{b})\"");
        let optional = |value: Option<String>| value.unwrap_or("null".into());
        format!(
            "{{\"buttons\":{},\"coin\":{},\"reader\":{},\"display\":{},\"boards\":{},\"log\":{}}}",
            list(&mut self.buttons.keys().map(|name| quote(name))),
            self.io4.is_some(),
            optional(self.reader.map(rgb)),
            optional(self.display.as_deref().map(quote)),
            list(&mut self.boards.values().map(|leds| {
                list(&mut leds.iter().map(|&[r, g, b, _]| rgb([r, g, b])))
            })),
            list(&mut self.log.iter().map(|line| quote(line))),
        )
    }

    /// `POST /press/<button>`, `/release/<button>`, `/coin`. False if there is no such thing.
    fn control(&self, path: &str) -> bool {
        let button = |name, pressed| self.buttons.get(name).map(|b| b.set(pressed)).is_some();
        match path.trim_start_matches('/').split_once('/') {
            Some(("press", name)) => button(name, true),
            Some(("release", name)) => button(name, false),
            None if path == "/coin" => self.io4.is_some_and(|io4| io4.insert_coin(0, 1).is_ok()),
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
    shared: Shared,
    /// Their requests have not arrived completely yet.
    waiting: Vec<(TcpStream, Vec<u8>)>,
    /// Pages that want to know what changes
    watching: Vec<TcpStream>,
    version: u64,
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
                self.version = 0; // Tell it at once.
                return Ok(());
            }
            (Some("POST"), Some(path)) => {
                // Other web sites could send this as well.
                let origin = header(request, "origin").and_then(|o| o.split_once("://"));
                let allowed = origin.is_none_or(|(_, o)| Some(o) == header(request, "host"));
                match allowed && self.shared.0.lock().unwrap().control(path) {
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
        let cabinet = self.shared.0.lock().unwrap();
        if self.watching.is_empty() || cabinet.version == self.version {
            return;
        }
        self.version = cabinet.version;
        let message = format!("data: {}\n\n", cabinet.json());
        drop(cabinet);
        self.watching.retain_mut(|page| page.write_all(message.as_bytes()).is_ok());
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

        let shared = Shared::default();
        let s = shared.clone();
        ctx.when(move |ctx, nfc: Nfc| s.nfc(ctx, nfc))?;
        let s = shared.clone();
        ctx.when(move |ctx, vfd: Vfd| s.vfd(ctx, vfd))?;
        let s = shared.clone();
        ctx.when(move |ctx, led15070: Led15070| s.leds(ctx, led15070))?;
        let s = shared.clone();
        ctx.when(move |ctx, io4: Io4| s.io4(ctx, io4))?;
        let s = shared.clone();
        ctx.when(move |ctx, game: Mai2| {
            let buttons = Mai2::BUTTONS.iter().map(|name| Ok((*name, game.button(name)?)));
            s.buttons(ctx, buttons.collect::<Result<Vec<_>>>()?)
        })?;
        let s = shared.clone();
        ctx.when(move |ctx, game: Mu3| {
            let buttons = Mu3::BUTTONS.iter().map(|name| Ok((*name, game.button(name)?)));
            s.buttons(ctx, buttons.collect::<Result<Vec<_>>>()?)
        })?;
        // Another plugin, see network-card. No type needed for a single event.
        let s = shared.clone();
        ctx.when_service("network_card", move |_, card| {
            let s = s.clone();
            card.subscribe("scanned", move |_| s.log("card sent over the network"))
        })?;

        ctx.log(format!("http://{}", config.listen));
        ctx.spawn("http", move |stop| {
            let (waiting, watching) = (Vec::new(), Vec::new());
            let mut server = Server { listener, shared, waiting, watching, version: 0 };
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
    fn describes_the_cabinet_as_json() {
        let shared = Shared::default();
        assert_eq!(
            shared.0.lock().unwrap().json(),
            r#"{"buttons":[],"coin":false,"reader":null,"display":null,"boards":[],"log":[]}"#
        );
        shared.log("a \"b\"\\\n");
        shared.change(|c| {
            c.reader = Some([1, 2, 3]);
            c.boards.insert(0, vec![[4, 5, 6, 0]]);
        });
        let json = shared.0.lock().unwrap().json();
        assert!(json.contains(r#""reader":"rgb(1,2,3)""#), "{json}");
        assert!(json.contains(r#""boards":[["rgb(4,5,6)"]]"#), "{json}");
        assert!(json.contains(r#""log":["a \"b\"\\\u000a"]"#), "{json}");
    }

    #[test]
    fn finds_headers() {
        let request = "POST /coin HTTP/1.1\r\nHost: a:1\r\norigin:http://a:1\r\n\r\n";
        assert_eq!(header(request, "host"), Some("a:1"));
        assert_eq!(header(request, "Origin"), Some("http://a:1"));
        assert_eq!(header(request, "x"), None);
    }
}
