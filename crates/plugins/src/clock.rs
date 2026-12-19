//! Built-in `clock` plugin: the time in Japan, where games of SEGA believe to be, and days without
//! the hours of their maintenance, as part of the PC that games see (`Srs::set_pc`).

use srs_plugin::srs::{Day, Pc};
use srs_plugin::{config, Ctx, Plugin, Result, Srs, Update};

/// In minutes east of UTC.
const JAPAN: i32 = 9 * 60;
/// Maintenance is from 2 to 7 in the morning in Japan: each day starts at 7, which is 22 in UTC, and
/// is over after 19 hours.
const NO_MAINTENANCE: Day = Day { starts: 22 * 60, lasts: 19 * 60 };

config! {
    #[name(en = "Clock", zh = "时钟", ja = "時計")]
    #[doc(
        en = "What time it is for the game. With enable = false, the game sees and sets the clock of Windows.
              Takes effect when the game starts again.",
        zh = "游戏看到的时间。enable = false 时游戏直接使用并能修改 Windows 的时间。
              重新启动游戏后生效。",
        ja = "ゲームから見た時刻。enable = false にすると、ゲームは Windows の時計をそのまま使い、変更もできます。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Japanese time", zh = "日本时区", ja = "日本時間")]
        #[doc(
            en = "Makes the game believe that it is in Japan. Games of SEGA misbehave in other time zones.",
            zh = "让游戏以为自己在日本。SEGA 的游戏在其他时区会出现各种问题。",
            ja = "ゲームに日本にいると思わせます。SEGA のゲームは他のタイムゾーンでは不具合が出ます。",
        )]
        #[advanced]
        timezone: bool = true,
        #[name(en = "Skip maintenance", zh = "跳过维护时间", ja = "メンテナンスを飛ばす")]
        #[doc(
            en = "Squeezes each day into 19 hours, so that the game never gets to its daily maintenance. The time in the game is wrong then.",
            zh = "把每天压缩成 19 小时，让游戏永远不进入每日维护时段。代价是游戏里的时间不准。",
            ja = "1 日を 19 時間に縮め、ゲームが毎日のメンテナンス時間に入らないようにします。その分ゲーム内の時刻はずれます。",
        )]
        timewarp: bool = false,
        #[name(en = "Let the game set the clock", zh = "允许游戏改时间", ja = "時計の変更を許可")]
        #[doc(
            en = "Lets the game change the clock and the time zone of Windows.",
            zh = "允许游戏修改 Windows 的时间和时区。",
            ja = "ゲームが Windows の時刻とタイムゾーンを変更できるようにします。",
        )]
        #[advanced]
        writeable: bool = false,
    }
}

impl Settings {
    fn pc(&self) -> Pc {
        Pc {
            timezone: self.timezone.then_some(JAPAN),
            day: self.timewarp.then_some(NO_MAINTENANCE),
            set_clock: Some(self.writeable),
            ..Pc::default()
        }
    }
}

pub struct Clock(Srs);

impl Plugin for Clock {
    const NAME: &'static str = "clock";
    const FORMERLY: &'static [&'static str] = &["srs.clock"];
    type Config = Settings;
    type Uses = Srs;

    fn start(_ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        srs.set_pc(&settings.pc())?;
        Ok(Self(srs))
    }

    /// The game has learned it as it started; the next one learns this.
    fn update(&mut self, _ctx: Ctx, settings: Settings) -> Result<Update> {
        self.0.set_pc(&settings.pc())?;
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_make_the_time() {
        let mut settings = Settings { timezone: true, timewarp: false, writeable: false };
        assert_eq!(settings.pc().lines(), "timezone 540\nset_clock no");
        (settings.timewarp, settings.writeable) = (true, true);
        assert_eq!(settings.pc().lines(), "timezone 540\nday 1320 1140\nset_clock yes");
    }
}
