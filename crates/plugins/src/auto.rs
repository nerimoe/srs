//! Built-in `auto` plugin (`provides = ["auto"]`, config section `[auto]`), which knows
//! the games and keeps `srs.toml` complete. When it starts:
//! - If `srs.toml` does not exist and the directory looks like a supported SEGA arcade title, it
//!   generates and writes a ready-to-run `srs.toml` using native game files (`amdaemon`'s
//!   `config_*.json` and game profile defaults).
//! - If `srs.toml` already exists (and `[auto] enable` is not `false`), it checks whether
//!   core sections (`[srs.platform]`, `[launch]`, `[devices.*]`) are missing and
//!   non-destructively appends only the missing sections without overwriting any user-edited keys.
//!   Files of older versions are brought up to date: `[plugin.<name>]` becomes `[<name>]`, and
//!   `[platform]`, `[keychip]` and the rest of srs itself become `[srs.platform]` and so on.
//!
//! srs reads the file again once plugins have started. Later, settings of plugins that are not in
//! the file yet are added with their defaults (`srs.defaults.missing`).
//!
//! Any external plugin declaring `provides = ["auto"]` replaces it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use srs_plugin::builtin::Srs;
use srs_plugin::{config, Ctx, Plugin, Result, Update};
use winhook::dprintf;
use winhook::toml::{TomlDoc, TomlValue};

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

config! {
    pub struct Settings {
        /// Whether to write to srs.toml at all
        #[hidden]
        write_file: bool = true,
    }
}

pub struct Auto;

impl Plugin for Auto {
    const NAME: &'static str = "auto";
    const PROVIDES: &'static [&'static str] = &["auto"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, _: Settings, srs: Srs) -> Result<Self> {
        ctx.provide("auto")?;
        if !allowed("AUTO") {
            return Ok(Self);
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let config_path = PathBuf::from(srs.config()?);
        let _ = ensure_config(&cwd, &config_path);
        srs.subscribe("srs.defaults.missing", move |data| {
            let _ = complete_plugin_defaults(&config_path, &decode_defaults(data));
        })?;
        Ok(Self)
    }

    /// It only does something when srs starts.
    fn update(&mut self, _: Ctx, _: Settings) -> Result<Update> {
        Ok(Update::Applied)
    }
}

/// A setting that is not in the config: key, value, and what it means.
type Default = (String, TomlValue, String);

fn decode_defaults(data: &[u8]) -> Vec<Default> {
    let Some(TomlValue::Array(items)) = TomlValue::decode(data) else {
        return Vec::new();
    };
    let decode = |item| match item {
        TomlValue::Array(parts) => match <[TomlValue; 3]>::try_from(parts) {
            Ok([TomlValue::Str(key), value, TomlValue::Str(doc)]) => Some((key, value, doc)),
            _ => None,
        },
        _ => None,
    };
    items.into_iter().filter_map(decode).collect()
}

/// Whether srs may touch `srs.toml`: `SRS_<name>` is unset or not `0`, `false` or `no`.
fn allowed(name: &str) -> bool {
    std::env::var(format!("SRS_{name}"))
        .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

/// Whether `[auto]` lets srs change the file it has.
fn may_change(doc: &TomlDoc) -> bool {
    doc.get_bool("auto.enable", true) && doc.get_bool("auto.write_file", true)
}

fn write(path: &Path, text: &str, what: &str) -> bool {
    match std::fs::write(path, text) {
        Ok(()) => {
            dprintf!("Auto: {what} {}\n", path.display());
            true
        }
        Err(e) => {
            dprintf!("Auto: failed to write {}: {e}\n", path.display());
            false
        }
    }
}

/// Non-destructively writes missing external-plugin default keys into an existing `srs.toml`.
pub fn complete_plugin_defaults(config_path: &Path, entries: &[Default]) -> AutoAction {
    if !allowed("AUTO_WRITE") || entries.is_empty() {
        return AutoAction::NoOp;
    }
    let Ok(existing) = std::fs::read_to_string(config_path) else {
        return AutoAction::NoOp;
    };
    let doc = TomlDoc::parse(&existing);
    if !may_change(&doc) {
        return AutoAction::NoOp;
    }
    let missing: Vec<Default> =
        entries.iter().filter(|(k, ..)| doc.get(k).is_none()).cloned().collect();
    let Some(merged) = merge_missing_keys_into_toml(&existing, &missing) else {
        return AutoAction::NoOp;
    };
    let what = format!("wrote {} default plugin key(s) to", missing.len());
    match write(config_path, &merged, &what) {
        true => AutoAction::Completed,
        false => AutoAction::NoOp,
    }
}

/// Merges missing dotted keys (`table.leaf`) into `existing` TOML without overwriting existing keys
/// or creating duplicate `[table]` headers. Returns `None` if nothing needed to be added.
pub fn merge_missing_keys_into_toml(existing: &str, entries: &[Default]) -> Option<String> {
    let mut table_order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (full_key, val, doc) in entries {
        let Some((table, leaf)) = full_key.rsplit_once('.') else {
            continue;
        };
        if table.is_empty() || leaf.is_empty() {
            continue;
        }
        if !grouped.contains_key(table) {
            table_order.push(table.to_string());
        }
        let lines = grouped.entry(table.to_string()).or_default();
        lines.extend(doc.lines().map(|line| format!("# {line}")));
        lines.push(format!("{leaf} = {}", toml_value(val)));
    }
    if table_order.is_empty() {
        return None;
    }

    let nl = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> =
        existing.lines().map(|l| l.trim_end_matches('\r').to_string()).collect();
    let mut append_tables: Vec<(String, Vec<String>)> = Vec::new();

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
            lines.splice(end_idx..end_idx, pairs);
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
        for line in pairs {
            out.push_str(&format!("{line}{nl}"));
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

fn toml_value(val: &TomlValue) -> String {
    match val {
        TomlValue::Bool(b) => b.to_string(),
        TomlValue::Int(n) => n.to_string(),
        TomlValue::Str(s) => toml_str(s),
        TomlValue::Array(items) => {
            format!("[{}]", items.iter().map(toml_value).collect::<Vec<_>>().join(", "))
        }
    }
}

/// A TOML string. Paths and commands are easier to read in single quotes, which leave `\` alone.
fn toml_str(s: &str) -> String {
    if !s.contains(['\'', '\n', '\r', '\t']) && (s.contains('\\') || s.contains('"')) {
        return format!("'{s}'");
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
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
    out.push('"');
    out
}

/// Checks `config_path` against `dir`:
/// - Missing file -> generates a full default `srs.toml` if `dir` is a recognized game directory.
/// - Existing file -> respects `[auto] enable` / `write_file`; if core sections are missing,
///   appends only the missing sections non-destructively.
pub fn ensure_config(dir: &Path, config_path: &Path) -> AutoAction {
    if !config_path.exists() {
        let Some(toml) = detect_and_generate(dir) else {
            return AutoAction::NoOp;
        };
        if allowed("AUTO_WRITE") {
            if let Some(parent) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let _ = std::fs::create_dir_all(parent);
            }
            if !write(config_path, &toml, "generated") {
                return AutoAction::NoOp;
            }
        }
        return AutoAction::Generated;
    }

    let Ok(mut existing) = std::fs::read_to_string(config_path) else {
        return AutoAction::NoOp;
    };
    let mut doc = TomlDoc::parse(&existing);
    if !may_change(&doc) {
        return AutoAction::NoOp;
    }
    let mut action = AutoAction::NoOp;
    if let Some(moved) = update_tables(&existing) {
        if allowed("AUTO_WRITE") && !write(config_path, &moved, "brought up to date") {
            return AutoAction::NoOp;
        }
        (existing, doc, action) = (moved.clone(), TomlDoc::parse(&moved), AutoAction::Completed);
    }
    let Some(found) = find_game_dir(dir) else {
        return action;
    };
    let patch: String = core_sections(dir, &found)
        .into_iter()
        .filter(|(keys, _)| keys.iter().all(|key| doc.get(key).is_none()))
        .map(|(_, section)| section)
        .collect();
    if patch.is_empty() {
        return action;
    }

    if allowed("AUTO_WRITE") {
        let sep = if existing.ends_with('\n') { "\n" } else { "\n\n" };
        let merged =
            format!("{existing}{sep}# Core sections completed by srs `auto` plugin\n{patch}");
        if !write(config_path, &merged, "completed missing core sections in") {
            return AutoAction::NoOp;
        }
    }
    AutoAction::Completed
}

/// Tables of srs itself before they were in `[srs.*]`.
const OLD_CORE: &[&str] =
    &["platform", "keychip", "vfs", "dns", "netenv", "pcbid", "system", "clock"];

/// Brings a file of an older version up to date: `[plugin.<name>]` is `[<name>]`, and the tables of
/// srs itself are in `[srs.*]`. `None` if there is nothing to change.
fn update_tables(existing: &str) -> Option<String> {
    let lines: Vec<&str> = existing.split_inclusive('\n').collect();
    let table = |line: &str| {
        let s = strip_toml_comment(line);
        let name = s.strip_prefix('[')?.strip_suffix(']')?;
        (!name.starts_with('[')).then(|| name.trim().to_string())
    };
    if lines.iter().filter_map(|line| table(line)).any(|t| crate::config::is_core(&t)) {
        return None;
    }
    let renamed = |name: &str| -> Option<String> {
        if let Some(plugin) = name.strip_prefix("plugin.") {
            return Some(plugin.to_string());
        }
        let first = name.split('.').next().unwrap_or(name);
        OLD_CORE.contains(&first).then(|| format!("srs.{name}"))
    };
    let mut changed = false;
    let mut out = String::with_capacity(existing.len() + 64);
    for line in lines {
        match table(line).and_then(|name| Some((renamed(&name)?, name))) {
            Some((new, old)) => {
                changed = true;
                out.push_str(&line.replacen(&old, &new, 1));
            }
            None => out.push_str(line),
        }
    }
    changed.then_some(out)
}

/// What srs needs to run the game, each with the keys that tell whether `srs.toml` has it already.
fn core_sections(root_dir: &Path, found: &FoundGame) -> Vec<(&'static [&'static str], String)> {
    let profile = found.profile;
    let am = read_amdaemon_config(&found.game_dir);
    let (game_id, platform_id) = resolve_platform_ids(root_dir, found, &am);
    let mut sections: Vec<(&'static [&'static str], String)> = Vec::new();

    sections.push((
        &["srs.platform.game_id"],
        format!(
            "[srs.platform]\ngame_id = {}\nplatform_id = {}\n\n",
            toml_str(&game_id),
            toml_str(&platform_id)
        ),
    ));

    let mut launch = String::from("[launch]\n");
    let game_exe = join_rel(found.rel_prefix, profile.exe);
    let game = match profile.game_args {
        "" => game_exe,
        args => format!("{game_exe} {args}"),
    };
    if exists_ci(&found.game_dir, "amdaemon.exe") {
        let daemon = build_amdaemon_cmd(&found.game_dir, found.rel_prefix);
        launch += &format!("daemon = {}\ngame = {}\n", toml_str(&daemon), toml_str(&game));
        launch += &format!(
            "game_hook = false\ngame_delay_ms = {}\ngame_new_console = true\n",
            profile.game_delay_ms
        );
    } else {
        launch += &format!("game = {}\n", toml_str(&game));
    }
    sections.push((&["launch.daemon", "launch.game"], launch + "\n"));

    let mut io4 = String::from("[devices.io4]\ntype = \"hid\"\npath = '$io4\\vid_0ca3'\n\n");
    if am.io4_enable == Some(false) {
        io4 += "[emulate.io4]\nenable = false\n\n";
    }
    sections.push((&["devices.io4.type"], io4));

    let nfc_port = am.nfc_port.unwrap_or(profile.nfc_port);
    let nfc_baud = if am.nfc_high_baudrate.unwrap_or(true) { 115200 } else { 38400 };
    let mut nfc =
        format!("[devices.nfc]\ntype = \"serial\"\nport = {nfc_port}\nbaud = {nfc_baud}\n\n");
    if am.nfc_enable == Some(false) {
        nfc += "[emulate.nfc]\nenable = false\n\n";
    }
    sections.push((&["devices.nfc.type"], nfc));

    if !profile.led_ports.is_empty() {
        let leds = profile.led_ports.iter().enumerate().map(|(i, port)| {
            format!("[devices.led15070.{i}]\ntype = \"serial\"\nport = {port}\nthrottle_async_read = true\n\n")
        });
        sections.push((&["devices.led15070.0.type"], leds.collect()));
    }

    let vfd_port = am.vfd_port.unwrap_or(profile.vfd_port);
    sections.push((
        &["devices.vfd.type"],
        format!("[devices.vfd]\ntype = \"serial\"\nport = {vfd_port}\n\n"),
    ));
    sections.push((
        &["devices.nusec.type"],
        "[devices.nusec]\ntype = \"ioctl\"\npath = '\\??\\FddDriver'\n\n".into(),
    ));
    sections.push((
        &["devices.hwmon.type"],
        "[devices.hwmon]\ntype = \"ioctl\"\npath = '\\\\.\\sghwmonitor'\n\n".into(),
    ));
    sections.push((&["devices.net.type"], "[devices.net]\ntype = \"net\"\n\n".into()));
    sections.push((
        &["srs.vfs.amfs"],
        "[srs.vfs]\nenable = true\namfs = \"amfs\"\noption = \"option\"\nappdata = \"appdata\"\n\n"
            .into(),
    ));
    sections
}

/// Inspects `dir` for known SEGA arcade game files and generates a default `srs.toml`.
/// Returns `None` if `dir` does not look like a recognized game directory.
pub fn detect_and_generate(dir: &Path) -> Option<String> {
    let found = find_game_dir(dir)?;
    let mut out = format!(
        "# Generated by the `auto` plugin of srs for {}\n#\n# [srs.*] are the settings of srs \
         itself. Every other section is a plugin, built in or not:\n# turn it off with `enable = \
         false`, replace it, or run it twice.\n\n",
        found.profile.exe
    );
    out.extend(core_sections(dir, &found).into_iter().map(|(_, section)| section));
    out.push_str(
        "[srs.keychip]\nenable = true\nid = \"A69E-01A88888888\"\nsubnet = \"192.168.100.0\"\nregion = 1\nsystem_flag = 0x64\n\n",
    );
    out.push_str("[srs.dns]\ndefault = \"127.0.0.1\"\n\n");
    out.push_str("[srs.netenv]\nenable = true\naddr_suffix = 11\nrouter_suffix = 254\n\n");
    out.push_str("[srs.system]\nenable = true\nfreeplay = false\ndipsw1 = true\n\n");
    out.push_str("[srs.clock]\ntimezone = true\ntimewarp = false\nwriteable = false\n");
    Some(out)
}

fn exists_ci(dir: &Path, filename: &str) -> bool {
    if dir.join(filename).exists() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(filename))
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

    let platform_id = if let Some(hdr) = icf.as_ref().filter(|h| (1..=9).contains(&h.platform_gen))
    {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use winhook::toml::TomlDoc;

    static TMP_SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("srs-auto-test-{tag}-{}-{n}", std::process::id()));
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
        assert_eq!(doc.get_str("srs.platform.game_id", ""), "SDGA");
        assert_eq!(doc.get_str("srs.platform.platform_id", ""), "ACA1");
        assert!(!doc.get_bool("emulate.io4.enable", true));
        assert!(doc.get_bool("emulate.nfc.enable", true));
        assert_eq!(doc.get_u32("devices.nfc.port", 0), 3);
        assert_eq!(doc.get_u32("devices.nfc.baud", 0), 38400);
        assert_eq!(doc.get_u32("devices.vfd.port", 0), 7);
        assert_eq!(
            doc.get_str("launch.daemon", ""),
            r"Package\amdaemon.exe -f -c Package\config_common.json Package\config_server.json"
        );
        assert!(doc.get_str("launch.game", "").starts_with(r"Package\Sinmai.exe"));
        assert!(!doc.get_bool("launch.game_hook", true));
        assert_eq!(doc.get_u32("launch.game_delay_ms", 0), 5000);
        assert_eq!(doc.get_str("devices.nusec.type", ""), "ioctl");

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
        assert_eq!(doc.get_str("srs.platform.game_id", ""), "SDGS");
        assert_eq!(doc.get_str("srs.platform.platform_id", ""), "ACA2");
        assert_eq!(
            doc.get_str("launch.daemon", ""),
            r"bin\amdaemon.exe -f -c bin\config_common.json bin\config_cvt.json bin\config_hook.json"
        );
        assert_eq!(doc.get_str("launch.game", ""), r"bin\ChusanApp.exe");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_files_are_brought_up_to_date() {
        let old = "[platform]\ngame_id = 'SDEZ'\n\n[launch] # mine\r\ngame = 'a.exe'\n\
                   [plugin.emulate.nfc.card_file]\nenable = false\n[keychip]\nid = 'x'\n";
        let new = update_tables(old).unwrap();
        let doc = TomlDoc::parse(&new);
        assert_eq!(doc.get_str("srs.platform.game_id", ""), "SDEZ");
        assert_eq!(doc.get_str("srs.keychip.id", ""), "x");
        assert_eq!(doc.get_str("launch.game", ""), "a.exe");
        assert!(!doc.get_bool("emulate.nfc.card_file.enable", true));
        assert!(new.contains("[launch] # mine\r\n"));
        assert_eq!(update_tables(&new), None);
        assert_eq!(update_tables("[launch]\ngame = 'a.exe'\n"), None);
    }

    #[test]
    fn strings_keep_every_character() {
        for text in [
            "SDEZ",
            r"bin\amdaemon.exe -f",
            r"D:\Games\Maimai's\Sinmai.exe",
            "a\"b",
            "tab\there",
            "",
        ] {
            let doc = TomlDoc::parse(&format!("key = {}", toml_str(text)));
            assert_eq!(doc.get_str("key", "?"), text);
        }
        assert_eq!(toml_str(r"bin\a.exe"), r"'bin\a.exe'");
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
        assert_eq!(doc.get_str("srs.platform.game_id", ""), "SDHD");

        // 2. Complete file -> NoOp.
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::NoOp);

        // 3. Partial file (only [dns], missing [platform]/[launch]/[devices.*]) -> non-destructive completion.
        std::fs::write(&cfg, "[srs.dns]\ndefault = \"my.custom.server\"\n").unwrap();
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::Completed);
        let doc = TomlDoc::load_file(&cfg).unwrap();
        assert_eq!(doc.get_str("srs.dns.default", ""), "my.custom.server");
        assert_eq!(doc.get_str("srs.platform.game_id", ""), "SDHD");
        assert!(doc.get_str("launch.game", "").starts_with("ChusanApp.exe"));
        assert_eq!(doc.get_str("devices.io4.type", ""), "hid");

        // 4. Disabled via [auto] enable = false -> never modifies partial file.
        std::fs::write(&cfg, "[auto]\nenable = false\n[srs.dns]\ndefault = \"only.dns\"\n")
            .unwrap();
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::NoOp);
        let doc = TomlDoc::load_file(&cfg).unwrap();
        assert!(doc.get("srs.platform.game_id").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_missing_keys_inserts_into_existing_tables_and_appends_new_ones() {
        let existing =
            "[network_card]\nlisten = \"0.0.0.0:8765\"\n\n[srs.dns]\ndefault = \"127.0.0.1\"\n";
        let entries = vec![
            (
                "network_card.hold_ms".to_string(),
                TomlValue::Int(1000),
                "How long\nit stays".to_string(),
            ),
            ("net_router.rules".to_string(), TomlValue::Str("a=1\nb=2".to_string()), String::new()),
            ("net_router.log".to_string(), TomlValue::Bool(false), String::new()),
            ("net_router.sub.port".to_string(), TomlValue::Int(8080), String::new()),
        ];
        let merged = merge_missing_keys_into_toml(existing, &entries).unwrap();
        // Should NOT create a duplicate `[network_card]` header.
        assert_eq!(merged.matches("[network_card]").count(), 1);
        let doc = TomlDoc::parse(&merged);
        assert_eq!(doc.get_str("network_card.listen", ""), "0.0.0.0:8765");
        assert_eq!(doc.get_u32("network_card.hold_ms", 0), 1000);
        assert_eq!(doc.get_str("net_router.rules", ""), "a=1\nb=2");
        assert!(!doc.get_bool("net_router.log", true));
        assert_eq!(doc.get_u32("net_router.sub.port", 0), 8080);
        assert_eq!(doc.get_str("srs.dns.default", ""), "127.0.0.1");
    }
}
