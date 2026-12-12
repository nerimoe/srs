//! Built-in `devices` plugin: reads declarative `[devices.<id>]`
//! entries from the config and registers their raw OS transports via `Ctx::register_transport`.
//!
//! Exposes the `devices` service (`Hook("resolve")`), which resolves device names, allows
//! external plugins to alias/redirect names, and creates unused `com<N>` serial ports on demand.

use std::collections::BTreeSet;
use std::sync::Mutex;

use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::{Ctx, Flow, Plugin, Result, Transport};
use winhook::dprintf;

pub struct DeviceTable;

/// The devices of every cabinet, and any others the config names.
pub struct Declared(Settings);

impl Config for Declared {
    fn describe() -> Vec<Setting> {
        let text = |key: &str, doc: &str, value: &str| {
            Setting::new(key, Some(value.to_string())).text("en", "", doc)
        };
        let number =
            |key: &str, doc: &str, value: u32| Setting::new(key, Some(value)).text("en", "", doc);
        let mut all = vec![
            text(
                "io4.type",
                "The I/O board: buttons, coins and lights. `enable = false` for none",
                "hid",
            ),
            text("io4.path", "", r"$io4\vid_0ca3"),
            text("nfc.type", "The card reader", "serial"),
            number("nfc.port", "", 1),
            number("nfc.baud", "38400 for older readers", 115200),
            text("vfd.type", "The display above the screen", "serial"),
            number("vfd.port", "", 2),
            text("nusec.type", "The keychip", "ioctl"),
            text("nusec.path", "", r"\??\FddDriver"),
            text("hwmon.type", "Temperatures of the board", "ioctl"),
            text("hwmon.path", "", r"\\.\sghwmonitor"),
            text("net.type", "The network, for the router of the shop", "net"),
        ];
        // Devices may have any name, so the others cannot be listed.
        let kind = srs_plugin::abi::VALUE_ANY;
        all.push(Setting { kind, ..Setting::new::<bool>("*", None) });
        all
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

    fn start(ctx: Ctx, config: Declared, (): ()) -> Result<Self> {
        let svc = ctx.provide("devices")?;
        let (registered, used_ports) = register_declared(&config.0, ctx);
        let registered = Mutex::new(registered);
        svc.hook("resolve")?.attach(move |h| {
            let Ok(name) = std::str::from_utf8(h.data()) else {
                return Flow::Stop;
            };
            let mut registered = registered.lock().unwrap();
            if !registered.contains(name) {
                if let Some(port_no) = name.strip_prefix("com").and_then(|n| n.parse::<u32>().ok())
                {
                    if port_no > 0 {
                        if used_ports.contains(&port_no) {
                            dprintf!(
                                "Ports: COM{port_no} belongs to a declared device, use its name\n"
                            );
                        } else {
                            let id = format!("com{port_no}");
                            let _ = ctx.register_transport(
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

fn register_declared(cfg: &Settings, ctx: Ctx) -> (BTreeSet<String>, Vec<u32>) {
    let mut registered = BTreeSet::new();
    let mut used_ports = Vec::new();

    for type_key in cfg.keys() {
        let Some(id) = type_key.strip_suffix(".type").filter(|id| !id.is_empty()) else {
            continue;
        };
        let device = cfg.section(id);
        if device.get::<bool>("enable") == Some(false) {
            continue;
        }
        let kind_str = device.get::<String>("type").unwrap_or_default();
        let transport = match kind_str.as_str() {
            "serial" => {
                let port = device.get("port").unwrap_or(0);
                if port == 0 {
                    continue;
                }
                let baud_rate = device.get("baud").unwrap_or(115200);
                let throttle_async_read = device.get("throttle_async_read").unwrap_or(false);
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

        if ctx.register_transport(id, &transport).is_ok() {
            registered.insert(id.to_string());
        }
    }

    (registered, used_ports)
}
