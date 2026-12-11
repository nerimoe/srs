//! Built-in `devices` plugin: reads declarative `[plugin.devices.<id>]`
//! entries from `srs.toml` and registers their raw OS transports via `Host::register_transport`.
//!
//! Exposes the `devices` service (`Hook("resolve")`), which resolves device names, allows
//! external plugins to alias/redirect names, and creates unused `com<N>` serial ports on demand.

use std::collections::BTreeSet;
use std::sync::Mutex;

use srs_plugin::{Flow, Host, Registrar, Transport};
use winhook::dprintf;
use winhook::toml::TomlDoc;

use crate::host::Context;

const PREFIX: &str = "plugin.devices.";

pub fn register(reg: &mut Registrar<'_>, context: &'static Context) {
    reg.name("devices");
    let svc = reg.provides("devices");
    let _cfg = reg.uses("config");
    reg.on_init(move |host| {
        let svc = svc.open(&host)?;
        let doc = context.doc();
        let (registered, used_ports) = register_from_doc(&doc, &host);
        let registered = Mutex::new(registered);
        svc.hook("resolve")?.attach(move |h| {
            let Ok(name) = std::str::from_utf8(h.data()) else {
                return Flow::Stop;
            };
            let mut registered = registered.lock().unwrap();
            if !registered.contains(name) {
                if let Some(port_no) = name.strip_prefix("com").and_then(|n| n.parse::<u32>().ok()) {
                    if port_no > 0 {
                        if used_ports.contains(&port_no) {
                            dprintf!(
                                "Ports: COM{port_no} belongs to a declared device, use its name\n"
                            );
                        } else {
                            let id = format!("com{port_no}");
                            let _ = host.register_transport(
                                &id,
                                &Transport::Serial {
                                    port: port_no,
                                    baud_rate: 115200,
                                    throttle_async_read: false,
                                },
                            );
                            registered.insert(id);
                        }
                    }
                }
            }
            Flow::Stop
        })?;
        Ok(())
    });
}

pub fn register_from_doc(doc: &TomlDoc, host: &Host) -> (BTreeSet<String>, Vec<u32>) {
    let mut registered = BTreeSet::new();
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
                let throttle_async_read =
                    doc.get_bool(&format!("{base}.throttle_async_read"), false);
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
                dprintf!("Devices: unknown type '{other}' for '{id}'\n");
                continue;
            }
        };

        if host.register_transport(id, &transport).is_ok() {
            registered.insert(id.to_string());
        }
    }

    (registered, used_ports)
}