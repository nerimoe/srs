use srs_plugin::{Device, Flow, Host, Result};

const GET_CPU_TEMP: u32 = (0x8000 << 16) | (1 << 14) | (0x800 << 2);
const DEFAULT_CPU_TEMP: [u8; 4] = 52u32.to_le_bytes();

pub fn init(host: Host, device: Device) -> Result<()> {
    let cpu_temp = host.provide("hwmon")?.state("cpu_temp")?;
    device.on_command_default(move |cmd| match cmd.opcode {
        GET_CPU_TEMP => {
            let mut temp = None;
            cpu_temp.for_each(|data| temp = temp.or(data.try_into().ok()));
            cmd.reply(&temp.unwrap_or(DEFAULT_CPU_TEMP));
            Flow::Stop
        }
        _ => Flow::Continue,
    })
}
