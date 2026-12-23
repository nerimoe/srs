//! Built-in `windows` plugin: what games may do to Windows (`Srs::set_pc`).

use srs_plugin::srs::Pc;
use srs_plugin::{config, Ctx, Plugin, Result, Srs, Update};

config! {
    #[name(en = "Windows", zh = "Windows", ja = "Windows")]
    #[doc(
        en = "Restricts what the game may do to Windows. When turned off, nothing is restricted.
              Takes effect when the game starts again.",
        zh = "限制游戏对 Windows 的操作。关闭时不作限制。
              重新启动游戏后生效。",
        ja = "ゲームが Windows に対して行える操作を制限します。オフにすると制限しません。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Let the game restart Windows", zh = "允许游戏重启电脑", ja = "Windows の再起動を許可")]
        #[doc(
            en = "Games restart the cabinet in some situations, e.g. after maintenance. When turned off, the restart is blocked.",
            zh = "游戏会在某些情况下重启机台，例如维护结束后。关闭时拦截重启。",
            ja = "ゲームはメンテナンス後などに筐体を再起動する場合があります。オフにすると再起動をブロックします。",
        )]
        allow_reboot: bool = false,
    }
}

fn tell(srs: &Srs, settings: &Settings) -> Result<()> {
    srs.set_pc(&Pc { restart: Some(settings.allow_reboot), ..Pc::default() })
}

pub struct Windows(Srs);

impl Plugin for Windows {
    const NAME: &'static str = "windows";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const FORMERLY: &'static [&'static str] = &["srs.misc"];
    type Config = Settings;
    type Uses = Srs;

    fn start(_ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        tell(&srs, &settings)?;
        Ok(Self(srs))
    }

    /// The game has learned it as it started; the next one learns this.
    fn update(&mut self, _ctx: Ctx, settings: Settings) -> Result<Update> {
        tell(&self.0, &settings)?;
        Ok(Update::Applied)
    }
}
