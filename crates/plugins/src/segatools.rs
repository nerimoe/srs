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
    /// Those of `dlls` that are in the plugins folder now, see [`Import::tidy`].
    pub placed: Vec<String>,
    /// The folder next to `file` that has what only segatools needed, and the names of what is in
    /// it, see [`Import::tidy`].
    pub backup: Option<(PathBuf, Vec<String>)>,
}

/// The folder for what only segatools needed, next to its `segatools.ini`.
pub const BACKUP: &str = "segatools_backup";

/// The first `segatools.ini` in `dirs`.
pub fn find(dirs: &[&Path]) -> Option<PathBuf> {
    dirs.iter().map(|dir| dir.join("segatools.ini")).find(|path| path.is_file())
}

/// What `text` says as `(section, key, value)`, both names in lower case.
pub fn parse(text: &str) -> Vec<(String, String, String)> {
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
    ("vfs", "enable", "vfs.enable", As::Flag),
    ("vfs", "amfs", "vfs.amfs", As::Text),
    ("vfs", "option", "vfs.option", As::Text),
    ("vfs", "appdata", "vfs.appdata", As::Text),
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
    ("keychip", "id", "keychip.id", As::Text),
    ("keychip", "subnet", "keychip.subnet", As::Text),
    ("keychip", "gameid", "keychip.game_id", As::Text),
    ("keychip", "platformid", "keychip.platform_id", As::Text),
    ("keychip", "region", "keychip.region", As::Number),
    ("keychip", "systemflag", "keychip.system_flag", As::Number),
    ("keychip", "billingca", "emulate.nusec.billing_ca", As::Text),
    ("keychip", "billingpub", "emulate.nusec.billing_pub", As::Text),
    ("keychip", "billingtype", "emulate.nusec.billing_type", As::Number),
    ("pcbid", "enable", "pcbid.enable", As::Flag),
    ("pcbid", "serialno", "pcbid.serial_no", As::Text),
    ("system", "enable", "system.enable", As::Flag),
    ("system", "freeplay", "system.freeplay", As::Flag),
    ("clock", "timezone", "clock.timezone", As::Flag),
    ("clock", "timewarp", "clock.timewarp", As::Flag),
    ("clock", "writeable", "clock.writeable", As::Flag),
    ("amvideo", "enable", "amvideo.enable", As::Flag),
    ("gfx", "enable", "display.enable", As::Flag),
    ("gfx", "windowed", "display.windowed", As::Flag),
    ("gfx", "framed", "display.framed", As::Flag),
    ("gfx", "monitor", "display.monitor", As::Number),
    ("gfx", "dpiaware", "display.dpi_aware", As::Flag),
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
    // `path32` and `path64` are for games that come for both.
    let is_path = |key: &str| matches!(key, "path" | "path32" | "path64");
    let of_dll = |section: &str| {
        section.ends_with("io") && all.iter().any(|(s, k, _)| s == section && is_path(k))
    };
    for (section, key, value) in all.clone() {
        if of_dll(&section) && !is_path(&key) {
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
                ("slider", "enable") => flag(&value)
                    .map(|on| vec![("devices.slider.enable".into(), TomlValue::Bool(on))]),
                (_, key) if section.ends_with("io") && is_path(key) => {
                    if !import.dlls.contains(&value) {
                        import.dlls.push(value.clone());
                    }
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

/// What a script says to run, word by word, in lower case and without quotes.
fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(|word| word.trim_matches('"').to_ascii_lowercase()).collect()
}

/// Whether `word` of a script is the `inject` of segatools, whatever it is called there.
fn is_inject(word: &str) -> bool {
    let name = word.rsplit(['\\', '/']).next().unwrap_or(word);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    matches!(name, "inject" | "inject_x86" | "inject_x64")
}

/// The DLLs that `script` has `inject` put into processes, in lower case.
fn hooks_of(script: &str) -> Vec<String> {
    let mut hooks = Vec::new();
    for line in script.lines() {
        let words = words(line);
        let Some(at) = words.iter().position(|word| is_inject(word)) else { continue };
        let mut rest = words[at + 1..].iter();
        while let Some(word) = rest.next() {
            if word == "-k" {
                hooks.extend(rest.next().cloned());
            }
        }
    }
    hooks
}

/// Whether `bytes` has `text` in it, as programs for Windows keep it: in one byte or in two.
fn mentions(bytes: &[u8], text: &str) -> bool {
    let wide: Vec<u8> = text.bytes().flat_map(|b| [b, 0]).collect();
    let has = |what: &[u8]| bytes.windows(what.len()).any(|part| part.eq_ignore_ascii_case(what));
    has(text.as_bytes()) || has(&wide)
}

/// The files in `dir` that are there for segatools only: the scripts that start the game with its
/// `inject`, `inject` itself, and its hook DLLs, which are those that the scripts name and those
/// called `*hook*.dll` that read `segatools.ini`. No file of the game is among them, whatever it
/// is called.
fn of_segatools(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut hooks = Vec::new();
    let mut scripts = Vec::new();
    for name in &names {
        let lower = name.to_ascii_lowercase();
        if !(lower.ends_with(".bat") || lower.ends_with(".cmd")) {
            continue;
        }
        let Ok(text) = std::fs::read(dir.join(name)) else { continue };
        let text = String::from_utf8_lossy(&text).into_owned();
        if text.lines().any(|line| words(line).iter().any(|word| is_inject(word))) {
            hooks.extend(hooks_of(&text));
            scripts.push(name.clone());
        }
    }
    names.retain(|name| {
        let lower = name.to_ascii_lowercase();
        if scripts.contains(name) || (lower.ends_with(".exe") && is_inject(&lower)) {
            return true;
        }
        if !lower.ends_with(".dll") {
            return false;
        }
        hooks.contains(&lower)
            || (lower.contains("hook")
                && std::fs::read(dir.join(name))
                    .is_ok_and(|bytes| mentions(&bytes, "segatools.ini")))
    });
    names
}

/// Moves `from` to `to`, which must not be there yet.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.exists() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to).or_else(|_| {
        std::fs::copy(from, to)?;
        std::fs::remove_file(from)
    })
}

impl Import {
    /// Makes the folder of the game one of srs: the DLLs of `dlls` go into `plugins`, and what was
    /// there for segatools only goes into [`BACKUP`] next to `segatools.ini`. That file stays where
    /// it is as long as a DLL may read it; with no DLL, it goes there too. Nothing is deleted or
    /// overwritten, and whatever cannot be moved stays. Says what it did.
    pub fn tidy(&mut self, plugins: &Path) -> Vec<String> {
        let mut said = Vec::new();
        let Some(dir) = self.file.parent().map(Path::to_path_buf) else { return said };
        let mut inside = Vec::new();
        for dll in &self.dlls {
            let from = dir.join(dll);
            let Some(name) = from.file_name() else { continue };
            let to = plugins.join(name);
            inside.push(name.to_string_lossy().to_ascii_lowercase());
            if to.is_file() {
                self.placed.push(dll.clone());
                continue;
            }
            if !from.is_file() {
                continue;
            }
            // A DLL from elsewhere may be that of another game too.
            let ours = Path::new(dll).is_relative() && !dll.contains("..");
            let done = std::fs::create_dir_all(plugins).and_then(|()| match ours {
                true => move_file(&from, &to),
                false => std::fs::copy(&from, &to).map(|_| ()),
            });
            match done {
                Ok(()) => {
                    said.push(format!("{} is in {} now", from.display(), plugins.display()));
                    self.placed.push(dll.clone());
                }
                Err(e) => said.push(format!("cannot put {} into the plugins: {e}", from.display())),
            }
        }
        let mut old = of_segatools(&dir);
        // A DLL that is still here is one that could not be moved: it is not to vanish.
        old.retain(|name| !inside.contains(&name.to_ascii_lowercase()));
        if self.dlls.is_empty() {
            old.extend(self.file.file_name().map(|name| name.to_string_lossy().into_owned()));
        }
        let backup = dir.join(BACKUP);
        let mut moved = Vec::new();
        for name in old {
            let done = std::fs::create_dir_all(&backup)
                .and_then(|()| move_file(&dir.join(&name), &backup.join(&name)));
            match done {
                Ok(()) => moved.push(name),
                Err(e) => said.push(format!("cannot put {name} into {}: {e}", backup.display())),
            }
        }
        if !moved.is_empty() {
            said.push(format!(
                "{} has what segatools needed: {}",
                backup.display(),
                moved.join(", ")
            ));
            if moved
                .iter()
                .any(|name| self.file.file_name().is_some_and(|file| file == name.as_str()))
            {
                self.file = backup.join(self.file.file_name().unwrap_or_default());
            }
            self.backup = Some((backup, moved));
        }
        said
    }

    /// What users read about it in the config, in `lang`.
    pub fn note(&self, lang: &str) -> String {
        let file = self.file.display();
        let mut lines = vec![match lang {
            "zh" => format!("以下设置导入自 {file}，此后以本文件为准。"),
            "ja" => format!(
                "これらの設定は {file} から取り込みました。今後はこのファイルが使われます。"
            ),
            _ => {
                format!("These settings were imported from {file}. From now on, this file is used.")
            }
        }];
        if !self.placed.is_empty() {
            lines.push(match lang {
                "zh" => "以下 DLL 已放入 srs_plugins 文件夹：".into(),
                "ja" => "次の DLL は srs_plugins フォルダーに入れました：".into(),
                _ => "These DLLs are in the srs_plugins folder now:".into(),
            });
            lines.extend(self.placed.iter().map(|dll| format!("- {dll}")));
        }
        let missing: Vec<&String> =
            self.dlls.iter().filter(|dll| !self.placed.contains(dll)).collect();
        if !missing.is_empty() {
            lines.push(match lang {
                "zh" => "请将以下 DLL 放入 srs_plugins 文件夹：".into(),
                "ja" => "次の DLL は srs_plugins フォルダーに入れてください：".into(),
                _ => "Put these DLLs into the srs_plugins folder:".into(),
            });
            lines.extend(missing.iter().map(|dll| format!("- {dll}")));
        }
        if let Some((backup, moved)) = &self.backup {
            let backup = backup.display();
            lines.push(match lang {
                "zh" => format!("仅 segatools 使用的文件已移至 {backup}。恢复使用 segatools 时，将它们放回原处："),
                "ja" => format!("segatools だけが使うファイルは {backup} に移しました。segatools に戻すときは元の場所に戻してください："),
                _ => format!("Files used only by segatools were moved to {backup}. To return to segatools, put them back:"),
            });
            lines.push(moved.join(", "));
        }
        if !self.theirs.is_empty() {
            lines.push(match lang {
                "zh" => "上述 DLL 会自行读取 segatools.ini 中的以下设置，请保留 segatools.ini：".into(),
                "ja" => "これらの DLL は次の設定を segatools.ini から自分で読むので、segatools.ini は残してください：".into(),
                _ => "These DLLs read the following settings from segatools.ini themselves, so keep segatools.ini:".into(),
            });
            lines.push(self.theirs.join(", "));
        }
        if !self.left.is_empty() {
            lines.push(match lang {
                "zh" => "以下设置在 srs 中没有对应项，未导入：".into(),
                "ja" => "次の設定は srs に対応するものがなく、取り込んでいません：".into(),
                _ => "These settings have no equivalent in srs and were not imported:".into(),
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
        assert_eq!(get("vfs.amfs"), Some(TomlValue::Str("amfs".into())));
        assert_eq!(get("vfs.option"), None);
        assert_eq!(get("devices.nfc.enable"), Some(TomlValue::Bool(false)));
        assert_eq!(get("keyboard.nfc.scan"), Some(TomlValue::Str("0x0D".into())));
        assert_eq!(get("devices.nfc.baud"), None);
        assert_eq!(get("keychip.id"), Some(TomlValue::Str("A69E-01A12345678".into())));
        assert_eq!(get("keychip.subnet"), Some(TomlValue::Str("192.168.123.0".into())));
        assert_eq!(get("display.windowed"), Some(TomlValue::Bool(true)));
        assert_eq!(get("display.framed"), Some(TomlValue::Bool(false)));
        assert_eq!(get("display.monitor"), Some(TomlValue::Int(1)));
        assert_eq!(get("display.dpi_aware"), Some(TomlValue::Bool(false)));
        assert_eq!(get("amdaemon.delivery"), Some(TomlValue::Str("client".into())));
        assert_eq!(get("devices.led15070.1.enable"), Some(TomlValue::Bool(true)));
        assert_eq!(get("keyboard.mai2.test"), Some(TomlValue::Str("0x70".into())));
        assert_eq!(import.dlls, ["hinata.dll"]);
        assert_eq!(import.theirs, ["[aimeio] serverurl"]);
        assert_eq!(import.left, ["[aime] highbaud", "[touch] p1enable"]);
        assert_eq!(find(&[&dir]), Some(ini));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A folder as segatools leaves it, with `ini` as its `segatools.ini`.
    fn folder(name: &str, ini: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("srs-segatools-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("segatools.ini"), ini).unwrap();
        let wide: Vec<u8> = ".\\segatools.ini".bytes().flat_map(|b| [b, 0]).collect();
        for (file, text) in [
            ("start.bat", &b"@echo off\r\nstart \"AMDaemon\" /min inject_x64.exe -d -k chusanhook_x64.dll amdaemon.exe -c config_common.json\r\ninject_x86 -d -k \"oddname.dll\" chusanApp.exe\r\n"[..]),
            ("tools.bat", b"echo nothing of segatools here, not even injection\r\n"),
            ("inject_x64.exe", b"MZ"),
            ("inject_x86.exe", b"MZ"),
            ("chusanhook_x64.dll", b"MZ"),
            ("oddname.dll", b"MZ"),
            ("mai2hook.dll", &wide),
            ("gamehook.dll", b"MZ a DLL of the game itself"),
            ("amdaemon.exe", b"MZ"),
            ("chuniio.dll", b"MZ"),
            ("aime_x86.dll", b"MZ"),
        ] {
            std::fs::write(dir.join(file), text).unwrap();
        }
        dir
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn dlls_go_to_the_plugins_and_what_only_segatools_needed_is_set_aside() {
        let dir = folder(
            "tidy",
            "[chuniio]\npath32=aime_x86.dll\npath64=chuniio.dll\nkey=1\n[aimeio]\npath=gone.dll\n",
        );
        let plugins = dir.join("srs_plugins");
        let mut import = import(&dir.join("segatools.ini"), "chusan").unwrap();
        assert_eq!(import.dlls, ["aime_x86.dll", "chuniio.dll", "gone.dll"]);
        assert_eq!(import.theirs, ["[chuniio] key"]);
        import.tidy(&plugins);
        assert_eq!(files(&plugins), ["aime_x86.dll", "chuniio.dll"]);
        assert_eq!(import.placed, ["aime_x86.dll", "chuniio.dll"]);
        assert_eq!(
            files(&dir.join(BACKUP)),
            [
                "chusanhook_x64.dll",
                "inject_x64.exe",
                "inject_x86.exe",
                "mai2hook.dll",
                "oddname.dll",
                "start.bat"
            ]
        );
        // The DLLs read it, and the rest is not of segatools.
        assert_eq!(
            files(&dir),
            ["amdaemon.exe", "gamehook.dll", "segatools.ini", BACKUP, "srs_plugins", "tools.bat"]
        );
        let note = import.note("en");
        assert!(note.contains("in the srs_plugins folder now"), "{note}");
        assert!(note.contains("Put these DLLs into the srs_plugins folder:\n- gone.dll"), "{note}");
        assert!(note.contains("start.bat"), "{note}");
        // Once more changes nothing.
        let before = (files(&dir), files(&plugins), files(&dir.join(BACKUP)));
        let mut again = super::import(&dir.join("segatools.ini"), "chusan").unwrap();
        again.tidy(&plugins);
        assert_eq!(before, (files(&dir), files(&plugins), files(&dir.join(BACKUP))));
        assert_eq!(again.placed, ["aime_x86.dll", "chuniio.dll"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_is_overwritten_and_the_ini_goes_too_when_no_dll_reads_it() {
        let dir = folder("keep", "[vfs]\namfs=amfs\n");
        std::fs::create_dir_all(dir.join(BACKUP)).unwrap();
        std::fs::write(dir.join(BACKUP).join("start.bat"), b"mine").unwrap();
        let mut import = import(&dir.join("segatools.ini"), "chusan").unwrap();
        let said = import.tidy(&dir.join("srs_plugins"));
        assert!(said.iter().any(|line| line.starts_with("cannot put start.bat")), "{said:?}");
        assert_eq!(std::fs::read(dir.join(BACKUP).join("start.bat")).unwrap(), b"mine");
        assert!(dir.join("start.bat").is_file());
        assert!(!dir.join("segatools.ini").exists());
        assert_eq!(import.file, dir.join(BACKUP).join("segatools.ini"));
        // DLLs that no setting names are not plugins.
        assert!(dir.join("chuniio.dll").is_file() && !dir.join("srs_plugins").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
