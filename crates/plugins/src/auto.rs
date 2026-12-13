//! Built-in `auto` plugin (`provides = ["auto"]`, config section `[auto]`), which knows
//! the games and keeps `srs.toml` complete. When it starts:
//! - If `srs.toml` does not exist and the directory looks like a supported SEGA arcade title, it
//!   generates and writes a ready-to-run `srs.toml` using native game files (`amdaemon`'s
//!   `config_*.json` and game profile defaults).
//! - If `srs.toml` already exists (and `[auto] enable` is not `false`), it checks whether
//!   core sections (`[srs.platform]`, `[launch]`, `[devices.*]`) are missing and
//!   non-destructively appends only the missing sections without overwriting any user-edited keys.
//!
//! srs reads the file again once plugins have started. Then, whenever srs starts, `auto` writes the
//! file again as plugins declare their settings (`srs.settings.declared`): in their order, with what
//! they say about them in the language of the config, and with defaults for what is missing. What
//! is set stays, and so do settings that no running plugin declares, along with their comments.
//!
//! Any external plugin declaring `provides = ["auto"]` replaces it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use srs_plugin::builtin::Srs;

use crate::segatools;
use srs_plugin::{config, Ctx, Plugin, Result, Update};
use winhook::dprintf;
use winhook::toml::{TomlDoc, TomlValue};

struct GameProfile {
    exe: &'static str,
    game_id: &'static str,
    platform_id: &'static str,
    game_args: &'static str,
    /// The kind of light board, `led15070` or `led15093`, and where they are.
    led_board: &'static str,
    led_ports: &'static [u32],
    /// The plugin that plays it with the keyboard.
    keyboard: &'static str,
    /// Where the slider is, 0 for none.
    slider_port: u32,
    game_delay_ms: u32,
    /// Whether the game talks to devices itself, too, and so needs srs as well as amdaemon.
    game_hook: bool,
    /// What `[amdaemon.override]` changes for the game to run outside a shop.
    amdaemon_changes: &'static [(&'static str, Change)],
}

/// A value of `[amdaemon.override]`.
#[derive(Clone, Copy)]
enum Change {
    Text(&'static str),
    Flag(bool),
}

/// CHUNITHM 2.55 authenticates in a way that servers outside SEGA don't know, unless told to use
/// the old one, which also needs the AWS signature off. Its e-money needs a reader that srs has
/// no answer for yet. Accounting and the ABaaS log go to SEGA, which such servers are not.
const CHUSAN_CHANGES: &[(&str, Change)] = &[
    ("allnet_auth.type", Change::Text("1.0")),
    ("net_delivery.use_aws_signature", Change::Flag(false)),
    ("emoney.enable", Change::Flag(false)),
    ("allnet_accounting.enable", Change::Flag(false)),
    ("abaas_log.enable", Change::Flag(false)),
];

const PROFILES: &[GameProfile] = &[
    GameProfile {
        exe: "Sinmai.exe",
        game_id: "SDEZ",
        platform_id: "ACA1",
        game_args: "-screen-fullscreen 0 -popupwindow -screen-width 1080 -screen-height 960",
        led_board: "led15070",
        led_ports: &[21, 23],
        keyboard: "keyboard.mai2",
        slider_port: 0,
        game_delay_ms: 5000,
        game_hook: false,
        amdaemon_changes: &[],
    },
    GameProfile {
        exe: "ChusanApp.exe",
        game_id: "SDHD",
        platform_id: "ACA2",
        game_args: "",
        led_board: "led15093",
        led_ports: &[20, 21],
        keyboard: "keyboard.chusan",
        slider_port: 1,
        game_delay_ms: 5000,
        game_hook: true,
        amdaemon_changes: CHUSAN_CHANGES,
    },
    GameProfile {
        exe: "chuniApp.exe",
        game_id: "SDBT",
        platform_id: "ACA1",
        game_args: "",
        led_board: "led15070",
        led_ports: &[],
        keyboard: "keyboard.chuni",
        slider_port: 0,
        game_delay_ms: 5000,
        game_hook: true,
        amdaemon_changes: &[],
    },
    GameProfile {
        exe: "mu3.exe",
        game_id: "SDDT",
        platform_id: "ACA1",
        game_args: "",
        led_board: "led15070",
        led_ports: &[20, 21],
        keyboard: "keyboard.mu3",
        slider_port: 0,
        game_delay_ms: 5000,
        game_hook: false,
        amdaemon_changes: &[],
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
        let import = (!config_path.exists()).then(|| import_segatools(&cwd)).flatten();
        let generated = ensure_config(&cwd, &config_path) == AutoAction::Generated;
        let import = import.filter(|_| generated);
        srs.subscribe("srs.settings.declared", move |data| {
            let declared = Declared::decode(data);
            let lang = srs.language().unwrap_or_default();
            let note = import.as_ref().map(|import| import.note(&lang));
            let _ = refresh(&config_path, &declared, &lang, note.as_deref());
        })?;
        Ok(Self)
    }

    /// It only does something when srs starts.
    fn update(&mut self, _: Ctx, _: Settings) -> Result<Update> {
        Ok(Update::Applied)
    }
}

/// A setting: key, value, and what it means.
type Default = (String, TomlValue, String);

/// What running plugins say about their settings, see `srs.settings.declared`.
#[derive(Default)]
pub struct Declared {
    settings: Vec<Default>,
    /// What users read about a table, by table.
    sections: BTreeMap<String, String>,
}

impl Declared {
    fn decode(data: &[u8]) -> Self {
        let mut declared = Self::default();
        let Some(TomlValue::Array(items)) = TomlValue::decode(data) else {
            return declared;
        };
        for item in items {
            let TomlValue::Array(parts) = item else { continue };
            match <[TomlValue; 3]>::try_from(parts) {
                Ok([TomlValue::Str(key), value, TomlValue::Str(doc)]) => {
                    declared.settings.push((key, value, doc))
                }
                Ok(_) => {}
                Err(parts) => {
                    if let Ok([TomlValue::Str(table), TomlValue::Str(doc)]) =
                        <[_; 2]>::try_from(parts)
                    {
                        declared.sections.insert(table, doc);
                    }
                }
            }
        }
        declared
    }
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

/// Comments in a file, by what they are above.
#[derive(Default)]
struct Comments {
    /// At the top, but for what srs writes there.
    top: Vec<String>,
    keys: BTreeMap<String, String>,
    tables: BTreeMap<String, String>,
}

impl Comments {
    /// `None` if there is a setting that `doc` has not understood, so that the file must stay as it
    /// is.
    fn of(text: &str, doc: &TomlDoc) -> Option<Self> {
        let ours: Vec<String> = ["en", "zh", "ja"]
            .iter()
            .flat_map(|lang| header(lang).lines().map(str::to_string).collect::<Vec<_>>())
            .collect();
        let mut comments = Self::default();
        let (mut table, mut pending, mut depth) = (None::<String>, Vec::<String>::new(), 0i32);
        for line in text.lines() {
            let trimmed = line.trim();
            if depth > 0 {
                depth += brackets(trimmed);
                continue;
            }
            if trimmed.starts_with('#') {
                pending.push(trimmed.to_string());
            } else if trimmed.is_empty() {
                if table.is_none() {
                    comments.top.extend(pending.drain(..).filter(|l| !ours.contains(l)));
                }
                pending.clear();
            } else if let Some(name) = table_name(trimmed) {
                if table.is_none() {
                    comments.top.retain(|l| !ours.contains(l));
                }
                let block = std::mem::take(&mut pending).join("\n");
                comments.tables.insert(name.clone(), block);
                table = Some(name);
            } else if let Some((key, value)) = trimmed.split_once('=') {
                let key = key.trim();
                let full = table.as_ref().map_or(key.to_string(), |t| format!("{t}.{key}"));
                doc.peek(&full)?;
                depth = brackets(value.split('#').next().unwrap_or(""));
                comments.keys.insert(full, std::mem::take(&mut pending).join("\n"));
            } else {
                return None;
            }
        }
        Some(comments)
    }
}

/// How many more `[` than `]` there are, which says that a list goes on in the next line.
fn brackets(text: &str) -> i32 {
    text.chars()
        .map(|c| match c {
            '[' => 1,
            ']' => -1,
            _ => 0,
        })
        .sum()
}

/// Writes the file again with everything that running plugins declare: in their order, with what
/// they say about it in `lang`, and what is set or else the default. What no running plugin
/// declares stays with its comments, next to what is most alike. `note` goes to the top.
fn refresh(config_path: &Path, declared: &Declared, lang: &str, note: Option<&str>) -> AutoAction {
    if !allowed("AUTO_WRITE") || declared.settings.is_empty() {
        return AutoAction::NoOp;
    }
    let Ok(existing) = std::fs::read_to_string(config_path) else {
        return AutoAction::NoOp;
    };
    let doc = TomlDoc::parse(&existing);
    if !may_change(&doc) {
        return AutoAction::NoOp;
    }
    let Some(comments) = Comments::of(&existing, &doc) else {
        dprintf!(
            "Auto: {} has what srs does not understand, so it stays as it is\n",
            config_path.display()
        );
        return AutoAction::NoOp;
    };
    let mut entries: Vec<Default> = declared
        .settings
        .iter()
        .map(|(key, value, comment)| {
            let value = doc.peek(key).cloned().unwrap_or_else(|| value.clone());
            (key.clone(), value, comment.clone())
        })
        .collect();
    let others =
        doc.keys_with_prefix("").into_iter().filter(|key| !entries.iter().any(|e| &e.0 == key));
    let others: Vec<Default> = others
        .map(|key| {
            let comment = comments.keys.get(key).map(|c| uncomment(c)).unwrap_or_default();
            (key.to_string(), doc.peek(key).cloned().expect("listed"), comment)
        })
        .collect();
    for other in others {
        let alike = |(key, ..): &Default| {
            key.split('.').zip(other.0.split('.')).take_while(|(a, b)| a == b).count()
        };
        let best = entries.iter().map(alike).max().unwrap_or(0);
        let at = entries.iter().rposition(|e| alike(e) == best).map_or(entries.len(), |at| at + 1);
        entries.insert(at, other);
    }
    let mut sections = declared.sections.clone();
    for (table, comment) in &comments.tables {
        if !sections.contains_key(table) && !comment.is_empty() {
            sections.insert(table.clone(), uncomment(comment));
        }
    }
    let mut top = header(lang);
    let mut extra: Vec<String> = note
        .into_iter()
        .flat_map(|n| n.lines())
        .map(|l| format!("# {l}").trim_end().to_string())
        .collect();
    for line in &comments.top {
        if !extra.contains(line) {
            extra.push(line.clone());
        }
    }
    if !extra.is_empty() {
        top.push('\n');
        top.extend(extra.iter().map(|line| format!("{line}\n")));
    }
    let Some(text) = merge_missing_keys_into_toml(&top, &entries, &sections) else {
        return AutoAction::NoOp;
    };
    let nl = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    let text = text.replace("\r\n", "\n").replace('\n', nl);
    if text == existing {
        return AutoAction::NoOp;
    }
    match write(config_path, &text, "brought the settings and what they mean up to date in") {
        true => AutoAction::Completed,
        false => AutoAction::NoOp,
    }
}

/// A comment block without its `#`.
fn uncomment(block: &str) -> String {
    let line = |l: &str| {
        let l = l.trim_start_matches('#');
        l.strip_prefix(' ').unwrap_or(l).to_string()
    };
    block.lines().map(line).collect::<Vec<_>>().join("\n")
}

/// What a generated file starts with: what it is, and what to change for what people usually want.
fn header(lang: &str) -> String {
    let text = match lang {
        "zh" => "由 srs 的 auto 插件生成。

[srs.*] 是 srs 本身的设置，其余每一段都是一个插件（内置或第三方都一样）：
可以用 enable = false 关掉，也可以换成别的插件。插件的设置改完立即生效，[srs.*] 要重启游戏。

常见情况
- 用键盘玩：保持默认即可。按键在 [keyboard.<游戏>]，如 [keyboard.chusan]。
- 刷卡：按住刷卡键（默认 Enter），读卡器上就是卡号文件里的卡，见 [emulate.nfc.card_file]。
- 读卡器有 srs 插件或 aimeio DLL：把它放进 srs_plugins 文件夹，其余保持默认。
- 读卡器能直接和游戏通信（官方读卡器或兼容的）：在 [devices.nfc] 写 enable = false。
- 使用真实的 IO4 板或兼容板：在 [devices.io4] 写 enable = false。
- 连接服务器：在 [srs.dns] 的 default 填服务器地址；服务器给了序列号的话，填进 [srs.keychip] 的 id。
- 不让 srs 启动游戏：在 [launch] 写 enable = false。",
        "ja" => "srs の auto プラグインが生成しました。

[srs.*] は srs 本体の設定です。それ以外の各セクションはプラグインで（内蔵も外部も同じ）、
enable = false で無効にしたり、別のプラグインに置き換えたりできます。プラグインの設定は変更するとすぐ反映され、[srs.*] はゲームの再起動が必要です。

よくある使い方
- キーボードで遊ぶ：そのままで大丈夫です。キーは [keyboard.<ゲーム>]（[keyboard.chusan] など）にあります。
- カードをかざす：スキャンキー（初期設定は Enter）を押している間、カードファイルのカードがリーダーに置かれます。[emulate.nfc.card_file] を参照。
- カードリーダーに srs のプラグインか aimeio DLL がある：srs_plugins フォルダーに入れ、ほかはそのままにします。
- カードリーダーがそれ自体でゲームと通信できる（純正品か互換品）：[devices.nfc] に enable = false と書きます。
- 本物の IO4 ボードか互換ボードを使う：[devices.io4] に enable = false と書きます。
- サーバーにつなぐ：[srs.dns] の default にサーバーのアドレスを書きます。シリアル番号をもらった場合は [srs.keychip] の id に書きます。
- srs にゲームを起動させない：[launch] に enable = false と書きます。",
        _ => "Generated by the auto plugin of srs.

[srs.*] are the settings of srs itself. Every other section is a plugin, built in or not:
turn it off with enable = false, or replace it with another one. Settings of plugins apply at once, those of [srs.*] when the game starts again.

What people usually want
- Play with the keyboard: nothing to change. The keys are in [keyboard.<game>], such as [keyboard.chusan].
- Scan a card: while the scan key (Enter) is held, the card of the card files is on the reader, see [emulate.nfc.card_file].
- A card reader that comes with a plugin for srs or an aimeio DLL: put it into the srs_plugins folder, and change nothing else.
- A card reader that talks to the game by itself (an original one, or one that works like it): write enable = false in [devices.nfc].
- A real IO4 board, or one that works like it: write enable = false in [devices.io4].
- Go online: put the address of the server into default of [srs.dns], and the serial number it gave you, if any, into id of [srs.keychip].
- Start the game yourself: write enable = false in [launch].",
    };
    text.lines().map(|line| format!("# {line}").trim_end().to_string() + "\n").collect()
}

/// Merges missing dotted keys (`table.leaf`) into `existing` TOML without overwriting existing keys
/// or creating duplicate `[table]` headers. New tables get what `sections` say about them and about
/// the tables they are in. Returns `None` if nothing needed to be added.
pub fn merge_missing_keys_into_toml(
    existing: &str,
    entries: &[Default],
    sections: &BTreeMap<String, String>,
) -> Option<String> {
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
        if !doc.is_empty() && !lines.is_empty() {
            lines.push(String::new());
        }
        lines.extend(doc.lines().map(|line| format!("# {line}").trim_end().to_string()));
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
    // Sections that have a table already, or that have been told about, are not told about again.
    let mut told: Vec<String> = lines.iter().filter_map(|line| table_name(line)).collect();
    for (table, pairs) in append_tables {
        if !out.is_empty() && !out.ends_with(&format!("{nl}{nl}")) {
            out.push_str(nl);
        }
        let parts: Vec<&str> = table.split('.').collect();
        for n in 1..=parts.len() {
            let section = parts[..n].join(".");
            if told.contains(&section) {
                continue;
            }
            if let Some(comment) = sections.get(&section).filter(|c| !c.is_empty()) {
                for line in comment.lines() {
                    out.push_str(format!("# {line}").trim_end());
                    out.push_str(nl);
                }
                // What a table is in stands apart from what the table is.
                if n < parts.len() {
                    out.push_str(nl);
                }
                told.push(section);
            }
        }
        told.push(table.clone());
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

/// The table that `line` starts, if it does.
fn table_name(line: &str) -> Option<String> {
    let s = strip_toml_comment(line);
    let name = s.strip_prefix('[')?.strip_suffix(']')?;
    (!name.starts_with('[')).then(|| name.trim().to_string())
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

    let Ok(existing) = std::fs::read_to_string(config_path) else {
        return AutoAction::NoOp;
    };
    let doc = TomlDoc::parse(&existing);
    if !may_change(&doc) {
        return AutoAction::NoOp;
    }
    let Some(found) = find_game_dir(dir) else {
        return AutoAction::NoOp;
    };
    let missing: Vec<Default> = detected(dir, &found)
        .into_iter()
        .filter(|(keys, _)| keys.iter().all(|key| doc.get(key).is_none()))
        .flat_map(|(_, entries)| entries)
        .collect();
    let Some(merged) = merge_missing_keys_into_toml(&existing, &missing, &BTreeMap::new()) else {
        return AutoAction::NoOp;
    };
    if allowed("AUTO_WRITE") && !write(config_path, &merged, "completed") {
        return AutoAction::NoOp;
    }
    AutoAction::Completed
}

/// What only a look at the game tells, grouped with the keys that say whether `srs.toml` has it
/// already. Everything else comes from what plugins declare.
fn detected(root_dir: &Path, found: &FoundGame) -> Vec<(&'static [&'static str], Vec<Default>)> {
    let profile = found.profile;
    let am = read_amdaemon_config(&found.game_dir);
    let (game_id, platform_id) = resolve_platform_ids(root_dir, found, &am);
    let entry = |key: &str, value: TomlValue| (key.to_string(), value, String::new());
    let text = |key: &str, value: &str| entry(key, TomlValue::Str(value.to_string()));
    let flag = |key: &str, value: bool| entry(key, TomlValue::Bool(value));
    let number = |key: &str, value: u32| entry(key, TomlValue::Int(value.into()));
    let mut all: Vec<(&'static [&'static str], Vec<Default>)> = Vec::new();

    all.push((
        &["srs.platform.game_id"],
        vec![
            text("srs.platform.game_id", &game_id),
            text("srs.platform.platform_id", &platform_id),
        ],
    ));

    let game_exe = join_rel(found.rel_prefix, profile.exe);
    let game = match profile.game_args {
        "" => game_exe,
        args => format!("{game_exe} {args}"),
    };
    let has_amdaemon = exists_ci(&found.game_dir, "amdaemon.exe");
    let launch = match has_amdaemon {
        true => vec![
            text("launch.game", &game),
            flag("launch.game_hook", profile.game_hook),
            number("launch.game_delay_ms", profile.game_delay_ms),
            flag("launch.game_new_console", true),
        ],
        false => vec![text("launch.game", &game)],
    };
    all.push((&["launch.daemon", "launch.game"], launch));
    if has_amdaemon {
        let configs = amdaemon_configs(&found.game_dir, found.rel_prefix);
        let configs = TomlValue::Array(configs.into_iter().map(TomlValue::Str).collect());
        let mut amdaemon = vec![
            text("amdaemon.path", &join_rel(found.rel_prefix, "amdaemon.exe")),
            entry("amdaemon.configs", configs),
        ];
        // Together with the rest, so that a change the user takes away stays away.
        amdaemon.extend(profile.amdaemon_changes.iter().map(|(key, change)| {
            let key = format!("amdaemon.override.{key}");
            match change {
                Change::Text(value) => text(&key, value),
                Change::Flag(value) => flag(&key, *value),
            }
        }));
        all.push((&["amdaemon.path"], amdaemon));
    }

    if am.io4_enable == Some(false) {
        all.push((&["emulate.io4.enable"], vec![flag("emulate.io4.enable", false)]));
    }
    if am.nfc_enable == Some(false) {
        all.push((&["emulate.nfc.enable"], vec![flag("emulate.nfc.enable", false)]));
    }
    if let Some(port) = am.nfc_port {
        all.push((&["devices.nfc.port"], vec![number("devices.nfc.port", port)]));
    }
    if let Some(high) = am.nfc_high_baudrate {
        let baud = if high { 115200 } else { 38400 };
        all.push((&["devices.nfc.baud"], vec![number("devices.nfc.baud", baud)]));
    }
    if let Some(port) = am.vfd_port {
        all.push((&["devices.vfd.port"], vec![number("devices.vfd.port", port)]));
    }
    let board = profile.led_board;
    let leds = profile.led_ports.iter().enumerate().flat_map(|(i, &port)| {
        let key = |leaf: &str| format!("devices.{board}.{i}.{leaf}");
        [
            text(&key("type"), "serial"),
            number(&key("port"), port),
            flag(&key("throttle_async_read"), true),
        ]
    });
    let leds: Vec<Default> = leds.collect();
    if !leds.is_empty() {
        let first: &'static [&'static str] = match board {
            "led15093" => &["devices.led15093.0.type"],
            _ => &["devices.led15070.0.type"],
        };
        all.push((first, leds));
    }
    if profile.slider_port != 0 {
        let slider = vec![
            text("devices.slider.type", "serial"),
            number("devices.slider.port", profile.slider_port),
            flag("devices.slider.throttle_async_read", true),
        ];
        all.push((&["devices.slider.type"], slider));
    }

    // Where SEGA's games keep their drives, next to them.
    let vfs = ["amfs", "option", "appdata"].map(|dir| text(&format!("srs.vfs.{dir}"), dir));
    all.push((&["srs.vfs.amfs"], vfs.into()));
    all
}

/// Inspects `dir` for known SEGA arcade game files and generates a `srs.toml` with what it finds.
/// The rest follows once plugins say what they need. `None` if `dir` is not a known game.
pub fn detect_and_generate(dir: &Path) -> Option<String> {
    let found = find_game_dir(dir)?;
    let header = header(crate::config::language(""));
    let mut entries: Vec<Default> =
        detected(dir, &found).into_iter().flat_map(|(_, e)| e).collect();
    // What the user has set up for segatools knows better.
    let import = import_segatools(dir).map(|import| import.settings).unwrap_or_default();
    for (key, value) in import {
        match entries.iter_mut().find(|(k, ..)| *k == key) {
            Some(entry) => entry.1 = value,
            None => entries.push((key, value, String::new())),
        }
    }
    merge_missing_keys_into_toml(&header, &entries, &BTreeMap::new())
}

/// The `segatools.ini` of the game in `dir`, if there is one.
fn import_segatools(dir: &Path) -> Option<segatools::Import> {
    let found = find_game_dir(dir)?;
    let path = segatools::find(&[&found.game_dir, dir])?;
    let lights = (found.profile.led_board, found.profile.led_ports.len());
    segatools::import(&path, lights, found.profile.keyboard)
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

/// The JSON files of amdaemon in `dir`, in the order it reads them.
fn amdaemon_configs(dir: &Path, rel_prefix: Option<&str>) -> Vec<String> {
    let found = AMDAEMON_CONFIGS.iter().filter(|candidate| exists_ci(dir, candidate));
    found.map(|candidate| join_rel(rel_prefix, candidate)).collect()
}

fn is_four_char_id(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_alphanumeric())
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

/// The first ID of a game or platform under one of `keys`, anywhere in `json`.
fn find_id(json: &Value, keys: &[&str]) -> Option<String> {
    match json {
        Value::Object(map) => {
            let own = keys.iter().filter_map(|key| map.get(*key)?.as_str());
            let own = own.map(str::trim).find(|id| is_four_char_id(id));
            own.map(str::to_ascii_uppercase)
                .or_else(|| map.values().find_map(|value| find_id(value, keys)))
        }
        Value::Array(items) => items.iter().find_map(|value| find_id(value, keys)),
        _ => None,
    }
}

fn read_amdaemon_config(game_dir: &Path) -> AmdaemonConfig {
    let mut cfg = AmdaemonConfig::default();
    for candidate in AMDAEMON_CONFIGS {
        let Ok(content) = std::fs::read_to_string(game_dir.join(candidate)) else {
            continue;
        };
        let json: Value = match serde_json::from_str(content.trim_start_matches('\u{feff}')) {
            Ok(json) => json,
            Err(e) => {
                dprintf!("Auto: cannot read {candidate}: {e}\n");
                continue;
            }
        };
        let port = |value: &Value| value.as_u64().and_then(|n| u32::try_from(n).ok());
        if let Some(v) = find_id(&json, &["game_id", "gameId"]) {
            cfg.game_id = Some(v);
        }
        if let Some(v) = find_id(&json, &["platform_id", "platformId"]) {
            cfg.platform_id = Some(v);
        }
        if let Some(v) = json.pointer("/usb_io/enable").and_then(Value::as_bool) {
            cfg.io4_enable = Some(v);
        }
        if let Some(v) = json.pointer("/aime/enable").and_then(Value::as_bool) {
            cfg.nfc_enable = Some(v);
        }
        if let Some(v) = json.pointer("/aime/high_baudrate").and_then(Value::as_bool) {
            cfg.nfc_high_baudrate = Some(v);
        }
        if let Some(v) = json.pointer("/aime/unit/0/port").and_then(port) {
            cfg.nfc_port = Some(v);
        }
        if let Some(v) = json.pointer("/emoney/display_port").and_then(port) {
            cfg.vfd_port = Some(v);
        }
    }
    cfg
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
        assert_eq!(doc.get_str("amdaemon.path", ""), r"Package\amdaemon.exe");
        assert_eq!(
            doc.get_string_list("amdaemon.configs"),
            [r"Package\config_common.json", r"Package\config_server.json"]
        );
        // amdaemon, as [amdaemon] says.
        assert!(doc.get("launch.daemon").is_none());
        assert!(doc.get("amdaemon.override.allnet_auth.type").is_none());
        assert!(doc.get_str("launch.game", "").starts_with(r"Package\Sinmai.exe"));
        assert!(!doc.get_bool("launch.game_hook", true));
        assert_eq!(doc.get_u32("launch.game_delay_ms", 0), 5000);
        // What plugins declare is theirs to write, see `srs.settings.declared`.
        assert!(doc.get("devices.nusec.type").is_none() && doc.get("srs.keychip.id").is_none());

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
            doc.get_string_list("amdaemon.configs"),
            [r"bin\config_common.json", r"bin\config_cvt.json", r"bin\config_hook.json"]
        );
        assert_eq!(doc.get_str("amdaemon.override.allnet_auth.type", ""), "1.0");
        assert!(!doc.get_bool("amdaemon.override.net_delivery.use_aws_signature", true));
        assert!(!doc.get_bool("amdaemon.override.abaas_log.enable", true));
        assert_eq!(doc.get_str("launch.game", ""), r"bin\ChusanApp.exe");
        // The x86 game talks to the slider and lights itself.
        assert!(doc.get_bool("launch.game_hook", false));
        assert_eq!(doc.get_u32("devices.led15093.1.port", 0), 21);
        assert_eq!(doc.get_u32("devices.slider.port", 0), 1);
        assert!(doc.get("devices.led15070.0.type").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn comments_are_new_whenever_srs_starts_and_what_users_wrote_stays() {
        let dir = temp_dir("refresh");
        let cfg = dir.join("srs.toml");
        std::fs::write(
            &cfg,
            "# Mine, at the top\n\n# Old words\n[a]\n# Old words\nport = 5\n\n# Off for now\n[gone]\n\
             # Do not forget\nx = 1\n",
        )
        .unwrap();
        let declared = Declared {
            settings: vec![
                ("a.port".into(), TomlValue::Int(1), "端口\n读卡器所在的口".into()),
                ("a.on".into(), TomlValue::Bool(true), "启用".into()),
            ],
            sections: [("a".to_string(), "甲".to_string())].into(),
        };
        assert_eq!(refresh(&cfg, &declared, "zh", None), AutoAction::Completed);
        let text = std::fs::read_to_string(&cfg).unwrap();
        let doc = TomlDoc::parse(&text);
        assert_eq!((doc.get_u32("a.port", 0), doc.get_bool("a.on", false)), (5, true));
        assert_eq!(doc.get_u32("gone.x", 0), 1);
        for line in [
            "# Mine, at the top",
            "# 甲\n[a]",
            "# 端口\n# 读卡器所在的口\nport = 5",
            "# Off for now\n[gone]",
            "# Do not forget\nx = 1",
        ] {
            assert!(text.contains(line), "{line}\n{text}");
        }
        assert!(!text.contains("Old words"), "{text}");
        assert!(text.starts_with(&header("zh")), "{text}");
        // Once it is up to date, it stays as it is.
        assert_eq!(refresh(&cfg, &declared, "zh", None), AutoAction::NoOp);
        // What srs does not understand, it does not touch.
        std::fs::write(&cfg, "[a]\nport = { x = 1 }\n").unwrap();
        assert_eq!(refresh(&cfg, &declared, "zh", None), AutoAction::NoOp);
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "[a]\nport = { x = 1 }\n");
        let _ = std::fs::remove_dir_all(&dir);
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
        assert!(doc.get("devices.io4.type").is_none());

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
        let merged = merge_missing_keys_into_toml(existing, &entries, &BTreeMap::new()).unwrap();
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
