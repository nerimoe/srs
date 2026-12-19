use winhook::toml::TomlDoc;

#[derive(Debug, Clone, Copy)]
pub struct GfxConfig {
    pub enable: bool,
    pub windowed: bool,
    pub framed: bool,
    pub monitor: u32,
    pub dpi_aware: bool,
}

#[derive(Debug, Clone)]
pub struct OpensslConfig {
    pub enable: bool,
    pub force_override: bool,
}

#[derive(Debug, Clone)]
pub struct PlatformConfig {
    pub gfx: GfxConfig,
    pub openssl: OpensslConfig,
}

impl PlatformConfig {
    pub fn load(doc: &TomlDoc) -> Self {
        Self {
            gfx: GfxConfig {
                enable: doc.get_bool("gfx.enable", true),
                windowed: doc.get_bool("gfx.windowed", false),
                framed: doc.get_bool("gfx.framed", true),
                monitor: doc.get_u32("gfx.monitor", 0),
                dpi_aware: doc.get_bool("gfx.dpi_aware", true),
            },
            openssl: OpensslConfig {
                enable: doc.get_bool("openssl.enable", true),
                force_override: doc.get_bool("openssl.force_override", false),
            },
        }
    }
}
