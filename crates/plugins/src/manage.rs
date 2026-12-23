//! What srs says of its plugins and their settings, and how these are changed, for the plugin that
//! shows them to the player (`page.settings`), in JSON:
//!
//! - Nothing: what there is, as `{ config, plugins: [...] }`. See [`list`].
//! - `{ "set": { "<key>": <value>, ... } }`: writes these to the config, with whole keys such as
//!   `http.listen`, and `null` for what is not to be set any more. All of them or, if anything is
//!   wrong, none: `{ "ok": true }` or `{ "error": "...", "key": "..." }`. srs then reads the config
//!   again as if the player had changed it.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{json, Map, Value};
use srs_plugin::abi;
use winhook::toml::{self, TomlDoc, TomlValue};

use crate::config::{self, Level, Setting, Text, RESERVED, SECTION};
use crate::host::Context;
use crate::instances::Overview;
use crate::loader;

/// What there is for an empty `request`, else whether it could be done.
pub fn answer(context: &'static Context, config: &Path, request: &[u8]) -> Vec<u8> {
    let answer = if request.is_empty() {
        list(context, config)
    } else {
        match serde_json::from_slice::<Value>(request) {
            Ok(request) => match request.get("set").and_then(Value::as_object) {
                Some(changes) => match set(context, config, changes) {
                    Ok(()) => json!({ "ok": true }),
                    Err((key, why)) => json!({ "error": why, "key": key }),
                },
                None => json!({ "error": "there is no 'set'" }),
            },
            Err(why) => json!({ "error": why.to_string() }),
        }
    };
    answer.to_string().into_bytes()
}

fn texts(texts: &[Text]) -> Value {
    let texts = texts.iter().map(|t| (t.lang.clone(), json!({ "name": t.name, "doc": t.doc })));
    Value::Object(texts.collect())
}

fn to_json(value: &TomlValue) -> Value {
    match value {
        TomlValue::Bool(b) => json!(b),
        TomlValue::Int(n) => json!(n),
        TomlValue::Str(s) => json!(s),
        TomlValue::Array(items) => Value::Array(items.iter().map(to_json).collect()),
    }
}

fn from_json(value: &Value) -> Option<TomlValue> {
    Some(match value {
        Value::Bool(b) => TomlValue::Bool(*b),
        Value::Number(n) => TomlValue::Int(n.as_i64()?),
        Value::String(s) => TomlValue::Str(s.clone()),
        Value::Array(items) => {
            TomlValue::Array(items.iter().map(from_json).collect::<Option<_>>()?)
        }
        Value::Null | Value::Object(_) => return None,
    })
}

fn full(plugin: &str, key: &str) -> String {
    match key {
        "" => plugin.to_string(),
        key => format!("{plugin}.{key}"),
    }
}

/// `key` is relative to the plugin, and `custom` if it is one that the player has named.
fn setting(plugin: &str, key: &str, setting: &Setting, doc: &TomlDoc, custom: bool) -> Value {
    let full = full(plugin, key);
    let set = doc.peek(&full);
    // What it is set to stays here.
    let shown = |value: Option<&TomlValue>| match setting.secret {
        true => Value::Null,
        false => value.map_or(Value::Null, to_json),
    };
    json!({
        "key": full,
        "kind": match setting.kind {
            SECTION => "section",
            abi::VALUE_BOOL => "bool",
            abi::VALUE_INT => "int",
            abi::VALUE_STR => "str",
            abi::VALUE_LIST => "list",
            _ => "any",
        },
        "default": shown(setting.default.as_ref()),
        "is_set": set.is_some(),
        "value": shown(set),
        "min": setting.range.0,
        "max": setting.range.1,
        "level": match setting.level {
            Level::Normal => "normal",
            Level::Advanced => "advanced",
            Level::Hidden => "hidden",
        },
        "secret": setting.secret,
        "custom": custom,
        "texts": texts(&setting.texts),
    })
}

/// For each plugin what it is, whether it runs and why not, and what it has said of its settings,
/// in its order, with what the config has. A setting whose key ends with `*` stands for any that
/// the player names; those that are set follow it.
fn list(context: &'static Context, config: &Path) -> Value {
    let doc = context.doc();
    let plugins = context.instances.overview(context);
    let names: BTreeSet<String> = plugins.iter().map(|p| p.spec.name.clone()).collect();
    let plugin = |Overview { spec, described, state, why }: &Overview| {
        let name = &spec.name;
        let all: Vec<Setting> = spec.settings.iter().chain(described.iter()).cloned().collect();
        let mut settings = Vec::new();
        for one in all.iter().filter(|s| s.level != Level::Hidden || s.key.ends_with('*')) {
            settings.push(setting(name, &one.key, one, &doc, false));
            let Some(table) = one.key.strip_suffix('*') else { continue };
            for key in doc.keys_with_prefix(&full(name, table)) {
                let own = &key[name.len() + 1..];
                let known = all.iter().any(|s| s.key == own) || RESERVED.contains(&own);
                if config::owner(key, &names) == Some(name) && !known {
                    settings.push(setting(name, own, one, &doc, true));
                }
            }
        }
        json!({
            "name": name,
            "file": spec.file,
            "version": spec.version,
            "external": spec.order.external,
            "copy_of": spec.copy_of,
            "games": spec.games,
            "category": {
                "order": spec.category.order,
                "texts": spec.category.texts.iter().map(|(lang, name)| (lang.clone(), json!(name))).collect::<Map<String, Value>>(),
            },
            "provides": spec.provides,
            "uses": spec.uses,
            "state": state,
            "why": why,
            "enabled": loader::enabled(spec, &doc),
            "resident": spec.resident,
            "settings": settings,
        })
    };
    json!({
        "config": std::path::absolute(config).unwrap_or(config.into()).to_string_lossy(),
        "plugins": plugins.iter().map(plugin).collect::<Vec<_>>(),
    })
}

/// `Err` has the key that is wrong, and why.
fn set(
    context: &'static Context,
    config: &Path,
    changes: &Map<String, Value>,
) -> Result<(), (String, String)> {
    let plugins = context.instances.overview(context);
    let names: BTreeSet<String> = plugins.iter().map(|p| p.spec.name.clone()).collect();
    let mut edits = Vec::new();
    for (key, value) in changes {
        let wrong = |why: &str| (key.clone(), why.to_string());
        let word = |c: char| c.is_alphanumeric() || "._-*".contains(c);
        if !key.chars().all(word) || key.split('.').any(str::is_empty) {
            return Err(wrong("this cannot be the name of a setting"));
        }
        let owner =
            config::owner(key, &names).ok_or_else(|| wrong("no plugin has this setting"))?;
        let plugin = plugins.iter().find(|p| p.spec.name == owner).expect("it is one of them");
        let own = &key[owner.len() + 1..];
        let all: Vec<Setting> =
            plugin.spec.settings.iter().chain(plugin.described.iter()).cloned().collect();
        let known = config::described(&all, own);
        if known.is_none() && !RESERVED.contains(&own) {
            return Err(wrong("the plugin has no such setting"));
        }
        let value = match value {
            Value::Null => None,
            value => Some(from_json(value).ok_or_else(|| wrong("this is no value of a setting"))?),
        };
        if let Some(value) = &value {
            let objection = match (own, known) {
                ("enable", _) if !matches!(value, TomlValue::Bool(_)) => {
                    Some("should be true or false".into())
                }
                (_, Some(known)) => known.objection(value),
                _ => None,
            };
            if let Some(why) = objection {
                return Err(wrong(&why));
            }
        }
        // The table that it belongs to at least: that of the settings it is one of.
        let table = known.map_or("", |k| k.key.rsplit_once('.').map_or("", |(table, _)| table));
        edits.push((key, full(owner, table), value));
    }

    let failed = |e: std::io::Error| (String::new(), format!("{}: {e}", config.display()));
    let _writing = config::WRITING.lock().unwrap();
    let mut text = match std::fs::read_to_string(config) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(failed(e)),
    };
    for (key, table, value) in edits {
        text = toml::edit(&text, key, &table, value.as_ref());
    }
    let tmp = config.with_extension("toml.tmp");
    std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, config)).map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::builtin_spec;
    use srs_plugin::settings::Setting as Said;

    #[test]
    fn settings_are_told_and_changed_but_no_secret_is() {
        let dir = std::env::temp_dir().join(format!("srs_manage_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("srs.toml");
        let text = "[pad]\nport = 5\ntoken = \"abc\"\n\n[pad.names]\none = \"1\"\n";
        std::fs::write(&path, text).unwrap();
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let core = crate::Core { config: path.clone(), ..Default::default() };
        let context = crate::Host::new(bus, core).context();
        context.instances.add([builtin_spec(|reg| {
            reg.name("pad")
                .setting(&Said::new("port", Some(1u8)).text("en", "Port", "Where"))
                .setting(&Said::new::<String>("token", None).secret())
                .setting(&Said::new::<String>("names.*", None))
                .on_init(|_| Ok(()));
        })]);
        context.instances.configure_quietly(context);

        let ask = |request: &str| -> Value {
            serde_json::from_slice(&answer(context, &path, request.as_bytes())).unwrap()
        };
        let all = ask("");
        assert!(!all.to_string().contains("abc"), "{all}");
        let pad = &all["plugins"][0];
        assert_eq!((&pad["name"], &pad["state"]), (&json!("pad"), &json!("running")));
        let [port, token, names, one] = &pad["settings"].as_array().unwrap()[..] else {
            panic!("{pad}")
        };
        assert_eq!(
            (&port["value"], &port["default"], &port["max"]),
            (&json!(5), &json!(1), &json!(255))
        );
        assert_eq!(port["texts"]["en"], json!({ "name": "Port", "doc": "Where" }));
        assert_eq!((&token["is_set"], &token["value"]), (&json!(true), &Value::Null));
        assert_eq!((&names["key"], &one["key"]), (&json!("pad.names.*"), &json!("pad.names.one")));
        assert_eq!((&one["custom"], &one["value"]), (&json!(true), &json!("1")));

        let done = ask(
            r#"{"set":{"pad.port":7,"pad.token":null,"pad.names.a.b":"x","pad.enable":false}}"#,
        );
        assert_eq!(done, json!({ "ok": true }));
        let now = std::fs::read_to_string(&path).unwrap();
        let wanted = "[pad]\nport = 7\nenable = false\n\n[pad.names]\none = \"1\"\na.b = \"x\"\n";
        assert_eq!(now, wanted);

        // All or nothing.
        for (bad, key) in [
            (r#"{"set":{"pad.enable":true,"pad.port":300}}"#, "pad.port"),
            (r#"{"set":{"pad.enable":1}}"#, "pad.enable"),
            (r#"{"set":{"pad.what":1}}"#, "pad.what"),
            (r#"{"set":{"pad.names.a\nb = 1":"x"}}"#, "pad.names.a\nb = 1"),
            (r#"{"set":{"other.x":1}}"#, "other.x"),
        ] {
            assert_eq!(ask(bad)["key"], json!(key), "{bad}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), wanted);
        context.instances.stop_all(context);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
