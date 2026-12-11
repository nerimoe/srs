//! Where settings come from, and which of them belong to which plugin.
//!
//! The config is `srs.toml`. A plugin that provides the service `config_source` can add to it and
//! override it, with TOML in the state `document` of that service.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use bus::{Bus, Member};
use srs_plugin::abi;
use winhook::dprintf;
use winhook::toml::{TomlDoc, TomlValue};

use crate::host::Context;

/// Service of plugins that bring settings along.
pub const SOURCE: &str = "config_source";

/// Settings that say how to run a plugin, rather than being its own.
const RESERVED: [&str; 3] = ["enable", "use", "games"];

/// What a plugin has said about one of its settings.
#[derive(Clone, Debug)]
pub struct Setting {
    /// Relative to the plugin's section. `*` for any.
    pub key: String,
    pub doc: String,
    /// `abi::VALUE_*`
    pub kind: u8,
    pub default: Option<TomlValue>,
    pub hidden: bool,
    pub range: (i64, i64),
}

impl Setting {
    /// What is wrong with `value`, if anything.
    fn objection(&self, value: &TomlValue) -> Option<String> {
        let what = match (self.kind, value) {
            (abi::VALUE_ANY, _)
            | (abi::VALUE_BOOL, TomlValue::Bool(_))
            | (abi::VALUE_STR, TomlValue::Str(_))
            | (abi::VALUE_LIST, TomlValue::Array(_)) => return None,
            (abi::VALUE_INT, TomlValue::Int(n)) => {
                let (min, max) = self.range;
                if (min..=max).contains(n) {
                    return None;
                }
                format!("a number from {min} to {max}")
            }
            (abi::VALUE_BOOL, _) => "true or false".into(),
            (abi::VALUE_INT, _) => "a number".into(),
            (abi::VALUE_STR, _) => "a text in quotes".into(),
            _ => "a list".into(),
        };
        Some(format!("should be {what}"))
    }
}

/// The settings of one plugin by key, relative to its section.
pub type Values = BTreeMap<String, TomlValue>;

/// Picks the settings of the plugin called `name` from the config, and says what is wrong with
/// them. `names` are those of all plugins, as `emulate.nfc` has nothing to do with `emulate`.
pub fn resolve(
    name: &str,
    settings: &[Setting],
    doc: &TomlDoc,
    names: &BTreeSet<String>,
) -> (Values, Vec<String>) {
    let mut values: Values = settings
        .iter()
        .filter_map(|s| Some((s.key.clone(), s.default.clone()?)))
        .collect();
    let mut complaints = Vec::new();
    for full in doc.keys_with_prefix(&format!("plugin.{name}.")) {
        if owner(full, names) != Some(name) {
            continue;
        }
        let key = &full["plugin.".len() + name.len() + 1..];
        let value = doc.peek(full).expect("it is in the list");
        if RESERVED.contains(&key) {
            continue;
        }
        let Some(setting) = settings.iter().find(|s| s.key == key || s.key == "*") else {
            let known = settings.iter().map(|s| s.key.as_str());
            complaints.push(match similar(key, known) {
                Some(other) => format!("there is no '{full}', did you mean '{other}'?"),
                None => format!("nothing uses '{full}'"),
            });
            continue;
        };
        match setting.objection(value) {
            Some(why) => complaints.push(format!("'{full}' {why}")),
            None => _ = values.insert(key.to_string(), value.clone()),
        }
    }
    (values, complaints)
}

/// Which plugin a key belongs to.
pub fn owner<'a>(key: &str, names: &'a BTreeSet<String>) -> Option<&'a str> {
    let key = key.strip_prefix("plugin.")?;
    let owns = |name: &&String| key.strip_prefix(name.as_str()).is_some_and(|k| k.starts_with('.'));
    names.iter().filter(owns).max_by_key(|name| name.len()).map(String::as_str)
}

/// Keys in `[plugin.*]` that belong to no plugin.
pub fn strays(doc: &TomlDoc, names: &BTreeSet<String>) -> Vec<String> {
    let stray = |key: &&str| {
        // `[plugin.emulate]` may turn off all of `emulate.*`.
        let group = key.strip_prefix("plugin.").and_then(|key| key.strip_suffix("enable"));
        owner(key, names).is_none()
            && !group.is_some_and(|group| names.iter().any(|name| name.starts_with(group)))
    };
    let strays = doc.keys_with_prefix("plugin.").into_iter().filter(stray);
    strays.map(|key| format!("nothing uses '{key}'")).collect()
}

fn similar<'a>(key: &str, known: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let best = known.map(|other| (distance(key, other), other)).min()?;
    (best.0 <= 1 + key.len() / 4).then_some(best.1)
}

/// How many letters to insert, remove or replace.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let replaced = diagonal + usize::from(x != *y);
            diagonal = row[j + 1];
            row[j + 1] = replaced.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

/// What the provider of `config_source` has to say.
fn source_document(bus: &Bus) -> Option<Arc<[u8]>> {
    match bus.service(SOURCE)?.member("document")? {
        Member::State(state) => state.values().into_iter().next(),
        _ => None,
    }
}

/// Something that changes whenever [`load`] would return something else.
pub fn stamp(bus: &Bus, path: &Path) -> impl PartialEq {
    let file = std::fs::metadata(path).ok().map(|m| (m.modified().ok(), m.len()));
    (file, source_document(bus))
}

/// Reads all settings. `None` if the file exists, but cannot be read right now.
pub fn load(bus: &Bus, path: &Path) -> Option<TomlDoc> {
    let file = match path.exists() {
        true => TomlDoc::load_file(path)?,
        false => TomlDoc::default(),
    };
    let Some(source) = source_document(bus) else {
        return Some(file);
    };
    let source = TomlDoc::parse(&String::from_utf8_lossy(&source));
    let entries = [&file, &source].into_iter().flat_map(|doc| {
        let keys = doc.keys_with_prefix("").into_iter();
        keys.map(|key| (key.to_string(), doc.peek(key).expect("it is in the list").clone()))
    });
    Some(TomlDoc::from_entries(entries))
}

/// Reads the settings again while plugins run. False if nothing has changed.
pub fn reload(context: &Context, path: &Path) -> bool {
    let old = context.doc();
    let Some(new) = load(context.bus, path) else {
        return false;
    };
    let keys: BTreeSet<&str> =
        old.keys_with_prefix("").into_iter().chain(new.keys_with_prefix("")).collect();
    let changed: Vec<&str> = keys.into_iter().filter(|k| old.peek(k) != new.peek(k)).collect();
    for key in changed.iter().filter(|key| !key.starts_with("plugin.")) {
        dprintf!("Config: '{key}' has changed, but that needs a restart of srs\n");
    }
    let any = !changed.is_empty();
    if any {
        context.set_doc(Arc::new(new));
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setting(key: &str, kind: u8, default: Option<TomlValue>) -> Setting {
        let doc = String::new();
        Setting { key: key.into(), doc, kind, default, hidden: false, range: (0, 255) }
    }

    #[test]
    fn plugins_get_their_own_settings_and_users_hear_about_mistakes() {
        let settings = [
            setting("port", abi::VALUE_INT, Some(TomlValue::Int(5))),
            setting("name", abi::VALUE_STR, Some(TomlValue::Str("x".into()))),
            setting("keyboard.test", abi::VALUE_STR, None),
            setting("on", abi::VALUE_BOOL, None),
        ];
        let doc = TomlDoc::parse(
            "[plugin.a]\nenable = true\nprot = 3\nname = 7\non = true\nwhatever = 1\n\
             [plugin.a.keyboard]\ntest = 'F1'\n[plugin.a.b]\nport = 300\n[plugin.ab]\nport = 1\n\
             [plugin.group]\nenable = false\n[plugin.gone]\nx = 1\n",
        );
        let names = ["a", "a.b", "group.c"].map(String::from).into();
        let (values, complaints) = resolve("a", &settings, &doc, &names);
        let show = |values: Values| format!("{values:?}").replace("TomlValue::", "");
        assert_eq!(
            show(values),
            r#"{"keyboard.test": Str("F1"), "name": Str("x"), "on": Bool(true), "port": Int(5)}"#
        );
        assert_eq!(
            complaints,
            [
                "'plugin.a.name' should be a text in quotes",
                "there is no 'plugin.a.prot', did you mean 'port'?",
                "nothing uses 'plugin.a.whatever'",
            ]
        );
        let (_, complaints) = resolve("a.b", &settings, &doc, &names);
        assert_eq!(complaints, ["'plugin.a.b.port' should be a number from 0 to 255"]);
        assert_eq!(strays(&doc, &names), ["nothing uses 'plugin.ab.port'", "nothing uses 'plugin.gone.x'"]);

        let any = [setting("*", abi::VALUE_ANY, None)];
        let (values, complaints) = resolve("a", &any, &doc, &names);
        assert_eq!((values.len(), complaints.len()), (5, 0));
    }
}
