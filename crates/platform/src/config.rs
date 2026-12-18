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
impl PlatformConfig {
    pub fn load(doc: &TomlDoc) -> Self {
        let mut dipsw = [false; 8];
        for (i, slot) in dipsw.iter_mut().enumerate() {
            *slot = doc.get_bool(&format!("system.dipsw{}", i + 1), i == 0);
        }

        Self {
            keychip: KeychipConfig::load(doc),
            vfs: VfsConfig {
                enable: doc.get_bool("vfs.enable", true),
                amfs: doc.get_str("vfs.amfs", ""),
                appdata: doc.get_str("vfs.appdata", ""),
                option: doc.get_str("vfs.option", ""),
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
