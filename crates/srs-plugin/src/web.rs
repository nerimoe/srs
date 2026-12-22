//! Pages and answers over HTTP, for plugins: what `http` serves on behalf of others, and the pages
//! of `webui`.
//!
//! A page is an HTML document of its own that `webui` shows in a tab, so it may be made with
//! anything. `/ui/srs.css` has the looks of the others, and `/ui/srs.js` what it takes to follow and
//! press what is on the bus (see "Pages" in `docs/plugins.md`).
//!
//! ```no_run
//! use srs_plugin::web::{Http, Page, WebUi};
//! use srs_plugin::{Ctx, Plugin, Result, State};
//!
//! struct Lamps {
//!     _page: State,
//! }
//!
//! impl Plugin for Lamps {
//!     const NAME: &'static str = "lamps";
//!     type Config = ();
//!     type Uses = (Http, WebUi);
//!     fn start(_: Ctx, (): (), (http, webui): (Http, WebUi)) -> Result<Self> {
//!         let page = Page::new("lamps").text("en", "Lamps").text("zh", "灯光");
//!         Ok(Self { _page: webui.page(&http, &page, "<!doctype html><p>Hello")? })
//!     }
//! }
//! ```

use crate::{service, Flow, Result, State};

service! {
    /// Serves HTTP. See [`Http::on_request`].
    pub struct Http("http");
    /// Shows the pages of plugins in a browser. See [`WebUi::page`].
    pub struct WebUi("webui");
}

/// Says whether a request comes from this PC. `http` adds it, whatever the client has sent.
pub const PEER_HEADER: &str = "x-srs-peer";

/// A request that `http` does not answer itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request<'a> {
    pub method: &'a str,
    /// Without what comes after `?`.
    pub path: &'a str,
    pub query: &'a str,
    pub headers: Vec<(&'a str, &'a str)>,
    pub body: &'a [u8],
}

impl<'a> Request<'a> {
    /// As the hook `request` of `http` has it.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let end = data.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = std::str::from_utf8(&data[..end]).ok()?;
        let mut lines = head.split("\r\n");
        let mut first = lines.next()?.split(' ');
        let (method, target) = (first.next()?, first.next()?);
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let headers = lines.filter_map(|line| line.split_once(':'));
        let headers = headers.map(|(name, value)| (name.trim(), value.trim())).collect();
        Some(Self { method, path, query, headers, body: &data[end + 4..] })
    }

    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, value)| *value)
    }

    /// Whether it comes from this PC, and not from another one that `[http] allow_remote` lets in.
    pub fn is_local(&self) -> bool {
        self.header(PEER_HEADER) == Some("local")
    }
}

/// An answer to a [`Request`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self { status: 200, content_type: content_type.into(), body: body.into() }
    }

    pub fn html(body: &str) -> Self {
        Self::new("text/html; charset=utf-8", body)
    }

    pub fn json(body: impl Into<Vec<u8>>) -> Self {
        Self::new("application/json; charset=utf-8", body)
    }

    pub fn status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    fn encode(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            400 => "Bad Request",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            _ => "Status",
        };
        let mut out = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
            self.status,
            self.content_type,
            self.body.len()
        )
        .into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

impl Http {
    /// Answers requests that `http` has no answer for itself: `None` leaves it to the next plugin.
    /// It runs on the thread of the connection.
    pub fn on_request(
        &self,
        f: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static,
    ) -> Result<()> {
        self.hook("request")?.attach(move |hook| {
            match Request::parse(hook.data()).and_then(|request| f(&request)) {
                Some(response) => {
                    hook.set(&response.encode());
                    Flow::Stop
                }
                None => Flow::Continue,
            }
        })
    }

    /// Where it listens, such as `127.0.0.1:48080`.
    pub fn listen(&self) -> Result<String> {
        let text = |data: &[u8]| String::from_utf8_lossy(data).into_owned();
        Ok(self.state("listen")?.value(|data| data.map(text).unwrap_or_default()))
    }
}

/// Where the page of a plugin is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Place {
    /// In a tab of its own.
    #[default]
    Tab,
    /// With the settings of the plugin.
    Settings,
}

/// A page of [`WebUi`].
#[derive(Clone, Debug)]
pub struct Page {
    id: String,
    order: i32,
    place: Place,
    icon: Option<String>,
    texts: Vec<(String, String)>,
}

impl Page {
    /// `id` is part of its address: letters, digits, `.`, `-` and `_`.
    pub fn new(id: &str) -> Self {
        Self { id: id.into(), order: 100, place: Place::Tab, icon: None, texts: Vec::new() }
    }

    /// Tabs come in this order. Those of srs are 0 to 1000; 100 unless set.
    pub fn order(mut self, order: i32) -> Self {
        self.order = order;
        self
    }

    pub fn place(mut self, place: Place) -> Self {
        self.place = place;
        self
    }

    /// What is drawn next to its name: the `d` of one SVG path in a box of 24 by 24, as the
    /// Material icons are. Without it, the page gets the same picture as others without.
    pub fn icon(mut self, path: &str) -> Self {
        self.icon = Some(path.into());
        self
    }

    /// What the tab is called in the language `lang`, e.g. `en`.
    pub fn text(mut self, lang: &str, name: &str) -> Self {
        self.texts.push((lang.into(), name.into()));
        self
    }

    fn path(&self) -> String {
        format!("/pages/{}/", self.id)
    }

    /// As the state `pages` of `webui` has it: `<id> <JSON>`.
    fn line(&self) -> String {
        let texts: Vec<String> = self
            .texts
            .iter()
            .map(|(lang, name)| format!("{}:{}", json(lang), json(name)))
            .collect();
        let place = match self.place {
            Place::Tab => "tab",
            Place::Settings => "settings",
        };
        let icon =
            self.icon.as_deref().map(|d| format!("\"icon\":{},", json(d))).unwrap_or_default();
        format!(
            "{} {{\"path\":{},\"order\":{},\"place\":\"{place}\",{icon}\"texts\":{{{}}}}}",
            self.id,
            json(&self.path()),
            self.order,
            texts.join(",")
        )
    }
}

/// `text` as a string of JSON.
fn json(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl WebUi {
    /// Shows `html` as a page, until what this returns is dropped or the plugin stops.
    pub fn page(&self, http: &Http, page: &Page, html: &str) -> Result<State> {
        let path = page.path();
        let response = Response::html(html);
        http.on_request(move |request| {
            (request.method == "GET" && request.path == path).then(|| response.clone())
        })?;
        let state = self.state_as("pages", &page.id)?;
        state.set(page.line().as_bytes());
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_read_as_http_passes_them_on() {
        let data = b"POST /api/x?a=1 HTTP/1.1\r\nhost: h:1\r\nX-Srs-Peer: local\r\n\r\n{\r\n\r\n}";
        let request = Request::parse(data).unwrap();
        assert_eq!((request.method, request.path, request.query), ("POST", "/api/x", "a=1"));
        assert_eq!(request.header("Host"), Some("h:1"));
        assert!(request.is_local());
        assert_eq!(request.body, b"{\r\n\r\n}");
        assert!(Request::parse(b"GET / HTTP/1.1\r\n").is_none());
    }

    #[test]
    fn a_page_says_where_it_is() {
        let page = Page::new("a").text("en", "A \"b\"\n").order(3).place(Place::Settings);
        assert_eq!(
            page.line(),
            r#"a {"path":"/pages/a/","order":3,"place":"settings","texts":{"en":"A \"b\"\u000a"}}"#
        );
    }
}
