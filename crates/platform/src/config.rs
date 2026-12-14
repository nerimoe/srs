use std::net::Ipv4Addr;

use winhook::toml::TomlDoc;

use crate::keychip::KeychipConfig;

#[derive(Debug, Clone)]
pub struct VfsConfig {
    pub enable: bool,
    pub amfs: String,
    pub appdata: String,
    pub option: String,
}

#[derive(Debug, Clone)]
pub struct DnsConfig {
    pub router: String,
    pub startup: String,
    pub billing: String,
    pub aimedb: String,
}

#[derive(Debug, Clone)]
pub struct NetenvConfig {
    pub enable: bool,
    pub addr_suffix: u8,
    pub router_suffix: u8,
    pub mac_addr: [u8; 6],
    /// Send packets for the virtual subnet's broadcast address to `broadcast` instead.
    pub redirect_broadcast: bool,
    pub broadcast: Ipv4Addr,
}

#[derive(Debug, Clone)]
pub struct PcbidConfig {
    pub enable: bool,
    pub serial_no: String,
}

#[derive(Debug, Clone)]
pub struct SystemConfig {
    pub enable: bool,
    pub freeplay: bool,
    pub dipsw: [bool; 8],
}

#[derive(Debug, Clone)]
pub struct ClockConfig {
    pub timezone: bool,
    pub timewarp: bool,
    pub writeable: bool,
}

#[derive(Debug, Clone)]
pub struct AmvideoConfig {
    pub enable: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct GfxConfig {
    pub enable: bool,
    pub windowed: bool,
    pub framed: bool,
    pub monitor: u32,
    pub dpi_aware: bool,
}

#[derive(Debug, Clone)]
pub struct MiscConfig {
    pub enable: bool,
    pub allow_reboot: bool,
}

#[derive(Debug, Clone)]
pub struct OpensslConfig {
    pub enable: bool,
    pub force_override: bool,
}

#[derive(Debug, Clone)]
pub struct DvdConfig {
    pub enable: bool,
}

#[derive(Debug, Clone)]
pub struct PlatformConfig {
    pub keychip: KeychipConfig,
    pub vfs: VfsConfig,
    pub dns: DnsConfig,
    pub netenv: NetenvConfig,
    pub pcbid: PcbidConfig,
    pub system: SystemConfig,
    pub clock: ClockConfig,
    pub amvideo: AmvideoConfig,
    pub gfx: GfxConfig,
    pub misc: MiscConfig,
    pub openssl: OpensslConfig,
    pub dvd: DvdConfig,
}

/// Parses `01:02:03:04:05:06`.
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let bytes: Option<Vec<u8>> =
        text.split(':').map(|part| u8::from_str_radix(part, 16).ok()).collect();
    bytes?.try_into().ok()
}

impl PlatformConfig {
    pub fn load(doc: &TomlDoc) -> Self {
        let mut dipsw = [false; 8];
        for (i, slot) in dipsw.iter_mut().enumerate() {
            *slot = doc.get_bool(&format!("system.dipsw{}", i + 1), i == 0);
        }

        // Like an unset key, an empty one means the default.
        let dns_default = doc.get_str("dns.default", "127.0.0.1");
        let dns_host = |key: &str| match doc.get_str(&format!("dns.{key}"), "") {
            host if host.is_empty() => dns_default.clone(),
            host => host,
        };

        Self {
            keychip: KeychipConfig::load(doc),
            vfs: VfsConfig {
                enable: doc.get_bool("vfs.enable", true),
                amfs: doc.get_str("vfs.amfs", ""),
                appdata: doc.get_str("vfs.appdata", ""),
                option: doc.get_str("vfs.option", ""),
            },
            dns: DnsConfig {
                router: dns_host("router"),
                startup: dns_host("startup"),
                billing: dns_host("billing"),
                aimedb: dns_host("aimedb"),
            },
            netenv: NetenvConfig {
                enable: doc.get_bool("netenv.enable", true),
                addr_suffix: doc.get_u32("netenv.addr_suffix", 11) as u8,
                router_suffix: doc.get_u32("netenv.router_suffix", 254) as u8,
                mac_addr: parse_mac(&doc.get_str("netenv.mac_addr", ""))
                    .unwrap_or([1, 2, 3, 4, 5, 6]),
                redirect_broadcast: doc.get_bool("netenv.redirect_broadcast", true),
                broadcast: doc
                    .get_str("netenv.broadcast", "")
                    .parse()
                    .unwrap_or(Ipv4Addr::BROADCAST),
            },
            pcbid: PcbidConfig {
                enable: doc.get_bool("pcbid.enable", true),
                serial_no: doc.get_str("pcbid.serial_no", "ACAE01A99999999"),
            },
            system: SystemConfig {
                enable: doc.get_bool("system.enable", true),
                freeplay: doc.get_bool("system.freeplay", false),
                dipsw,
            },
            clock: ClockConfig {
                timezone: doc.get_bool("clock.timezone", true),
                timewarp: doc.get_bool("clock.timewarp", false),
                writeable: doc.get_bool("clock.writeable", false),
            },
            amvideo: AmvideoConfig { enable: doc.get_bool("amvideo.enable", true) },
            gfx: GfxConfig {
                enable: doc.get_bool("gfx.enable", true),
                windowed: doc.get_bool("gfx.windowed", false),
                framed: doc.get_bool("gfx.framed", true),
                monitor: doc.get_u32("gfx.monitor", 0),
                dpi_aware: doc.get_bool("gfx.dpi_aware", true),
            },
            misc: MiscConfig {
                enable: doc.get_bool("misc.enable", true),
                allow_reboot: doc.get_bool("misc.allow_reboot", false),
            },
            openssl: OpensslConfig {
                enable: doc.get_bool("openssl.enable", true),
                force_override: doc.get_bool("openssl.force_override", false),
            },
            dvd: DvdConfig { enable: doc.get_bool("dvd.enable", true) },
        }
    }
}
