//! Built-in `devices` plugin: reads declarative `[plugin.devices.<id>]`
//! entries from the config and registers their raw OS transports via `Host::register_transport`.
//!
//! Exposes the `devices` service (`Hook("resolve")`), which resolves device names, allows
//! external plugins to alias/redirect names, and creates unused `com<N>` serial ports on demand.

use std::collections::BTreeSet;
use std::sync::Mutex;

use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::{Flow, Host, Plugin, Result, Transport};
use winhook::dprintf;

pub struct DeviceTable;

/// Devices may have any name, so their settings cannot be listed.
pub struct Declared(Settings);

impl Config for Declared {
    fn describe() -> Vec<Setting> {
        let kind = srs_plugin::abi::VALUE_ANY;
        vec![Setting { kind, ..Setting::new::<bool>("*", "", None) }]
    }
    fn read(settings: &Settings) -> Self {
        Self(settings.clone())
    }
}

impl Plugin for DeviceTable {
    const NAME: &'static str = "devices";
    const PROVIDES: &'static [&'static str] = &["devices"];
    type Config = Declared;
    type Uses = ();

    fn start(host: &Host, config: Declared, (): ()) -> Result<Self> {
        let host = *host;
        let svc = host.provide("devices")?;
        let (registered, used_ports) = register_declared(&config.0, &host);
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
        Ok(Self)
    }
}

fn register_declared(cfg: &Settings, host: &Host) -> (BTreeSet<String>, Vec<u32>) {
    let mut registered = BTreeSet::new();
    let mut used_ports = Vec::new();

    for type_key in cfg.keys() {
        let Some(id) = type_key.strip_suffix(".type").filter(|id| !id.is_empty()) else {
            continue;
        };
        let device = cfg.section(id);
        let kind_str = device.get::<String>("type").unwrap_or_default();
        let transport = match kind_str.as_str() {
            "serial" => {
                let port = device.get("port").unwrap_or(0);
                if port == 0 {
                    continue;
                }
                let baud_rate = device.get("baud").unwrap_or(115200);
                let throttle_async_read =
                    device.get("throttle_async_read").unwrap_or(false);
                used_ports.push(port);
                Transport::Serial { port, baud_rate, throttle_async_read }
            }
            "hid" => {
                let path = device.get::<String>("path").unwrap_or_default();
                if path.is_empty() {
                    continue;
                }
                Transport::Hid { path }
            }
            "ioctl" => {
                let path = device.get::<String>("path").unwrap_or_default();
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
