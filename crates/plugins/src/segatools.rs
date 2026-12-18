//! What `auto` takes over from `segatools.ini` when it generates `srs.toml`.

use std::path::{Path, PathBuf};

use winhook::toml::TomlValue;

/// Settings of `segatools.ini` in the terms of srs, and what had no place.
#[derive(Debug, Default, PartialEq)]
pub struct Import {
    pub file: PathBuf,
    /// Keys of `srs.toml` and their values.
    pub settings: Vec<(String, TomlValue)>,
    /// `[section] key` of what srs has nothing for.
    pub left: Vec<String>,
    /// DLLs that go into the srs_plugins folder, such as that of `[aimeio] path`.
    pub dlls: Vec<String>,
    /// `[section] key` of the sections of those DLLs, which they read from `segatools.ini` themselves.
    pub theirs: Vec<String>,
}

/// The first `segatools.ini` in `dirs`.
pub fn find(dirs: &[&Path]) -> Option<PathBuf> {
    dirs.iter().map(|dir| dir.join("segatools.ini")).find(|path| path.is_file())
}

/// What `text` says as `(section, key, value)`, both names in lower case.
fn parse(text: &str) -> Vec<(String, String, String)> {
    let mut section = String::new();
    let mut all = Vec::new();
    for line in text.lines() {
        let line = line.split([';', '#']).next().unwrap_or("").trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name.trim().to_ascii_lowercase();
        } else if let Some((key, value)) = line.split_once('=') {
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim().to_string());
            if !key.is_empty() && !value.is_empty() {
                all.push((section.clone(), key, value));
            }
        }
    }
    all
}

fn number(value: &str) -> Option<i64> {
    match value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) {
        Some(hex) => i64::from_str_radix(hex, 16).ok(),
        None => value.parse().ok(),
    }
}

/// How a value of segatools becomes one of srs.
#[derive(Clone, Copy)]
enum As {
    Text,
    Number,
    Flag,
    /// A virtual-key code, which srs writes as `0x..`.
    Key,
    /// `0` means that the real device is used: the device of srs is off.
    RealDevice,
}

/// `[section] key` of segatools, and where it goes in `srs.toml`.
const MAP: &[(&str, &str, &str, As)] = &[
    ("vfs", "enable", "srs.vfs.enable", As::Flag),
    ("vfs", "amfs", "srs.vfs.amfs", As::Text),
    ("vfs", "option", "srs.vfs.option", As::Text),
    ("vfs", "appdata", "srs.vfs.appdata", As::Text),
    ("dns", "enable", "dns.enable", As::Flag),
    ("dns", "default", "dns.default", As::Text),
    ("dns", "router", "dns.router", As::Text),
    ("dns", "startup", "dns.startup", As::Text),
    ("dns", "billing", "dns.billing", As::Text),
    ("dns", "aimedb", "dns.aimedb", As::Text),
    ("netenv", "enable", "netenv.enable", As::Flag),
    ("netenv", "addrsuffix", "netenv.addr_suffix", As::Number),
    ("netenv", "routersuffix", "netenv.router_suffix", As::Number),
    ("netenv", "macaddr", "netenv.mac_addr", As::Text),
    ("keychip", "enable", "devices.nusec.enable", As::RealDevice),
    ("keychip", "id", "srs.keychip.id", As::Text),
    ("keychip", "gameid", "srs.keychip.game_id", As::Text),
    ("keychip", "platformid", "srs.keychip.platform_id", As::Text),
    ("keychip", "region", "srs.keychip.region", As::Number),
    ("keychip", "systemflag", "srs.keychip.system_flag", As::Number),
    ("keychip", "billingca", "emulate.nusec.billing_ca", As::Text),
    ("keychip", "billingpub", "emulate.nusec.billing_pub", As::Text),
    ("keychip", "billingtype", "emulate.nusec.billing_type", As::Number),
    ("pcbid", "enable", "srs.pcbid.enable", As::Flag),
    ("pcbid", "serialno", "srs.pcbid.serial_no", As::Text),
    ("system", "enable", "srs.system.enable", As::Flag),
    ("system", "freeplay", "srs.system.freeplay", As::Flag),
    ("clock", "timezone", "srs.clock.timezone", As::Flag),
    ("clock", "timewarp", "srs.clock.timewarp", As::Flag),
    ("clock", "writeable", "srs.clock.writeable", As::Flag),
    ("amvideo", "enable", "srs.amvideo.enable", As::Flag),
    ("gfx", "enable", "srs.gfx.enable", As::Flag),
    ("gfx", "windowed", "srs.gfx.windowed", As::Flag),
    ("gfx", "framed", "srs.gfx.framed", As::Flag),
    ("gfx", "monitor", "srs.gfx.monitor", As::Number),
    ("gfx", "dpiaware", "srs.gfx.dpi_aware", As::Flag),
    ("hwmon", "enable", "devices.hwmon.enable", As::RealDevice),
    ("aime", "enable", "devices.nfc.enable", As::RealDevice),
    ("aime", "gen", "emulate.nfc.gen", As::Number),
    ("aime", "aimepath", "emulate.nfc.card_file.aime_path", As::Text),
    ("aime", "aimegen", "emulate.nfc.card_file.aime_gen", As::Flag),
    ("aime", "felicapath", "emulate.nfc.card_file.felica_path", As::Text),
    ("aime", "scan", "keyboard.nfc.scan", As::Key),
    ("vfd", "enable", "devices.vfd.enable", As::RealDevice),
    ("io4", "enable", "devices.io4.enable", As::RealDevice),
    // Mapped under `keyboard.<service>.*` for the detected game service.
    ("io4", "test", "keyboard.{service}.test", As::Key),
    ("io4", "service", "keyboard.{service}.service", As::Key),
    ("io4", "coin", "keyboard.{service}.coin", As::Key),
];

/// Reads `path`. `service` is the game's service name, such as `chusan` or `mai2`. Where devices
/// are, srs knows from the game.
pub fn import(path: &Path, service: &str) -> Option<Import> {
    let text = std::fs::read(path).ok()?;
    let mut import = Import { file: path.to_path_buf(), ..Import::default() };
    let all = parse(&String::from_utf8_lossy(&text));
    let of_dll = |section: &str| {
        section.ends_with("io") && all.iter().any(|(s, k, _)| s == section && k == "path")
    };
    for (section, key, value) in all.clone() {
        if of_dll(&section) && key != "path" {
            import.theirs.push(format!("[{section}] {key}"));
            continue;
        }
        let flag = |value: &str| number(value).map(|n| n != 0);
        let mapped = MAP.iter().find(|(s, k, ..)| *s == section && *k == key);
        let converted = match mapped {
            Some(&(_, _, to, how)) => {
                let value = match how {
                    As::Text => Some(TomlValue::Str(value.clone())),
                    As::Number => number(&value).map(TomlValue::Int),
                    As::Flag => flag(&value).map(TomlValue::Bool),
                    As::Key => number(&value).map(|code| TomlValue::Str(format!("0x{code:02X}"))),
                    As::RealDevice => flag(&value).map(TomlValue::Bool),
                };
                let to = to.replace("{service}", service);
                value.map(|value| vec![(to, value)])
            }
            None => match (section.as_str(), key.as_str()) {
                // The first DIP switch says whether this is the server of the shop.
                ("system" | "gpio", "dipsw1") => flag(&value).map(|server| {
                    let delivery = if server { "server" } else { "client" };
                    vec![("amdaemon.delivery".into(), TomlValue::Str(delivery.into()))]
                }),
                (board @ ("led15070" | "led15093"), "enable") => flag(&value).map(|on| {
                    (0..2)
                        .map(|i| (format!("devices.{board}.{i}.enable"), TomlValue::Bool(on)))
                        .collect()
                }),
                // The keychip names the network of the shop, and the game must be in it.
                ("keychip", "subnet") => Some(
                    ["srs.keychip.subnet", "netenv.subnet"]
                        .map(|to| (to.to_string(), TomlValue::Str(value.clone())))
                        .to_vec(),
                ),
                ("slider", "enable") => flag(&value)
                    .map(|on| vec![("devices.slider.enable".into(), TomlValue::Bool(on))]),
                (_, "path") if section.ends_with("io") => {
                    import.dlls.push(value.clone());
                    continue;
                }
                _ => None,
            },
        };
        match converted {
            Some(settings) => import.settings.extend(settings),
            None => import.left.push(format!("[{section}] {key}")),
        }
    }
    Some(import)
}

impl Import {
    /// What users read about it in the config, in `lang`.
    pub fn note(&self, lang: &str) -> String {
        let file = self.file.display();
        let mut lines = vec![match lang {
            "zh" => format!("这些设置是从 {file} 导入的，此后以本文件为准。"),
            "ja" => format!(
                "これらの設定は {file} から取り込みました。今後はこのファイルが使われます。"
            ),
            _ => format!("These settings come from {file}. From now on, this file is what counts."),
        }];
        if !self.dlls.is_empty() {
            lines.push(match lang {
                "zh" => "以下 DLL 请放进 srs_plugins 文件夹：".into(),
                "ja" => "次の DLL は srs_plugins フォルダーに入れてください：".into(),
                _ => "Put these DLLs into the srs_plugins folder:".into(),
            });
            lines.extend(self.dlls.iter().map(|dll| format!("- {dll}")));
        }
        if !self.theirs.is_empty() {
            lines.push(match lang {
                "zh" => "这些 DLL 自己会读取 segatools.ini 里的以下设置，所以请保留 segatools.ini：".into(),
                "ja" => "これらの DLL は次の設定を segatools.ini から自分で読むので、segatools.ini は残してください：".into(),
                _ => "Those DLLs read these from segatools.ini themselves, so keep it:".into(),
            });
            lines.push(self.theirs.join(", "));
        }
        if !self.left.is_empty() {
            lines.push(match lang {
                "zh" => "以下设置 srs 没有对应项，没有导入：".into(),
                "ja" => "次の設定は srs に対応するものがなく、取り込んでいません：".into(),
                _ => "srs has nothing for these, so they are not here:".into(),
            });
            lines.push(self.left.join(", "));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segatools_settings_find_their_place() {
        let dir = std::env::temp_dir().join(format!("srs-segatools-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ini = dir.join("segatools.ini");
        std::fs::write(
            &ini,
            "; comment\n[vfs]\namfs=amfs\noption=\n[aime]\nenable=0\nscan=0x0D\nhighBaud=0\n\
             [gfx]\nwindowed=1\nframed=0\nmonitor=1\ndpiAware=0\n\
             [keychip]\nid=A69E-01A12345678 ; mine\nsubnet=192.168.123.0\n[gpio]\ndipsw1=0\n\
             [led15070]\nenable=1\n[io4]\ntest=0x70\n[aimeio]\npath=hinata.dll\nserverUrl=x\n[touch]\np1Enable=1\n",
        )
        .unwrap();
        let import = import(&ini, "mai2").unwrap();
        let get =
            |key: &str| import.settings.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(get("srs.vfs.amfs"), Some(TomlValue::Str("amfs".into())));
        assert_eq!(get("srs.vfs.option"), None);
        assert_eq!(get("devices.nfc.enable"), Some(TomlValue::Bool(false)));
        assert_eq!(get("keyboard.nfc.scan"), Some(TomlValue::Str("0x0D".into())));
        assert_eq!(get("devices.nfc.baud"), None);
        assert_eq!(get("srs.keychip.id"), Some(TomlValue::Str("A69E-01A12345678".into())));
        assert_eq!(get("srs.keychip.subnet"), Some(TomlValue::Str("192.168.123.0".into())));
        assert_eq!(get("netenv.subnet"), Some(TomlValue::Str("192.168.123.0".into())));
        assert_eq!(get("srs.gfx.windowed"), Some(TomlValue::Bool(true)));
        assert_eq!(get("srs.gfx.framed"), Some(TomlValue::Bool(false)));
        assert_eq!(get("srs.gfx.monitor"), Some(TomlValue::Int(1)));
        assert_eq!(get("srs.gfx.dpi_aware"), Some(TomlValue::Bool(false)));
        assert_eq!(get("amdaemon.delivery"), Some(TomlValue::Str("client".into())));
        assert_eq!(get("devices.led15070.1.enable"), Some(TomlValue::Bool(true)));
        assert_eq!(get("keyboard.mai2.test"), Some(TomlValue::Str("0x70".into())));
        assert_eq!(import.dlls, ["hinata.dll"]);
        assert_eq!(import.theirs, ["[aimeio] serverurl"]);
        assert_eq!(import.left, ["[aime] highbaud", "[touch] p1enable"]);
        assert_eq!(find(&[&dir]), Some(ini));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
