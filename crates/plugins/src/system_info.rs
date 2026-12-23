//! Built-in `system_info` plugin: what the system of a cabinet says about itself, which games
//! expect to find in the registry. It has no settings; it makes the values up through `srs`
//! (`Srs::set_registry`), as any plugin could. Without it, a game may stop with an error, as it
//! does not find what it expects.

use srs_plugin::srs::{RegValue, Srs};
use srs_plugin::{Ctx, Plugin, Result};

const ROOT: &str = r"HKLM\SYSTEM\SEGA\SystemProperty";

fn values(platform_id: &str) -> Vec<(String, &'static str, RegValue)> {
    let text = |text: &str| RegValue::Text(text.to_string());
    let values = [
        ("", "OSVersion", text("0_0_0")),
        ("static", "CpuTempError", RegValue::Dword(100)),
        ("static", "CpuTempWarning", RegValue::Dword(95)),
        ("static", "PlatformId", text(platform_id)),
        ("static", "PlatformName", text("ALLS MX2.1")),
        ("Master", "AppLoaderCount", RegValue::Dword(1)),
        ("Master", "NextProcess", text("")),
        ("Master", "SystemError", RegValue::Void),
        ("wirelessNetwork", "main_nic", text("")),
        ("wirelessNetwork", "extend_nic", text("")),
        ("downloadui", "IsDone", RegValue::Dword(1)),
    ];
    let key = |sub: &str| if sub.is_empty() { ROOT.to_string() } else { format!(r"{ROOT}\{sub}") };
    values.into_iter().map(|(sub, name, value)| (key(sub), name, value)).collect()
}

fn tell(srs: &Srs) -> Result<()> {
    let values = values(&srs.platform_id()?);
    let values: Vec<_> = values.iter().map(|(k, n, v)| (k.as_str(), *n, v.clone())).collect();
    srs.set_registry(&values)
}

pub struct SystemInfo;

impl Plugin for SystemInfo {
    const NAME: &'static str = "system_info";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    type Config = ();
    type Uses = Srs;

    fn start(_ctx: Ctx, (): (), srs: Srs) -> Result<Self> {
        tell(&srs)?;
        let again = srs;
        srs.interface.state("platform_id")?.subscribe(false, move |_| _ = tell(&again))?;
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winhook::reg::parse_line;

    #[test]
    fn every_value_is_one_that_the_hook_can_read() {
        let values = values("ACA1");
        assert_eq!(values.len(), 11);
        for (key, name, value) in &values {
            let (_, subkey, entry) = parse_line(&value.line(key, name)).unwrap();
            assert!(subkey.starts_with(r"SYSTEM\SEGA\SystemProperty"), "{subkey}");
            assert_eq!(&entry.name, name);
            assert_eq!(entry.reader.is_none(), *value == RegValue::Void);
        }
    }
}
