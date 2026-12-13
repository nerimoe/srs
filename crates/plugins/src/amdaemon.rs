//! Built-in `amdaemon` plugin: what amdaemon is started with. SEGA's games that run on ALLS start
//! amdaemon with JSON files, each one changing what those before it say. `[amdaemon]` names the
//! files of the game, and `[amdaemon.override]` changes what they say; srs writes those changes to
//! a file of its own, which comes last.
//!
//! - `State`: `command`, the command line that starts amdaemon, empty if there is none. `launch`
//!   starts it unless `[launch] daemon` says otherwise.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;

use serde_json::{Map, Value as Json};

use srs_plugin::abi;
use srs_plugin::settings::{Config, Raw, Setting, Settings};
use srs_plugin::{Ctx, Plugin, Result, State, Update};
use winhook::dprintf;

/// The table of changes, and of nothing else.
const OVERRIDE: &str = "override";

/// `[amdaemon]`
pub struct Daemon {
    path: String,
    configs: Vec<String>,
    /// From `[amdaemon.override]`: the key within the JSON, dotted, and the value.
    changes: Vec<(String, Raw)>,
}

type Texts = [(&'static str, &'static str, &'static str); 3];

fn about(setting: Setting, texts: Texts) -> Setting {
    texts.into_iter().fold(setting, |setting, (lang, name, doc)| setting.text(lang, name, doc))
}

impl Config for Daemon {
    fn describe() -> Vec<Setting> {
        vec![
            about(Setting::section(""), [
                ("en", "amdaemon", "SEGA's program that the game talks to about the cabinet and the network. srs finds it in the game."),
                ("zh", "amdaemon", "游戏用来和机台、网络打交道的 SEGA 程序。srs 会在游戏里找到它。"),
                ("ja", "amdaemon", "ゲームが筐体やネットワークとやり取りする SEGA のプログラム。srs がゲームの中から見つけます。"),
            ]),
            about(Setting::new("path", Some(String::new())), [
                ("en", "Program", "Empty: no amdaemon, as for games that have none."),
                ("zh", "程序", "留空表示没有 amdaemon，有些游戏本来就没有。"),
                ("ja", "プログラム", "空欄なら amdaemon はありません。持たないゲームもあります。"),
            ])
            .advanced(),
            about(Setting::new("configs", Some(Vec::<String>::new())), [
                ("en", "Settings of the game", "The JSON files of the game, in this order. Those that come later change what those before say."),
                ("zh", "游戏的设置文件", "游戏自带的 JSON 文件，按这个顺序读取，后面的会改写前面的。"),
                ("ja", "ゲームの設定ファイル", "ゲームの JSON ファイルで、この順に読まれます。後のものが前のものを書き換えます。"),
            ])
            .advanced(),
            about(Setting::section(OVERRIDE), [
                ("en", "Changes", "Changes to what the files above say, such as allnet_auth.type = \"1.0\". They come last, so they win."),
                ("zh", "改动", "对上面那些文件内容的改动，例如 allnet_auth.type = \"1.0\"。它们最后生效，所以以这里为准。"),
                ("ja", "変更", "上のファイルの内容への変更。たとえば allnet_auth.type = \"1.0\"。最後に効くので、こちらが優先されます。"),
            ]),
            // Whatever amdaemon knows may be changed.
            Setting { kind: abi::VALUE_ANY, ..Setting::new::<bool>("*", None) },
        ]
    }

    fn read(settings: &Settings) -> Self {
        let prefix = format!("{OVERRIDE}.");
        let changes = settings
            .keys()
            .into_iter()
            .filter_map(|key| {
                let inner = key.strip_prefix(&prefix)?.to_string();
                Some((inner, settings.raw(&key)?))
            })
            .collect();
        Self {
            path: settings.get("path").unwrap_or_default(),
            configs: settings.get("configs").unwrap_or_default(),
            changes,
        }
    }
}

fn json(raw: &Raw) -> Json {
    match raw {
        Raw::Bool(b) => Json::Bool(*b),
        Raw::Int(n) => Json::from(*n),
        Raw::Str(s) => Json::String(s.clone()),
        Raw::List(items) => Json::Array(items.iter().map(json).collect()),
    }
}

/// `allnet_auth.type = "1.0"` becomes `{"allnet_auth": {"type": "1.0"}}`.
fn changes_as_json(changes: &[(String, Raw)]) -> Json {
    let mut root = Map::new();
    for (key, value) in changes {
        let mut parts: Vec<&str> = key.split('.').collect();
        let leaf = parts.pop().unwrap_or_default();
        let mut table = &mut root;
        for part in parts {
            let entry = table.entry(part).or_insert_with(|| Json::Object(Map::new()));
            if !entry.is_object() {
                *entry = Json::Object(Map::new());
            }
            table = entry.as_object_mut().expect("made an object above");
        }
        table.insert(leaf.to_string(), json(value));
    }
    Json::Object(root)
}

fn quote(arg: &str) -> String {
    match arg.contains([' ', '\t']) {
        true => format!("\"{arg}\""),
        false => arg.to_string(),
    }
}

/// Where srs keeps what it makes, also the hook DLLs.
fn dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from);
    base.join("srs")
}

/// Writes the changes to a file named after what is in it, and removes those of other changes.
fn write_changes(text: &str) -> std::io::Result<PathBuf> {
    let dir = dir();
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    let path = dir.join(format!("amdaemon-{:016x}.json", hasher.finish()));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
        std::fs::create_dir_all(&dir)?;
        let temp = dir.join(format!("amdaemon-{}.tmp", std::process::id()));
        std::fs::write(&temp, text)?;
        std::fs::rename(&temp, &path)?;
    }
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("amdaemon-") && name.ends_with(".json") && entry.path() != path {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(path)
}

/// The command line that starts amdaemon, empty without one.
fn command(settings: &Daemon) -> String {
    if settings.path.trim().is_empty() {
        return String::new();
    }
    let mut args = vec![quote(settings.path.trim()), "-f".to_string()];
    let mut configs: Vec<String> = settings.configs.iter().map(|c| quote(c)).collect();
    if !settings.changes.is_empty() {
        let text = serde_json::to_string_pretty(&changes_as_json(&settings.changes))
            .expect("JSON of plain values");
        match write_changes(&text) {
            Ok(path) => configs.push(quote(&path.to_string_lossy())),
            Err(e) => dprintf!("amdaemon: cannot write the changes, they do not apply: {e}\n"),
        }
    }
    if !configs.is_empty() {
        args.push("-c".to_string());
        args.extend(configs);
    }
    args.join(" ")
}

pub struct Amdaemon {
    command: State,
}

impl Plugin for Amdaemon {
    const NAME: &'static str = "amdaemon";
    const PROVIDES: &'static [&'static str] = &["amdaemon"];
    type Config = Daemon;
    type Uses = ();

    fn start(ctx: Ctx, settings: Daemon, (): ()) -> Result<Self> {
        let command = ctx.provide("amdaemon")?.state("command")?;
        command.set(self::command(&settings).as_bytes());
        Ok(Self { command })
    }

    fn update(&mut self, _: Ctx, settings: Daemon) -> Result<Update> {
        self.command.set(command(&settings).as_bytes());
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_nest_and_keep_their_types() {
        let changes = [
            ("allnet_auth.type".to_string(), Raw::Str("1.0".into())),
            ("net_delivery.use_aws_signature".to_string(), Raw::Bool(false)),
            ("emoney.enable".to_string(), Raw::Bool(false)),
            ("credit.max_credit".to_string(), Raw::Int(24)),
        ];
        let json = changes_as_json(&changes);
        assert_eq!(json["allnet_auth"]["type"], "1.0");
        assert_eq!(json["net_delivery"]["use_aws_signature"], false);
        assert_eq!(json["emoney"]["enable"], false);
        assert_eq!(json["credit"]["max_credit"], 24);
    }

    #[test]
    fn no_program_means_no_command() {
        let settings =
            Daemon { path: String::new(), configs: vec!["a.json".into()], changes: vec![] };
        assert_eq!(command(&settings), "");
        let settings = Daemon {
            path: r"bin\amdaemon.exe".into(),
            configs: vec![r"bin\config_common.json".into(), r"my dir\x.json".into()],
            changes: vec![],
        };
        assert_eq!(
            command(&settings),
            r#"bin\amdaemon.exe -f -c bin\config_common.json "my dir\x.json""#
        );
    }
}
