//! Plugin DLL for the `srs` integration tests: replaces the `config` service with one that reads
//! `settings.txt`, where each line is a full key and a value.

use std::collections::BTreeMap;

use srs_plugin::{Flow, Registrar, CONFIG_TAG_BOOL, CONFIG_TAG_INT, CONFIG_TAG_STR};

srs_plugin::export!(register);

fn encode(value: &str) -> Vec<u8> {
    match (value.parse::<bool>(), value.parse::<i64>()) {
        (Ok(b), _) => vec![CONFIG_TAG_BOOL, b as u8],
        (_, Ok(n)) => [&[CONFIG_TAG_INT][..], &n.to_le_bytes()].concat(),
        _ => [&[CONFIG_TAG_STR][..], value.as_bytes()].concat(),
    }
}

fn register(reg: &mut Registrar) {
    reg.name("config_plugin");
    let svc = reg.provides("config");
    reg.on_init(move |host| {
        let text = std::fs::read_to_string("settings.txt")?;
        let settings: BTreeMap<String, Vec<u8>> = text
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(key, value)| (key.to_string(), encode(value)))
            .collect();

        let svc = svc.open(&host)?;
        let keys: Vec<String> = settings.keys().cloned().collect();
        svc.hook("keys")?.attach(move |h| {
            let mut list = String::from_utf8_lossy(h.data()).into_owned();
            let prefix = list.lines().next().unwrap_or_default().to_string();
            for key in keys.iter().filter(|key| key.starts_with(&prefix)) {
                list += &format!("\n{key}");
            }
            h.set(list.as_bytes());
            Flow::Continue
        })?;
        svc.hook("get")?.attach(move |h| {
            match std::str::from_utf8(h.data()).ok().and_then(|key| settings.get(key)) {
                Some(value) => {
                    h.set(value);
                    Flow::Stop
                }
                None => Flow::Continue,
            }
        })
    });
}
