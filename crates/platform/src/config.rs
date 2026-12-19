use winhook::toml::TomlDoc;

#[derive(Debug, Clone)]
pub struct PcbidConfig {
    pub enable: bool,
    pub serial_no: String,
}

#[derive(Debug, Clone)]
pub struct ClockConfig {
    pub timezone: bool,
    pub timewarp: bool,
    pub writeable: bool,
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
    pub pcbid: PcbidConfig,
    pub clock: ClockConfig,
    pub gfx: GfxConfig,
    pub misc: MiscConfig,
    pub openssl: OpensslConfig,
    pub dvd: DvdConfig,
}

impl PlatformConfig {
    pub fn load(doc: &TomlDoc) -> Self {
        Self {
            pcbid: PcbidConfig {
                enable: doc.get_bool("pcbid.enable", true),
                serial_no: doc.get_str("pcbid.serial_no", "ACAE01A99999999"),
            },
            clock: ClockConfig {
                timezone: doc.get_bool("clock.timezone", true),
                timewarp: doc.get_bool("clock.timewarp", false),
                writeable: doc.get_bool("clock.writeable", false),
            },
            gfx: GfxConfig {
                enable: doc.get_bool("gfx.enable", true),
                windowed: doc.get_bool("gfx.windowed", false),
                framed: doc.get_bool("gfx.framed", true),
                monitor: doc.get_u32("gfx.monitor", 0),
                dpi_aware: doc.get_bool("gfx.dpi_aware", true),
            },
            misc: MiscConfig { allow_reboot: doc.get_bool("misc.allow_reboot", false) },
            openssl: OpensslConfig {
                enable: doc.get_bool("openssl.enable", true),
                force_override: doc.get_bool("openssl.force_override", false),
            },
            dvd: DvdConfig { enable: doc.get_bool("dvd.enable", true) },
        }
    }
}
