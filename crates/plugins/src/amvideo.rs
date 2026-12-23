//! Built-in `amvideo` plugin: tells the game which DLL sets up its screen, and what the screen is
//! like, in the registry (`Srs::set_registry`). The DLL is one that is not there: what it answers is
//! made up as well (`Srs::set_functions`), and leaves the screen alone.

use srs_plugin::srs::{Answer, RegValue, Srs};
use srs_plugin::{config, Ctx, Plugin, Result};

/// Not there, as the `$` says.
const DLL: &str = "$amvideo";
const DLL_KEY: &str = r"HKLM\SYSTEM\SEGA\SystemProperty\amVideo";
const SCREEN_KEY: &str = r"HKLM\SYSTEM\SEGA\SystemProperty\sgsetdisplaysetting\CurrentSetting";
const PORTS: [&str; 8] =
    ["port_1", "port_2", "port_3", "port_4", "port_5", "port_6", "port_7", "port_8"];

config! {
    #[name(en = "amvideo (emulated)", zh = "amvideo（模拟）", ja = "amvideo（エミュレート）")]
    #[doc(
        en = "The cabinet component that the game asks to set the screen resolution and orientation (amvideo.dll), emulated by srs: the game is told that all is set, and the screen is left as it is. How the game shows is set in \"Display\". When turned off, the game needs the real amvideo.dll for the graphics card and its registry settings.
              Takes effect when the game starts again.",
        zh = "游戏用来设置屏幕分辨率和方向的机台组件（amvideo.dll），由 srs 模拟：只向游戏回答“已设置”，不改动实际屏幕。画面的显示方式在“画面”中设置。关闭时，游戏需要与显卡对应的真实 amvideo.dll 及其注册表设置。
              重新启动游戏后生效。",
        ja = "ゲームが画面の解像度と向きの設定に使う筐体のコンポーネント（amvideo.dll）。srs がエミュレートし、ゲームには設定済みと答えるだけで、実際の画面は変更しません。表示方法は「画面表示」で設定します。オフにすると、グラフィックカードに対応した本物の amvideo.dll とそのレジストリ設定が必要です。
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

fn functions() -> [(&'static str, &'static str, Answer); 4] {
    [
        (DLL, "amDllVideoOpen@1", Answer::Number(0)),
        (DLL, "amDllVideoClose@2", Answer::Number(0)),
        (DLL, "amDllVideoSetResolution@3", Answer::Number(0)),
        (DLL, "amDllVideoGetVBiosVersion@4", Answer::Fill("01.02.03.04.05".into())),
    ]
}

pub struct Amvideo;

impl Plugin for Amvideo {
    const NAME: &'static str = "amvideo";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const FORMERLY: &'static [&'static str] = &["srs.amvideo"];
    type Config = Settings;
    type Uses = Srs;

    fn start(_ctx: Ctx, _: Settings, srs: Srs) -> Result<Self> {
        srs.set_registry(&values())?;
        srs.set_functions(&functions())?;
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
        for (dll, name, answer) in functions() {
            let function = winhook::functions::parse_line(&answer.line(dll, name)).unwrap();
            assert_eq!(format!("{}@{}", function.name, function.ordinal), name);
        }
    }
}
