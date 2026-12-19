//! Built-in `amvideo` plugin: tells the game which DLL sets up its screen, and what the screen is
//! like, in the registry (`Srs::set_registry`). The DLL is the one that the hook stands in for,
//! which leaves the screen alone.

use srs_plugin::srs::{RegValue, Srs};
use srs_plugin::{config, Ctx, Plugin, Result};

/// What the hook answers to, see `platform::amvideo`.
const DLL: &str = "$amvideo";
const DLL_KEY: &str = r"HKLM\SYSTEM\SEGA\SystemProperty\amVideo";
const SCREEN_KEY: &str = r"HKLM\SYSTEM\SEGA\SystemProperty\sgsetdisplaysetting\CurrentSetting";
const PORTS: [&str; 8] =
    ["port_1", "port_2", "port_3", "port_4", "port_5", "port_6", "port_7", "port_8"];

config! {
    #[name(en = "Screen", zh = "屏幕", ja = "画面")]
    #[doc(
        en = "Stands in for the part of the cabinet that sets the resolution and the orientation of the screen (amvideo.dll). With enable = false, the game needs the real amvideo.dll for your graphics card, and the settings in the registry that go with it.
              Takes effect when the game starts again.",
        zh = "代替机台上负责设置屏幕分辨率和方向的组件（amvideo.dll）。enable = false 时，游戏需要和你的显卡对应的真实 amvideo.dll，以及配套的注册表设置。
              重新启动游戏后生效。",
        ja = "画面の解像度と向きを設定する筐体の部品（amvideo.dll）の代わりをします。enable = false にすると、グラフィックカードに合った本物の amvideo.dll と、対応するレジストリ設定が必要になります。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {}
}

fn values() -> Vec<(&'static str, &'static str, RegValue)> {
    let text = |text: &str| RegValue::Text(text.to_string());
    let mut values = vec![
        (DLL_KEY, "name", text(DLL)),
        (DLL_KEY, "name_x86", text(DLL)),
        (SCREEN_KEY, "monitor_setting_1", text("0")),
        (SCREEN_KEY, "monitor_setting_2", text("0")),
        (SCREEN_KEY, "resolution_1", text("1920x1080")),
        (SCREEN_KEY, "resolution_2", text("1920x1080")),
        (SCREEN_KEY, "use_segatiming", RegValue::Dword(0)),
    ];
    values.extend(PORTS.map(|port| (SCREEN_KEY, port, RegValue::Dword(1))));
    values
}

pub struct Amvideo;

impl Plugin for Amvideo {
    const NAME: &'static str = "amvideo";
    const FORMERLY: &'static [&'static str] = &["srs.amvideo"];
    type Config = Settings;
    type Uses = Srs;

    fn start(_ctx: Ctx, _: Settings, srs: Srs) -> Result<Self> {
        srs.set_registry(&values())?;
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_value_is_one_that_the_hook_can_read() {
        assert_eq!(values().len(), 15);
        for (key, name, value) in values() {
            let (_, _, entry) = winhook::reg::parse_line(&value.line(key, name)).unwrap();
            assert_eq!(entry.name, name);
        }
    }
}
