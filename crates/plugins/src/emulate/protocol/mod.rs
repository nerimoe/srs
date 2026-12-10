//! Built-in `emulate.protocol.*` plugins: wire-protocol codecs that claim raw transports and
//! translate byte/HID streams into synchronous Command-Reply dispatches.

pub mod io4;
pub mod led15070;
pub mod nfc;
pub mod vfd;

use std::sync::Arc;

use bus::{Bus, CommandNames, Device, RawDevice};
use srs_plugin::Registrar;

fn register_single(
    reg: &mut Registrar<'_>,
    bus: &'static Bus,
    dev_name: &'static str,
    commands: CommandNames,
    make: fn(Arc<Device>) -> Arc<dyn RawDevice>,
) {
    let plugin_name = format!("emulate.protocol.{dev_name}");
    reg.name(&plugin_name);
    let svc = reg.provides(&format!("protocol.{dev_name}"));
    let _devices = reg.uses("devices");
    reg.on_init(move |host| {
        let _svc = svc.open(&host)?;
        let Some(owner) = bus.find_plugin(&plugin_name) else {
            return Ok(());
        };
        if let Some(dev) = bus.find_device(dev_name) {
            dev.set_command_names(commands);
            if let Some(dref) = bus.device(&owner, dev_name) {
                dref.claim(&owner, make(dev));
            }
        }
        Ok(())
    });
}

fn register_multi(
    reg: &mut Registrar<'_>,
    bus: &'static Bus,
    kind_name: &'static str,
    commands: CommandNames,
    make: fn(Arc<Device>) -> Arc<dyn RawDevice>,
) {
    let plugin_name = format!("emulate.protocol.{kind_name}");
    reg.name(&plugin_name);
    let svc = reg.provides(&format!("protocol.{kind_name}"));
    let _devices = reg.uses("devices");
    reg.on_init(move |host| {
        let _svc = svc.open(&host)?;
        let Some(owner) = bus.find_plugin(&plugin_name) else {
            return Ok(());
        };
        for dev in bus.device_units(kind_name) {
            dev.set_command_names(commands);
            if let Some(dref) = bus.device(&owner, &dev.id) {
                dref.claim(&owner, make(dev));
            }
        }
        Ok(())
    });
}

pub fn register_io4(reg: &mut Registrar<'_>, bus: &'static Bus) {
    register_single(reg, bus, "io4", io4::COMMANDS, |d| Arc::new(io4::Board::new(d)));
}

pub fn register_nfc(reg: &mut Registrar<'_>, bus: &'static Bus) {
    register_single(reg, bus, "nfc", nfc::COMMANDS, |d| Arc::new(nfc::Reader::new(d)));
}

pub fn register_led15070(reg: &mut Registrar<'_>, bus: &'static Bus) {
    register_multi(reg, bus, "led15070", led15070::COMMANDS, |d| Arc::new(led15070::Board::new(d)));
}

pub fn register_vfd(reg: &mut Registrar<'_>, bus: &'static Bus) {
    register_single(reg, bus, "vfd", vfd::COMMANDS, |d| Arc::new(vfd::Display::new(d)));
}

pub const REGISTERS: [fn(&mut Registrar<'_>, &'static Bus); 4] = [
    register_io4,
    register_nfc,
    register_led15070,
    register_vfd,
];