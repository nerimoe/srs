//! Built-in `devices` plugin: reads declarative `[plugin.devices.<id>]`
//! entries from `Service("config")` and registers their raw OS transports via `Host::register_transport`.
//!
//! Exposes the `devices` service (`Hook("resolve")`), which resolves device names, allows
//! external plugins to alias/redirect names, and creates unused `com<N>` serial ports on demand.

use std::collections::BTreeSet;
use std::sync::Mutex;

use srs_plugin::{Config, Flow, Host, Registrar, Transport};
use winhook::dprintf;

pub fn register(reg: &mut Registrar<'_>) {
    reg.name("devices");
    let svc = reg.provides("devices");
    let cfg = reg.uses_as::<Config>();
    reg.on_init(move |host| {
        let svc = svc.open(&host)?;
        let cfg = cfg.get(&host)?.plugin("devices").hidden();
        let (registered, used_ports) = register_declared(&cfg, &host);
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

fn register_declared(cfg: &Config, host: &Host) -> (BTreeSet<String>, Vec<u32>) {
    let mut registered = BTreeSet::new();
    let mut used_ports = Vec::new();

    for type_key in cfg.keys() {
        let Some(id) = type_key.strip_suffix(".type").filter(|id| !id.is_empty()) else {
            continue;
        };
        let device = cfg.section(id);
        let kind_str = device.string("type", "");
        let transport = match kind_str.as_str() {
            "serial" => {
                let port = u32::try_from(device.int("port", 0)).unwrap_or(0);
                if port == 0 {
                    continue;
                }
                let baud_rate = u32::try_from(device.int("baud", 115200)).unwrap_or(115200);
                let throttle_async_read =
                    device.bool("throttle_async_read", false);
                used_ports.push(port);
                Transport::Serial { port, baud_rate, throttle_async_read }
            }
            "hid" => {
                let path = device.string("path", "");
                if path.is_empty() {
                    continue;
                }
                Transport::Hid { path }
            }
            "ioctl" => {
                let path = device.string("path", "");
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
