//! Built-in `emulate.protocol.*` plugins: wire-protocol codecs that claim raw devices from
//! `devices` and translate byte/HID streams into synchronous Command-Reply dispatches on their
//! own `protocol.<dev>` service's `"commands"` [`CommandChannel`].

pub mod io4;
pub mod led15070;
pub mod nfc;
pub mod vfd;

use srs_plugin::{CommandChannel, Devices, RawDevice, Registrar};

fn register_single<R: RawDevice>(
    reg: &mut Registrar<'_>,
    dev_name: &'static str,
    commands: &[(u32, &'static str)],
    make: fn(CommandChannel) -> R,
) {
    let plugin_name = format!("emulate.protocol.{dev_name}");
    reg.name(&plugin_name);
    let svc = reg.provides(&format!("protocol.{dev_name}"));
    let devices = reg.uses_as::<Devices>();
    let commands: Vec<(u32, &'static str)> = commands.to_vec();
    reg.on_init(move |host| {
        let svc = svc.open(&host)?;
        let devices = devices.get(&host)?;
        let ch = svc.command_channel("commands")?;
        for &(op, name) in &commands {
            ch.set_command_name(op, name);
        }
        if let Ok(dev) = devices.get(dev_name) {
            dev.claim(make(ch))?;
        }
        Ok(())
    });
}

fn register_multi<R: RawDevice>(
    reg: &mut Registrar<'_>,
    kind_name: &'static str,
    commands: &[(u32, &'static str)],
    make: fn(CommandChannel, u32) -> R,
) {
    let plugin_name = format!("emulate.protocol.{kind_name}");
    reg.name(&plugin_name);
    let svc = reg.provides(&format!("protocol.{kind_name}"));
    let devices = reg.uses_as::<Devices>();
    let commands: Vec<(u32, &'static str)> = commands.to_vec();
    reg.on_init(move |host| {
        let svc = svc.open(&host)?;
        let devices = devices.get(&host)?;
        let ch = svc.command_channel("commands")?;
        for &(op, name) in &commands {
            ch.set_command_name(op, name);
        }
        for unit in 0..8u32 {
            if let Ok(dev) = devices.get(&format!("{kind_name}.{unit}")) {
                dev.claim(make(ch, unit))?;
            }
        }
        Ok(())
    });
}

pub fn register_io4(reg: &mut Registrar<'_>) {
    register_single(reg, "io4", io4::COMMANDS, io4::Board::new);
}

pub fn register_nfc(reg: &mut Registrar<'_>) {
    register_single(reg, "nfc", nfc::COMMANDS, nfc::Reader::new);
}

pub fn register_led15070(reg: &mut Registrar<'_>) {
    register_multi(reg, "led15070", led15070::COMMANDS, led15070::Board::new);
}

pub fn register_vfd(reg: &mut Registrar<'_>) {
    register_single(reg, "vfd", vfd::COMMANDS, vfd::Display::new);
}

pub const REGISTERS: [fn(&mut Registrar<'_>); 4] = [
    register_io4,
    register_nfc,
    register_led15070,
    register_vfd,
];