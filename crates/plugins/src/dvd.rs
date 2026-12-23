//! Built-in `dvd` plugin: hides DVD drives from games (`Srs::set_pc`).

use srs_plugin::srs::Pc;
use srs_plugin::{config, Ctx, Plugin, Result, Srs};

config! {
    #[name(en = "DVD drive", zh = "光驱", ja = "DVD ドライブ")]
    #[doc(
        en = "Hides DVD drives from the game so that it does not access them.
              Takes effect when the game starts again.",
        zh = "对游戏隐藏光驱，避免游戏访问它。
              重新启动游戏后生效。",
        ja = "ゲームから DVD ドライブを隠し、ゲームがアクセスしないようにします。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
    }
}

pub struct Dvd;

impl Plugin for Dvd {
    const NAME: &'static str = "dvd";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const FORMERLY: &'static [&'static str] = &["srs.dvd"];
    type Config = Settings;
    type Uses = Srs;

    fn start(_ctx: Ctx, _: Settings, srs: Srs) -> Result<Self> {
        srs.set_pc(&Pc { hidden: vec!["CdRom".into()], ..Pc::default() })?;
        Ok(Self)
    }
}
