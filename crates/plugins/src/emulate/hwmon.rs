use srs_plugin::builtin;
use srs_plugin::command::Handlers;
use srs_plugin::{Ctx, Export, Flow, Result};

use super::Emulator;

const GET_CPU_TEMP: u32 = (0x8000 << 16) | (1 << 14) | (0x800 << 2);
const DEFAULT_CPU_TEMP: [u8; 4] = 52u32.to_le_bytes();

pub struct Hwmon;

impl Emulator for Hwmon {
    const NAME: &'static str = "hwmon";
    const PLUGIN: &'static str = "emulate.hwmon";
    type Device = builtin::Hwmon;
    type Config = ();

    fn init(ctx: Ctx, commands: Handlers, svc: Export, config: ()) -> Result<()> {
        init(ctx, commands, svc, config)
    }
}

fn init(
    _ctx: Ctx,
    commands: Handlers,
    svc: Export,
    (): (),
) -> Result<()> {
    let cpu_temp = svc.state("cpu_temp")?;
    commands.on_command(move |cmd| match cmd.opcode {
        GET_CPU_TEMP => {
            let mut temp = None;
            cpu_temp.for_each(|data| temp = temp.or(data.try_into().ok()));
            cmd.reply(&temp.unwrap_or(DEFAULT_CPU_TEMP));
            cmd.keep();
            Flow::Stop
        }
        _ => Flow::Continue,
    })
}
