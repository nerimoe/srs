//! Built-in `page.settings`: the page of `webui` with the settings of all plugins, made from what
//! they say of them, and `/api/settings`, which it uses: `GET` for what there is, `POST` to change
//! it, see [`crate::manage`].
//!
//! Only for this PC, also where `[http] allow_remote` lets others in: whoever can change the settings
//! can have srs start any program.

use std::sync::Arc;

use bus::PluginOrder;
use srs_plugin::web::{Http, Page, Request, Response, WebUi};

use crate::instances::Spec;

/// The plugin. `settings` answers what is asked of them; the bus has no such thing, as plugins do
/// not see the settings of others.
pub fn spec(
    order: PluginOrder,
    settings: impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static,
) -> Spec {
    let settings = Arc::new(settings);
    crate::loader::collect_builtin(order, |reg| {
        reg.name("page.settings").version(env!("CARGO_PKG_VERSION"));
        reg.uses("http").uses("webui");
        reg.on_init(move |ctx| {
            let (http, webui) = (ctx.service_as::<Http>()?, ctx.service_as::<WebUi>()?);
            let settings = Arc::clone(&settings);
            http.on_request(move |request| {
                (request.path == "/api/settings").then(|| answer(request, &*settings))
            })?;
            let page = Page::new("settings")
                .order(500)
                .icon("M3 17v2h6v-2H3zM3 5v2h10V5H3zm10 16v-2h8v-2h-8v-2h-2v6h2zM7 9v2H3v2h4v2h2V9H7zm14 4v-2H11v2h10zm-6-4h2V7h4V5h-4V3h-2v6z")
                .text("en", "Settings")
                .text("zh", "设置")
                .text("ja", "設定");
            let page = webui.page(&http, &page, include_str!("settings.html"))?;
            ctx.on_stop(move || drop(page));
            Ok(())
        });
    })
}

fn answer(request: &Request, settings: &dyn Fn(&[u8]) -> Vec<u8>) -> Response {
    let error = |status, why: &str| {
        Response::json(serde_json::json!({ "error": why }).to_string()).status(status)
    };
    if !request.is_local() {
        return error(403, "settings are only for the PC that srs runs on");
    }
    match request.method {
        "GET" => Response::json(settings(&[])),
        "POST" if !request.body.is_empty() => Response::json(settings(request.body)),
        "POST" => error(400, "there is no body"),
        _ => error(405, "GET or POST"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webui::test::{ask, serve};

    #[test]
    fn settings_are_only_for_this_pc_and_no_other_site() {
        let page = spec(PluginOrder::builtin(0, 99), |asked| [b"[\"", asked, b"\"]"].concat());
        let (context, at) = serve([page]);
        let path = "/api/settings";
        assert_eq!(ask(&at, "GET", "/pages/settings/", "", "").0, 200);
        assert_eq!(ask(&at, "GET", path, "", ""), (200, "[\"\"]".into()));
        assert_eq!(ask(&at, "POST", path, "", "x"), (200, "[\"x\"]".into()));
        assert_eq!(ask(&at, "POST", path, "", "").0, 400);
        assert_eq!(ask(&at, "PUT", path, "", "x").0, 405);
        // What a client says of itself does not count.
        assert_eq!(ask(&at, "GET", path, "X-Srs-Peer: remote\r\n", "").0, 200);
        assert_eq!(ask(&at, "POST", path, "Origin: http://evil.example\r\n", "x").0, 403);
        let request = b"GET /api/settings HTTP/1.1\r\nx-srs-peer: remote\r\n\r\n";
        let request = Request::parse(request).unwrap();
        assert_eq!(answer(&request, &|_| panic!("it is not asked")).status, 403);
        context.instances.stop_all(context);
    }
}
