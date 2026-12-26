//! Which settings in `srs.toml` belong to which plugin, and whether they make sense.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use srs_plugin::abi;
pub use srs_plugin::settings::{Level, Text, SECTION};
use winhook::toml::{TomlDoc, TomlValue};

use crate::host::Context;

/// Held while srs changes the config: it reads it, and writes what it has made of it.
pub static WRITING: Mutex<()> = Mutex::new(());

/// Settings that say how to run a plugin, rather than being its own.
pub const RESERVED: [&str; 3] = ["enable", "use", "games"];

/// What a plugin has said about one of its settings, or about a section of them.
#[derive(Clone, Debug)]
pub struct Setting {
    /// Relative to the plugin's section. `*` for any, `""` for the section itself.
    pub key: String,
    /// `abi::VALUE_*`, or [`SECTION`].
    pub kind: u8,
    pub default: Option<TomlValue>,
    pub range: (i64, i64),
    pub level: Level,
    /// Nobody is told what it is set to.
    pub secret: bool,
    pub texts: Vec<Text>,
}

impl Setting {
    /// Anything, for a plugin that has not described its settings.
    pub fn any() -> Self {
        let (kind, range) = (abi::VALUE_ANY, (i64::MIN, i64::MAX));
        Self {
            key: "*".into(),
            kind,
            default: None,
            range,
            level: Level::Normal,
            secret: false,
            texts: Vec::new(),
        }
    }

    /// A text of a language replaces what there was in that language.
    pub fn add_text(&mut self, text: Text) {
        self.texts.retain(|t| t.lang != text.lang);
        self.texts.push(text);
    }

    /// What is wrong with `value`, if anything.
    pub fn objection(&self, value: &TomlValue) -> Option<String> {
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

/// What users read in the config about a setting or a section: its name, what it does, and for
/// advanced ones a warning. In `lang` if there is a text in it, else in English, else in any.
pub fn comment(texts: &[Text], level: Level, lang: &str) -> String {
    let pick = |part: fn(&Text) -> &str| {
        let found = |lang: &str| texts.iter().find(|t| t.lang == lang).map(part);
        let found = found(lang).filter(|s| !s.is_empty()).or_else(|| found("en"));
        found.filter(|s| !s.is_empty()).or_else(|| texts.iter().map(part).find(|s| !s.is_empty()))
    };
    let mut lines: Vec<&str> = pick(|t| &t.name).into_iter().collect();
    lines.extend(pick(|t| &t.doc).into_iter().flat_map(str::lines));
    let warning = warning(lang);
    if level == Level::Advanced {
        lines.push(&warning);
    }
    lines.join("\n")
}

/// For advanced settings.
fn warning(lang: &str) -> String {
    srs_plugin::text!(lang, en = "⚠ Advanced: change it only if you know what it does. The game may not start otherwise.", zh = "⚠ 进阶：不清楚用途请勿修改，改错可能导致游戏无法启动。", ja = "⚠ 上級者向け：分からなければ変更しないでください。ゲームが起動しなくなることがあります。")
}

/// The language of what srs writes to the config: `setting` if it is one srs knows, else that of
/// Windows.
pub fn language(setting: &str) -> &'static str {
    match setting.trim().to_ascii_lowercase().as_str() {
        "en" => "en",
        "zh" => "zh",
        "ja" => "ja",
        _ => {
            use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
            match unsafe { GetUserDefaultUILanguage() } & 0x3ff {
                0x04 => "zh",
                0x11 => "ja",
                _ => "en",
            }
        }
    }
}

/// The settings of one plugin by key, relative to its section.
pub type Values = BTreeMap<String, TomlValue>;

/// Settings of srs itself are in `[srs.*]`. Every other table belongs to the plugin of that name.
pub const CORE: &str = "srs";

/// Whether `key` is one of srs itself.
pub fn is_core(key: &str) -> bool {
    key.strip_prefix(CORE).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// Picks the settings of the plugin called `name` from the config, and says what is wrong with
/// them. `names` are those of all plugins, as `emulate.nfc` has nothing to do with `emulate`.
pub fn resolve(
    name: &str,
    settings: &[Setting],
    doc: &TomlDoc,
    names: &BTreeSet<String>,
) -> (Values, Vec<String>) {
    let mut values: Values =
        settings.iter().filter_map(|s| Some((s.key.clone(), s.default.clone()?))).collect();
    let mut complaints = Vec::new();
    for full in doc.keys_with_prefix(&format!("{name}.")) {
        if owner(full, names) != Some(name) {
            continue;
        }
        let key = &full[name.len() + 1..];
        let value = doc.peek(full).expect("it is in the list");
        if RESERVED.contains(&key) {
            continue;
        }
        let Some(setting) = described(settings, key) else {
            let known = settings.iter().filter(|s| s.kind != SECTION).map(|s| s.key.as_str());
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

/// What a plugin has said about `key` of its section, if anything.
pub fn described<'a>(settings: &'a [Setting], key: &str) -> Option<&'a Setting> {
    let described = settings.iter().filter(|s| s.kind != SECTION);
    // `*` is any key, `urls.*` any key of `[<name>.urls]`: the plugin sees to those itself.
    let any = |s: &&Setting| match s.key.strip_suffix('*') {
        Some(table) => key.len() > table.len() && key.starts_with(table),
        None => false,
    };
    described.clone().find(|s| s.key == key).or_else(|| described.clone().find(any))
}

/// Which keys of the config nothing uses: no plugin of `plugins` (all there are, running or not)
/// has said anything about them, and they are not about running a plugin either. Of those that
/// are `set`, and of those that are turned `off`: for these, what stands for any key (`*`) says
/// nothing. A plugin with such a setting sees to what its keys are itself, so what is turned off
/// there stays so until the plugin names it.
pub fn unused<'a>(
    set: impl Iterator<Item = &'a str>,
    off: impl Iterator<Item = &'a str>,
    plugins: &[(&str, &[Setting])],
) -> Vec<String> {
    let names: BTreeSet<String> = plugins.iter().map(|(name, _)| name.to_string()).collect();
    let unused = |full: &str, named: bool| match owner(full, &names) {
        Some(name) => {
            let key = &full[name.len() + 1..];
            let settings = plugins.iter().find(|(n, _)| *n == name).map_or(&[][..], |(_, s)| s);
            let said = described(settings, key).filter(|setting| !named || setting.key == key);
            !RESERVED.contains(&key) && said.is_none()
        }
        None => is_stray(full, &names),
    };
    let (set, off) = (set.filter(|key| unused(key, false)), off.filter(|key| unused(key, true)));
    set.chain(off).map(str::to_string).collect()
}

/// Whether `key` belongs to no plugin, and is not of srs itself either.
fn is_stray(key: &str, names: &BTreeSet<String>) -> bool {
    // `[emulate]` may turn off all of `emulate.*`.
    let group = key.strip_suffix("enable");
    !is_core(key)
        && owner(key, names).is_none()
        && !group.is_some_and(|group| names.iter().any(|name| name.starts_with(group)))
}

/// Which plugin a key belongs to. Those of `[srs.*]` belong to the plugin `srs`.
pub fn owner<'a>(key: &str, names: &'a BTreeSet<String>) -> Option<&'a str> {
    let owns = |name: &&String| key.strip_prefix(name.as_str()).is_some_and(|k| k.starts_with('.'));
    names.iter().filter(owns).max_by_key(|name| name.len()).map(String::as_str)
}

/// Keys outside `[srs.*]` that belong to no plugin.
pub fn strays(doc: &TomlDoc, names: &BTreeSet<String>) -> Vec<String> {
    let strays = doc.keys_with_prefix("").into_iter().filter(|key| is_stray(key, names));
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

/// Reads all settings. `None` if the file exists, but cannot be read right now.
pub fn load(path: &Path) -> Option<TomlDoc> {
    match path.exists() {
        true => TomlDoc::load_file(path),
        false => Some(TomlDoc::default()),
    }
}

/// Reads the settings again while plugins run. False if nothing has changed.
pub fn reload(context: &Context, path: &Path) -> bool {
    let old = context.doc();
    let Some(new) = load(path) else {
        return false;
    };
    let keys: BTreeSet<&str> =
        old.keys_with_prefix("").into_iter().chain(new.keys_with_prefix("")).collect();
    // Whether that matters is up to the plugins: `[srs.*]` are those of `srs`.
    let any = keys.into_iter().any(|k| old.peek(k) != new.peek(k));
    if any {
        context.set_doc(Arc::new(new));
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setting(key: &str, kind: u8, default: Option<TomlValue>) -> Setting {
        Setting { key: key.into(), kind, default, range: (0, 255), ..Setting::any() }
    }

    /// What is turned off under a plugin that sees to its keys itself comes back when the plugin
    /// names it, not by what stands for any key.
    #[test]
    fn what_is_turned_off_is_used_again_once_a_plugin_names_it() {
        let any = setting("*", abi::VALUE_ANY, None);
        let named = setting("nfc", abi::VALUE_BOOL, Some(TomlValue::Bool(true)));
        let unused = |settings: &[Setting]| {
            let set = ["devices.io4", "devices.table.key"].into_iter();
            unused(set, ["devices.nfc", "devices.nfcc"].into_iter(), &[("devices", settings)])
        };
        assert_eq!(unused(std::slice::from_ref(&any)), ["devices.nfc", "devices.nfcc"]);
        assert_eq!(unused(&[any, named]), ["devices.nfcc"]);
        assert_eq!(unused(&[]).len(), 4);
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
            "[a]\nenable = true\nprot = 3\nname = 7\non = true\nwhatever = 1\n\
             [a.keyboard]\ntest = 'F1'\n[a.b]\nport = 300\n[ab]\nport = 1\n\
             [group]\nenable = false\n[gone]\nx = 1\n",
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
                "'a.name' should be a text in quotes",
                "there is no 'a.prot', did you mean 'port'?",
                "nothing uses 'a.whatever'",
            ]
        );
        let (_, complaints) = resolve("a.b", &settings, &doc, &names);
        assert_eq!(complaints, ["'a.b.port' should be a number from 0 to 255"]);
        assert_eq!(strays(&doc, &names), ["nothing uses 'ab.port'", "nothing uses 'gone.x'"]);

        let any = [setting("*", abi::VALUE_ANY, None)];
        let (values, complaints) = resolve("a", &any, &doc, &names);
        assert_eq!((values.len(), complaints.len()), (5, 0));
    }
}
