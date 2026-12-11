const COMMANDS: &[(u32, &str)] = &[((0x8000 << 16) | (1 << 14) | (0x800 << 2), "get_cpu_temp")];

use srs_plugin::{CommandChannel, Ctx, Export, Flow, Result};

use super::{Emulator, IoctlChannelRaw};

const GET_CPU_TEMP: u32 = (0x8000 << 16) | (1 << 14) | (0x800 << 2);
const DEFAULT_CPU_TEMP: [u8; 4] = 52u32.to_le_bytes();

pub struct Hwmon;

impl Emulator for Hwmon {
    const NAME: &'static str = "hwmon";
    const PLUGIN: &'static str = "emulate.hwmon";
    const COMMANDS: &'static [(u32, &'static str)] = COMMANDS;
    type Config = ();
    type Raw = IoctlChannelRaw;

    fn raw(commands: CommandChannel, _unit: u32) -> IoctlChannelRaw {
        IoctlChannelRaw(commands)
    }

    fn init(ctx: Ctx, commands: CommandChannel, svc: Export, config: ()) -> Result<()> {
        init(ctx, commands, svc, config)
    }
}

fn init(
    _ctx: Ctx,
    device: CommandChannel,
    svc: Export,
    (): (),
) -> Result<()> {
    let cpu_temp = svc.state("cpu_temp")?;
    device.on_command(move |cmd| match cmd.opcode {
        GET_CPU_TEMP => {
            let mut temp = None;
            cpu_temp.for_each(|data| temp = temp.or(data.try_into().ok()));
            cmd.reply(&temp.unwrap_or(DEFAULT_CPU_TEMP));
            Flow::Stop
        }
        _ => Flow::Continue,
    })
}
