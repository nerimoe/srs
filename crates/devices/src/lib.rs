//! The cabinet's hardware as the game sees it. Devices only decode commands and encode
//! replies; what a command does is up to the plugins, starting with the built-in hardware plugins.

mod device;
pub mod hwmon;
pub mod io4;
pub mod led15070;
pub mod net;
pub mod nfc;
pub mod nusec;
mod port;
pub mod vfd;

use std::sync::Arc;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::E_FAIL;

use bus::ipc::Client;
use bus::{Bus, Endpoint, Plugin};
use winhook::dprintf;
use winhook::iobuf::failed;
use winhook::toml::TomlDoc;

/// Registers the devices enabled in the config on the bus (in `srs.exe`) and claims each
/// wire-protocol device under `owner` (`emulate`) so framing runs in `srs.exe` while any
/// external plugin calling `claim()` automatically outranks `emulate` via `PluginOrder`.
pub fn register(doc: &TomlDoc, bus: &Bus, owner: &Arc<Plugin>) {
    let enabled = |name: &str| doc.get_bool(&format!("plugin.emulate.{name}.enable"), true);
    let mut used_ports = Vec::new();

    if enabled("nusec") {
        bus.add_device("nusec", None, nusec::COMMANDS);
    }
    if enabled("hwmon") {
        bus.add_device("hwmon", None, hwmon::COMMANDS);
    }
    let claim = |id: &str, raw: Arc<dyn bus::RawDevice>| {
        bus.device(owner, id).expect("just registered").claim(owner, raw);
    };
    let led_ports = doc.get_u32_list("plugin.emulate.led15070.ports", &[]);
    if enabled("led15070") {
        for (index, &port) in (0..).zip(&led_ports).filter(|(_, p)| **p != 0) {
            let dev = bus.add_device("led15070", Some(index), led15070::COMMANDS);
            claim(&dev.id, Arc::new(led15070::Board::new(dev.clone())));
            used_ports.push(port);
        }
    }
    let nfc_port = doc.get_u32("plugin.emulate.nfc.port", 1);
    let _ = doc.get_bool("plugin.emulate.nfc.high_baudrate", true);
    if enabled("nfc") {
        let dev = bus.add_device("nfc", None, nfc::COMMANDS);
        claim(&dev.id, Arc::new(nfc::Reader::new(dev.clone())));
        used_ports.push(nfc_port);
    }
    let vfd_port = doc.get_u32("plugin.emulate.vfd.port", 2);
    if enabled("vfd") {
        let dev = bus.add_device("vfd", None, vfd::COMMANDS);
        claim(&dev.id, Arc::new(vfd::Display::new(dev.clone())));
        used_ports.push(vfd_port);
    }
    if enabled("io4") {
        let dev = bus.add_device("io4", None, io4::COMMANDS);
        claim(&dev.id, Arc::new(io4::Board::new(dev.clone())));
    }
    if enabled("net") {
        bus.add_device("net", None, net::COMMANDS);
    }
    port::register(used_ports, bus);
}

/// Installs Win32 I/O hooks for the enabled devices in a game process and attaches each device
/// to `srs.exe` over IPC.
pub fn init(doc: &TomlDoc, client: &Client) -> Result<Option<net::NetenvOverride>, HRESULT> {
    let enabled = |name: &str| doc.get_bool(&format!("plugin.emulate.{name}.enable"), true);
    let check = |hr: HRESULT| if failed(hr) { Err(hr) } else { Ok(()) };
    let attach = |id: &str| -> Result<Arc<dyn Endpoint>, HRESULT> {
        client
            .attach(id)
            .map(|dev| dev as Arc<dyn Endpoint>)
            .map_err(|e| {
                dprintf!("Devices: cannot attach '{id}': {e}\n");
                E_FAIL
            })
    };

    if enabled("nusec") {
        check(nusec::init(attach("nusec")?))?;
    }
    if enabled("hwmon") {
        check(hwmon::init(attach("hwmon")?))?;
    }
    let led_ports = doc.get_u32_list("plugin.emulate.led15070.ports", &[]);
    if enabled("led15070") {
        let mut boards = Vec::new();
        for (index, &port) in (0..).zip(&led_ports).filter(|(_, p)| **p != 0) {
            boards.push((port, attach(&format!("led15070.{index}"))?));
        }
        check(led15070::init(&led_ports, boards))?;
    }
    let nfc_port = doc.get_u32("plugin.emulate.nfc.port", 1);
    let high_baudrate = doc.get_bool("plugin.emulate.nfc.high_baudrate", true);
    if enabled("nfc") {
        check(nfc::init(nfc_port, high_baudrate, attach("nfc")?))?;
    }
    let vfd_port = doc.get_u32("plugin.emulate.vfd.port", 2);
    if enabled("vfd") {
        check(vfd::init(vfd_port, attach("vfd")?))?;
    }
    if enabled("io4") {
        check(io4::init(attach("io4")?))?;
    }
    let netenv_override = if enabled("net") {
        net::init(attach("net")?)?
    } else {
        None
    };

    // Extra COM ports claimed by plugins during init in srs.exe.
    let mut extra_ports = Vec::new();
    for dev in client.devices().iter().filter(|d| d.extra_port) {
        if let Some(port_no) = dev.id.strip_prefix("com").and_then(|n| n.parse::<u32>().ok()) {
            extra_ports.push((port_no, attach(&dev.id)?));
        }
    }
    check(port::init(extra_ports))?;
    Ok(netenv_override)
}
