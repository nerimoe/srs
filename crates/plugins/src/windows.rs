//! Built-in `windows` plugin: what games may do to Windows (`Srs::set_pc`).

use srs_plugin::srs::Pc;
use srs_plugin::{config, Ctx, Plugin, Result, Srs, Update};

config! {
    #[name(en = "Windows", zh = "Windows", ja = "Windows")]
    #[doc(
        en = "What the game may do to Windows. With enable = false, anything that Windows lets it do.
              Takes effect when the game starts again.",
        zh = "游戏可以对 Windows 做的事。enable = false 时不加限制。
              重新启动游戏后生效。",
        ja = "ゲームが Windows に対してできること。enable = false にすると制限しません。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Let the game restart Windows", zh = "允许游戏重启电脑", ja = "Windows の再起動を許可")]
        #[doc(
            en = "Games sometimes restart the cabinet, e.g. after maintenance. Off: that is stopped.",
            zh = "游戏有时会重启机台，例如维护之后。关闭时会拦下来。",
            ja = "ゲームはメンテナンス後などに筐体を再起動することがあります。オフならそれを止めます。",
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
