//! Built-in `webui` plugin (off by default): attaches to `http`'s `request` hook to serve a
//! cabinet-agnostic web UI driven completely by `/api/graph`, `/api/states`, and `/api/ws`.
//! Uses only the public [`srs_plugin`] SDK.

use serde_json::{json, Map, Value};
use srs_plugin::plugin::register;
use srs_plugin::settings::Text;
use srs_plugin::{config, service, Ctx, Flow, Plugin, Registrar, Result, Update};

pub const ALL: [fn(&mut Registrar<'_>); 1] = [register::<WebUi>];

const HTML: &str = include_str!("webui.html");

/// Where the page takes its words from.
const TEXTS_SLOT: &str = "/*SRS_UI_TEXTS*/{}";

/// The page's own words, `(key, [(language, text)])`, in the languages that control and setting
/// texts come in. The page picks them by `srs.language` as it picks those of controls, and follows
/// when it changes.
const WORDS: &[(&str, &[(&str, &str)])] = &[
    ("connecting", &[("en", "connecting..."), ("zh", "连接中…"), ("ja", "接続中…")]),
    ("reconnecting", &[("en", "reconnecting..."), ("zh", "重新连接中…"), ("ja", "再接続中…")]),
    (
        "connecting_ws",
        &[("en", "Connecting to /api/ws..."), ("zh", "正在连接 /api/ws…"), ("ja", "/api/ws に接続中…")],
    ),
    ("game_view", &[("en", "Game View"), ("zh", "游戏视图"), ("ja", "ゲームビュー")]),
    ("hardware_view", &[("en", "Hardware View"), ("zh", "硬件视图"), ("ja", "ハードウェアビュー")]),
    ("filter", &[("en", "Filter..."), ("zh", "筛选…"), ("ja", "絞り込み…")]),
    ("advanced", &[("en", "Advanced"), ("zh", "高级"), ("ja", "詳細")]),
    ("language", &[("en", "Language"), ("zh", "语言"), ("ja", "言語")]),
    ("no_connections", &[("en", "no connections"), ("zh", "无连接"), ("ja", "接続なし")]),
    ("via", &[("en", "via"), ("zh", "经由"), ("ja", "経由")]),
    ("idle", &[("en", "idle"), ("zh", "空闲"), ("ja", "待機中")]),
    ("connected_idle", &[("en", "connected, idle"), ("zh", "已连接，空闲"), ("ja", "接続済み・待機中")]),
    ("value", &[("en", "value"), ("zh", "值"), ("ja", "値")]),
    ("toggle_hold", &[("en", "Toggle hold"), ("zh", "切换保持"), ("ja", "押しっぱなしを切り替え")]),
    ("trigger_pulse", &[("en", "Trigger Pulse"), ("zh", "触发脉冲"), ("ja", "パルスを送る")]),
    ("release", &[("en", "Rel"), ("zh", "释放"), ("ja", "離す")]),
    ("pulses", &[("en", "pulses"), ("zh", "脉冲数"), ("ja", "パルス数")]),
    ("hold", &[("en", "Hold / Click"), ("zh", "按住 / 点击"), ("ja", "押す / クリック")]),
    (
        "latched",
        &[("en", "Latched (click release)"), ("zh", "已锁定（点击释放）"), ("ja", "固定中（クリックで解除）")],
    ),
    ("latch", &[("en", "Latch"), ("zh", "锁定"), ("ja", "固定")]),
    ("unlatch", &[("en", "Unlatch"), ("zh", "解锁"), ("ja", "固定解除")]),
    (
        "no_controls",
        &[
            ("en", "No described controls match the current filter. Enable a game plugin or check Advanced."),
            ("zh", "没有符合当前筛选的控件。请启用游戏插件，或勾选“高级”。"),
            ("ja", "現在の絞り込みに一致するコントロールはありません。ゲームプラグインを有効にするか、「詳細」をオンにしてください。"),
        ],
    ),
    ("provider", &[("en", "provider"), ("zh", "提供者"), ("ja", "提供元")]),
    ("other_controls", &[("en", "Other"), ("zh", "其他"), ("ja", "その他")]),
    ("root_member", &[("en", "Root Member"), ("zh", "根成员"), ("ja", "ルートメンバー")]),
    ("merge", &[("en", "Merge"), ("zh", "合并"), ("ja", "合成")]),
    ("merged_value", &[("en", "Merged Value"), ("zh", "合并值"), ("ja", "合成値")]),
    ("referrers", &[("en", "Referrers"), ("zh", "引用者"), ("ja", "参照元")]),
    (
        "connections_sources",
        &[("en", "Connections & Sources"), ("zh", "连接与来源"), ("ja", "接続とソース")],
    ),
    ("collapse", &[("en", "Collapse"), ("zh", "收起"), ("ja", "折りたたむ")]),
    ("show_all", &[("en", "Show all"), ("zh", "全部显示"), ("ja", "すべて表示")]),
    (
        "no_roots",
        &[
            ("en", "No root state members match the filter."),
            ("zh", "没有符合筛选的根状态成员。"),
            ("ja", "絞り込みに一致するルート状態メンバーはありません。"),
        ],
    ),
    (
        "hardware_controls",
        &[("en", "Hardware Controls"), ("zh", "硬件控件"), ("ja", "ハードウェアコントロール")],
    ),
    (
        "internal_states",
        &[
            ("en", "Internal / Undescribed States"),
            ("zh", "内部 / 未描述的状态"),
            ("ja", "内部 / 説明のない状態"),
        ],
    ),
    ("kind_button", &[("en", "button"), ("zh", "按钮"), ("ja", "ボタン")]),
    ("kind_pressure", &[("en", "pressure"), ("zh", "压力"), ("ja", "圧力")]),
    ("kind_axis", &[("en", "axis"), ("zh", "轴"), ("ja", "軸")]),
    ("kind_analog", &[("en", "analog"), ("zh", "模拟量"), ("ja", "アナログ")]),
    ("kind_pulse", &[("en", "pulse"), ("zh", "脉冲"), ("ja", "パルス")]),
];

/// The words as [`Text`]s, by key.
fn words() -> impl Iterator<Item = (&'static str, Vec<Text>)> {
    WORDS.iter().map(|(key, texts)| {
        let texts = texts
            .iter()
            .map(|(lang, name)| Text {
                lang: (*lang).into(),
                name: (*name).into(),
                doc: String::new(),
            })
            .collect();
        (*key, texts)
    })
}

/// `{ key: { lang: { name, doc } } }`, the shape `/api/graph` gives the texts of controls in.
fn words_json() -> Value {
    let mut out = Map::new();
    for (key, texts) in words() {
        let by_lang: Map<String, Value> =
            texts.into_iter().map(|t| (t.lang, json!({ "name": t.name, "doc": t.doc }))).collect();
        out.insert(key.into(), Value::Object(by_lang));
    }
    Value::Object(out)
}

/// The page with its words.
fn page() -> String {
    HTML.replacen(TEXTS_SLOT, &words_json().to_string(), 1)
}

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
        let html = page();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            html.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(html.as_bytes());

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
    fn every_word_of_the_page_is_there_in_every_language() {
        assert_eq!(HTML.matches(TEXTS_SLOT).count(), 1);
        let keys: Vec<_> = WORDS.iter().map(|(key, _)| *key).collect();
        let mut unique = keys.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), keys.len(), "a key twice");
        for (key, texts) in words() {
            for lang in ["en", "zh", "ja"] {
                assert!(
                    texts.iter().any(|t| t.lang == lang && !t.name.trim().is_empty()),
                    "'{key}' has no {lang} text"
                );
            }
        }

        // Every word the page asks for: t("key"), and the kinds of controls as t(`kind_${..}`).
        let script = HTML.split("<script>").nth(1).unwrap();
        let mut asked = 0;
        for (at, _) in script.match_indices("t(\"") {
            let before = script[..at].chars().next_back().unwrap_or(' ');
            if before.is_alphanumeric() || before == '_' || before == '.' || before == '$' {
                continue; // createElement("span") and the like
            }
            let key = script[at + 3..].split('"').next().unwrap();
            assert!(keys.contains(&key), "the page asks for '{key}', which is not in WORDS");
            asked += 1;
        }
        assert!(asked >= 25, "only {asked} words asked for");
        // And every word is used: by t("key"), or as "key" given to t() later (columns, status).
        for key in &keys {
            let used = key.starts_with("kind_") || script.contains(&format!("\"{key}\""));
            assert!(used, "'{key}' is not used by the page");
        }
        for kind in ["button", "pressure", "axis", "analog", "pulse"] {
            assert!(keys.contains(&format!("kind_{kind}").as_str()), "kind_{kind}");
        }
        // And no English is left in what the page shows.
        for english in ["Game View", "Trigger Pulse", "Connections & Sources", "· idle", "\"Rel\""]
        {
            assert!(!HTML.contains(english), "'{english}' is still in the page");
        }

        let served = page();
        assert!(!served.contains(TEXTS_SLOT));
        let start = served.find("const UI_TEXTS = ").unwrap() + "const UI_TEXTS = ".len();
        // The line ends with ";\n" or, checked out with CRLF, ";\r\n".
        let end = start + served[start..].find('\n').unwrap();
        let line = served[start..end].trim_end_matches('\r').trim_end_matches(';');
        let texts: Value = serde_json::from_str(line).unwrap();
        assert_eq!(texts["game_view"]["zh"]["name"], "游戏视图");
        assert_eq!(texts["game_view"]["ja"]["name"], "ゲームビュー");
        assert_eq!(texts["idle"]["en"], json!({ "name": "idle", "doc": "" }));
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
