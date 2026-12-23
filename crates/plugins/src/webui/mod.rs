//! Built-in `webui` plugin: shows pages of plugins in a browser, each in a tab, through `http`. It
//! knows none of them: a plugin says in the state `pages` which it has, and serves them itself, see
//! [`srs_plugin::web`]. Those of srs do so like any other, each a plugin of its own:
//!
//! - `page.dashboard` ([`dashboard`]): the cabinet as plugins of games have drawn it.
//! - `page.settings` ([`settings`]): all plugins, what they need of each other, and their settings.
//! - `page.about` ([`about`]): which srs this is, and with which plugins.
//!
//! Uses only the public [`srs_plugin`] SDK.
//!
//! - `State`: `pages` (`MergeMode::Keyed`), one page per line, `<id> <JSON>`, with its `path`,
//!   its `order` among the tabs, `place` (`tab`, or `settings` for with the settings of the plugin)
//!   and `texts`, what it is called by language
//! - `State`: `panels` (`MergeMode::Keyed`), one drawing of a cabinet per line, `<id> <JSON>`, for
//!   any page to show. See "Drawings" in `docs/plugins.md`

mod about;
mod dashboard;
mod settings;

pub use settings::spec as settings_page;

use srs_plugin::plugin::register;
use srs_plugin::web::{Http, Response};
use srs_plugin::{config, Ctx, Export, MergeMode, Plugin, Registrar, Result, Srs, Update};

/// All but [`settings_page`], which needs more than other plugins do.
pub const ALL: &[fn(&mut Registrar<'_>)] =
    &[register::<WebUi>, register::<dashboard::Dashboard>, register::<about::About>];

const SHELL: &str = include_str!("shell.html");
const STYLE: &str = include_str!("srs.css");
const SCRIPT: &str = include_str!("srs.js");

config! {
    #[name(en = "Web pages", zh = "网页界面", ja = "Web ページ")]
    #[doc(
        en = "Shows the cabinet, the plugins and their settings in a browser. The address is set in [http]; the default is http://127.0.0.1:48080. `srs.exe --setup` opens it without starting the game.",
        zh = "在浏览器中显示机台、插件及其设置。地址由 [http] 决定，默认为 http://127.0.0.1:48080。运行 `srs.exe --setup` 可在不启动游戏的情况下打开。",
        ja = "筐体、プラグイン、その設定をブラウザーに表示します。アドレスは [http] で決まり、既定は http://127.0.0.1:48080 です。`srs.exe --setup` でゲームを起動せずに開けます。",
    )]
    pub struct Settings {
        #[name(en = "On", zh = "启用", ja = "有効")]
        enable: bool = true,
    }
}

pub struct WebUi {
    _service: Export,
}

impl Plugin for WebUi {
    const NAME: &'static str = "webui";
    const CATEGORY: srs_plugin::Category = srs_sega::category::SRS;
    const PROVIDES: &'static [&'static str] = &["webui"];
    type Config = Settings;
    type Uses = Http;

    fn start(ctx: Ctx, _: Settings, http: Http) -> Result<Self> {
        let service = ctx.provide("webui")?;
        let _pages = service.state("pages", MergeMode::Keyed)?;
        let _panels = service.state("panels", MergeMode::Keyed)?;
        http.on_request(|request| {
            let path = request.path.strip_suffix("index.html").unwrap_or(request.path);
            match (request.method, path) {
                ("GET", "/") => Some(Response::html(SHELL)),
                ("GET", "/ui/srs.css") => Some(Response::new("text/css; charset=utf-8", STYLE)),
                ("GET", "/ui/srs.js") => {
                    Some(Response::new("text/javascript; charset=utf-8", SCRIPT))
                }
                _ => None,
            }
        })?;
        let address = address(&http.listen()?);
        ctx.log(format!("open {address} in a browser"));
        ctx.when(move |ctx, srs: Srs| {
            if srs.setting_up()? {
                open(ctx, &address);
            }
            Ok(())
        })?;
        Ok(Self { _service: service })
    }

    fn update(&mut self, _: Ctx, _: Settings) -> Result<Update> {
        Ok(Update::Applied)
    }
}

/// Where a browser on this PC finds what listens at `listen`.
fn address(listen: &str) -> String {
    let at = match listen.parse::<std::net::SocketAddr>() {
        Ok(at) if at.ip().is_unspecified() => format!("127.0.0.1:{}", at.port()),
        _ => listen.to_string(),
    };
    format!("http://{at}/")
}

fn open(ctx: Ctx, address: &str) {
    let opened = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", address])
        .spawn();
    if let Err(e) = opened {
        ctx.log(format!("cannot open the browser: {e}"));
    }
}

#[cfg(test)]
pub(super) mod test {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::Arc;

    use ::bus::PluginOrder;
    use winhook::toml::TomlDoc;

    use crate::host::Context;
    use crate::instances::Spec;
    use crate::loader::collect_builtin;

    use super::*;

    /// srs with `http`, `webui`, its pages and `plugins`, and where it listens.
    pub fn serve(plugins: impl IntoIterator<Item = Spec>) -> (&'static Context, String) {
        let bus: &'static ::bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::parse("[http]\nlisten = '127.0.0.1:0'\n");
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDEZ")));
        context.instances.add(plugins);
        for (n, plugin) in crate::http::ALL.iter().chain(ALL).enumerate() {
            context.instances.add([collect_builtin(PluginOrder::builtin(0, 50 + n), *plugin)]);
        }
        context.instances.configure_quietly(context);
        let Some(::bus::Member::State(listen)) = bus.service("http").unwrap().member("listen")
        else {
            panic!("http does not say where it listens");
        };
        (context, String::from_utf8(listen.value_bytes().unwrap()).unwrap())
    }

    /// The status and the body.
    pub fn ask(at: &str, method: &str, path: &str, more: &str, body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(at).unwrap();
        let length = body.len();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {at}\r\n{more}Content-Length: {length}\r\n\r\n{body}"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        (head.split(' ').nth(1).unwrap().parse().unwrap(), body.to_string())
    }

    #[test]
    fn pages_of_plugins_are_found_and_served_as_long_as_they_run() {
        use srs_plugin::web::{Page, WebUi as Pages};
        let plugin = crate::loader::builtin_spec(|reg| {
            reg.name("mine").uses("http").uses("webui").on_init(|ctx| {
                let page = Page::new("mine").text("en", "Mine");
                let (http, webui) = (ctx.service_as()?, ctx.service_as::<Pages>()?);
                let page = webui.page(&http, &page, "<p>mine")?;
                ctx.on_stop(move || drop(page));
                Ok(())
            });
        });
        let (context, at) = serve([plugin]);
        let get = |path: &str| ask(&at, "GET", path, "", "");
        assert_eq!(get("/"), (200, SHELL.to_string()));
        assert_eq!(get("/ui/srs.js"), (200, SCRIPT.to_string()));
        assert_eq!(get("/pages/mine/"), (200, "<p>mine".to_string()));
        let pages = |context: &Context| {
            let Some(::bus::Member::State(pages)) =
                context.bus.service("webui").unwrap().member("pages")
            else {
                panic!("no pages");
            };
            let text = String::from_utf8(pages.value_bytes().unwrap_or_default()).unwrap();
            let mut ids: Vec<String> =
                text.lines().map(|l| l.split(' ').next().unwrap().to_string()).collect();
            ids.sort();
            ids
        };
        // Not `settings`, see `settings_page`.
        assert_eq!(pages(context), ["about", "dashboard", "mine"]);
        for id in pages(context) {
            assert_eq!(get(&format!("/pages/{id}/")).0, 200, "{id}");
        }
        context.instances.switch(context, "mine", false);
        assert_eq!(pages(context), ["about", "dashboard"]);
        assert_eq!(get("/pages/mine/").0, 404);
        context.instances.stop_all(context);
    }

    #[test]
    fn a_browser_on_this_pc_is_sent_to_this_pc() {
        assert_eq!(address("0.0.0.0:80"), "http://127.0.0.1:80/");
        assert_eq!(address("192.168.1.2:80"), "http://192.168.1.2:80/");
        assert_eq!(address("[::1]:80"), "http://[::1]:80/");
    }
}
