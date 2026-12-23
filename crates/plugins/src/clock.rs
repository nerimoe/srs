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
        en = "The time reported to the game. When turned off, the game reads and can change the Windows clock.
              Takes effect when the game starts again.",
        zh = "游戏看到的时间。关闭时游戏直接使用并能修改 Windows 的时间。
              重新启动游戏后生效。",
        ja = "ゲームに通知する時刻。オフにすると、ゲームは Windows の時計を直接参照し、変更もできます。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Japanese time", zh = "日本时区", ja = "日本時間")]
        #[doc(
            en = "Reports the Japanese time zone to the game. SEGA games malfunction in other time zones.",
            zh = "向游戏报告日本时区。SEGA 的游戏在其他时区下会出错。",
            ja = "ゲームに日本のタイムゾーンを通知します。SEGA のゲームはほかのタイムゾーンでは正しく動作しません。",
        )]
        #[advanced]
        timezone: bool = true,
        #[name(en = "Skip maintenance", zh = "跳过维护时间", ja = "メンテナンスを飛ばす")]
        #[doc(
            en = "Compresses each day into 19 hours so that the game never enters its daily maintenance period. The in-game time becomes inaccurate.",
            zh = "把一天压缩为 19 小时，使游戏不进入每日维护时段。游戏内的时间会因此不准。",
            ja = "1 日を 19 時間に圧縮し、ゲームが毎日のメンテナンス時間帯に入らないようにします。ゲーム内の時刻は不正確になります。",
        )]
        timewarp: bool = false,
        #[name(en = "Let the game set the clock", zh = "允许游戏改时间", ja = "時計の変更を許可")]
        #[doc(
            en = "Allows the game to change the Windows clock and time zone.",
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
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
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
