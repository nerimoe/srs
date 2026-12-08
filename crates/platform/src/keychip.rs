//! What the system reports about the keychip. Its security functions are device `nusec`.

use std::net::Ipv4Addr;

use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;

use winhook::reg::{reg_hook_push_key, RegValueEntry};
use winhook::toml::TomlDoc;

#[derive(Debug, Clone)]
pub struct KeychipConfig {
    pub enable: bool,
    pub id: String,
    pub game_id: String,
    pub platform_id: String,
    pub subnet: u32,
    pub region: u32,
    pub system_flag: u32,
}

impl KeychipConfig {
    pub fn load(doc: &TomlDoc) -> Self {
        let subnet = doc.get_str("keychip.subnet", "192.168.100.0");
        let subnet: Ipv4Addr = subnet.parse().unwrap_or(Ipv4Addr::new(192, 168, 100, 0));
        Self {
            enable: doc.get_bool("keychip.enable", true),
            id: doc.get_str("keychip.id", "A69E-01A88888888"),
            game_id: doc.get_str("keychip.game_id", ""),
            platform_id: doc.get_str("keychip.platform_id", ""),
            subnet: u32::from(subnet),
            region: doc.get_u32("keychip.region", 1),
            system_flag: doc.get_u32("keychip.system_flag", 0x64),
        }
    }
}

/// Registry values have a fixed size, whatever the config says.
fn fixed<const N: usize>(text: &str) -> Vec<u8> {
    text.bytes().chain([0; N]).take(N).collect()
}

pub fn init(cfg: &KeychipConfig, game_id: &str, platform_id: &str) {
    if !cfg.enable {
        return;
    }
    let pick = |own: &str, default: &str| if own.len() == 4 { own } else { default }.to_string();
    let game_id = pick(&cfg.game_id, game_id);
    let platform_id = pick(&cfg.platform_id, platform_id);
    let model_type = match platform_id.as_bytes().get(3) {
        Some(b @ b'0'..=b'9') => (b - b'0') as u32,
        _ => 0,
    };
    reg_hook_push_key(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\SEGA\SystemProperty\keychip",
        vec![
            RegValueEntry::binary("gameId", fixed::<4>(&game_id)),
            RegValueEntry::binary("keychipId", fixed::<16>(&cfg.id)),
            RegValueEntry::dword("modelType", model_type),
            RegValueEntry::binary("platformId", fixed::<3>(&platform_id)),
            RegValueEntry::dword("region", cfg.region),
            RegValueEntry::binary("serverIpIpv4", cfg.subnet.to_be_bytes().to_vec()),
            RegValueEntry::binary("serverIpIpv6", vec![0u8; 16]),
            RegValueEntry::dword("systemFlag", cfg.system_flag),
        ],
    );
}
