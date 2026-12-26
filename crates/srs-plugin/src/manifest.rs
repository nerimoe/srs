//! What a plugin says of itself to srs when it registers, as text.
//!
//! It is TOML, as `srs.toml` is, so that a thing more to say is a key more, and not another
//! function between srs and its plugins. [`Registrar`](crate::Registrar) writes it; a plugin in C
//! writes it out.
//!
//! ```toml
//! name = "example"        # these three only for what is not a DLL of its own, which says
//! version = "1.2.0"       # them in what it exports
//! update_url = "https://example.com/example.json"
//! min_srs = "0.5.0"
//! games = ["SDEZ"]
//! provides = ["example"]
//! uses = ["nfc"]
//! resident = true
//! game_files = ["..."]
//!
//! [category]
//! order = 30
//! en = "Lights"
//! zh = "灯光"
//!
//! [about]                 # the section of the plugin itself
//! en = ["Example", "What it does."]
//!
//! [about.port]            # a setting, by its key in the section
//! type = "string"         # bool, int, string, list, any; section for the text of a section.
//! default = "COM5"        # Not needed with a default, which says it
//! min = 0                 # for numbers
//! max = 10
//! level = "advanced"      # or hidden
//! secret = true
//! en = ["Port", "Where the reader is connected."]
//! zh = ["端口", "读卡器连接的端口。"]
//! ```
//!
//! Settings are in the config in the order of their tables here. A key ending in `*` stands for
//! any, see [`Setting::key`]. srs leaves out what it does not know, and says so: a plugin that
//! needs srs to know it says from which version on, in `min_srs`.

use crate::abi;
use crate::settings::{Level, Raw, Setting, SECTION};

/// `text` in quotes.
pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A list of texts.
pub fn list<T: AsRef<str>>(items: &[T]) -> String {
    let items: Vec<String> = items.iter().map(|item| quote(item.as_ref())).collect();
    format!("[{}]", items.join(", "))
}

/// A list of numbers.
pub fn numbers<T: Copy + Into<i64>>(items: &[T]) -> String {
    let items: Vec<String> = items.iter().map(|item| (*item).into().to_string()).collect();
    format!("[{}]", items.join(", "))
}

fn value(raw: &Raw) -> String {
    match raw {
        Raw::Bool(b) => b.to_string(),
        Raw::Int(n) => n.to_string(),
        Raw::Str(s) => quote(s),
        Raw::List(items) => {
            format!("[{}]", items.iter().map(value).collect::<Vec<_>>().join(", "))
        }
    }
}

/// What `type` is for a setting of that kind.
fn kind(kind: u8) -> &'static str {
    match kind {
        abi::VALUE_BOOL => "bool",
        abi::VALUE_INT => "int",
        abi::VALUE_STR => "string",
        abi::VALUE_LIST => "list",
        SECTION => "section",
        _ => "any",
    }
}

/// The tables that describe `settings`, in their order.
pub fn about(settings: &[Setting]) -> String {
    let mut out = String::new();
    for setting in settings {
        match setting.key.as_str() {
            "" => out.push_str("\n[about]\n"),
            key => out.push_str(&format!("\n[about.{key}]\n")),
        }
        out.push_str(&format!("type = {}\n", quote(kind(setting.kind))));
        if let Some(default) = &setting.default {
            out.push_str(&format!("default = {}\n", value(default)));
        }
        let (min, max) = setting.range;
        if setting.kind == abi::VALUE_INT && min != i64::MIN {
            out.push_str(&format!("min = {min}\n"));
        }
        if setting.kind == abi::VALUE_INT && max != i64::MAX {
            out.push_str(&format!("max = {max}\n"));
        }
        match setting.about.level {
            Level::Normal => {}
            Level::Advanced => out.push_str("level = \"advanced\"\n"),
            Level::Hidden => out.push_str("level = \"hidden\"\n"),
        }
        if setting.about.secret {
            out.push_str("secret = true\n");
        }
        for text in &setting.about.texts {
            out.push_str(&format!("{} = {}\n", text.lang, list(&[&text.name, &text.doc])));
        }
    }
    out
}

/// What a plugin says of itself, see the [module](self).
#[derive(Clone, Debug, Default)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub update_url: String,
    pub min_srs: String,
    pub games: Vec<String>,
    pub provides: Vec<String>,
    pub uses: Vec<String>,
    pub resident: bool,
    pub game_files: Vec<String>,
    /// Where it is among the categories, and what the category is called by language.
    pub category: Option<(u32, Vec<(String, String)>)>,
    pub settings: Vec<Setting>,
}

impl Manifest {
    pub fn text(&self) -> String {
        let mut out = String::new();
        let words = [
            ("name", &self.name),
            ("version", &self.version),
            ("update_url", &self.update_url),
            ("min_srs", &self.min_srs),
        ];
        for (key, text) in words.into_iter().filter(|(_, text)| !text.is_empty()) {
            out.push_str(&format!("{key} = {}\n", quote(text)));
        }
        let lists = [
            ("games", &self.games),
            ("provides", &self.provides),
            ("uses", &self.uses),
            ("game_files", &self.game_files),
        ];
        for (key, items) in lists.into_iter().filter(|(_, items)| !items.is_empty()) {
            out.push_str(&format!("{key} = {}\n", list(items)));
        }
        if self.resident {
            out.push_str("resident = true\n");
        }
        if let Some((order, texts)) = &self.category {
            out.push_str(&format!("\n[category]\norder = {order}\n"));
            for (lang, name) in texts {
                out.push_str(&format!("{lang} = {}\n", quote(name)));
            }
        }
        out.push_str(&about(&self.settings));
        out
    }
}
