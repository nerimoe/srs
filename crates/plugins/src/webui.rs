//! Built-in `webui` plugin (off by default): attaches to `http`'s `request` hook to serve a
//! cabinet-agnostic web UI driven completely by `/api/graph`, `/api/states`, and `/api/ws`.
//! Uses only the public [`srs_plugin`] SDK.

use srs_plugin::plugin::register;
use srs_plugin::{config, service, Ctx, Flow, Plugin, Registrar, Result, Update};

pub const ALL: [fn(&mut Registrar<'_>); 1] = [register::<WebUi>];

const HTML: &str = include_str!("webui.html");

service! {
    pub struct Http("http");
}

config! {
    #[name(en = "Web UI", zh = "网页控制台", ja = "Web UI")]
    #[doc(
        en = "Serves an interactive browser UI through the http plugin, built from live bus descriptors.",
        zh = "通过 http 插件提供交互式网页界面，完全由总线实时描述符动态构建。",
        ja = "バスのライブ記述子から動的に構築される対話型 Web UI を http プラグイン経由で提供します。",
    )]
    pub struct Settings {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Serve the Web UI on / and /index.html via [http].",
            zh = "通过 [http] 在 / 与 /index.html 提供网页控制台。",
            ja = "[http] を通じて / および /index.html で Web UI を配信します。",
        )]
        enable: bool = false,
    }
}

pub struct WebUi;

impl Plugin for WebUi {
    const NAME: &'static str = "webui";
    type Config = Settings;
    type Uses = Http;

    fn start(_: Ctx, _: Settings, http: Http) -> Result<Self> {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            HTML.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(HTML.as_bytes());

        http.hook("request")?.attach(move |hook| {
            let req = match std::str::from_utf8(hook.data()) {
                Ok(s) => s,
                Err(_) => return Flow::Continue,
            };
            let Some(line) = req.lines().next() else {
                return Flow::Continue;
            };
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("");
            let path = target.split('?').next().unwrap_or(target);
            if method == "GET" && (path == "/" || path == "/index.html") {
                hook.set(&response);
                return Flow::Stop;
            }
            Flow::Continue
        })?;

        Ok(Self)
    }

    fn update(&mut self, _: Ctx, _: Settings) -> Result<Update> {
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{json, Value};
    use srs_plugin::control::Control;
    use srs_plugin::{MergeMode, RefTransform};
    use winhook::toml::TomlDoc;

    use crate::host::Context;
    use crate::http::Http;
    use crate::loader::{builtin_spec, collect_builtin};
    use bus::PluginOrder;

    use super::*;

    fn http_raw(addr: SocketAddr, method: &str, path: &str, body: Option<&Value>) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).unwrap();
        let body_bytes = body.map(|v| serde_json::to_vec(v).unwrap()).unwrap_or_default();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body_bytes.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.write_all(&body_bytes).unwrap();
        stream.flush().unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, payload) = raw.split_once("\r\n\r\n").unwrap();
        let code: u16 =
            head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        (code, payload.to_string())
    }

    #[test]
    fn webui_served_through_http_hook_and_uses_api() {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::parse(
            "[http]\nenable = true\nlisten = \"127.0.0.1:0\"\n[webui]\nenable = true\n",
        );
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDEZ")));

        let io4 = builtin_spec(|reg| {
            reg.name("mock.io4").provides("io4").on_init(|ctx| {
                let exp = ctx.provide("io4")?;
                let pin = exp.state("switch.0.2", MergeMode::Or)?;
                ctx.on_stop(move || drop(pin));
                Ok(())
            });
        });
        let game = builtin_spec(|reg| {
            reg.name("mock.mai2").provides("mai2").uses("io4").on_init(|ctx| {
                let io4 = ctx.service("io4")?;
                let exp = ctx.provide("mai2")?;
                exp.control(
                    "p1_button1",
                    io4.target("switch.0.2"),
                    RefTransform::Identity,
                    Control::button()
                        .group("1P")
                        .order(1)
                        .text("en", "1P Button 1", "")
                        .text("zh", "1P 按键 1", "")
                        .text("ja", "1P ボタン1", ""),
                )?;
                Ok(())
            });
        });
        let http_spec = collect_builtin(PluginOrder::builtin(0, 10), register::<Http>);
        let webui_spec = collect_builtin(PluginOrder::builtin(0, 11), register::<WebUi>);
        context.instances.add([io4, game, http_spec, webui_spec]);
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

        // Served cleanly on `/` via http Hook("request").
        let (code, html) = http_raw(addr, "GET", "/", None);
        assert_eq!(code, 200);
        assert!(html.contains("/api/ws"));
        assert!(!html.contains("/api/events"));
        assert!(!html.contains("/api/controls"));
        assert!(html.contains("/api/graph"));
        assert!(html.contains("Game View"));
        assert!(html.contains("Hardware View"));
        assert!(html.contains("group_texts"));
        assert!(html.contains("setPointerCapture"));
        assert!(html.contains("Internal / Undescribed States"));
        assert!(html.contains("no connections"));

        // Simulating a `webui` labelled button input over `/api/ws`.
        let mut ws = TcpStream::connect(addr).unwrap();
        ws.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let req = format!(
            "GET /api/ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(req.as_bytes()).unwrap();
        ws.flush().unwrap();
        let mut buf = [0u8; 512];
        let mut head = Vec::new();
        loop {
            let n = ws.read(&mut buf).unwrap();
            assert!(n > 0);
            head.extend_from_slice(&buf[..n]);
            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101 "));

        let msg =
            json!({ "op": "set", "id": "mai2.p1_button1", "label": "webui", "value": 1, "req": 1 })
                .to_string();
        let bytes = msg.as_bytes();
        let mask = [0x11, 0x22, 0x33, 0x44];
        let mut frame = vec![0x81, 0x80 | (bytes.len() as u8)];
        frame.extend_from_slice(&mask);
        for (i, &b) in bytes.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        ws.write_all(&frame).unwrap();
        ws.flush().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let (code, body) = http_raw(addr, "GET", "/api/states/io4/switch.0.2", None);
            assert_eq!(code, 200);
            let parsed: Value = serde_json::from_str(&body).unwrap();
            if parsed["value"]["bytes"] == json!([1]) {
                assert_eq!(parsed["sources"][0]["label"], "webui");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for WS set");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(ws);

        context.instances.stop_all(context);
    }
}
