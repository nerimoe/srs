//! Built-in `config` plugin (`provides = ["config"]`, `uses = ["auto"]`).
//!
//! Exposes `Service("config")`:
//! - `Hook("get")`: a UTF-8 key (e.g. `"platform.game_id"`) goes in, the encoded value comes out
//!   with `Flow::Stop`. See [`TomlValue::encode`] for the encoding.
//! - `Hook("keys")`: lists the settings. The buffer holds the wanted prefix on its first line;
//!   handlers append one full key per line and return `Flow::Continue`.
//! - `Hook("default")`: told about settings that plugins read but nobody has set. Optional.
//!
//! External plugins can attach to `get` (and `keys`, for settings that are not in the file) to
//! override individual settings, or declare `provides = ["config"]` to replace the entire source
//! (e.g. INI, JSON, or remote HTTP config). Either way the result also reaches the hook DLL in the
//! game processes, see [`snapshot`].

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use bus::{Bus, Hook, Member};
use srs_plugin::{Flow, Host, Result};
use winhook::dprintf;
use winhook::toml::TomlDoc;

use crate::host::Context;

pub use winhook::toml::TomlValue as ConfigValue;

/// Decodes a `Hook("default")` record: `[key_len: u16 LE][key_utf8][encoded value]`.
pub fn decode_default_record(bytes: &[u8]) -> Option<(String, ConfigValue)> {
    if bytes.len() < 3 {
        return None;
    }
    let key_len = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    let rest = bytes.get(2..)?;
    let (key_bytes, val_bytes) = rest.split_at_checked(key_len)?;
    let key = std::str::from_utf8(key_bytes).ok()?.to_string();
    let val = ConfigValue::decode(val_bytes)?;
    Some((key, val))
}

fn get_hook(bus: &Bus, name: &str) -> Option<Arc<Hook>> {
    match bus.service("config")?.member(name)? {
        Member::Hook(h) => Some(h),
        _ => None,
    }
}

/// Queries `Service("config")`'s `get` hook for `key`. Returns `None` if no config service or
/// handler provided a value.
pub fn query(bus: &Bus, key: &str) -> Option<ConfigValue> {
    let (outcome, data) = get_hook(bus, "get")?.run(key.as_bytes());
    outcome.stopped_by.and_then(|_| ConfigValue::decode(&data))
}

/// `doc` is the fallback, and learns that `key` is in use.
pub fn query_bool(bus: &Bus, doc: &TomlDoc, key: &str, default: bool) -> bool {
    doc.mark_used(key);
    match query(bus, key) {
        Some(ConfigValue::Bool(b)) => b,
        Some(ConfigValue::Int(n)) => n != 0,
        _ => doc.get_bool(key, default),
    }
}

/// `doc` is the fallback, and learns that `key` is in use.
pub fn query_str(bus: &Bus, doc: &TomlDoc, key: &str, default: &str) -> String {
    doc.mark_used(key);
    match query(bus, key) {
        Some(ConfigValue::Str(s)) => s,
        _ => doc.get_str(key, default),
    }
}

/// Everything `Service("config")` has to say right now, whoever provides it.
pub fn snapshot(bus: &Bus) -> TomlDoc {
    let Some(hook) = get_hook(bus, "keys") else {
        if let Some(provider) = bus.service_provider("config") {
            dprintf!(
                "Config: WARNING: '{provider}' has no hook 'keys', so [platform], [plugin.devices.*] \
                 and other settings that are looked up by prefix are lost\n"
            );
        }
        return TomlDoc::default();
    };
    let (_, data) = hook.run(b"\n");
    let text = String::from_utf8_lossy(&data);
    let keys: BTreeSet<&str> = text.lines().skip(1).filter(|key| !key.is_empty()).collect();
    TomlDoc::from_entries(keys.into_iter().filter_map(|k| Some((k.to_string(), query(bus, k)?))))
}

/// Built-in `config` plugin entry point: loads `config_path` into `TomlDoc`, updates `context`,
/// and exposes `Service("config")` with `Hook("get")`.
pub fn register(reg: &mut srs_plugin::Registrar<'_>, config_path: &Path, context: &'static Context) {
    reg.name("config");
    let svc = reg.provides("config");
    // It may write the file first.
    let auto = reg.uses("auto");
    let cfg_path = config_path.to_path_buf();
    reg.on_init(move |host| {
        let doc = Arc::new(TomlDoc::load_file(&cfg_path).unwrap_or_else(|| {
            dprintf!("Config: cannot read {}, using defaults\n", cfg_path.display());
            TomlDoc::default()
        }));
        context.set_doc(doc.clone());
        let game_id = doc.get_str("platform.game_id", "SDEZ");
        context.set_game_id(&game_id);

        serve(host, svc, Some(auto), move || context.doc())
    });
}

/// Runs whenever a plugin provides `config`.
pub fn started(context: &'static Context, external: bool) {
    // The built-in one has done this itself. With any other, everything that reads settings on the
    // host side (`games`, `enable`) has to go through the service.
    if external {
        context.set_doc(Arc::new(snapshot(context.bus)));
        let doc = context.doc();
        context.set_game_id(&query_str(context.bus, &doc, "platform.game_id", "SDEZ"));
    }
}

/// Reads the file again. Returns the keys that have changed.
pub fn reload(context: &'static Context, path: &Path) -> BTreeSet<String> {
    let old = context.doc();
    let Some(new) = TomlDoc::load_file(path) else {
        return BTreeSet::new();
    };
    let keys = old.keys_with_prefix("").into_iter().chain(new.keys_with_prefix(""));
    let keys: BTreeSet<String> = keys.map(String::from).collect();
    let changed: BTreeSet<String> = keys.into_iter().filter(|k| old.peek(k) != new.peek(k)).collect();
    for key in changed.iter().filter(|key| !key.starts_with("plugin.")) {
        dprintf!("Config: '{key}' has changed, but that needs a restart of srs\n");
    }
    if !changed.is_empty() {
        context.set_doc(Arc::new(new));
    }
    changed
}

/// Exposes `Service("config")` backed by an already-loaded `TomlDoc`.
pub fn init_from_doc(
    host: Host,
    svc_handle: srs_plugin::ProvideHandle,
    auto_handle: Option<srs_plugin::ServiceHandle>,
    doc: Arc<TomlDoc>,
) -> Result<()> {
    serve(host, svc_handle, auto_handle, move || doc.clone())
}

/// `doc` is asked every time, as the file may change.
fn serve(
    host: Host,
    svc_handle: srs_plugin::ProvideHandle,
    auto_handle: Option<srs_plugin::ServiceHandle>,
    doc: impl Fn() -> Arc<TomlDoc> + Clone + Send + Sync + 'static,
) -> Result<()> {
    let svc = svc_handle.open(&host)?;
    let names = doc.clone();
    svc.hook("get")?.attach(move |h| {
        let Ok(key) = std::str::from_utf8(h.data()) else {
            return Flow::Continue;
        };
        if let Some(val) = doc().get(key) {
            h.set(&val.encode());
            return Flow::Stop;
        }
        Flow::Continue
    })?;
    svc.hook("keys")?.attach(move |h| {
        let mut list = h.data().to_vec();
        let prefix = list.split(|b| *b == b'\n').next().unwrap_or_default();
        let prefix = String::from_utf8_lossy(prefix).into_owned();
        for key in names().keys_with_prefix(&prefix) {
            if list.last() != Some(&b'\n') {
                list.push(b'\n');
            }
            list.extend_from_slice(key.as_bytes());
        }
        h.set(&list);
        Flow::Continue
    })?;

    let default_hook = svc.hook("default")?;
    let auto = auto_handle.map(|h| h.get(&host)).transpose()?;
    if let Some(auto_record) =
        auto.filter(|auto| auto.has("record_default")).and_then(|auto| auto.hook("record_default").ok())
    {
        default_hook.attach(move |h| {
            let _ = auto_record.run(h.data());
            Flow::Continue
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::test::TestBus;

    #[test]
    fn snapshots_include_what_plugins_override_and_add() {
        let t = TestBus::new("", "[a]\nx = 1\ny = 'keep'\nz = ['p', 'q']");
        let (_, host) = t.plugin_with("overlay", &[], &["config"]);
        let config = host.resolve(srs_plugin::ServiceHandle(1)).unwrap();
        config
            .on_hook("get", |h| match h.data() {
                b"a.x" => {
                    h.set(&ConfigValue::Int(2).encode());
                    Flow::Stop
                }
                b"b.new" => {
                    h.set(&ConfigValue::Bool(true).encode());
                    Flow::Stop
                }
                _ => Flow::Continue,
            })
            .unwrap();
        config
            .on_hook("keys", |h| {
                let list = [h.data(), b"\nb.new"].concat();
                h.set(&list);
                Flow::Continue
            })
            .unwrap();

        let doc = snapshot(t.bus);
        assert_eq!(doc.unused_keys(), ["a.x", "a.y", "a.z", "b.new"]);
        assert_eq!(doc.get_int("a.x", 0), 2);
        assert_eq!(doc.get_str("a.y", ""), "keep");
        assert_eq!(doc.get_string_list("a.z"), ["p", "q"]);
        assert!(doc.get_bool("b.new", false));
    }
}
