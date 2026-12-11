const COMMANDS: &[(u32, &str)] = &[((0x8000 << 16) | (1 << 14) | (0x800 << 2), "get_cpu_temp")];

use srs_plugin::{CommandChannel, Export, Flow, Host, Result};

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

    fn init(host: Host, commands: CommandChannel, svc: Export, config: ()) -> Result<()> {
        init(host, commands, svc, config)
    }
}

fn init(
    _host: Host,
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
