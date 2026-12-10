//! Built-in `config` plugin (`provides = ["config"]`, `optional = ["auto"]`).
//!
//! Exposes `Service("config")` with `Hook("get")`:
//! - Input: UTF-8 config key (e.g. `"platform.game_id"`, `"plugin.io4.keyboard.enable"`).
//! - Output (when a handler returns `Flow::Stop`):
//!   - `0x01` + 1 byte (`0`/`1`): boolean
//!   - `0x02` + 8 bytes LE: `i64`
//!   - `0x03` + UTF-8 bytes: string
//!
//! External plugins can either attach to `Service("config")`'s `get` hook to override individual
//! keys, or declare `provides = ["config"]` to replace the entire config parser / source (e.g.
//! INI, JSON, or remote HTTP config).

use std::path::Path;
use std::sync::Arc;

use bus::{Bus, Hook, HookBuf, Member};
use srs_plugin::{Flow, Host, Result};
use winhook::dprintf;
use winhook::toml::{TomlDoc, TomlValue};

use crate::host::Context;

pub const TAG_BOOL: u8 = 1;
pub const TAG_INT: u8 = 2;
pub const TAG_STR: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigValue {
    Bool(bool),
    Int(i64),
    Str(String),
}

pub fn encode_value(val: &TomlValue) -> Option<Vec<u8>> {
    match val {
        TomlValue::Bool(b) => Some(vec![TAG_BOOL, *b as u8]),
        TomlValue::Int(n) => {
            let mut out = Vec::with_capacity(9);
            out.push(TAG_INT);
            out.extend_from_slice(&n.to_le_bytes());
            Some(out)
        }
        TomlValue::Str(s) => {
            let mut out = Vec::with_capacity(1 + s.len());
            out.push(TAG_STR);
            out.extend_from_slice(s.as_bytes());
            Some(out)
        }
        _ => None,
    }
}

pub fn decode_value(bytes: &[u8]) -> Option<ConfigValue> {
    let (&tag, rest) = bytes.split_first()?;
    match tag {
        TAG_BOOL if !rest.is_empty() => Some(ConfigValue::Bool(rest[0] != 0)),
        TAG_INT if rest.len() == 8 => {
            Some(ConfigValue::Int(i64::from_le_bytes(rest.try_into().ok()?)))
        }
        TAG_STR => std::str::from_utf8(rest).ok().map(|s| ConfigValue::Str(s.to_string())),
        _ => None,
    }
}

/// Decodes a `Hook("default")` record: `[key_len: u16 LE][key_utf8][tag: u8][value_bytes]`.
pub fn decode_default_record(bytes: &[u8]) -> Option<(String, ConfigValue)> {
    if bytes.len() < 3 {
        return None;
    }
    let key_len = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    let rest = bytes.get(2..)?;
    let (key_bytes, val_bytes) = rest.split_at_checked(key_len)?;
    let key = std::str::from_utf8(key_bytes).ok()?.to_string();
    let val = decode_value(val_bytes)?;
    Some((key, val))
}

fn get_hook(bus: &Bus) -> Option<Arc<Hook>> {
    match bus.service("config")?.member("get")? {
        Member::Hook(h) => Some(h),
        _ => None,
    }
}

/// Queries `Service("config")`'s `get` hook for `key`. Returns `None` if no config service or
/// handler provided a value.
pub fn query(bus: &Bus, key: &str) -> Option<ConfigValue> {
    let hook = get_hook(bus)?;
    if hook.is_empty() {
        return None;
    }
    let mut buf = HookBuf::small(key.as_bytes());
    let outcome = hook.run_buf(&mut buf);
    if outcome.stopped_by.is_some() {
        decode_value(buf.as_slice())
    } else {
        None
    }
}

pub fn query_bool(bus: &Bus, doc: &TomlDoc, key: &str, default: bool) -> bool {
    match query(bus, key) {
        Some(ConfigValue::Bool(b)) => b,
        Some(ConfigValue::Int(n)) => n != 0,
        _ => doc.get_bool(key, default),
    }
}

pub fn query_str(bus: &Bus, doc: &TomlDoc, key: &str, default: &str) -> String {
    match query(bus, key) {
        Some(ConfigValue::Str(s)) => s,
        _ => doc.get_str(key, default),
    }
}

/// Built-in `config` plugin entry point: loads `config_path` into `TomlDoc`, updates `context`,
/// and exposes `Service("config")` with `Hook("get")`.
pub fn init(host: Host, config_path: &Path, context: &'static Context) -> Result<()> {
    let doc = Arc::new(TomlDoc::load_file(config_path).unwrap_or_else(|| {
        dprintf!("Config: cannot read {}, using defaults\n", config_path.display());
        TomlDoc::default()
    }));
    context.set_doc(doc.clone());
    let game_id = doc.get_str("platform.game_id", "SDEZ");
    context.set_game_id(&game_id);

    init_from_doc(host, context.bus, doc)
}

/// Exposes `Service("config")` backed by an already-loaded `TomlDoc`.
pub fn init_from_doc(host: Host, bus: &'static Bus, doc: Arc<TomlDoc>) -> Result<()> {
    let svc = host.provide("config")?;
    svc.hook("get")?.attach(move |h| {
        let Ok(key) = std::str::from_utf8(h.data()) else {
            return Flow::Continue;
        };
        if let Some(val) = doc.get(key) {
            if let Some(encoded) = encode_value(val) {
                h.set(&encoded);
                return Flow::Stop;
            }
        }
        Flow::Continue
    })?;

    let default_hook = svc.hook("default")?;
    if let Ok(auto_record) = host.service("auto").and_then(|auto| auto.hook("record_default")) {
        default_hook.attach(move |h| {
            let data = h.data();
            if data.len() >= 3 {
                let key_len = u16::from_le_bytes([data[0], data[1]]) as usize;
                if let Some(key) = data.get(2..2 + key_len).and_then(|b| std::str::from_utf8(b).ok()) {
                    if let Some(plugin_name) =
                        key.strip_prefix("plugin.").and_then(|rest| rest.split('.').next())
                    {
                        if bus.is_external_plugin(plugin_name) {
                            let _ = auto_record.run(data);
                        }
                    }
                }
            }
            Flow::Continue
        })?;
    }
    Ok(())
}
