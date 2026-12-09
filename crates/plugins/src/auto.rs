//! Independent built-in `auto` plugin (`uses = ["launch"]`, config section `[plugin.auto]`).
//!
//! Attaches a default handler to `Service("launch")`'s `pre_launch` hook. Completely self-managed:
//! it reads the current directory and `SRS_CONFIG` (or `srs.toml`) on its own:
//! - If `srs.toml` does not exist and the directory looks like a supported SEGA arcade title, it
//!   generates and writes a ready-to-run `srs.toml` (importing key settings from `segatools.ini`
//!   if present).
//! - If `srs.toml` already exists (and `[plugin.auto] enable` is not `false`), it checks whether
//!   core sections (`[platform]`, `[launch]`, core `[device.*]`) are missing and non-destructively
//!   appends only the missing sections without overwriting any user-edited keys.
//!
//! Because it uses `attach_default`, any other plugin attaching to `pre_launch` runs ahead of
//! `auto` and can return `Flow::Stop` (empty buffer) to bypass it cleanly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use srs_plugin::{Flow, Host, Result};
use winhook::dprintf;
use winhook::toml::TomlDoc;

struct GameProfile {
    exe: &'static str,
    game_id: &'static str,
    platform_id: &'static str,
    game_args: &'static str,
    game_plugin: &'static str,
    led_ports: &'static [u32],
    led_board: &'static str,
    led_fw_ver: u32,
    led_fw_sum: u32,
    nfc_port: u32,
    vfd_port: u32,
    game_delay_ms: u32,
}

const PROFILES: &[GameProfile] = &[
    GameProfile {
        exe: "Sinmai.exe",
        game_id: "SDEZ",
        platform_id: "ACA1",
        game_args: "-screen-fullscreen 0 -popupwindow -screen-width 1080 -screen-height 960",
        game_plugin: "maimai",
        led_ports: &[21, 23],
        led_board: "15070-04",
        led_fw_ver: 0x90,
        led_fw_sum: 0xADF7,
        nfc_port: 1,
        vfd_port: 2,
        game_delay_ms: 5000,
    },
    GameProfile {
        exe: "ChusanApp.exe",
        game_id: "SDHD",
        platform_id: "ACA2",
        game_args: "",
        game_plugin: "chunithm",
        led_ports: &[20, 21],
        led_board: "15070-04",
        led_fw_ver: 0x90,
        led_fw_sum: 0xADF7,
        nfc_port: 1,
        vfd_port: 2,
        game_delay_ms: 5000,
    },
    GameProfile {
        exe: "chuniApp.exe",
        game_id: "SDBT",
        platform_id: "ACA1",
        game_args: "",
        game_plugin: "chunithm",
        led_ports: &[],
        led_board: "15070-04",
        led_fw_ver: 0x90,
        led_fw_sum: 0xADF7,
        nfc_port: 1,
        vfd_port: 2,
        game_delay_ms: 5000,
    },
    GameProfile {
        exe: "mu3.exe",
        game_id: "SDDT",
        platform_id: "ACA1",
        game_args: "",
        game_plugin: "ongeki",
        led_ports: &[20, 21],
        led_board: "15070-04",
        led_fw_ver: 0x90,
        led_fw_sum: 0xADF7,
        nfc_port: 1,
        vfd_port: 2,
        game_delay_ms: 5000,
    },
];

/// Outcome of `ensure_config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoAction {
    /// Directory not recognized, disabled, or config already complete.
    NoOp,
    /// Config file did not exist and was generated from scratch.
    Generated,
    /// Config file existed but lacked core sections, which were appended non-destructively.
    Completed,
}

/// Independent built-in plugin entry point (`name = "auto"`, `uses = ["launch"]`).
pub fn init(host: Host) -> Result<()> {
    let cfg = host.config();
    // Touch known keys so `[plugin.auto]` never triggers unused-config warnings.
    let _write_file = cfg.bool("write_file", true);

    let launch = host.service("launch")?;
    let hook = launch.hook("pre_launch")?;
    hook.attach_default(|_h| {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let config_path = std::env::var_os("SRS_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("srs.toml"));
        let _ = ensure_config(&cwd, &config_path);
        Flow::Continue
    })?;
    Ok(())
}

/// Checks `config_path` against `dir`:
/// - Missing file -> generates a full default `srs.toml` if `dir` is a recognized game directory.
/// - Existing file -> respects `[plugin.auto] enable` / `write_file`; if core sections are missing,
///   appends only the missing sections non-destructively.
pub fn ensure_config(dir: &Path, config_path: &Path) -> AutoAction {
    let env_write = std::env::var("SRS_AUTO_WRITE")
        .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true);

    if !config_path.exists() {
        let Some(toml) = detect_and_generate(dir) else {
            return AutoAction::NoOp;
        };
        if env_write {
            if let Some(parent) = config_path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            match std::fs::write(config_path, &toml) {
                Ok(()) => dprintf!("Auto: generated {}\n", config_path.display()),
                Err(e) => {
                    dprintf!("Auto: failed to write {}: {e}\n", config_path.display());
                    return AutoAction::NoOp;
                }
            }
        }
        return AutoAction::Generated;
    }

    let Ok(existing) = std::fs::read_to_string(config_path) else {
        return AutoAction::NoOp;
    };
    let doc = TomlDoc::parse(&existing);
    if !doc.get_bool("plugin.auto.enable", true) || !doc.get_bool("plugin.auto.write_file", true) {
        return AutoAction::NoOp;
    }

    let Some(profile) = PROFILES.iter().find(|p| exists_ci(dir, p.exe)) else {
        return AutoAction::NoOp;
    };
    let patch = build_missing_core_sections(dir, profile, &doc);
    if patch.is_empty() {
        return AutoAction::NoOp;
    }

    if env_write {
        let sep = if existing.ends_with('\n') { "\n" } else { "\n\n" };
        let merged = format!(
            "{existing}{sep}# Core sections completed by srs `auto` plugin\n{patch}"
        );
        match std::fs::write(config_path, merged) {
            Ok(()) => dprintf!("Auto: completed missing core sections in {}\n", config_path.display()),
            Err(e) => {
                dprintf!("Auto: failed to update {}: {e}\n", config_path.display());
                return AutoAction::NoOp;
            }
        }
    }
    AutoAction::Completed
}

fn build_missing_core_sections(dir: &Path, profile: &GameProfile, doc: &TomlDoc) -> String {
    let mut patch = String::new();
    let ini = read_segatools_ini(dir);

    if doc.get("platform.game_id").is_none() {
        patch.push_str(&format!(
            "[platform]\ngame_id = \"{}\"\nplatform_id = \"{}\"\n\n",
            profile.game_id, profile.platform_id
        ));
    }

    if doc.get("launch.daemon").is_none() && doc.get("launch.game").is_none() {
        let daemon_cmd = if exists_ci(dir, "amdaemon.exe") {
            build_amdaemon_cmd(dir)
        } else {
            String::new()
        };
        let game_cmd = if profile.game_args.is_empty() {
            profile.exe.to_string()
        } else {
            format!("{} {}", profile.exe, profile.game_args)
        };
        patch.push_str("[launch]\n");
        if !daemon_cmd.is_empty() {
            patch.push_str(&format!("daemon = '{}'\n", escape_literal(&daemon_cmd)));
        }
        patch.push_str(&format!("game = '{}'\n", escape_literal(&game_cmd)));
        if !daemon_cmd.is_empty() {
            patch.push_str("game_hook = false\n");
            patch.push_str(&format!("game_delay_ms = {}\n", profile.game_delay_ms));
            patch.push_str("game_new_console = true\n");
        }
        patch.push('\n');
    }

    if doc.get("device.io4.enable").is_none() {
        patch.push_str("[device.io4]\nenable = true\n\n");
    }
    if doc.get("device.nfc.enable").is_none() && doc.get("device.nfc.port").is_none() {
        let high_baudrate = ini_bool(&ini, "aime", "highBaudrate").unwrap_or(true);
        patch.push_str(&format!(
            "[device.nfc]\nenable = true\nport = {}\nhigh_baudrate = {}\n\n",
            profile.nfc_port, high_baudrate
        ));
    }
    if !profile.led_ports.is_empty()
        && doc.get("device.led15070.enable").is_none()
        && doc.get("device.led15070.ports").is_none()
    {
        let ports: Vec<String> = profile.led_ports.iter().map(|p| p.to_string()).collect();
        patch.push_str(&format!(
            "[device.led15070]\nenable = true\nports = [{}]\n\n",
            ports.join(", ")
        ));
    }
    if doc.get("device.vfd.enable").is_none() && doc.get("device.vfd.port").is_none() {
        patch.push_str(&format!(
            "[device.vfd]\nenable = true\nport = {}\n\n",
            profile.vfd_port
        ));
    }
    if doc.get("vfs.amfs").is_none() {
        let amfs = ini_str(&ini, "vfs", "amfs").unwrap_or("amfs");
        let option = ini_str(&ini, "vfs", "option").unwrap_or("option");
        let appdata = ini_str(&ini, "vfs", "appdata").unwrap_or("appdata");
        patch.push_str(&format!(
            "[vfs]\nenable = true\namfs = \"{}\"\noption = \"{}\"\nappdata = \"{}\"\n\n",
            escape_basic(amfs),
            escape_basic(option),
            escape_basic(appdata)
        ));
    }

    patch
}

/// Inspects `dir` for known SEGA arcade game files and generates a default `srs.toml`.
/// Returns `None` if `dir` does not look like a recognized game directory.
pub fn detect_and_generate(dir: &Path) -> Option<String> {
    let profile = PROFILES.iter().find(|p| exists_ci(dir, p.exe))?;
    let ini = read_segatools_ini(dir);
    let has_amdaemon = exists_ci(dir, "amdaemon.exe");

    let daemon_cmd = if has_amdaemon {
        build_amdaemon_cmd(dir)
    } else {
        String::new()
    };
    let game_cmd = if profile.game_args.is_empty() {
        profile.exe.to_string()
    } else {
        format!("{} {}", profile.exe, profile.game_args)
    };

    let amfs = ini_str(&ini, "vfs", "amfs").unwrap_or("amfs");
    let option = ini_str(&ini, "vfs", "option").unwrap_or("option");
    let appdata = ini_str(&ini, "vfs", "appdata").unwrap_or("appdata");

    let dns_default = ini_str(&ini, "dns", "default").unwrap_or("127.0.0.1");
    let keychip_id = ini_str(&ini, "keychip", "id").unwrap_or("A69E-01A88888888");
    let keychip_subnet = ini_str(&ini, "keychip", "subnet").unwrap_or("192.168.100.0");

    let netenv_enable = ini_bool(&ini, "netenv", "enable").unwrap_or(true);
    let addr_suffix = ini_u32(&ini, "netenv", "addrSuffix").unwrap_or(11);
    let freeplay = ini_bool(&ini, "system", "freeplay").unwrap_or(false);
    let dipsw1 = ini_bool(&ini, "system", "dipsw1").unwrap_or(true);
    let high_baudrate = ini_bool(&ini, "aime", "highBaudrate").unwrap_or(true);

    let mut out = String::with_capacity(2048);
    if ini.is_empty() {
        out.push_str(&format!(
            "# Auto-generated by srs `auto` plugin for {} ({})\n\n",
            profile.game_id, profile.exe
        ));
    } else {
        out.push_str(&format!(
            "# Auto-generated by srs `auto` plugin for {} ({}, imported from segatools.ini)\n\n",
            profile.game_id, profile.exe
        ));
    }

    out.push_str(&format!(
        "[platform]\ngame_id = \"{}\"\nplatform_id = \"{}\"\n\n",
        profile.game_id, profile.platform_id
    ));

    out.push_str("[launch]\n");
    if !daemon_cmd.is_empty() {
        out.push_str(&format!("daemon = '{}'\n", escape_literal(&daemon_cmd)));
    }
    out.push_str(&format!("game = '{}'\n", escape_literal(&game_cmd)));
    if !daemon_cmd.is_empty() {
        out.push_str("game_hook = false\n");
        out.push_str(&format!("game_delay_ms = {}\n", profile.game_delay_ms));
        out.push_str("game_new_console = true\n");
    }
    out.push('\n');

    out.push_str("[device.io4]\nenable = true\n\n");
    out.push_str(&format!(
        "[device.nfc]\nenable = true\nport = {}\nhigh_baudrate = {}\n\n",
        profile.nfc_port, high_baudrate
    ));

    if !profile.led_ports.is_empty() {
        let ports: Vec<String> = profile.led_ports.iter().map(|p| p.to_string()).collect();
        out.push_str(&format!(
            "[device.led15070]\nenable = true\nports = [{}]\n\n",
            ports.join(", ")
        ));
    }

    out.push_str(&format!(
        "[device.vfd]\nenable = true\nport = {}\n\n",
        profile.vfd_port
    ));
    out.push_str("[device.nusec]\nenable = true\n\n");
    out.push_str("[device.hwmon]\nenable = true\n\n");

    out.push_str(
        "[plugin.builtin.io4.keyboard]\nenable = true\ntest = \"F1\"\nservice = \"F2\"\ncoin = \"0x42\"\n\n",
    );
    out.push_str(&format!(
        "[plugin.{}.keyboard]\nenable = true\n\n",
        profile.game_plugin
    ));

    out.push_str("[plugin.builtin.nfc]\ngen = 3\nmobile_felica = false\nproxy_flag = 2\n");
    if dir.join("DEVICE").join("authdata.bin").exists() {
        out.push_str("authdata_path = 'DEVICE\\authdata.bin'\n");
    }
    out.push('\n');

    out.push_str(
        "[plugin.builtin.nfc.card_file]\nenable = true\nscan_key = \"Enter\"\naime_path = 'DEVICE\\aime.txt'\naime_gen = true\nfelica_path = 'DEVICE\\felica.txt'\n\n",
    );

    if !profile.led_ports.is_empty() {
        out.push_str(&format!(
            "[plugin.builtin.led15070]\nboard_number = \"{}\"\nfw_ver = 0x{:02X}\nfw_sum = 0x{:04X}\n\n",
            profile.led_board, profile.led_fw_ver, profile.led_fw_sum
        ));
    }

    if dir.join("DEVICE").join("ca.crt").exists() || dir.join("DEVICE").join("billing.pub").exists() {
        out.push_str("[plugin.builtin.nusec]\n");
        if dir.join("DEVICE").join("ca.crt").exists() {
            out.push_str("billing_ca = 'DEVICE\\ca.crt'\n");
        }
        if dir.join("DEVICE").join("billing.pub").exists() {
            out.push_str("billing_pub = 'DEVICE\\billing.pub'\n");
        }
        out.push_str("billing_type = 1\n\n");
    }

    out.push_str(&format!(
        "[keychip]\nenable = true\nid = \"{}\"\nsubnet = \"{}\"\nregion = 1\nsystem_flag = 0x64\n\n",
        escape_basic(keychip_id),
        escape_basic(keychip_subnet)
    ));
    out.push_str(&format!(
        "[vfs]\nenable = true\namfs = \"{}\"\noption = \"{}\"\nappdata = \"{}\"\n\n",
        escape_basic(amfs),
        escape_basic(option),
        escape_basic(appdata)
    ));
    out.push_str(&format!(
        "[dns]\ndefault = \"{}\"\n\n",
        escape_basic(dns_default)
    ));
    out.push_str(&format!(
        "[netenv]\nenable = {}\naddr_suffix = {}\nrouter_suffix = 254\n\n",
        netenv_enable, addr_suffix
    ));
    out.push_str(&format!(
        "[system]\nenable = true\nfreeplay = {}\ndipsw1 = {}\n\n",
        freeplay, dipsw1
    ));
    out.push_str("[clock]\ntimezone = true\ntimewarp = false\nwriteable = false\n");

    Some(out)
}

fn exists_ci(dir: &Path, filename: &str) -> bool {
    if dir.join(filename).exists() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(filename))
}

fn build_amdaemon_cmd(dir: &Path) -> String {
    let mut configs = Vec::new();
    for candidate in ["config_common.json", "config_server.json", "config_client.json"] {
        if exists_ci(dir, candidate) {
            configs.push(candidate);
        }
    }
    if configs.is_empty() {
        "amdaemon.exe -f".to_string()
    } else {
        format!("amdaemon.exe -f -c {}", configs.join(" "))
    }
}

fn read_segatools_ini(dir: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Ok(content) = std::fs::read_to_string(dir.join("segatools.ini")) else {
        return map;
    };
    let mut section = String::new();
    for raw in content.lines() {
        let line = raw.split(';').next().unwrap_or("").trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = format!("{}.{}", section, k.trim().to_ascii_lowercase());
            let val = v.trim();
            if !val.is_empty() {
                map.insert(key, val.to_string());
            }
        }
    }
    map
}

fn ini_str<'a>(ini: &'a BTreeMap<String, String>, sec: &str, key: &str) -> Option<&'a str> {
    ini.get(&format!("{}.{}", sec.to_ascii_lowercase(), key.to_ascii_lowercase()))
        .map(String::as_str)
}

fn ini_bool(ini: &BTreeMap<String, String>, sec: &str, key: &str) -> Option<bool> {
    match ini_str(ini, sec, key)?.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn ini_u32(ini: &BTreeMap<String, String>, sec: &str, key: &str) -> Option<u32> {
    let s = ini_str(ini, sec, key)?;
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        s.parse().ok()
    }
}

fn escape_basic(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn escape_literal(s: &str) -> String {
    s.replace('\'', "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch;
    use crate::TestBus;
    use srs_plugin::Flow;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Arc;
    use winhook::toml::TomlDoc;

    static TMP_SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("srs-auto-test-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_maimai_and_imports_segatools_ini() {
        let dir = temp_dir("sdez");
        std::fs::write(dir.join("Sinmai.exe"), b"").unwrap();
        std::fs::write(dir.join("amdaemon.exe"), b"").unwrap();
        std::fs::write(dir.join("config_common.json"), b"{}").unwrap();
        std::fs::write(dir.join("config_server.json"), b"{}").unwrap();
        std::fs::create_dir_all(dir.join("DEVICE")).unwrap();
        std::fs::write(dir.join("DEVICE").join("ca.crt"), b"").unwrap();
        std::fs::write(
            dir.join("segatools.ini"),
            "[dns]\ndefault=play.example.test\n[keychip]\nid=A113-07238181337\n[system]\nfreeplay=1\n",
        )
        .unwrap();

        let toml = detect_and_generate(&dir).expect("should detect SDEZ");
        let doc = TomlDoc::parse(&toml);
        assert_eq!(doc.get_str("platform.game_id", ""), "SDEZ");
        assert_eq!(doc.get_str("platform.platform_id", ""), "ACA1");
        assert_eq!(doc.get_str("dns.default", ""), "play.example.test");
        assert_eq!(doc.get_str("keychip.id", ""), "A113-07238181337");
        assert!(doc.get_bool("system.freeplay", false));
        assert_eq!(
            doc.get_str("launch.daemon", ""),
            "amdaemon.exe -f -c config_common.json config_server.json"
        );
        assert!(doc.get_str("launch.game", "").starts_with("Sinmai.exe"));
        assert!(!doc.get_bool("launch.game_hook", true));
        assert_eq!(doc.get_u32("launch.game_delay_ms", 0), 5000);
        assert_eq!(doc.get_str("plugin.builtin.nusec.billing_ca", ""), r"DEVICE\ca.crt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn returns_none_for_unknown_directory() {
        let dir = temp_dir("empty");
        assert!(detect_and_generate(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_config_generates_completes_missing_core_and_respects_disable() {
        let dir = temp_dir("ensure");
        std::fs::write(dir.join("ChusanApp.exe"), b"").unwrap();
        std::fs::write(dir.join("amdaemon.exe"), b"").unwrap();
        let cfg = dir.join("srs.toml");

        // 1. Missing file -> full generate.
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::Generated);
        let doc = TomlDoc::load_file(&cfg).unwrap();
        assert_eq!(doc.get_str("platform.game_id", ""), "SDHD");

        // 2. Complete file -> NoOp.
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::NoOp);

        // 3. Partial file (only [dns], missing [platform]/[launch]/[device.*]) -> non-destructive completion.
        std::fs::write(&cfg, "[dns]\ndefault = \"my.custom.server\"\n").unwrap();
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::Completed);
        let doc = TomlDoc::load_file(&cfg).unwrap();
        assert_eq!(doc.get_str("dns.default", ""), "my.custom.server");
        assert_eq!(doc.get_str("platform.game_id", ""), "SDHD");
        assert!(doc.get_str("launch.game", "").starts_with("ChusanApp.exe"));
        assert!(doc.get_bool("device.io4.enable", false));

        // 4. Disabled via [plugin.auto] enable = false -> never modifies partial file.
        std::fs::write(&cfg, "[plugin.auto]\nenable = false\n[dns]\ndefault = \"only.dns\"\n").unwrap();
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::NoOp);
        let doc = TomlDoc::load_file(&cfg).unwrap();
        assert!(doc.get("platform.game_id").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_launch_hook_runs_with_empty_payload_and_can_bypass_or_abort() {
        let tb = TestBus::new("", "");
        let (_p1, h1) = tb.plugin("launch");
        launch::init(h1).unwrap();

        let default_ran = Arc::new(AtomicBool::new(false));
        let flag = default_ran.clone();
        let (_p2, h2) = tb.plugin("default_prep");
        h2.service("launch")
            .unwrap()
            .hook("pre_launch")
            .unwrap()
            .attach_default(move |h| {
                assert!(h.data().is_empty(), "pre_launch carries empty payload");
                flag.store(true, Ordering::SeqCst);
                Flow::Continue
            })
            .unwrap();

        // External plugin returns empty Flow::Stop -> bypasses default_prep without aborting.
        let (_p3, h3) = tb.plugin("override_prep");
        h3.service("launch")
            .unwrap()
            .hook("pre_launch")
            .unwrap()
            .attach(|_| Flow::Stop)
            .unwrap();

        launch::run_pre_launch(tb.bus).unwrap();
        assert!(!default_ran.load(Ordering::SeqCst));

        // Another plugin writes an abort reason + Flow::Stop -> aborts launch.
        let (_p4, h4) = tb.plugin("abort_prep");
        h4.service("launch")
            .unwrap()
            .hook("pre_launch")
            .unwrap()
            .attach(|h| {
                h.set(b"runtime check failed");
                Flow::Stop
            })
            .unwrap();

        let err = launch::run_pre_launch(tb.bus).unwrap_err();
        assert_eq!(err, "runtime check failed");
    }

}
