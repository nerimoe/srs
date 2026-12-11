pub const COMMANDS: &[(u32, &str)] = &[((0x8000 << 16) | (1 << 14) | (0x800 << 2), "get_cpu_temp")];

use srs_plugin::{CommandChannel, Config, Export, Flow, Host, Result, TypedService};

const GET_CPU_TEMP: u32 = (0x8000 << 16) | (1 << 14) | (0x800 << 2);
const DEFAULT_CPU_TEMP: [u8; 4] = 52u32.to_le_bytes();

pub fn init(
    _host: Host,
    device: CommandChannel,
    svc: Export,
    _cfg: TypedService<Config>,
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
