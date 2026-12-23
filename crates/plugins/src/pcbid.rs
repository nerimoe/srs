//! Built-in `pcbid` plugin: the serial number of the board of the cabinet, which games find as the
//! name of the computer (`Srs::set_pc`).

use srs_plugin::srs::Pc;
use srs_plugin::{config, Ctx, Error, Plugin, Result, Srs, Update};

config! {
    #[name(en = "Board", zh = "主板", ja = "基板")]
    #[doc(
        en = "The serial number of the cabinet's board, which the game reads from the computer name. When turned off, the game reads the actual name of this PC.
              Takes effect when the game starts again.",
        zh = "机台主板的序列号，游戏从计算机名读取。关闭时游戏读到本机的真实计算机名。
              重新启动游戏后生效。",
        ja = "筐体の基板のシリアル番号。ゲームはコンピューター名から読み取ります。オフにすると、ゲームはこの PC の実際のコンピューター名を読み取ります。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Serial number", zh = "序列号", ja = "シリアル番号")]
        #[doc(
            en = "Such as ACAE01A99999999.",
            zh = "例如 ACAE01A99999999。",
            ja = "ACAE01A99999999 のような形式。",
        )]
        #[advanced]
        serial_no: String = "ACAE01A99999999",
    }
}

impl Settings {
    fn pc(&self) -> Result<Pc> {
        let serial = self.serial_no.trim();
        if serial.len() != 15 || !serial.bytes().all(|c| c.is_ascii_alphanumeric()) {
            return Err(Error(format!(
                "serial_no has 15 letters and digits, such as ACAE01A99999999, not '{serial}'"
            )));
        }
        Ok(Pc { name: Some(serial.to_string()), ..Pc::default() })
    }
}

pub struct Pcbid(Srs);

impl Plugin for Pcbid {
    const NAME: &'static str = "pcbid";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const FORMERLY: &'static [&'static str] = &["srs.pcbid"];
    type Config = Settings;
    type Uses = Srs;

    fn start(_ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        srs.set_pc(&settings.pc()?)?;
        Ok(Self(srs))
    }

    /// The game has learned it as it started; the next one learns this.
    fn update(&mut self, _ctx: Ctx, settings: Settings) -> Result<Update> {
        self.0.set_pc(&settings.pc()?)?;
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_serial_number_has_fifteen_letters_and_digits() {
        let lines = |serial: &str| Settings { serial_no: serial.into() }.pc().map(|pc| pc.lines());
        assert_eq!(lines(" ACAE01A99999999 ").unwrap(), "name ACAE01A99999999");
        for wrong in ["", "ACAE01A9999999", "ACAE01A999 9999", "机台机台机"] {
            assert!(lines(wrong).is_err(), "{wrong}");
        }
    }
}
