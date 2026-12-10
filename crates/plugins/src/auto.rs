//! Independent built-in `auto` plugin (`provides = ["auto"]`, config section `[plugin.auto]`).
//!
//! Runs ahead of `config` (`config` declares `optional = ["auto"]`) in the single flat startup
//! topology. Completely self-managed:
//! - If `srs.toml` does not exist and the directory looks like a supported SEGA arcade title, it
//!   generates and writes a ready-to-run `srs.toml` using native game files (`amdaemon`'s
//!   `config_*.json` and game profile defaults).
//! - If `srs.toml` already exists (and `[plugin.auto] enable` is not `false`), it checks whether
//!   core sections (`[platform]`, `[launch]`, core `[plugin.emulate.*]`) are missing and non-destructively
//!   appends only the missing sections without overwriting any user-edited keys.
//!
//! Any external plugin declaring `provides = ["auto"]` starts ahead of built-in `auto` and
//! replaces it cleanly.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bus::{Bus, HookBuf, Member};
use srs_plugin::{Flow, Host, Result};
use winhook::dprintf;
use winhook::toml::TomlDoc;

use crate::config::{self, ConfigValue};

struct GameProfile {
    exe: &'static str,
    game_id: &'static str,
    platform_id: &'static str,
    game_args: &'static str,
    led_ports: &'static [u32],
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
        led_ports: &[21, 23],
        nfc_port: 1,
        vfd_port: 2,
        game_delay_ms: 5000,
    },
    GameProfile {
        exe: "ChusanApp.exe",
        game_id: "SDHD",
        platform_id: "ACA2",
        game_args: "",
        led_ports: &[20, 21],
        nfc_port: 1,
        vfd_port: 2,
        game_delay_ms: 5000,
    },
    GameProfile {
        exe: "chuniApp.exe",
        game_id: "SDBT",
        platform_id: "ACA1",
        game_args: "",
        led_ports: &[],
        nfc_port: 1,
        vfd_port: 2,
        game_delay_ms: 5000,
    },
    GameProfile {
        exe: "mu3.exe",
        game_id: "SDDT",
        platform_id: "ACA1",
        game_args: "",
        led_ports: &[20, 21],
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

/// Independent built-in plugin registration (`name = "auto"`, `provides = ["auto"]`).
pub fn register(reg: &mut srs_plugin::Registrar<'_>) {
    reg.name("auto");
    let svc = reg.provides("auto");
    reg.on_init(move |host| {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let config_path = std::env::var_os("SRS_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("srs.toml"));
        init_with_paths(host, svc, cwd, config_path)
    });
}

fn init_with_paths(
    host: Host,
    svc_handle: srs_plugin::ProvideHandle,
    cwd: PathBuf,
    config_path: PathBuf,
) -> Result<()> {
    let svc = svc_handle.open(&host)?;
    let env_auto = std::env::var("SRS_AUTO")
        .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true);
    if !env_auto {
        return Ok(());
    }
    let _ = ensure_config(&cwd, &config_path);

    let recorded: Arc<Mutex<Vec<(String, ConfigValue)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let rec_in = recorded.clone();
    let seen_in = seen.clone();
    svc.hook("record_default")?.attach(move |h| {
        if let Some((key, val)) = config::decode_default_record(h.data()) {
            if seen_in.lock().unwrap().insert(key.clone()) {
                rec_in.lock().unwrap().push((key, val));
            }
        }
        Flow::Continue
    })?;

    svc.hook("flush_defaults")?.attach(move |_| {
        let entries = std::mem::take(&mut *recorded.lock().unwrap());
        seen.lock().unwrap().clear();
        if entries.is_empty() {
            return Flow::Continue;
        }
        if host.service_provider("config").as_deref() != Some("config") {
            return Flow::Continue;
        }
        let _ = complete_plugin_defaults(&config_path, &entries);
        Flow::Continue
    })?;

    Ok(())
}

/// Triggers `Service("auto")`'s `flush_defaults` hook, if an `auto` provider registered one.
pub fn flush_defaults(bus: &Bus) {
    let Some(svc) = bus.service("auto") else {
        return;
    };
    let Some(Member::Hook(hook)) = svc.member("flush_defaults") else {
        return;
    };
    if !hook.is_empty() {
        let mut buf = HookBuf::small(&[]);
        let _ = hook.run_buf(&mut buf);
    }
}

/// Non-destructively writes missing external-plugin default keys into an existing `srs.toml`.
pub fn complete_plugin_defaults(config_path: &Path, entries: &[(String, ConfigValue)]) -> AutoAction {
    let env_write = std::env::var("SRS_AUTO_WRITE")
        .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true);
    if !env_write || !config_path.exists() || entries.is_empty() {
        return AutoAction::NoOp;
    }
    let Ok(existing) = std::fs::read_to_string(config_path) else {
        return AutoAction::NoOp;
    };
    let doc = TomlDoc::parse(&existing);
    if !doc.get_bool("plugin.auto.enable", true) || !doc.get_bool("plugin.auto.write_file", true) {
        return AutoAction::NoOp;
    }
    let missing: Vec<(String, ConfigValue)> =
        entries.iter().filter(|(k, _)| doc.get(k).is_none()).cloned().collect();
    let Some(merged) = merge_missing_keys_into_toml(&existing, &missing) else {
        return AutoAction::NoOp;
    };
    match std::fs::write(config_path, merged) {
        Ok(()) => {
            dprintf!(
                "Auto: wrote {} default plugin key(s) to {}
",
                missing.len(),
                config_path.display()
            );
            AutoAction::Completed
        }
        Err(e) => {
            dprintf!("Auto: failed to update {}: {e}
", config_path.display());
            AutoAction::NoOp
        }
    }
}

/// Merges missing dotted keys (`table.leaf`) into `existing` TOML without overwriting existing keys
/// or creating duplicate `[table]` headers. Returns `None` if nothing needed to be added.
pub fn merge_missing_keys_into_toml(
    existing: &str,
    entries: &[(String, ConfigValue)],
) -> Option<String> {
    let mut table_order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (full_key, val) in entries {
        let Some((table, leaf)) = full_key.rsplit_once('.') else {
            continue;
        };
        if table.is_empty() || leaf.is_empty() {
            continue;
        }
        if !grouped.contains_key(table) {
            table_order.push(table.to_string());
        }
        grouped
            .entry(table.to_string())
            .or_default()
            .push((leaf.to_string(), format_toml_value(val)));
    }
    if table_order.is_empty() {
        return None;
    }

    let nl = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> =
        existing.lines().map(|l| l.trim_end_matches('\r').to_string()).collect();
    let mut append_tables: Vec<(String, Vec<(String, String)>)> = Vec::new();

    for table in table_order {
        let pairs = grouped.remove(&table).unwrap_or_default();
        if pairs.is_empty() {
            continue;
        }
        if let Some(header_idx) = find_table_header(&lines, &table) {
            // Find the end of this table (before the next `[...]` header), skipping trailing blank lines.
            let mut end_idx = lines.len();
            for (idx, line) in lines.iter().enumerate().skip(header_idx + 1) {
                if is_table_header(line) {
                    end_idx = idx;
                    break;
                }
            }
            while end_idx > header_idx + 1 && lines[end_idx - 1].trim().is_empty() {
                end_idx -= 1;
            }
            let to_insert: Vec<String> =
                pairs.into_iter().map(|(k, v)| format!("{k} = {v}")).collect();
            lines.splice(end_idx..end_idx, to_insert);
        } else {
            append_tables.push((table, pairs));
        }
    }

    let mut out = lines.join(nl);
    if !out.is_empty() && !out.ends_with(nl) {
        out.push_str(nl);
    }
    for (table, pairs) in append_tables {
        if !out.is_empty() && !out.ends_with(&format!("{nl}{nl}")) {
            out.push_str(nl);
        }
        out.push_str(&format!("[{table}]{nl}"));
        for (k, v) in pairs {
            out.push_str(&format!("{k} = {v}{nl}"));
        }
    }
    Some(out)
}

fn strip_toml_comment(line: &str) -> &str {
    let trimmed = line.trim();
    if trimmed.starts_with('[') {
        trimmed.split('#').next().unwrap_or(trimmed).trim()
    } else {
        trimmed
    }
}

fn is_table_header(line: &str) -> bool {
    let s = strip_toml_comment(line);
    s.starts_with('[') && s.ends_with(']')
}

fn find_table_header(lines: &[String], table: &str) -> Option<usize> {
    lines.iter().position(|line| {
        let s = strip_toml_comment(line);
        s.starts_with('[')
            && s.ends_with(']')
            && !s.starts_with("[[")
            && s[1..s.len() - 1].trim() == table
    })
}

fn format_toml_value(val: &ConfigValue) -> String {
    match val {
        ConfigValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        ConfigValue::Int(n) => n.to_string(),
        ConfigValue::Str(s) => format!("\"{}\"", escape_basic_toml(s)),
    }
}

fn escape_basic_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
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

    let Some(found) = find_game_dir(dir) else {
        return AutoAction::NoOp;
    };
    let patch = build_missing_core_sections(dir, &found, &doc);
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

fn build_missing_core_sections(root_dir: &Path, found: &FoundGame, doc: &TomlDoc) -> String {
    let profile = found.profile;
    let mut patch = String::new();
    let am = read_amdaemon_config(&found.game_dir);
    let (game_id, platform_id) = resolve_platform_ids(root_dir, found, &am);

    if doc.get("platform.game_id").is_none() {
        patch.push_str(&format!(
            "[platform]\ngame_id = \"{}\"\nplatform_id = \"{}\"\n\n",
            escape_basic(&game_id),
            escape_basic(&platform_id)
        ));
    }

    if doc.get("launch.daemon").is_none() && doc.get("launch.game").is_none() {
        let daemon_cmd = if exists_ci(&found.game_dir, "amdaemon.exe") {
            build_amdaemon_cmd(&found.game_dir, found.rel_prefix)
        } else {
            String::new()
        };
        let game_exe = join_rel(found.rel_prefix, profile.exe);
        let game_cmd = if profile.game_args.is_empty() {
            game_exe
        } else {
            format!("{game_exe} {}", profile.game_args)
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

    if doc.get("plugin.emulate.transport.io4.type").is_none() {
        patch.push_str("[plugin.emulate.transport.io4]\ntype = \"hid\"\npath = '$io4\\vid_0ca3'\n\n");
        if am.io4_enable == Some(false) {
            patch.push_str("[plugin.emulate.protocol.io4]\nenable = false\n\n");
        }
    }
    if doc.get("plugin.emulate.transport.nfc.type").is_none() {
        let nfc_port = am.nfc_port.unwrap_or(profile.nfc_port);
        let nfc_baud = if am.nfc_high_baudrate.unwrap_or(true) { 115200 } else { 38400 };
        patch.push_str(&format!(
            "[plugin.emulate.transport.nfc]\ntype = \"serial\"\nport = {nfc_port}\nbaud = {nfc_baud}\n\n"
        ));
        if am.nfc_enable == Some(false) {
            patch.push_str("[plugin.emulate.protocol.nfc]\nenable = false\n\n");
        }
    }
    if !profile.led_ports.is_empty() && doc.get("plugin.emulate.transport.led15070.0.type").is_none() {
        for (i, &port) in profile.led_ports.iter().enumerate() {
            patch.push_str(&format!(
                "[plugin.emulate.transport.led15070.{i}]\ntype = \"serial\"\nport = {port}\nthrottle_async_read = true\n\n"
            ));
        }
    }
    if doc.get("plugin.emulate.transport.vfd.type").is_none() {
        let vfd_port = am.vfd_port.unwrap_or(profile.vfd_port);
        patch.push_str(&format!(
            "[plugin.emulate.transport.vfd]\ntype = \"serial\"\nport = {vfd_port}\n\n"
        ));
    }
    if doc.get("plugin.emulate.transport.nusec.type").is_none() {
        patch.push_str("[plugin.emulate.transport.nusec]\ntype = \"ioctl\"\npath = '\\??\\FddDriver'\n\n");
    }
    if doc.get("plugin.emulate.transport.hwmon.type").is_none() {
        patch.push_str("[plugin.emulate.transport.hwmon]\ntype = \"ioctl\"\npath = '\\\\.\\sghwmonitor'\n\n");
    }
    if doc.get("plugin.emulate.transport.net.type").is_none() {
        patch.push_str("[plugin.emulate.transport.net]\ntype = \"net\"\n\n");
    }
    if doc.get("vfs.amfs").is_none() {
        patch.push_str("[vfs]\nenable = true\namfs = \"amfs\"\noption = \"option\"\nappdata = \"appdata\"\n\n");
    }

    patch
}

/// Inspects `dir` for known SEGA arcade game files and generates a default `srs.toml`.
/// Returns `None` if `dir` does not look like a recognized game directory.
pub fn detect_and_generate(dir: &Path) -> Option<String> {
    let found = find_game_dir(dir)?;
    let profile = found.profile;
    let am = read_amdaemon_config(&found.game_dir);
    let (game_id, platform_id) = resolve_platform_ids(dir, &found, &am);
    let has_amdaemon = exists_ci(&found.game_dir, "amdaemon.exe");

    let daemon_cmd = if has_amdaemon {
        build_amdaemon_cmd(&found.game_dir, found.rel_prefix)
    } else {
        String::new()
    };
    let game_exe = join_rel(found.rel_prefix, profile.exe);
    let game_cmd = if profile.game_args.is_empty() {
        game_exe
    } else {
        format!("{game_exe} {}", profile.game_args)
    };

    let io4_enable = am.io4_enable.unwrap_or(true);
    let nfc_enable = am.nfc_enable.unwrap_or(true);
    let nfc_port = am.nfc_port.unwrap_or(profile.nfc_port);
    let high_baudrate = am.nfc_high_baudrate.unwrap_or(true);
    let vfd_port = am.vfd_port.unwrap_or(profile.vfd_port);

    let mut out = String::with_capacity(2048);
    out.push_str(&format!(
        "# Auto-generated by srs `auto` plugin for {game_id} ({})\n\n",
        profile.exe
    ));

    out.push_str(&format!(
        "[platform]\ngame_id = \"{}\"\nplatform_id = \"{}\"\n\n",
        escape_basic(&game_id),
        escape_basic(&platform_id)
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

    let nfc_baud = if high_baudrate { 115200 } else { 38400 };
    out.push_str("[plugin.emulate.transport.io4]\ntype = \"hid\"\npath = '$io4\\vid_0ca3'\n\n");
    out.push_str(&format!(
        "[plugin.emulate.transport.nfc]\ntype = \"serial\"\nport = {nfc_port}\nbaud = {nfc_baud}\n\n"
    ));
    for (i, &port) in profile.led_ports.iter().enumerate() {
        out.push_str(&format!(
            "[plugin.emulate.transport.led15070.{i}]\ntype = \"serial\"\nport = {port}\nthrottle_async_read = true\n\n"
        ));
    }
    out.push_str(&format!(
        "[plugin.emulate.transport.vfd]\ntype = \"serial\"\nport = {vfd_port}\n\n"
    ));
    out.push_str("[plugin.emulate.transport.nusec]\ntype = \"ioctl\"\npath = '\\??\\FddDriver'\n\n");
    out.push_str("[plugin.emulate.transport.hwmon]\ntype = \"ioctl\"\npath = '\\\\.\\sghwmonitor'\n\n");
    out.push_str("[plugin.emulate.transport.net]\ntype = \"net\"\n\n");
    if !io4_enable {
        out.push_str("[plugin.emulate.protocol.io4]\nenable = false\n\n");
    }
    if !nfc_enable {
        out.push_str("[plugin.emulate.protocol.nfc]\nenable = false\n\n");
    }

    out.push_str(
        "[keychip]\nenable = true\nid = \"A69E-01A88888888\"\nsubnet = \"192.168.100.0\"\nregion = 1\nsystem_flag = 0x64\n\n",
    );
    out.push_str(
        "[vfs]\nenable = true\namfs = \"amfs\"\noption = \"option\"\nappdata = \"appdata\"\n\n",
    );
    out.push_str("[dns]\ndefault = \"127.0.0.1\"\n\n");
    out.push_str("[netenv]\nenable = true\naddr_suffix = 11\nrouter_suffix = 254\n\n");
    out.push_str("[system]\nenable = true\nfreeplay = false\ndipsw1 = true\n\n");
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

const AMDAEMON_CONFIGS: &[&str] = &[
    "config_common.json",
    "config_server.json",
    "config_client.json",
    "config_cvt.json",
    "config_sp.json",
    "config_hook.json",
];

struct FoundGame {
    game_dir: PathBuf,
    rel_prefix: Option<&'static str>,
    profile: &'static GameProfile,
}

fn find_game_dir(root: &Path) -> Option<FoundGame> {
    for sub in [None, Some("bin"), Some("Package")] {
        let candidate = match sub {
            Some(s) => root.join(s),
            None => root.to_path_buf(),
        };
        if let Some(profile) = PROFILES.iter().find(|p| exists_ci(&candidate, p.exe)) {
            return Some(FoundGame { game_dir: candidate, rel_prefix: sub, profile });
        }
    }
    None
}

fn join_rel(prefix: Option<&str>, name: &str) -> String {
    match prefix {
        Some(p) => format!("{p}\\{name}"),
        None => name.to_string(),
    }
}

fn build_amdaemon_cmd(dir: &Path, rel_prefix: Option<&str>) -> String {
    let mut configs = Vec::new();
    for candidate in AMDAEMON_CONFIGS {
        if exists_ci(dir, candidate) {
            configs.push(join_rel(rel_prefix, candidate));
        }
    }
    let exe = join_rel(rel_prefix, "amdaemon.exe");
    if configs.is_empty() {
        format!("{exe} -f")
    } else {
        format!("{exe} -f -c {}", configs.join(" "))
    }
}

fn is_four_char_id(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn extract_json_str(content: &str, keys: &[&str]) -> Option<String> {
    for key in keys {
        let needle = format!("\"{key}\"");
        let mut rest = content;
        while let Some(pos) = rest.find(&needle) {
            rest = &rest[pos + needle.len()..];
            let trimmed = rest.trim_start();
            let Some(after_colon) = trimmed.strip_prefix(':') else { continue };
            let after_colon = after_colon.trim_start();
            let Some(after_quote) = after_colon.strip_prefix('"') else { continue };
            let Some(end) = after_quote.find('"') else { continue };
            let val = after_quote[..end].trim();
            if is_four_char_id(val) {
                return Some(val.to_ascii_uppercase());
            }
        }
    }
    None
}

fn resolve_platform_ids(
    root_dir: &Path,
    found: &FoundGame,
    am: &AmdaemonConfig,
) -> (String, String) {
    let profile = found.profile;
    let icf = crate::icf::read_icf_from_dirs(&found.game_dir, root_dir);

    let game_id = icf
        .as_ref()
        .map(|h| h.game_id.clone())
        .or_else(|| am.game_id.clone())
        .unwrap_or_else(|| profile.game_id.to_string());

    let platform_id = if let Some(hdr) = icf.as_ref().filter(|h| (1..=9).contains(&h.platform_gen)) {
        format!("{}{}", hdr.platform_prefix, hdr.platform_gen)
    } else if let Some(pid) = am.platform_id.as_ref() {
        pid.clone()
    } else if let Some(hdr) = icf.as_ref() {
        if profile.platform_id.starts_with(&hdr.platform_prefix) {
            profile.platform_id.to_string()
        } else {
            format!("{}0", hdr.platform_prefix)
        }
    } else {
        profile.platform_id.to_string()
    };

    (game_id, platform_id)
}

#[derive(Default)]
struct AmdaemonConfig {
    game_id: Option<String>,
    platform_id: Option<String>,
    io4_enable: Option<bool>,
    nfc_enable: Option<bool>,
    nfc_port: Option<u32>,
    nfc_high_baudrate: Option<bool>,
    vfd_port: Option<u32>,
}

fn read_amdaemon_config(game_dir: &Path) -> AmdaemonConfig {
    let mut cfg = AmdaemonConfig::default();
    for candidate in AMDAEMON_CONFIGS {
        let Ok(content) = std::fs::read_to_string(game_dir.join(candidate)) else {
            continue;
        };
        if let Some(v) = extract_json_str(&content, &["game_id", "gameId"]) {
            cfg.game_id = Some(v);
        }
        if let Some(v) = extract_json_str(&content, &["platform_id", "platformId"]) {
            cfg.platform_id = Some(v);
        }
        if let Some(usb_io) = extract_json_object(&content, "usb_io") {
            if let Some(v) = extract_json_bool(usb_io, "enable") {
                cfg.io4_enable = Some(v);
            }
        }
        if let Some(aime) = extract_json_object(&content, "aime") {
            if let Some(v) = extract_json_bool(aime, "enable") {
                cfg.nfc_enable = Some(v);
            }
            if let Some(v) = extract_json_bool(aime, "high_baudrate") {
                cfg.nfc_high_baudrate = Some(v);
            }
            if let Some(port) = extract_json_array(aime, "unit")
                .and_then(|arr| arr.get(1..))
                .and_then(|inner| extract_delimited(inner, b'{', b'}'))
                .and_then(|u0| extract_json_u32(u0, "port"))
            {
                cfg.nfc_port = Some(port);
            }
        }
        if let Some(emoney) = extract_json_object(&content, "emoney") {
            if let Some(v) = extract_json_u32(emoney, "display_port") {
                cfg.vfd_port = Some(v);
            }
        }
    }
    cfg
}

fn extract_delimited(s: &str, open: u8, close: u8) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut start = None;
    let mut depth = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            c if c == open => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            c if c == close && depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[start?..=i]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_json_value<'a>(obj: &'a str, key: &str) -> Option<&'a str> {
    let trimmed = obj.trim_start();
    let inner = trimmed.strip_prefix('{').unwrap_or(trimmed);
    let bytes = inner.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
                i += 1;
            }
            b'"' => {
                let str_start = i + 1;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        break;
                    }
                    i += 1;
                }
                let str_end = i;
                i += 1;
                if depth == 0 && inner.get(str_start..str_end) == Some(key) {
                    let rest = inner.get(i..)?.trim_start();
                    if let Some(after_colon) = rest.strip_prefix(':') {
                        return Some(after_colon.trim_start());
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn extract_json_object<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let val = find_json_value(json, key)?;
    if !val.starts_with('{') {
        return None;
    }
    extract_delimited(val, b'{', b'}')
}

fn extract_json_array<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let val = find_json_value(json, key)?;
    if !val.starts_with('[') {
        return None;
    }
    extract_delimited(val, b'[', b']')
}

fn extract_json_bool(json: &str, key: &str) -> Option<bool> {
    let val = find_json_value(json, key)?;
    for (lit, b) in [("true", true), ("false", false)] {
        if let Some(rest) = val.strip_prefix(lit) {
            if !rest.as_bytes().first().is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_') {
                return Some(b);
            }
        }
    }
    None
}

fn extract_json_u32(json: &str, key: &str) -> Option<u32> {
    let val = find_json_value(json, key)?;
    let digits_len = val.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    val[..digits_len].parse().ok()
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
    use std::sync::atomic::{AtomicU32, Ordering};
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
    fn detects_mai2_and_reads_amdaemon_json() {
        let dir = temp_dir("sdez");
        let pkg = dir.join("Package");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("Sinmai.exe"), b"").unwrap();
        std::fs::write(pkg.join("amdaemon.exe"), b"").unwrap();
        std::fs::write(
            pkg.join("config_common.json"),
            r#"{
                "usb_io": { "enable": false },
                "aime": {
                    "enable": true,
                    "unit": [ { "port": 3, "id": 1 } ],
                    "high_baudrate": false
                },
                "emoney": { "enable": false, "display_port": 7 }
            }"#,
        )
        .unwrap();
        std::fs::write(pkg.join("config_server.json"), b"{}").unwrap();
        std::fs::create_dir_all(pkg.join("amfs")).unwrap();
        std::fs::write(
            pkg.join("amfs").join("ICF1"),
            crate::icf::tests::make_test_icf(b"SDGA", b"ACA", 0),
        )
        .unwrap();

        let toml = detect_and_generate(&dir).expect("should detect Package/Sinmai.exe");
        let doc = TomlDoc::parse(&toml);
        assert_eq!(doc.get_str("platform.game_id", ""), "SDGA");
        assert_eq!(doc.get_str("platform.platform_id", ""), "ACA1");
        assert!(!doc.get_bool("plugin.emulate.protocol.io4.enable", true));
        assert!(doc.get_bool("plugin.emulate.protocol.nfc.enable", true));
        assert_eq!(doc.get_u32("plugin.emulate.transport.nfc.port", 0), 3);
        assert_eq!(doc.get_u32("plugin.emulate.transport.nfc.baud", 0), 38400);
        assert_eq!(doc.get_u32("plugin.emulate.transport.vfd.port", 0), 7);
        assert_eq!(
            doc.get_str("launch.daemon", ""),
            r"Package\amdaemon.exe -f -c Package\config_common.json Package\config_server.json"
        );
        assert!(doc.get_str("launch.game", "").starts_with(r"Package\Sinmai.exe"));
        assert!(!doc.get_bool("launch.game_hook", true));
        assert_eq!(doc.get_u32("launch.game_delay_ms", 0), 5000);
        assert_eq!(doc.get_str("plugin.emulate.transport.nusec.type", ""), "ioctl");

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn detects_subdir_extra_json_configs_and_json_platform_ids() {
        let dir = temp_dir("bin-chusan");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("ChusanApp.exe"), b"").unwrap();
        std::fs::write(bin.join("amdaemon.exe"), b"").unwrap();
        std::fs::write(
            bin.join("config_common.json"),
            r#"{"system": {"game_id": "SDGS", "platform_id": "ACA2"}}"#,
        )
        .unwrap();
        std::fs::write(bin.join("config_cvt.json"), b"{}").unwrap();
        std::fs::write(bin.join("config_hook.json"), b"{}").unwrap();

        let toml = detect_and_generate(&dir).expect("should detect bin/ChusanApp.exe");
        let doc = TomlDoc::parse(&toml);
        assert_eq!(doc.get_str("platform.game_id", ""), "SDGS");
        assert_eq!(doc.get_str("platform.platform_id", ""), "ACA2");
        assert_eq!(
            doc.get_str("launch.daemon", ""),
            r"bin\amdaemon.exe -f -c bin\config_common.json bin\config_cvt.json bin\config_hook.json"
        );
        assert_eq!(doc.get_str("launch.game", ""), r"bin\ChusanApp.exe");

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

        // 3. Partial file (only [dns], missing [platform]/[launch]/[plugin.emulate.*]) -> non-destructive completion.
        std::fs::write(&cfg, "[dns]\ndefault = \"my.custom.server\"\n").unwrap();
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::Completed);
        let doc = TomlDoc::load_file(&cfg).unwrap();
        assert_eq!(doc.get_str("dns.default", ""), "my.custom.server");
        assert_eq!(doc.get_str("platform.game_id", ""), "SDHD");
        assert!(doc.get_str("launch.game", "").starts_with("ChusanApp.exe"));
        assert_eq!(doc.get_str("plugin.emulate.transport.io4.type", ""), "hid");

        // 4. Disabled via [plugin.auto] enable = false -> never modifies partial file.
        std::fs::write(&cfg, "[plugin.auto]\nenable = false\n[dns]\ndefault = \"only.dns\"\n").unwrap();
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::NoOp);
        let doc = TomlDoc::load_file(&cfg).unwrap();
        assert!(doc.get("platform.game_id").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_missing_keys_inserts_into_existing_tables_and_appends_new_ones() {
        let existing = "[plugin.network_card]\nlisten = \"0.0.0.0:8765\"\n\n[dns]\ndefault = \"127.0.0.1\"\n";
        let entries = vec![
            ("plugin.network_card.hold_ms".to_string(), ConfigValue::Int(1000)),
            ("plugin.net_router.rules".to_string(), ConfigValue::Str("a=1\nb=2".to_string())),
            ("plugin.net_router.log".to_string(), ConfigValue::Bool(false)),
            ("plugin.net_router.sub.port".to_string(), ConfigValue::Int(8080)),
        ];
        let merged = merge_missing_keys_into_toml(existing, &entries).unwrap();
        // Should NOT create a duplicate `[plugin.network_card]` header.
        assert_eq!(merged.matches("[plugin.network_card]").count(), 1);
        let doc = TomlDoc::parse(&merged);
        assert_eq!(doc.get_str("plugin.network_card.listen", ""), "0.0.0.0:8765");
        assert_eq!(doc.get_u32("plugin.network_card.hold_ms", 0), 1000);
        assert_eq!(doc.get_str("plugin.net_router.rules", ""), "a=1\nb=2");
        assert!(!doc.get_bool("plugin.net_router.log", true));
        assert_eq!(doc.get_u32("plugin.net_router.sub.port", 0), 8080);
        assert_eq!(doc.get_str("dns.default", ""), "127.0.0.1");
    }

    #[test]
    fn auto_captures_visible_defaults_for_all_plugins_and_skips_hidden() {
        use crate::host::{make_host, Context};
        use bus::PluginOrder;
        use srs_plugin::Config;

        let dir = temp_dir("all-defaults");
        let cfg_path = dir.join("srs.toml");
        std::fs::write(
            &cfg_path,
            "[platform]\ngame_id = \"SDEZ\"\n\n[plugin.ext_demo]\nexisting = \"keep\"\n",
        )
        .unwrap();

        let bus: &'static Bus = Box::leak(Box::default());
        let doc = Arc::new(TomlDoc::load_file(&cfg_path).unwrap());
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, doc.clone(), "SDEZ")));

        use srs_plugin::{Import, OptionalHandle, ProvideHandle, ServiceHandle};

        let auto_p = bus.add_plugin_ordered("auto", "auto", PluginOrder::builtin(0, 0)).unwrap();
        let auto_host = unsafe {
            Host::from_raw(make_host(&auto_p, context, vec!["auto".into()], Vec::new()))
        };
        init_with_paths(auto_host, ProvideHandle(1), dir.clone(), cfg_path.clone()).unwrap();

        let cfg_p = bus.add_plugin_ordered("config", "config", PluginOrder::builtin(0, 1)).unwrap();
        let cfg_host = unsafe {
            Host::from_raw(make_host(&cfg_p, context, vec!["config".into()], vec!["auto".into()]))
        };
        crate::config::init_from_doc(cfg_host, ProvideHandle(1), Some(OptionalHandle(1)), doc)
            .unwrap();

        // Built-in plugin: visible keys ARE written; `.hidden()` keys are NOT written.
        let bi_p = bus.add_plugin_ordered("io4", "io4", PluginOrder::builtin(1, 0)).unwrap();
        let bi_host = unsafe {
            Host::from_raw(make_host(&bi_p, context, Vec::new(), vec!["config".into()]))
        };
        let bi_cfg = Config::new(bi_host.resolve(ServiceHandle(1)).unwrap())
            .unwrap()
            .plugin(bi_host.name());
        assert!(bi_cfg.section("keyboard").bool("enable", true));
        assert!(!bi_cfg.section("switch").hidden().bool("0.0.active_low", false));

        // External plugin: visible keys written, existing preserved, `.hidden()` skipped.
        let ext_p =
            bus.add_plugin_ordered("ext_demo", "ext_demo.dll", PluginOrder::external(0, 0)).unwrap();
        let ext_host = unsafe {
            Host::from_raw(make_host(&ext_p, context, Vec::new(), vec!["config".into()]))
        };
        let ext_cfg = Config::new(ext_host.resolve(ServiceHandle(1)).unwrap())
            .unwrap()
            .plugin(ext_host.name());
        assert_eq!(ext_cfg.string("existing", "ignored"), "keep");
        assert_eq!(ext_cfg.string("listen", "127.0.0.1:8765"), "127.0.0.1:8765");
        assert_eq!(ext_cfg.int("hold_ms", 1000), 1000);
        assert!(ext_cfg.section("adv").bool("fast", true));
        assert!(!ext_cfg.hidden().bool("debug_dump", false));

        flush_defaults(bus);

        let updated = std::fs::read_to_string(&cfg_path).unwrap();
        assert_eq!(updated.matches("[plugin.ext_demo]").count(), 1);
        let after = TomlDoc::parse(&updated);
        assert!(after.get_bool("plugin.io4.keyboard.enable", false));
        assert!(after.get("plugin.io4.switch.0.0.active_low").is_none());
        assert_eq!(after.get_str("plugin.ext_demo.existing", ""), "keep");
        assert_eq!(after.get_str("plugin.ext_demo.listen", ""), "127.0.0.1:8765");
        assert_eq!(after.get_u32("plugin.ext_demo.hold_ms", 0), 1000);
        assert!(after.get_bool("plugin.ext_demo.adv.fast", false));
        assert!(after.get("plugin.ext_demo.debug_dump").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
