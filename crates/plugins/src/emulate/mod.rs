//! Built-in `emulate` plugin: registers raw OS transports on the bus and translates each
//! wire-protocol device (HID reports, serial frames) into synchronous command/reply dispatches.

pub mod hwmon;
pub mod io4;
pub mod led15070;
pub mod net;
pub mod nfc;
pub mod nusec;
pub mod vfd;

use std::sync::Arc;

use bus::{Bus, Plugin, RawDevice, Transport};
use winhook::dprintf;
use winhook::toml::TomlDoc;

/// Registers the devices enabled in `[plugin.emulate.*]` with their raw OS transports and
/// claims each wire-protocol device under `owner` (`emulate`). Any external plugin calling
/// `claim()` automatically outranks `emulate` via `PluginOrder`.
pub fn register(doc: &TomlDoc, bus: &Bus, owner: &Arc<Plugin>) {
    let enabled = |name: &str| doc.get_bool(&format!("plugin.emulate.{name}.enable"), true);
    let mut used_ports = Vec::new();

    if enabled("nusec") {
        bus.add_device_with_transport(
            "nusec",
            None,
            nusec::COMMANDS,
            Transport::Ioctl { path: r"\??\FddDriver".into() },
        );
    }
    if enabled("hwmon") {
        bus.add_device_with_transport(
            "hwmon",
            None,
            hwmon::COMMANDS,
            Transport::Ioctl { path: r"\\.\sghwmonitor".into() },
        );
    }
    let claim = |id: &str, raw: Arc<dyn RawDevice>| {
        bus.device(owner, id).expect("just registered").claim(owner, raw);
    };
    let led_ports = doc.get_u32_list("plugin.emulate.led15070.ports", &[]);
    if enabled("led15070") {
        for (index, &port) in (0..).zip(&led_ports).filter(|(_, p)| **p != 0) {
            let dev = bus.add_device_with_transport(
                "led15070",
                Some(index),
                led15070::COMMANDS,
                Transport::Serial { port, baud_rate: 115200, throttle_async_read: true },
            );
            claim(&dev.id, Arc::new(led15070::Board::new(dev.clone())));
            used_ports.push(port);
        }
    }
    let nfc_port = doc.get_u32("plugin.emulate.nfc.port", 1);
    let high_baudrate = doc.get_bool("plugin.emulate.nfc.high_baudrate", true);
    if enabled("nfc") {
        let baud_rate = if high_baudrate { 115200 } else { 38400 };
        let dev = bus.add_device_with_transport(
            "nfc",
            None,
            nfc::COMMANDS,
            Transport::Serial { port: nfc_port, baud_rate, throttle_async_read: false },
        );
        claim(&dev.id, Arc::new(nfc::Reader::new(dev.clone())));
        used_ports.push(nfc_port);
    }
    let vfd_port = doc.get_u32("plugin.emulate.vfd.port", 2);
    if enabled("vfd") {
        let dev = bus.add_device_with_transport(
            "vfd",
            None,
            vfd::COMMANDS,
            Transport::Serial { port: vfd_port, baud_rate: 115200, throttle_async_read: false },
        );
        claim(&dev.id, Arc::new(vfd::Display::new(dev.clone())));
        used_ports.push(vfd_port);
    }
    if enabled("io4") {
        let dev = bus.add_device_with_transport(
            "io4",
            None,
            io4::COMMANDS,
            Transport::Hid { path: r"$io4\vid_0ca3".into() },
        );
        claim(&dev.id, Arc::new(io4::Board::new(dev.clone())));
    }
    if enabled("net") {
        bus.add_device_with_transport("net", None, net::COMMANDS, Transport::Net);
    }

    bus.set_port_factory(move |bus, port_no| {
        if used_ports.contains(&port_no) {
            dprintf!("Ports: COM{port_no} belongs to an emulated device, use that device's name\n");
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