use winhook::toml::TomlDoc;

#[derive(Debug, Clone, Copy)]
pub struct GfxConfig {
    pub enable: bool,
    pub windowed: bool,
    pub framed: bool,
    pub monitor: u32,
    pub dpi_aware: bool,
}

impl GfxConfig {
    /// From the table `display` of `srs`, one `<what> <value>` per line: `windowed` and `framed`
    /// with `yes` or `no`, `monitor` with its number, `dpi_aware` with `yes` or `no`. `size` is for
    /// games that take it as an argument. Without any line, the game shows as it does by itself.
    pub fn of_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Self {
        let mut cfg =
            Self { enable: false, windowed: false, framed: true, monitor: 0, dpi_aware: true };
        for line in lines {
            let Some((what, value)) = line.trim().split_once(' ') else { continue };
            cfg.enable = true;
            let yes = value.trim() == "yes";
            match what {
                "windowed" => cfg.windowed = yes,
                "framed" => cfg.framed = yes,
                "monitor" => cfg.monitor = value.trim().parse().unwrap_or(0),
                "dpi_aware" => cfg.dpi_aware = yes,
                _ => {}
            }
        }
        cfg
    }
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
    /// From the settings of srs and from what plugins say of how the game shows, see
    /// [`GfxConfig::of_lines`].
    pub fn load(doc: &TomlDoc, display: &[String]) -> Self {
        Self {
            gfx: GfxConfig::of_lines(display.iter().map(String::as_str)),
            openssl: OpensslConfig {
                enable: doc.get_bool("openssl.enable", true),
                force_override: doc.get_bool("openssl.force_override", false),
            },
        }
    }
}
