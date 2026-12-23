//! Built-in `data`: plugins without code. Each `.toml` file in the plugins folder is a plugin, named
//! `data.<file name>`, that says on the bus what the file has, as any plugin in the folder would: it
//! comes after the built-in ones, so what it says counts first. Put it in to have it, take it away
//! to be back to what was before. `[data.<file name>] enable = false` turns it off, too.
//!
//! ```toml
//! # Only for these games. Without it, for all.
//! games = ["SDHD"]
//!
//! # The tables are services, the keys their states.
//! [devices]
//! declare = ["led15093.0 serial 22 115200 throttled"]
//!
//! [srs]
//! dipsw.1 = false
//! ```
//!
//! Values: a string is its text, a list of strings is one line each, `true` and `false` are `[1]`
//! and `[0]`, and a number up to 255, or a list of them, are bytes, such as
//! `active_low = [0x00, 0x38, 0x00, 0x38]` of `[io4]`.

use std::collections::BTreeMap;

use srs_plugin::Registrar;
use winhook::toml::{TomlDoc, TomlValue};

pub fn register(reg: &mut Registrar<'_>) {
    reg.name("data").category(&srs_sega::category::SRS);
    reg.on_init(|ctx| {
        ctx.add_loader(|file, reg| {
            let is_toml = file.path().extension().is_some_and(|e| e.eq_ignore_ascii_case("toml"));
            if !is_toml {
                return false;
            }
            let Some(doc) = TomlDoc::load_file(file.path()) else {
                return false;
            };
            let data = Data::of(&doc);
            let name: String = file
                .stem()
                .chars()
                .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
                .collect();
            reg.name(format!("data.{name}"));
            let games: Vec<&str> = data.games.iter().map(String::as_str).collect();
            reg.games(&games);
            reg.on_init(move |ctx| {
                for (key, value) in &data.unknown {
                    ctx.log(format!("{key} = {value} is not understood, so it is left out"));
                }
                // Services and states both have dots in their names, so any dot may be the one
                // between them. Rarely is there more than one service for a key.
                for (key, value) in &data.states {
                    for (at, _) in key.match_indices('.') {
                        let (service, state) = (key[..at].to_string(), key[at + 1..].to_string());
                        let value = value.clone();
                        ctx.when_service(&service.clone(), move |ctx, svc| {
                            match svc.state(&state) {
                                Ok(handle) => {
                                    handle.set(&value);
                                    Ok(Some(handle))
                                }
                                Err(_) => {
                                    ctx.log(format!("{service} has no state {state}"));
                                    Ok(None)
                                }
                            }
                        })?;
                    }
                }
                Ok(())
            });
            true
        })
    });
}

/// What a file says.
#[derive(Default)]
struct Data {
    games: Vec<String>,
    /// By `<service>.<state>`.
    states: BTreeMap<String, Vec<u8>>,
    unknown: Vec<(String, String)>,
}

impl Data {
    fn of(doc: &TomlDoc) -> Self {
        let mut data = Self { games: doc.get_string_list("games"), ..Self::default() };
        for key in doc.keys_with_prefix("") {
            let value = doc.peek(key).expect("listed");
            let key = key.replace('"', "");
            match bytes(value).filter(|_| key.contains('.')) {
                Some(bytes) => _ = data.states.insert(key, bytes),
                None if key == "games" => {}
                None => data.unknown.push((key, format!("{value:?}"))),
            }
        }
        data
    }
}

/// A value as a state has it.
fn bytes(value: &TomlValue) -> Option<Vec<u8>> {
    let byte = |value: &TomlValue| match value {
        TomlValue::Int(n) => u8::try_from(*n).ok(),
        _ => None,
    };
    match value {
        TomlValue::Str(text) => Some(text.as_bytes().to_vec()),
        TomlValue::Bool(on) => Some(vec![*on as u8]),
        TomlValue::Int(_) => byte(value).map(|b| vec![b]),
        TomlValue::Array(items) if items.iter().all(|i| matches!(i, TomlValue::Str(_))) => {
            let lines: Vec<&str> = items.iter().filter_map(TomlValue::as_str).collect();
            Some(lines.join("\n").into_bytes())
        }
        TomlValue::Array(items) => items.iter().map(byte).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_file_says() {
        let data = Data::of(&TomlDoc::parse(
            "games = ['SDHD']\n\
             [devices]\ndeclare = ['a serial 1 115200', 'b off']\n\
             [srs]\ndipsw.1 = false\n\"dipsw.2\" = true\n\
             [io4]\nactive_low = [0x00, 0x38, 0, 56]\n\
             [launch]\ngame = 'bin\\x.exe'\nbad = 300\n",
        ));
        assert_eq!(data.games, ["SDHD"]);
        let state = |key: &str| data.states.get(key).cloned();
        assert_eq!(state("devices.declare").unwrap(), b"a serial 1 115200\nb off");
        assert_eq!(state("srs.dipsw.1").unwrap(), [0]);
        assert_eq!(state("srs.dipsw.2").unwrap(), [1]);
        assert_eq!(state("io4.active_low").unwrap(), [0, 0x38, 0, 0x38]);
        assert_eq!(state("launch.game").unwrap(), br"bin\x.exe");
        assert_eq!(
            data.unknown.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["launch.bad"]
        );
    }
}
