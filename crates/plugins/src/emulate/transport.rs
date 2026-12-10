//! Built-in `emulate.transport` plugin: reads declarative `[plugin.emulate.transport.<id>]`
//! entries from `srs.toml` and registers their raw OS transports on the bus.
//!
//! This layer has zero knowledge of arcade hardware protocols. A registered transport is only
//! hooked in the game process if at least one plugin claims it or attaches a command hook;
//! unclaimed transports pass straight through to real Windows hardware.

use bus::{Bus, Transport};
use srs_plugin::Registrar;
use winhook::dprintf;
use winhook::toml::TomlDoc;

use crate::host::Context;

const PREFIX: &str = "plugin.emulate.transport.";

pub fn register(reg: &mut Registrar<'_>, bus: &'static Bus, context: &'static Context) {
    reg.name("emulate.transport");
    let svc = reg.provides("emulate.transport");
    let _cfg = reg.uses("config");
    reg.on_init(move |host| {
        let _svc = svc.open(&host)?;
        let doc = context.doc();
        register_from_doc(&doc, bus);
        Ok(())
    });
}

/// Parses every `[plugin.emulate.transport.<id>]` table in `doc` and registers it on `bus`.
pub fn register_from_doc(doc: &TomlDoc, bus: &Bus) {
    let mut used_ports = Vec::new();
    let type_keys: Vec<String> = doc
        .keys_with_prefix(PREFIX)
        .into_iter()
        .filter(|k| k.ends_with(".type"))
        .map(String::from)
        .collect();

    for type_key in type_keys {
        let id = &type_key[PREFIX.len()..type_key.len() - ".type".len()];
        if id.is_empty() {
            continue;
        }
        let base = format!("{PREFIX}{id}");
        let kind_str = doc.get_str(&type_key, "");
        let transport = match kind_str.as_str() {
            "serial" => {
                let port = doc.get_u32(&format!("{base}.port"), 0);
                if port == 0 {
                    continue;
                }
                let baud_rate = doc.get_u32(&format!("{base}.baud"), 115200);
                let throttle_async_read = doc.get_bool(&format!("{base}.throttle_async_read"), false);
                used_ports.push(port);
                Transport::Serial { port, baud_rate, throttle_async_read }
            }
            "hid" => {
                let path = doc.get_str(&format!("{base}.path"), "");
                if path.is_empty() {
                    continue;
                }
                Transport::Hid { path }
            }
            "ioctl" => {
                let path = doc.get_str(&format!("{base}.path"), "");
                if path.is_empty() {
                    continue;
                }
                Transport::Ioctl { path }
            }
            "net" => Transport::Net,
            other => {
                dprintf!("Transport: unknown type '{other}' for '{id}'\n");
                continue;
            }
        };

        let (kind, unit) = split_kind_unit(id);
        bus.add_device_with_transport(kind, unit, &[], transport);
    }

    bus.set_port_factory(move |bus, port_no| {
        if used_ports.contains(&port_no) {
            dprintf!("Ports: COM{port_no} belongs to a declared transport, use its name\n");
            return None;
        }
        Some(bus.add_device_with_transport(
            &format!("com{port_no}"),
            None,
            &[],
            Transport::Serial { port: port_no, baud_rate: 115200, throttle_async_read: false },
        ))
    });
}

fn split_kind_unit(id: &str) -> (&str, Option<u32>) {
    if let Some((head, tail)) = id.rsplit_once('.') {
        if let Ok(unit) = tail.parse::<u32>() {
            return (head, Some(unit));
        }
    }
    (id, None)
}