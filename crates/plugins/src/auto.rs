//! Built-in `auto` plugin (`provides = ["auto"]`, config section `[auto]`), which recognizes the
//! game and keeps `srs.toml` complete. What it finds that is not for the player to say, it says on
//! the bus: the game, with its arguments, to `launch` (state `game`), and where amdaemon is, to
//! `amdaemon` (state `path`). What the cabinet is like, the plugin of the game knows. When it
//! starts:
//! - Creates the plugins folder if it does not exist yet.
//! - Checks the configured `amfs` folder (if VFS is enabled) and logs a localized startup hint
//!   when `ICF1` / `ICF2` is missing or unreadable.
//! - If `srs.toml` does not exist and the directory looks like a supported SEGA arcade title, it
//!   generates and writes a ready-to-run `srs.toml` using native game files (`amdaemon`'s
//!   `config_*.json` and game profile defaults).
//! - If `srs.toml` already exists (and `[auto] enable` is not `false`), it checks whether
//!   core sections (`[srs.platform]`, `[srs.vfs]`) are missing and
//!   non-destructively appends only the missing sections without overwriting any user-edited keys.
//!
//! srs reads the file again once plugins have started. Then, whenever srs starts, `auto` writes the
//! file again as plugins declare their settings (`srs.settings.declared`): in their order, with what
//! they say about them in the language of the config, and with defaults for what is missing. What
//! is set stays, and so do settings that no running plugin declares, along with their comments.
//! The first line of the file, `# srs-version: <version> (<commit>)`, says which srs wrote it; a newer srs
//! changes that line and nothing else.
//!
//! Any external plugin declaring `provides = ["auto"]` replaces it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;
use srs_plugin::srs::Srs;

use crate::segatools;
use srs_plugin::{config, Ctx, Plugin, Result, Update};
use winhook::dprintf;
use winhook::toml::{TomlDoc, TomlValue, OFF_MARK};

struct GameProfile {
    exe: &'static str,
    game_id: &'static str,
    platform_id: &'static str,
    game_args: &'static str,
    /// The service that names this game's controls.
    service: &'static str,
}

const PROFILES: &[GameProfile] = &[
    GameProfile {
        exe: "Sinmai.exe",
        game_id: "SDEZ",
        platform_id: "ACA1",
        game_args: "-screen-fullscreen 0 -popupwindow -screen-width 2160 -screen-height 1920",
        service: "mai2",
    },
    GameProfile {
        exe: "ChusanApp.exe",
        game_id: "SDHD",
        platform_id: "ACA2",
        game_args: "",
        service: "chusan",
    },
    GameProfile {
        exe: "chuniApp.exe",
        game_id: "SDBT",
        platform_id: "ACA1",
        game_args: "",
        service: "chuni",
    },
    GameProfile {
        exe: "mu3.exe",
        game_id: "SDDT",
        platform_id: "ACA1",
        game_args: "",
        service: "mu3",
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

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        ctx.provide("auto")?;
        if !allowed("AUTO") {
            return Ok(Self);
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let found = find_game_dir(&cwd);
        if let Some(found) = &found {
            say(ctx, found)?;
        }
        let describing = srs.describing()?;
        if settings.write_file && !describing {
            let plugins = srs.plugins()?;
            if !plugins.is_empty() {
                ensure_plugins_dir(&cwd.join(plugins));
            }
        }
        let config_path = PathBuf::from(srs.config()?);
        let import = (!config_path.exists()).then(|| import_segatools(&cwd)).flatten();
        let generated = ensure_config(&cwd, &config_path) == AutoAction::Generated;
        let import = import.filter(|_| generated);
        if !describing {
            let lang = crate::config::language(&srs.language().unwrap_or_default());
            warn_if_icf_missing(&cwd, &config_path, found.is_some(), lang);
        }
        let seen = std::sync::Mutex::new(
            None::<(BTreeMap<String, (TomlValue, String)>, BTreeMap<String, String>, String)>,
        );
        srs.state("srs.settings.declared")?.subscribe(true, move |u| {
            let Some(data) = u.data else { return };
            let mut declared = Declared::decode(data);
            // srs says what nothing uses before it says what is declared.
            let unused = srs.state("srs.settings.unused").ok().and_then(|state| {
                state.value(|v| v.map(|data| String::from_utf8_lossy(data).into_owned()))
            });
            declared.unused =
                unused.iter().flat_map(|text| text.lines()).map(str::to_string).collect();
            let renamed = srs.state("srs.settings.renamed").ok().and_then(|state| {
                state.value(|v| v.map(|data| String::from_utf8_lossy(data).into_owned()))
            });
            let renamed = renamed.iter().flat_map(|text| text.lines());
            declared.renamed = renamed
                .filter_map(|line| line.split_once('\t'))
                .map(|(old, new)| (old.to_string(), new.to_string()))
                .collect();
            let lang = srs.language().unwrap_or_default();
            let should_refresh = {
                let mut guard = seen.lock().unwrap();
                match &mut *guard {
                    None => {
                        *guard = Some((
                            declared
                                .settings
                                .iter()
                                .map(|(k, v, c)| (k.clone(), (v.clone(), c.clone())))
                                .collect(),
                            declared.sections.clone(),
                            lang.clone(),
                        ));
                        true
                    }
                    Some((seen_settings, seen_sections, seen_lang)) => {
                        let mut changed = *seen_lang != lang;
                        if changed {
                            *seen_lang = lang.clone();
                        }
                        for (k, v, c) in &declared.settings {
                            if seen_settings.get(k) != Some(&(v.clone(), c.clone())) {
                                seen_settings.insert(k.clone(), (v.clone(), c.clone()));
                                changed = true;
                            }
                        }
                        for (t, c) in &declared.sections {
                            if seen_sections.get(t) != Some(c) {
                                seen_sections.insert(t.clone(), c.clone());
                                changed = true;
                            }
                        }
                        changed
                    }
                }
            };
            if !should_refresh {
                return;
            }
            let note = import.as_ref().map(|import| import.note(&lang));
            let version =
                version_line(&srs.version().unwrap_or_default(), &srs.commit().unwrap_or_default());
            let _ = refresh(&config_path, &declared, &lang, note.as_deref(), &version);
        })?;
        Ok(Self)
    }

    /// It only does something when srs starts.
    fn update(&mut self, _: Ctx, _: Settings) -> Result<Update> {
        Ok(Update::Applied)
    }
}

/// Tells `launch` what the game is and `amdaemon` where it is, whenever they are there.
fn say(ctx: Ctx, found: &FoundGame) -> Result<()> {
    let game = found.game();
    ctx.when_service("launch", move |_, launch| {
        let state = launch.state("game")?;
        state.set(game.as_bytes());
        Ok(state)
    })?;
    if let Some(path) = found.amdaemon() {
        ctx.when_service("amdaemon", move |_, amdaemon| {
            let state = amdaemon.state("path")?;
            state.set(path.as_bytes());
            Ok(state)
        })?;
    }
    Ok(())
}

/// A setting: key, value, and what it means.
type Default = (String, TomlValue, String);

/// What running plugins say about their settings, see `srs.settings.declared`.
#[derive(Default)]
pub struct Declared {
    settings: Vec<Default>,
    /// What users read about a table, by table.
    sections: BTreeMap<String, String>,
    /// The keys that nothing uses, see `srs.settings.unused`.
    unused: BTreeSet<String>,
    /// The sections that have another name now: the former name, and the name. See
    /// `srs.settings.renamed`.
    renamed: Vec<(String, String)>,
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
    let tmp = path.with_extension("toml.tmp");
    let res = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path)).or_else(|_| {
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(path, text)
    });
    match res {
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

/// Creates the plugins folder if it does not exist yet.
fn ensure_plugins_dir(dir: &Path) -> bool {
    if !allowed("AUTO_WRITE") || dir.as_os_str().is_empty() || dir.exists() {
        return false;
    }
    match std::fs::create_dir_all(dir) {
        Ok(()) => {
            dprintf!("Auto: created {}\n", dir.display());
            true
        }
        Err(e) => {
            dprintf!("Auto: failed to create {}: {e}\n", dir.display());
            false
        }
    }
}

/// Where `[srs.vfs] amfs` points, if enabled or implied by a detected game directory.
fn resolve_amfs_dir(cwd: &Path, config_path: &Path, found_game: bool) -> Option<PathBuf> {
    if let Ok(text) = std::fs::read_to_string(config_path) {
        let doc = TomlDoc::parse(&text);
        if !doc.get_bool("srs.vfs.enable", true) {
            return None;
        }
        let amfs = doc.get_str("srs.vfs.amfs", "");
        let trimmed = amfs.trim();
        if !trimmed.is_empty() {
            let mut pb = PathBuf::from(trimmed);
            if pb.is_relative() {
                if let Ok(base) = std::env::var("SEGATOOLS_VFS_RELATIVE_PATH") {
                    if !base.is_empty() {
                        pb = PathBuf::from(base).join(pb);
                    }
                }
                if pb.is_relative() {
                    pb = cwd.join(pb);
                }
            }
            return Some(pb);
        }
    }
    found_game.then(|| cwd.join("amfs"))
}

/// Startup hint in `lang` when `amfs_dir` lacks a readable `ICF1` / `ICF2`.
fn icf_hint(amfs_dir: &Path, status: crate::icf::IcfStatus, lang: &str) -> Option<String> {
    let dir = amfs_dir.display();
    match (status, lang) {
        (crate::icf::IcfStatus::Ok, _) => None,
        (crate::icf::IcfStatus::Missing, "zh") => Some(format!(
            "⚠ 在 {dir} 中未找到 ICF1 / ICF2，游戏启动时可能会报 4105 错误。\
             请将游戏原本的 ICF1 放入该目录，或在 [srs.vfs] 的 amfs 中指向包含 ICF1 的文件夹。"
        )),
        (crate::icf::IcfStatus::Missing, "ja") => Some(format!(
            "⚠ {dir} に ICF1 / ICF2 が見つかりません。ゲームの起動時にエラー 4105 が出ることがあります。\
             ゲーム本来の ICF1 をこのフォルダーに入れるか、[srs.vfs] の amfs で ICF1 のあるフォルダーを指定してください。"
        )),
        (crate::icf::IcfStatus::Missing, _) => Some(format!(
            "⚠ No ICF1 / ICF2 found in {dir}; the game may fail to start with error 4105. \
             Put the game's ICF1 into this folder, or point amfs in [srs.vfs] to the folder that has it."
        )),
        (crate::icf::IcfStatus::Invalid, "zh") => Some(format!(
            "⚠ {dir} 中的 ICF1 / ICF2 无法读取或已损坏，游戏启动时可能会报 4105 错误。\
             请检查该文件是否完整（需为加密的原生 ICF 文件）。"
        )),
        (crate::icf::IcfStatus::Invalid, "ja") => Some(format!(
            "⚠ {dir} の ICF1 / ICF2 を読み込めないか破損しています。ゲームの起動時にエラー 4105 が出ることがあります。\
             ファイルが壊れていないか（暗号化された本来の ICF か）確認してください。"
        )),
        (crate::icf::IcfStatus::Invalid, _) => Some(format!(
            "⚠ ICF1 / ICF2 in {dir} could not be read or is corrupted; the game may fail to start with error 4105. \
             Check that the file is intact and in the original encrypted ICF format."
        )),
    }
}

fn warn_if_icf_missing(cwd: &Path, config_path: &Path, found_game: bool, lang: &str) {
    let Some(amfs_dir) = resolve_amfs_dir(cwd, config_path, found_game) else {
        return;
    };
    let status = crate::icf::check_dir(&amfs_dir);
    if let Some(msg) = icf_hint(&amfs_dir, status, lang) {
        dprintf!("Auto: {msg}\n");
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
    fn of(text: &str, doc: &TomlDoc, declared: &BTreeSet<&str>) -> Option<Self> {
        let ours: Vec<String> = ["en", "zh", "ja"]
            .iter()
            .flat_map(|lang| header(lang).lines().map(str::to_string).collect::<Vec<_>>())
            .collect();
        let ours = |line: &String| ours.contains(line) || line.starts_with(VERSION_MARK);
        let mut comments = Self::default();
        let (mut table, mut pending, mut depth) = (None::<String>, Vec::<String>::new(), 0i32);
        for line in text.lines() {
            let trimmed = line.trim();
            if depth > 0 {
                depth += brackets(trimmed);
                continue;
            }
            if trimmed.starts_with(OFF_MARK) {
                // What is turned off, with what srs says about it above: the caller has them.
                pending.clear();
            } else if trimmed.starts_with('#') {
                // A default that srs writes, with what it says about it above.
                let default = trimmed.trim_start_matches('#').split_once('=').map(|(key, _)| {
                    let key = key.trim();
                    table.as_ref().map_or(key.to_string(), |t| format!("{t}.{key}"))
                });
                if default.is_some_and(|key| declared.contains(key.as_str())) {
                    pending.clear();
                    continue;
                }
                pending.push(trimmed.to_string());
            } else if trimmed.is_empty() {
                if table.is_none() {
                    comments.top.extend(pending.drain(..).filter(|l| !ours(l)));
                }
                pending.clear();
            } else if let Some(name) = table_name(trimmed) {
                if table.is_none() {
                    comments.top.retain(|l| !ours(l));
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
/// declares stays with its comments, next to what is most alike. `note` goes to the top, below
/// `version`, the first line, which tells which srs wrote the file.
///
/// What nothing uses (`declared.unused`) is turned off: it goes to the end of the file, as
/// [`OFF_MARK`] lines, so that the file only sets what counts. It comes back by itself once
/// something uses it again, such as when its plugin is back. If its section has another name now
/// (`declared.renamed`), it goes there instead, unless that is set already.
fn refresh(
    config_path: &Path,
    declared: &Declared,
    lang: &str,
    note: Option<&str>,
    version: &str,
) -> AutoAction {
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
    let keys: BTreeSet<&str> = declared.settings.iter().map(|(key, ..)| key.as_str()).collect();
    let Some(comments) = Comments::of(&existing, &doc, &keys) else {
        dprintf!(
            "Auto: {} has what srs does not understand, so it stays as it is\n",
            config_path.display()
        );
        return AutoAction::NoOp;
    };
    let set = doc.keys_with_prefix("");
    // Where a key is now, if its section has another name.
    let renamed = |key: &str| {
        declared.renamed.iter().find_map(|(old, new)| {
            Some(format!("{new}.{}", key.strip_prefix(old.as_str())?.strip_prefix('.')?))
        })
    };
    // What nothing uses, set or turned off before, goes to its new name, or else is turned off.
    // `gone` are the keys that are set now and will not be.
    let (mut off, mut back, mut moved) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    let (mut gone, mut newly) = (BTreeSet::new(), Vec::new());
    let was_off = doc.off().iter().map(|(key, value)| (key.as_str(), value, false));
    let is_set = set.iter().map(|key| (*key, doc.peek(key).expect("listed"), true));
    for (key, value, set) in was_off.chain(is_set) {
        if !declared.unused.contains(key) {
            // In use again, unless the player has set it anew in the meantime.
            if !set && doc.peek(key).is_none() {
                back.insert(key.to_string(), value);
            }
            continue;
        }
        if set {
            gone.insert(key);
        }
        match renamed(key).filter(|to| doc.peek(to).is_none() && !moved.contains_key(to)) {
            Some(to) => {
                dprintf!("Auto: {key} is {to} now: moved in {}\n", config_path.display());
                moved.insert(to, value);
            }
            None => {
                off.insert(key, value);
                newly.extend(set.then_some(key));
            }
        }
    }
    if !newly.is_empty() {
        dprintf!(
            "Auto: nothing uses {}: turned off in {}\n",
            newly.join(", "),
            config_path.display()
        );
    }
    if !back.is_empty() {
        let keys: Vec<&str> = back.keys().map(String::as_str).collect();
        dprintf!("Auto: {} in use again: back in {}\n", keys.join(", "), config_path.display());
    }
    back.extend(moved);
    // What is set, as far as the new file goes.
    let value_of = |key: &str| match gone.contains(key) {
        true => None,
        false => doc.peek(key).or_else(|| back.get(key).copied()),
    };
    let mut entries: Vec<Default> = declared
        .settings
        .iter()
        .map(|(key, value, comment)| {
            let value = value_of(key).cloned().unwrap_or_else(|| value.clone());
            (key.clone(), value, comment.clone())
        })
        .collect();
    // What the player has not set is written as a comment, so that it is plain what they have.
    let defaults: BTreeSet<String> =
        keys.iter().filter(|key| value_of(key).is_none()).map(|key| key.to_string()).collect();
    let others = set.iter().copied().chain(back.keys().map(String::as_str));
    let others: Vec<Default> = others
        .filter(|key| !entries.iter().any(|e| e.0 == *key))
        .filter_map(|key| {
            let comment = comments.keys.get(key).map(|c| uncomment(c)).unwrap_or_default();
            Some((key.to_string(), value_of(key)?.clone(), comment))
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
    let mut top = format!("{version}\n{}", header(lang));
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
    let Some(mut text) = merge_missing_keys_into_toml(&top, &entries, &sections, &defaults) else {
        return AutoAction::NoOp;
    };
    if !off.is_empty() {
        text.push('\n');
        text.extend(off_header(lang).lines().map(|line| format!("# {line}\n")));
        text.extend(
            off.iter().map(|(key, value)| format!("{OFF_MARK} {key} = {}\n", toml_value(value))),
        );
    }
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

/// What srs says above the settings that it has turned off.
fn off_header(lang: &str) -> &'static str {
    match crate::config::language(lang) {
        "zh" => "未使用\n没有任何插件使用下面这些设置，所以 srs 把它们停用了。用到它们的插件回来后，它们会自动恢复。\n想自己恢复某一项，就把它去掉 #~ 写回所属的段里。",
        "ja" => "未使用\n以下の設定を使うプラグインがないため、srs が無効にしました。使うプラグインが戻れば自動で元に戻ります。\n自分で戻すには、#~ を外して元のセクションに書きます。",
        _ => "Not in use\nNothing uses these settings, so srs has turned them off. They come back by themselves when the plugin that uses them does.\nTo bring one back yourself, write it into its section without the #~.",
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
/// What the line that says which srs wrote the file starts with.
const VERSION_MARK: &str = "# srs-version:";

/// The first line of the file: the version of srs, and the commit it was built from if it says.
fn version_line(version: &str, commit: &str) -> String {
    let version = if version.is_empty() { env!("CARGO_PKG_VERSION") } else { version };
    match commit.get(..7) {
        Some(short) => format!("{VERSION_MARK} {version} ({short})"),
        None => format!("{VERSION_MARK} {version}"),
    }
}

fn header(lang: &str) -> String {
    let text = match lang {
        "zh" => "由 srs 的 auto 插件生成。

[srs.*] 是 srs 本身的设置，其余每一段都是一个插件（内置或第三方都一样）：
可以用 enable = false 关掉，也可以换成别的插件。插件的设置改完立即生效，[srs.*] 要重启游戏。
前面带 # 的 键 = 值 是默认值，去掉 # 再改才算你的设置；没去掉的，默认值变了也会跟着变。

常见情况
- 用键盘玩：保持默认即可。要改键时在 [keyboard] 里写完整操作 ID（如 mai2.test = 'F1'、chusan.slider.1 = 'Z'、nfc.scan = 'Enter'）；运行 `srs.exe --describe` 可列出所有操作。
- 刷卡：按住 nfc.scan（默认 Enter），读卡器上就是卡号文件里的卡，见 [emulate.nfc.card_file]。
- 读卡器有 srs 插件或 aimeio DLL：把它放进 srs_plugins 文件夹，其余保持默认。
- 读卡器能直接和游戏通信（官方读卡器或兼容的）：在 [devices.nfc] 写 enable = false。
- 使用真实的 IO4 板或兼容板：在 [devices.io4] 写 enable = false。
- 连接服务器：在 [dns] 的 default 填服务器地址；服务器给了序列号的话，填进 [keychip] 的 id。
- 不让 srs 启动游戏：在 [launch] 写 enable = false。",
        "ja" => "srs の auto プラグインが生成しました。

[srs.*] は srs 本体の設定です。それ以外の各セクションはプラグインで（内蔵も外部も同じ）、
enable = false で無効にしたり、別のプラグインに置き換えたりできます。プラグインの設定は変更するとすぐ反映され、[srs.*] はゲームの再起動が必要です。
# が付いた キー = 値 は初期値です。# を外して変えるとあなたの設定になります。付いたままなら、初期値が変わればそれに従います。

よくある使い方
- キーボードで遊ぶ：そのままで大丈夫です。変更する場合は [keyboard] に完全 ID（mai2.test = 'F1'、chusan.slider.1 = 'Z'、nfc.scan = 'Enter' など）を書きます。一覧は `srs.exe --describe` で確認できます。
- カードをかざす：nfc.scan（初期設定は Enter）を押している間、カードファイルのカードがリーダーに置かれます。[emulate.nfc.card_file] を参照。
- カードリーダーに srs のプラグインか aimeio DLL がある：srs_plugins フォルダーに入れ、ほかはそのままにします。
- カードリーダーがそれ自体でゲームと通信できる（純正品か互換品）：[devices.nfc] に enable = false と書きます。
- 本物の IO4 ボードか互換ボードを使う：[devices.io4] に enable = false と書きます。
- サーバーにつなぐ：[dns] の default にサーバーのアドレスを書きます。シリアル番号をもらった場合は [keychip] の id に書きます。
- srs にゲームを起動させない：[launch] に enable = false と書きます。",
        _ => "Generated by the auto plugin of srs.

[srs.*] are the settings of srs itself. Every other section is a plugin, built in or not:
turn it off with enable = false, or replace it with another one. Settings of plugins apply at once, those of [srs.*] when the game starts again.
A key = value after # is a default. Take the # away to make it yours; while it is there, it follows the default.

What people usually want
- Play with the keyboard: nothing to change. Override keys under [keyboard] by full ID (e.g. mai2.test = 'F1', chusan.slider.1 = 'Z', nfc.scan = 'Enter'); run `srs.exe --describe` to list all live IDs.
- Scan a card: while nfc.scan (Enter by default) is held, the card of the card files is on the reader, see [emulate.nfc.card_file].
- A card reader that comes with a plugin for srs or an aimeio DLL: put it into the srs_plugins folder, and change nothing else.
- A card reader that talks to the game by itself (an original one, or one that works like it): write enable = false in [devices.nfc].
- A real IO4 board, or one that works like it: write enable = false in [devices.io4].
- Go online: put the address of the server into default of [dns], and the serial number it gave you, if any, into id of [keychip].
- Start the game yourself: write enable = false in [launch].",
    };
    text.lines().map(|line| format!("# {line}").trim_end().to_string() + "\n").collect()
}

/// Merges missing dotted keys (`table.leaf`) into `existing` TOML without overwriting existing keys
/// or creating duplicate `[table]` headers. New tables get what `sections` say about them and about
/// the tables they are in, and the keys in `defaults` are written as comments. Returns `None` if
/// nothing needed to be added.
pub fn merge_missing_keys_into_toml(
    existing: &str,
    entries: &[Default],
    sections: &BTreeMap<String, String>,
    defaults: &BTreeSet<String>,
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
        let hash = if defaults.contains(full_key) { "# " } else { "" };
        lines.push(format!("{hash}{leaf} = {}", toml_value(val)));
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
    let Some(merged) =
        merge_missing_keys_into_toml(&existing, &missing, &BTreeMap::new(), &BTreeSet::new())
    else {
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
    let am = read_amdaemon_config(&found.game_dir);
    let (game_id, platform_id) = resolve_platform_ids(root_dir, found, &am);
    let entry = |key: &str, value: TomlValue| (key.to_string(), value, String::new());
    let text = |key: &str, value: &str| entry(key, TomlValue::Str(value.to_string()));
    let mut all: Vec<(&'static [&'static str], Vec<Default>)> = Vec::new();

    all.push((
        &["srs.platform.game_id"],
        vec![
            text("srs.platform.game_id", &game_id),
            text("srs.platform.platform_id", &platform_id),
        ],
    ));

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
    merge_missing_keys_into_toml(&header, &entries, &BTreeMap::new(), &BTreeSet::new())
}

/// The `segatools.ini` of the game in `dir`, if there is one.
fn import_segatools(dir: &Path) -> Option<segatools::Import> {
    let found = find_game_dir(dir)?;
    let path = segatools::find(&[&found.game_dir, dir])?;
    segatools::import(&path, found.profile.service)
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

struct FoundGame {
    game_dir: PathBuf,
    rel_prefix: Option<&'static str>,
    profile: &'static GameProfile,
}

impl FoundGame {
    /// The game, with its arguments, as srs starts it from `root`.
    fn game(&self) -> String {
        let exe = join_rel(self.rel_prefix, self.profile.exe);
        match self.profile.game_args {
            "" => exe,
            args => format!("{exe} {args}"),
        }
    }

    fn amdaemon(&self) -> Option<String> {
        exists_ci(&self.game_dir, "amdaemon.exe").then(|| join_rel(self.rel_prefix, "amdaemon.exe"))
    }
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
    for candidate in crate::amdaemon::FILES {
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
        if let Some(v) = find_id(&json, &["game_id", "gameId"]) {
            cfg.game_id = Some(v);
        }
        if let Some(v) = find_id(&json, &["platform_id", "platformId"]) {
            cfg.platform_id = Some(v);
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
        // What the cabinet is like, the plugin of the game says on the bus.
        for key in ["emulate.io4.enable", "devices.nfc.port", "amdaemon.path", "launch.game"] {
            assert!(doc.get(key).is_none(), "{key}");
        }
        let found = find_game_dir(&dir).unwrap();
        assert!(found.game().starts_with(r"Package\Sinmai.exe -screen-fullscreen 0"));
        assert_eq!(found.amdaemon().as_deref(), Some(r"Package\amdaemon.exe"));
        // What plugins declare is theirs to write, see `srs.settings.declared`.
        assert!(doc.get("srs.keychip.id").is_none());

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
        assert_eq!(find_game_dir(&dir).unwrap().game(), r"bin\ChusanApp.exe");
        assert!(doc.get("devices.slider.port").is_none());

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
            ..Declared::default()
        };
        assert_eq!(
            refresh(&cfg, &declared, "zh", None, &version_line("1.2.3", "abcdef0123")),
            AutoAction::Completed
        );
        let text = std::fs::read_to_string(&cfg).unwrap();
        let doc = TomlDoc::parse(&text);
        assert_eq!(doc.get_u32("a.port", 0), 5);
        // What is not set is there to read, but not set.
        assert!(doc.get("a.on").is_none());
        assert_eq!(doc.get_u32("gone.x", 0), 1);
        for line in [
            "# Mine, at the top",
            "# 甲\n[a]",
            "# 端口\n# 读卡器所在的口\nport = 5",
            "# Off for now\n[gone]",
            "# Do not forget\nx = 1",
            "# 启用\n# on = true",
        ] {
            assert!(text.contains(line), "{line}\n{text}");
        }
        assert!(!text.contains("Old words"), "{text}");
        assert!(
            text.starts_with(&format!("# srs-version: 1.2.3 (abcdef0)\n{}", header("zh"))),
            "{text}"
        );
        // A new srs changes the line, and only that: the old one does not stay as a comment.
        let newer = version_line("1.3.0", "");
        assert_eq!(refresh(&cfg, &declared, "zh", None, &newer), AutoAction::Completed);
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.starts_with(&format!("# srs-version: 1.3.0\n{}", header("zh"))), "{text}");
        assert_eq!(text.matches("srs-version").count(), 1, "{text}");
        let same = version_line("1.2.3", "abcdef0123");
        assert_eq!(refresh(&cfg, &declared, "zh", None, &same), AutoAction::Completed);
        // Once it is up to date, it stays as it is.
        assert_eq!(
            refresh(&cfg, &declared, "zh", None, &version_line("1.2.3", "abcdef0123")),
            AutoAction::NoOp
        );
        // What the player sets is theirs, even when it is the default.
        let set = std::fs::read_to_string(&cfg).unwrap().replace("# on = true", "on = true");
        std::fs::write(&cfg, &set).unwrap();
        assert_eq!(
            refresh(&cfg, &declared, "zh", None, &version_line("1.2.3", "abcdef0123")),
            AutoAction::NoOp
        );
        assert!(TomlDoc::parse(&std::fs::read_to_string(&cfg).unwrap()).get_bool("a.on", false));
        // What srs does not understand, it does not touch.
        std::fs::write(&cfg, "[a]\nport = { x = 1 }\n").unwrap();
        assert_eq!(
            refresh(&cfg, &declared, "zh", None, &version_line("1.2.3", "abcdef0123")),
            AutoAction::NoOp
        );
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "[a]\nport = { x = 1 }\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_nothing_uses_is_turned_off_and_comes_back_with_its_plugin() {
        let dir = temp_dir("unused");
        let cfg = dir.join("srs.toml");
        std::fs::write(
            &cfg,
            "[a]\nport = 5\n\n# Mine\n[gone]\nname = \"x # y\"\nlist = [1, 2]\n\n[off]\nenable = false\n",
        )
        .unwrap();
        let settings = vec![("a.port".to_string(), TomlValue::Int(1), "Port".to_string())];
        let unused = ["gone.name", "gone.list"].map(str::to_string).into();
        let declared = Declared { settings: settings.clone(), unused, ..Declared::default() };
        let version = version_line("1.2.3", "");
        assert_eq!(refresh(&cfg, &declared, "en", None, &version), AutoAction::Completed);
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.ends_with("#~ gone.list = [1, 2]\n#~ gone.name = \"x # y\"\n"), "{text}");
        assert!(text.contains("# Not in use\n# Nothing uses these settings"), "{text}");
        assert!(!text.contains("[gone]"), "{text}");
        // What belongs to a plugin that is off stays.
        assert!(text.contains("[off]\nenable = false\n"), "{text}");
        let doc = TomlDoc::parse(&text);
        assert_eq!(doc.peek("gone.name"), None);
        assert_eq!(doc.peek("a.port"), Some(&TomlValue::Int(5)));
        assert_eq!(doc.off().get("gone.name"), Some(&TomlValue::Str("x # y".into())));
        // As long as nothing uses them, they stay as they are.
        assert_eq!(refresh(&cfg, &declared, "en", None, &version), AutoAction::NoOp);

        // The plugin is back, and so are its settings: one that it declares, one that it does not.
        let mut settings = settings;
        settings.push(("gone.name".into(), TomlValue::Str("default".into()), "Name".into()));
        let declared = Declared { settings, ..Declared::default() };
        assert_eq!(refresh(&cfg, &declared, "en", None, &version), AutoAction::Completed);
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(!text.contains(OFF_MARK) && !text.contains("Not in use"), "{text}");
        let doc = TomlDoc::parse(&text);
        assert_eq!(doc.peek("gone.name"), Some(&TomlValue::Str("x # y".into())));
        assert_eq!(
            doc.peek("gone.list"),
            Some(&TomlValue::Array(vec![TomlValue::Int(1), TomlValue::Int(2)]))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_is_set_under_a_former_name_of_a_section_moves_to_the_new_one() {
        let dir = temp_dir("renamed");
        let cfg = dir.join("srs.toml");
        std::fs::write(
            &cfg,
            "[srs.keychip]\nid = \"mine\"\nregion = 2\n\n[keychip]\nregion = 4\n\n[old]\nx = 1\n\n\
             #~ srs.dns.default = \"my.server\"\n",
        )
        .unwrap();
        let text = |key: &str, default: &str| {
            (key.to_string(), TomlValue::Str(default.into()), String::new())
        };
        let declared = Declared {
            settings: vec![
                text("keychip.id", "A69E"),
                ("keychip.region".into(), TomlValue::Int(1), String::new()),
                text("dns.default", "127.0.0.1"),
            ],
            unused: ["srs.keychip.id", "srs.keychip.region", "old.x", "srs.dns.default"]
                .map(str::to_string)
                .into(),
            renamed: [("srs.keychip", "keychip"), ("srs.dns", "dns"), ("srs.netenv", "netenv")]
                .map(|(old, new)| (old.to_string(), new.to_string()))
                .into(),
            ..Declared::default()
        };
        let version = version_line("1.2.3", "");
        assert_eq!(refresh(&cfg, &declared, "en", None, &version), AutoAction::Completed);
        let text = std::fs::read_to_string(&cfg).unwrap();
        let doc = TomlDoc::parse(&text);
        // Set under the former name: it is set under the new one, and gone from the old.
        assert_eq!(doc.peek("keychip.id"), Some(&TomlValue::Str("mine".into())));
        assert_eq!(doc.peek("srs.keychip.id"), None);
        assert!(!doc.off().contains_key("srs.keychip.id"), "{text}");
        // Turned off by an earlier srs that did not know where it belongs: back, under the new one.
        assert_eq!(doc.peek("dns.default"), Some(&TomlValue::Str("my.server".into())));
        assert!(!doc.off().contains_key("srs.dns.default"), "{text}");
        // What the player has set under the new name already counts, and the old one is turned off.
        assert_eq!(doc.peek("keychip.region"), Some(&TomlValue::Int(4)));
        assert_eq!(doc.off().get("srs.keychip.region"), Some(&TomlValue::Int(2)));
        // No new name: turned off.
        assert_eq!(doc.off().get("old.x"), Some(&TomlValue::Int(1)));
        assert!(!text.contains("[srs.keychip]") && !text.contains("[old]"), "{text}");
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

        // 3. Partial file (only [dns], missing [platform]) -> non-destructive completion.
        std::fs::write(&cfg, "[dns]\ndefault = \"my.custom.server\"\n").unwrap();
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::Completed);
        let doc = TomlDoc::load_file(&cfg).unwrap();
        assert_eq!(doc.get_str("dns.default", ""), "my.custom.server");
        assert_eq!(doc.get_str("srs.platform.game_id", ""), "SDHD");
        assert!(doc.get("launch.game").is_none() && doc.get("devices.io4.type").is_none());

        // 4. Disabled via [auto] enable = false -> never modifies partial file.
        std::fs::write(&cfg, "[auto]\nenable = false\n[dns]\ndefault = \"only.dns\"\n").unwrap();
        assert_eq!(ensure_config(&dir, &cfg), AutoAction::NoOp);
        let doc = TomlDoc::load_file(&cfg).unwrap();
        assert!(doc.get("srs.platform.game_id").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_missing_keys_inserts_into_existing_tables_and_appends_new_ones() {
        let existing =
            "[network_card]\nlisten = \"0.0.0.0:8765\"\n\n[dns]\ndefault = \"127.0.0.1\"\n";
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
        let merged =
            merge_missing_keys_into_toml(existing, &entries, &BTreeMap::new(), &BTreeSet::new())
                .unwrap();
        // Should NOT create a duplicate `[network_card]` header.
        assert_eq!(merged.matches("[network_card]").count(), 1);
        let doc = TomlDoc::parse(&merged);
        assert_eq!(doc.get_str("network_card.listen", ""), "0.0.0.0:8765");
        assert_eq!(doc.get_u32("network_card.hold_ms", 0), 1000);
        assert_eq!(doc.get_str("net_router.rules", ""), "a=1\nb=2");
        assert!(!doc.get_bool("net_router.log", true));
        assert_eq!(doc.get_u32("net_router.sub.port", 0), 8080);
        assert_eq!(doc.get_str("dns.default", ""), "127.0.0.1");
    }

    #[test]
    fn ensure_plugins_dir_creates_missing_folder_and_is_idempotent() {
        let dir = temp_dir("plugins-dir");
        let nested = dir.join("nested").join("srs_plugins");
        assert!(!nested.exists());
        assert!(ensure_plugins_dir(&nested));
        assert!(nested.is_dir());
        assert!(!ensure_plugins_dir(&nested));
        assert!(!ensure_plugins_dir(Path::new("")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_creates_plugins_dir_from_srs_and_respects_flags() {
        let run = |tag: &str, cfg_text: &str, describe: &'static str| {
            let dir = temp_dir(tag);
            let cfg_path = dir.join("srs.toml");
            std::fs::write(&cfg_path, cfg_text).unwrap();
            let plugins_dir = dir.join("srs_plugins");
            let plugins_str = plugins_dir.to_string_lossy().into_owned();
            let cfg_str = cfg_path.to_string_lossy().into_owned();
            let bus: &'static bus::Bus = Box::leak(Box::default());
            let context: &'static crate::host::Context = Box::leak(Box::new(
                crate::host::Context::new(bus, std::sync::Arc::new(TomlDoc::parse(cfg_text)), ""),
            ));
            let mock_srs = crate::loader::builtin_spec(move |reg| {
                reg.name("srs");
                let _ = reg.provides("srs");
                reg.on_init(move |ctx| {
                    let svc = ctx.provide("srs")?;
                    let mut held = Vec::new();
                    for (k, v) in [
                        ("config", cfg_str.as_bytes()),
                        ("plugins", plugins_str.as_bytes()),
                        ("describe", describe.as_bytes()),
                        ("language", b"en"),
                    ] {
                        let s = svc.state(k, srs_plugin::MergeMode::Highest)?;
                        s.set(v);
                        held.push(s);
                    }
                    ctx.on_stop(move || drop(held));
                    let _ = svc.state("srs.settings.declared", srs_plugin::MergeMode::Latest)?;
                    Ok(())
                });
            });
            let auto = crate::loader::builtin_spec(srs_plugin::plugin::register::<Auto>);
            context.instances.add([mock_srs, auto]);
            context.instances.configure_quietly(context);
            let created = plugins_dir.is_dir();
            context.instances.stop_all(context);
            let _ = std::fs::remove_dir_all(&dir);
            created
        };

        assert!(run("auto-plugins-default", "", ""));
        assert!(!run("auto-plugins-no-write", "[auto]\nwrite_file = false\n", ""));
        assert!(!run("auto-plugins-describe", "", "1"));
        assert!(!run("auto-plugins-disabled", "[auto]\nenable = false\n", ""));
    }

    #[test]
    fn icf_hint_follows_config_language_and_vfs_settings() {
        let dir = temp_dir("icf-hint");
        let cfg = dir.join("srs.toml");

        assert_eq!(resolve_amfs_dir(&dir, &cfg, false), None);
        assert_eq!(resolve_amfs_dir(&dir, &cfg, true), Some(dir.join("amfs")));

        std::fs::write(&cfg, "[srs.vfs]\nenable = false\namfs = \"amfs\"\n").unwrap();
        assert_eq!(resolve_amfs_dir(&dir, &cfg, true), None);

        std::fs::write(&cfg, "[srs.vfs]\namfs = \"custom_amfs\"\n").unwrap();
        assert_eq!(resolve_amfs_dir(&dir, &cfg, false), Some(dir.join("custom_amfs")));

        let abs_amfs = dir.join("abs_amfs");
        std::fs::write(
            &cfg,
            format!("[srs.vfs]\namfs = {}\n", toml_str(&abs_amfs.to_string_lossy())),
        )
        .unwrap();
        assert_eq!(resolve_amfs_dir(&dir, &cfg, false), Some(abs_amfs.clone()));

        for lang in ["zh", "ja", "en"] {
            assert_eq!(icf_hint(&abs_amfs, crate::icf::IcfStatus::Ok, lang), None);
        }

        let dir_str = abs_amfs.display().to_string();
        let zh_missing = icf_hint(&abs_amfs, crate::icf::IcfStatus::Missing, "zh").unwrap();
        assert!(
            zh_missing.contains(&dir_str)
                && zh_missing.contains("4105")
                && zh_missing.contains("未找到")
        );
        let zh_invalid = icf_hint(&abs_amfs, crate::icf::IcfStatus::Invalid, "zh").unwrap();
        assert!(
            zh_invalid.contains(&dir_str)
                && zh_invalid.contains("4105")
                && zh_invalid.contains("无法读取")
        );

        let ja_missing = icf_hint(&abs_amfs, crate::icf::IcfStatus::Missing, "ja").unwrap();
        assert!(
            ja_missing.contains(&dir_str)
                && ja_missing.contains("4105")
                && ja_missing.contains("見つかりません")
        );
        let ja_invalid = icf_hint(&abs_amfs, crate::icf::IcfStatus::Invalid, "ja").unwrap();
        assert!(
            ja_invalid.contains(&dir_str)
                && ja_invalid.contains("4105")
                && ja_invalid.contains("破損")
        );

        let en_missing = icf_hint(&abs_amfs, crate::icf::IcfStatus::Missing, "en").unwrap();
        assert!(
            en_missing.contains(&dir_str)
                && en_missing.contains("4105")
                && en_missing.contains("No ICF1 / ICF2 found")
        );
        let en_invalid = icf_hint(&abs_amfs, crate::icf::IcfStatus::Invalid, "en").unwrap();
        assert!(
            en_invalid.contains(&dir_str)
                && en_invalid.contains("4105")
                && en_invalid.contains("corrupted")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_is_idempotent_across_repeated_and_shrinking_declared_updates() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        srs_plugin::config! {
            struct Demo1Cfg {
                #[name(en = "X")]
                #[doc(en = "Demo setting")]
                x: i64 = 1,
            }
        }
        struct Demo1;
        impl Plugin for Demo1 {
            const NAME: &'static str = "demo";
            type Config = Demo1Cfg;
            type Uses = ();
            fn start(_: Ctx, _: Demo1Cfg, (): ()) -> Result<Self> {
                Ok(Self)
            }
        }

        srs_plugin::config! {
            struct Demo2Cfg {
                #[name(en = "Y")]
                #[doc(en = "Second setting")]
                y: bool = true,
            }
        }
        struct Demo2;
        impl Plugin for Demo2 {
            const NAME: &'static str = "demo2";
            type Config = Demo2Cfg;
            type Uses = ();
            fn start(_: Ctx, _: Demo2Cfg, (): ()) -> Result<Self> {
                Ok(Self)
            }
        }

        let dir = temp_dir("auto-idempotent");
        let cfg = dir.join("srs.toml");
        std::fs::write(&cfg, "[demo]\nx = 2\n").unwrap();

        let bus: &'static bus::Bus = Box::leak(Box::default());
        let core = crate::Core {
            config: cfg.clone(),
            plugins: dir.join("plugins"),
            ..std::default::Default::default()
        };
        let host = crate::Host::new(bus, core.clone());
        let ctx = host.context();

        let bridge = std::sync::Arc::new(crate::core::CoreBridge::new(core));
        let settled_bridge = std::sync::Arc::clone(&bridge);
        ctx.set_on_settled(move |c| {
            let lang = crate::config::language(&c.doc().get_str("srs.language", ""));
            settled_bridge.settings_declared(&c.instances.declared(lang));
        });

        let demo = crate::loader::collect_builtin(
            bus::PluginOrder::builtin(0, 1),
            srs_plugin::plugin::register::<Demo1>,
        );
        let auto = crate::loader::collect_builtin(
            bus::PluginOrder::builtin(0, 2),
            srs_plugin::plugin::register::<Auto>,
        );
        ctx.instances.add([
            crate::core::spec(bus::PluginOrder::builtin(0, 0), std::sync::Arc::clone(&bridge)),
            demo,
            auto,
        ]);
        ctx.instances.configure_quietly(ctx);

        let wait_contains = |needle: &str| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let text = std::fs::read_to_string(&cfg).unwrap();
                if text.contains(needle) {
                    return text;
                }
                assert!(Instant::now() < deadline, "timed out waiting for '{needle}' in:\n{text}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let initial = wait_contains("# Demo setting");
        assert!(initial.contains("x = 2"), "{initial}");

        // Overwrite with an un-alphabetized key pair; disabling `demo` must NOT rewrite the file.
        let edited = initial.replace("\nx = 2\n", "\nx = 2\nenable = false\n");
        std::fs::write(&cfg, &edited).unwrap();
        ctx.set_doc(std::sync::Arc::new(TomlDoc::parse(&edited)));
        ctx.instances.configure_quietly(ctx);

        let (tx, rx) = mpsc::channel();
        let watcher = bus.add_plugin("watcher", "").unwrap();
        let _sub = bus
            .service("srs")
            .unwrap()
            .member("srs.settings.declared")
            .and_then(|m| match m {
                bus::Member::State(s) => Some(s),
                _ => None,
            })
            .unwrap()
            .subscribe(
                &watcher,
                false,
                std::sync::Arc::new(move |_| {
                    let _ = tx.send(());
                }),
            );
        // Re-publishing identical declared content is a no-op.
        bridge.settings_declared(&ctx.instances.declared("en"));
        rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), edited);

        // Adding a new plugin triggers an update while preserving `x = 2\nenable = false`.
        let demo2 = crate::loader::collect_builtin(
            bus::PluginOrder::builtin(0, 3),
            srs_plugin::plugin::register::<Demo2>,
        );
        ctx.instances.add([demo2]);
        ctx.instances.configure_quietly(ctx);
        let updated = wait_contains("# Second setting");
        assert!(updated.contains("x = 2") && updated.contains("enable = false"), "{updated}");

        bus.remove_plugin(&watcher);
        ctx.instances.stop_all(ctx);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
