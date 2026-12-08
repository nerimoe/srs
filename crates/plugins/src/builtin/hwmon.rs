use srs_plugin::{Device, Handled, Host, Result};

const DEFAULT_CPU_TEMP: [u8; 4] = 52u32.to_le_bytes();

pub fn init(host: Host, device: Device) -> Result<()> {
    let cpu_temp = host.export("hwmon")?.state("cpu_temp")?;
    device.on_request("get_cpu_temp", move |cmd| {
        let mut temp = None;
        cpu_temp.for_each(|data| temp = temp.or(data.try_into().ok()));
        cmd.reply(&temp.unwrap_or(DEFAULT_CPU_TEMP));
        Handled
    })
}
