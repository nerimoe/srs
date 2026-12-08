//! The cabinet's hardware as the game sees it. Devices only decode commands and encode
//! replies; what a command does is up to the plugins, starting with `builtin`.

mod device;
pub mod hwmon;
pub mod io4;
pub mod led15070;
pub mod nfc;
pub mod nusec;
mod port;
pub mod vfd;

use windows_sys::core::HRESULT;

use bus::Bus;
use winhook::iobuf::failed;
use winhook::toml::TomlDoc;

/// Creates the devices that are enabled in the config.
pub fn init(doc: &TomlDoc, bus: &Bus) -> Result<(), HRESULT> {
    let enabled = |name: &str| doc.get_bool(&format!("device.{name}.enable"), true);
    let check = |hr: HRESULT| if failed(hr) { Err(hr) } else { Ok(()) };
    let mut ports = Vec::new();

    if enabled("nusec") {
        check(nusec::init(bus))?;
    }
    if enabled("hwmon") {
        check(hwmon::init(bus))?;
    }
    let led_ports = doc.get_u32_list("device.led15070.ports", &[]);
    if enabled("led15070") {
        check(led15070::init(&led_ports, bus))?;
        ports.extend(led_ports);
    }
    let nfc_port = doc.get_u32("device.nfc.port", 1);
    let high_baudrate = doc.get_bool("device.nfc.high_baudrate", true);
    if enabled("nfc") {
        check(nfc::init(nfc_port, high_baudrate, bus))?;
        ports.push(nfc_port);
    }
    let vfd_port = doc.get_u32("device.vfd.port", 2);
    if enabled("vfd") {
        check(vfd::init(vfd_port, bus))?;
        ports.push(vfd_port);
    }
    if enabled("io4") {
        check(io4::init(bus))?;
    }
    port::init(ports, bus);
    Ok(())
}
