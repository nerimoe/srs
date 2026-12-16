use srs_plugin::builtin;
use srs_plugin::command::Handlers;
use srs_plugin::{Ctx, Export, Flow, MergeMode, Result};

use super::Emulator;

const GET_CPU_TEMP: u32 = (0x8000 << 16) | (1 << 14) | (0x800 << 2);
const DEFAULT_CPU_TEMP: [u8; 4] = 52u32.to_le_bytes();

pub struct Hwmon;

impl Emulator for Hwmon {
    const NAME: &'static str = "hwmon";
    const PLUGIN: &'static str = "emulate.hwmon";
    type Device = builtin::Hwmon;
    type Config = ();

    fn init(_ctx: Ctx, commands: Handlers, svc: Export, (): ()) -> Result<()> {
        let cpu_temp = svc.state("cpu_temp", MergeMode::Highest)?;
        commands.on_command(move |cmd| match cmd.opcode {
            GET_CPU_TEMP => {
                let reply = cpu_temp.value(|data| {
                    data.and_then(|d| <[u8; 4]>::try_from(d).ok()).unwrap_or(DEFAULT_CPU_TEMP)
                });
                cmd.reply(&reply);
                cmd.keep();
                Flow::Stop
            }
            _ => Flow::Continue,
        })
    }
}
