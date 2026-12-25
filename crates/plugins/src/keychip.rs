//! Built-in `keychip` plugin: what the system of a cabinet tells the game about its keychip. That is
//! a handful of values in the registry, which it makes up through `srs` (`Srs::set_registry`), as
//! any plugin could. The security functions of the keychip are the device `nusec`.
//!
//! - Service `keychip`, state `subnet`: the network of the shop as the keychip has it, 4 bytes.
//! - State `region`: the region of the cabinet as the keychip has it, a `u32`.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use srs_plugin::srs::{RegValue, Srs};
use srs_plugin::{config, Ctx, MergeMode, Plugin, Result, State, Update};

const KEY: &str = r"HKLM\SYSTEM\SEGA\SystemProperty\keychip";
pub const SUBNET: Ipv4Addr = Ipv4Addr::new(192, 168, 100, 0);

config! {
    #[name(en = "Keychip", zh = "Keychip（加密狗）", ja = "キーチップ")]
    #[doc(
        en = "The keychip of the cabinet. Servers identify a cabinet by its serial number. When turned off, the game needs a real keychip and does not start without one.
              Takes effect when the game starts again.",
        zh = "机台的 keychip。联网时服务器以其序列号识别机台。关闭时游戏需要真实的 keychip，否则无法启动。
              重新启动游戏后生效。",
        ja = "筐体のキーチップ。サーバーはそのシリアル番号で筐体を識別します。オフにすると本物のキーチップが必要になり、なければゲームは起動しません。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Serial number", zh = "序列号", ja = "シリアル番号")]
        #[doc(
            en = "For example A69E-01A88888888. Some servers assign a dedicated serial number.",
            zh = "例如 A69E-01A88888888。部分服务器会分配专用序列号。",
            ja = "例：A69E-01A88888888。専用のシリアル番号を割り当てるサーバーもあります。",
        )]
        id: String = "A69E-01A88888888",
        #[name(en = "Other game ID", zh = "另行指定游戏 ID", ja = "別のゲーム ID")]
        #[doc(
            en = "Empty: the game ID of [srs.platform]. The game reports an error if it does not match.",
            zh = "留空则使用 [srs.platform] 的游戏 ID。与游戏不符时游戏会报错。",
            ja = "空欄なら [srs.platform] のゲーム ID。ゲームと一致しないとエラーになります。",
        )]
        #[advanced]
        game_id: String = "",
        #[name(en = "Other platform ID", zh = "另行指定平台 ID", ja = "別のプラットフォーム ID")]
        #[doc(
            en = "Empty: the platform ID of [srs.platform].",
            zh = "留空则使用 [srs.platform] 的平台 ID。",
            ja = "空欄なら [srs.platform] のプラットフォーム ID。",
        )]
        #[advanced]
        platform_id: String = "",
        #[name(en = "Network of the shop", zh = "店铺网段", ja = "店舗のネットワーク")]
        #[doc(
            en = "The local network reported to the game. It must be the same for all cabinets of a shop.",
            zh = "向游戏报告的局域网网段。同一店铺的机台须一致。",
            ja = "ゲームに通知するローカルネットワーク。同じ店舗の筐体はすべて同じ値にします。",
        )]
        #[advanced]
        subnet: String = "192.168.100.0",
        #[name(en = "Region", zh = "地区", ja = "地域")]
        #[doc(
            en = "1 Japan, 2 USA, 4 export (Asia), 8 China. Most games use other settings instead.",
            zh = "1 日本，2 美国，4 出口版（亚洲），8 中国。多数游戏以其他设置为准。",
            ja = "1 日本、2 アメリカ、4 輸出版（アジア）、8 中国。多くのゲームは別の設定に従います。",
        )]
        #[advanced]
        region: u32 = 1,
        #[name(en = "System flags", zh = "系统标志", ja = "システムフラグ")]
        #[doc(
            en = "No effect on almost any game.",
            zh = "对绝大多数游戏没有影响。",
            ja = "ほとんどのゲームでは影響がありません。",
        )]
        #[advanced]
        system_flag: u32 = 0x64,
    }
}

/// Values of the registry have a fixed size, whatever the config says.
fn fixed<const N: usize>(text: &str) -> Vec<u8> {
    text.bytes().chain([0; N]).take(N).collect()
}

impl Settings {
    fn subnet(&self) -> Ipv4Addr {
        self.subnet.trim().parse().unwrap_or(SUBNET)
    }

    /// What the game finds in the registry. `game_id` and `platform_id` are those of the game,
    /// which count unless the settings have their own.
    fn values(
        &self,
        game_id: &str,
        platform_id: &str,
    ) -> Vec<(&'static str, &'static str, RegValue)> {
        let pick = |own: &str, theirs: &str| if own.len() == 4 { own } else { theirs }.to_string();
        let game_id = pick(&self.game_id, game_id);
        let platform_id = pick(&self.platform_id, platform_id);
        let model_type = match platform_id.as_bytes().get(3) {
            Some(b @ b'0'..=b'9') => (b - b'0') as u32,
            _ => 0,
        };
        let values = [
            ("gameId", RegValue::Binary(fixed::<4>(&game_id))),
            ("keychipId", RegValue::Binary(fixed::<16>(&self.id))),
            ("modelType", RegValue::Dword(model_type)),
            ("platformId", RegValue::Binary(fixed::<3>(&platform_id))),
            ("region", RegValue::Dword(self.region)),
            ("serverIpIpv4", RegValue::Binary(self.subnet().octets().to_vec())),
            ("serverIpIpv6", RegValue::Binary(vec![0; 16])),
            ("systemFlag", RegValue::Dword(self.system_flag)),
        ];
        values.into_iter().map(|(name, value)| (KEY, name, value)).collect()
    }
}

pub struct Keychip {
    srs: Srs,
    settings: Arc<Mutex<Settings>>,
    said: Said,
}

/// What the plugin says of the keychip on the bus.
#[derive(Clone)]
struct Said {
    subnet: State,
    region: State,
}

/// Tells the game and other plugins about the keychip, as the settings and the game are now.
fn tell(srs: &Srs, settings: &Settings, said: &Said) -> Result<()> {
    srs.set_registry(&settings.values(&srs.game_id()?, &srs.platform_id()?))?;
    said.subnet.set(&settings.subnet().octets());
    said.region.set(&settings.region.to_le_bytes());
    Ok(())
}

impl Plugin for Keychip {
    const NAME: &'static str = "keychip";
    const CATEGORY: srs_plugin::Category = srs_sega::category::NETWORK;
    const FORMERLY: &'static [&'static str] = &["srs.keychip"];
    const PROVIDES: &'static [&'static str] = &["keychip"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let keychip = ctx.provide("keychip")?;
        let said = Said {
            subnet: keychip.state("subnet", MergeMode::Highest)?,
            region: keychip.state("region", MergeMode::Highest)?,
        };
        tell(&srs, &settings, &said)?;
        let settings = Arc::new(Mutex::new(settings));
        // The game may be another one from now on.
        for id in ["game_id", "platform_id"] {
            let (srs, settings, said) = (srs, Arc::clone(&settings), said.clone());
            srs.interface.state(id)?.subscribe(false, move |_| {
                let _ = tell(&srs, &settings.lock().unwrap(), &said);
            })?;
        }
        Ok(Self { srs, settings, said })
    }

    /// Games read the registry as they start; the next one reads these.
    fn update(&mut self, _ctx: Ctx, settings: Settings) -> Result<Update> {
        tell(&self.srs, &settings, &self.said)?;
        *self.settings.lock().unwrap() = settings;
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winhook::reg::{parse_line, RegValueData};

    fn settings() -> Settings {
        Settings {
            id: "A69E-01A88888888".into(),
            game_id: String::new(),
            platform_id: String::new(),
            subnet: "192.168.77.0".into(),
            region: 1,
            system_flag: 0x64,
        }
    }

    /// What the plugin says is what the hook makes of it.
    #[test]
    fn the_game_finds_the_keychip_in_the_registry_as_it_is_set() {
        let read = |settings: &Settings, name: &str| {
            let values = settings.values("SDHD", "ACA2");
            let (key, _, value) = values.iter().find(|(_, n, _)| *n == name).unwrap();
            let (_, subkey, entry) = parse_line(&value.line(key, name)).unwrap();
            assert_eq!(subkey, r"SYSTEM\SEGA\SystemProperty\keychip");
            assert_eq!(entry.name, name);
            match entry.reader.unwrap()() {
                RegValueData::Dword(number) => number.to_le_bytes().to_vec(),
                RegValueData::Binary(bytes) => bytes,
                RegValueData::WideStr(text) => text.into_bytes(),
            }
        };
        let own = settings();
        assert_eq!(read(&own, "gameId"), b"SDHD");
        assert_eq!(read(&own, "platformId"), b"ACA");
        assert_eq!(read(&own, "modelType"), [2, 0, 0, 0]);
        assert_eq!(read(&own, "keychipId"), b"A69E-01A88888888");
        assert_eq!(read(&own, "serverIpIpv4"), [192, 168, 77, 0]);
        assert_eq!(read(&own, "systemFlag"), [0x64, 0, 0, 0]);

        let other = Settings { game_id: "SDEZ".into(), id: "short".into(), ..settings() };
        assert_eq!(read(&other, "gameId"), b"SDEZ");
        assert_eq!(read(&other, "keychipId"), b"short\0\0\0\0\0\0\0\0\0\0\0");
    }
}
