//! Built-in `amdaemon` plugin: what amdaemon, SEGA's program for the cabinet and the network, is
//! started with. It reads the JSON files next to it, each changing what those before say, and each
//! only on a cabinet whose DIP switches match its `condition`: `config_server.json` for the server
//! of the shop, `config_sp.json` for one kind of cabinet, and so on. It knows no game.
//!
//! - Setting `delivery`: whether this cabinet is the server of the shop, which is DIP switch 1.
//! - State `path`: where amdaemon is, as `auto` finds it. None, no amdaemon.
//! - State `change`: changes to what the files say, one per line, `key = <JSON>`, such as
//!   `allnet_auth.type = "1.0"`. Of several for one key, that of the plugin loaded last counts.
//!   srs writes them to a file of its own, which comes last, each with the whole section that it
//!   is in: amdaemon knows nothing of a section that a file has turned off (`enable: false`) but
//!   that it is off, so one that only said `emoney.enable: true` would leave it without the
//!   rest, which amdaemon takes for a mistake and does not start with.
//! - It tells `launch` how to start amdaemon, through its hook `daemon`, as the files are then.
//! - When a game connects, it tells `devices` where the card reader is and how fast, as the files
//!   say for the DIP switches of the cabinet.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value as Json};

use std::sync::{Arc, Mutex};

use srs_plugin::device::{Declared, Devices, Transport};
use srs_plugin::srs::{DipSwitch, RegValue, Srs};
use srs_plugin::{config, Ctx, Flow, MergeMode, Plugin, Result, State, Update, When};
use winhook::dprintf;

/// Where amdaemon keeps what its payment service (e-money) is set up with.
const PAYMENT_KEYS: &str = r"HKLM\SOFTWARE\TFPaymentService";

/// The files amdaemon may have, in the order it reads them.
pub const FILES: &[&str] = &[
    "config_common.json",
    "config_server.json",
    "config_client.json",
    "config_cvt.json",
    "config_sp.json",
    "config_hook.json",
];

config! {
    #[name(en = "amdaemon", zh = "amdaemon", ja = "amdaemon")]
    #[doc(
        en = "The program of SEGA that comes with the game and talks to the cabinet and the network for it.",
        zh = "游戏附带的 SEGA 程序，负责与机台和网络通信。",
        ja = "ゲームに付属する SEGA のプログラム。筐体やネットワークとの通信を担います。",
    )]
    pub struct Settings {
        #[name(en = "Delivery", zh = "配信", ja = "配信")]
        #[doc(
            en = "server: this cabinet is the shop's server and distributes updates to the others. client: another cabinet is the server. Use server for a single cabinet.
                  Takes effect when the game starts again.",
            zh = "server：本机作为店内服务器，向其他机台分发更新。client：由另一台机台担任服务器。只有一台机台时选 server。
                  重新启动游戏后生效。",
            ja = "server：この筐体が店内サーバーとなり、ほかの筐体に更新を配信します。client：別の筐体がサーバーです。1 台のみの場合は server を選びます。
                  ゲームの再起動後に反映されます。",
        )]
        delivery: String = "server",
    }
}

impl Settings {
    fn server(&self) -> bool {
        self.delivery.trim() != "client"
    }
}

/// Reads a UTF-8 state value from its core-merged result.
fn read_text(state: &State) -> Option<String> {
    state.value(|v| v.map(|data| String::from_utf8_lossy(data).into_owned()))
}

/// Parses the core-merged `Keyed` `change` state (`key = <JSON>`) into structured JSON entries.
fn changes(state: &State) -> BTreeMap<String, Json> {
    let mut all = BTreeMap::new();
    state.value(|data| {
        let Some(data) = data else { return };
        for line in String::from_utf8_lossy(data).lines().filter(|l| !l.trim().is_empty()) {
            let parsed = line.split_once('=').and_then(|(key, value)| {
                Some((key.trim().to_string(), serde_json::from_str(value.trim()).ok()?))
            });
            match parsed {
                Some((key, value)) => _ = all.insert(key, value),
                None => dprintf!("amdaemon: what is '{line}'? Changes are key = <JSON>\n"),
            }
        }
    });
    all
}

/// Sets what `key` names, such as `allnet_auth.type`, in `all`, and makes what is on the way.
fn set(all: &mut Json, key: &str, value: &Json) {
    let mut parts: Vec<&str> = key.split('.').collect();
    let leaf = parts.pop().unwrap_or_default();
    let mut table = all;
    for part in parts {
        if !table.is_object() {
            *table = Json::Object(Map::new());
        }
        let map = table.as_object_mut().expect("made an object above");
        table = map.entry(part).or_insert_with(|| Json::Object(Map::new()));
    }
    if !table.is_object() {
        *table = Json::Object(Map::new());
    }
    table.as_object_mut().expect("made an object above").insert(leaf.to_string(), value.clone());
}

/// The section of a key, such as `allnet_auth` of `allnet_auth.type`.
fn section(key: &str) -> &str {
    key.split('.').next().unwrap_or(key)
}

/// What `over` says, and what `base` says that `over` does not.
fn deep(base: &mut Json, over: Json) {
    match (base, over) {
        (Json::Object(base), Json::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(old) => deep(old, value),
                    None => _ = base.insert(key, value),
                }
            }
        }
        (base, over) => *base = over,
    }
}

/// What a later file (`over`) makes of what the earlier ones say (`base`): in each section, what
/// it says and what they say that it does not. Of a section that they have turned off
/// (`enable: false`), amdaemon knows nothing else, so there the later file says all there is.
fn merge(base: &mut Json, over: Json) {
    let (Json::Object(base), Json::Object(over)) = (base, over) else { return };
    for (name, section) in over {
        let off = |old: &Json| old.get("enable") == Some(&Json::Bool(false));
        match base.get_mut(&name) {
            Some(old) if !off(old) => deep(old, section),
            _ => _ = base.insert(name, section),
        }
    }
}

/// Whether a file applies on a cabinet with these DIP switches (bit 0 is switch 1).
fn applies(json: &Json, dipsw: u8) -> bool {
    let condition = json.pointer("/condition/dipsw");
    let number = |key| condition.and_then(|c| c.get(key)).and_then(Json::as_u64).unwrap_or(0);
    u64::from(dipsw) & number("mask") == number("value")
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

/// The files next to amdaemon at `path`, as `path` names them.
fn files(path: &str) -> Vec<String> {
    let dir = Path::new(path).parent().unwrap_or(Path::new(""));
    let named = FILES.iter().map(|name| dir.join(name));
    named.filter(|file| file.exists()).map(|file| file.to_string_lossy().into_owned()).collect()
}

/// What the file of srs says: each section that a change is in, whole, as the files have it on a
/// cabinet with these DIP switches and with the changes.
fn changed_sections(path: &str, dipsw: u8, changes: &BTreeMap<String, Json>) -> Json {
    let all = effective(path, dipsw, changes);
    let sections = changes.keys().map(|key| section(key));
    let whole = sections.filter_map(|name| Some((name.to_string(), all.get(name)?.clone())));
    Json::Object(whole.collect())
}

/// The command line that starts amdaemon at `path` on a cabinet with these DIP switches, empty
/// without one.
fn command(path: &str, dipsw: u8, changes: &BTreeMap<String, Json>) -> String {
    let path = path.trim();
    if path.is_empty() {
        return String::new();
    }
    let mut configs: Vec<String> = files(path).iter().map(|c| quote(c)).collect();
    if !changes.is_empty() {
        let text = serde_json::to_string_pretty(&changed_sections(path, dipsw, changes))
            .expect("JSON of plain values");
        match write_changes(&text) {
            Ok(file) => configs.push(quote(&file.to_string_lossy())),
            Err(e) => dprintf!("amdaemon: cannot write the changes, they do not apply: {e}\n"),
        }
    }
    let mut args = vec![quote(path), "-f".to_string()];
    if !configs.is_empty() {
        args.push("-c".to_string());
        args.extend(configs);
    }
    args.join(" ")
}

/// What amdaemon makes of its files on a cabinet with these DIP switches.
fn effective(path: &str, dipsw: u8, changes: &BTreeMap<String, Json>) -> Json {
    let mut all = Json::Object(Map::new());
    for file in files(path) {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        match serde_json::from_str::<Json>(text.trim_start_matches('\u{feff}')) {
            Ok(json) if applies(&json, dipsw) => merge(&mut all, json),
            Ok(_) => {}
            Err(e) => dprintf!("amdaemon: cannot read {file}: {e}\n"),
        }
    }
    // A change says one thing of a section, and leaves the rest of it as it is.
    for (key, value) in changes {
        set(&mut all, key, value);
    }
    all
}

/// Where the card reader is and how fast, as amdaemon has it.
fn reader(settings: &Json) -> Option<Transport> {
    let port = settings.pointer("/aime/unit/0/port")?.as_u64()?;
    let high = settings.pointer("/aime/high_baudrate").and_then(Json::as_bool).unwrap_or(true);
    let baud_rate = if high { 115200 } else { 38400 };
    Some(Transport::Serial { port: port as u32, baud_rate })
}

/// The DIP switches of the cabinet as the hook gets them, switch 1 in bit 0.
fn dipsw(srs: &Srs) -> u8 {
    (1..=crate::core::DIPSW).fold(0, |bits, n| {
        let on = srs.dipsw(n).ok().and_then(|sw| sw.0.value(|v| v.map(|b| b.first() != Some(&0))));
        match on.unwrap_or(n == 1) {
            true => bits | 1 << (n - 1),
            false => bits,
        }
    })
}

pub struct Amdaemon {
    cabinet: When<(Srs, DipSwitch)>,
}

impl Plugin for Amdaemon {
    const NAME: &'static str = "amdaemon";
    const CATEGORY: srs_plugin::Category = srs_sega::category::GAME;
    const PROVIDES: &'static [&'static str] = &["amdaemon"];
    type Config = Settings;
    type Uses = ();

    fn start(ctx: Ctx, settings: Settings, (): ()) -> Result<Self> {
        let svc = ctx.provide("amdaemon")?;
        let (path, change) =
            (svc.state("path", MergeMode::Highest)?, svc.state("change", MergeMode::Keyed)?);
        let (l_path, l_change) = (path.clone(), change.clone());
        ctx.when_service("launch", move |ctx, launch| {
            let (path, change) = (l_path.clone(), l_change.clone());
            // Which files amdaemon reads is up to the DIP switches of the cabinet.
            ctx.when(move |_, srs: Srs| {
                let (path, change) = (path.clone(), change.clone());
                launch.hook("daemon")?.attach(move |h| {
                    let path = read_text(&path).unwrap_or_default();
                    let command = command(&path, dipsw(&srs), &changes(&change));
                    match command.is_empty() {
                        true => Flow::Continue,
                        false => {
                            h.set(command.as_bytes());
                            Flow::Stop
                        }
                    }
                })
            })?;
            Ok(())
        })?;
        let server = settings.server();
        let cabinet = ctx.when(move |_, (srs, devices): (Srs, Devices)| {
            let dipsw1 = srs.dipsw(1)?;
            dipsw1.set(server);
            // With e-money on, amdaemon makes keys for its payment service and writes to them,
            // which Windows only lets an administrator do: refused, it goes on with an error
            // (4105) and then neither takes coins nor spends credits. They are its own here.
            srs.set_registry(&[(PAYMENT_KEYS, "*", RegValue::Tree)])?;
            let declared: Arc<Mutex<Option<State>>> = Arc::default();
            let (h_path, h_change) = (path.clone(), change.clone());
            srs.on_handshake(move || {
                let path = read_text(&h_path).unwrap_or_default();
                if path.trim().is_empty() {
                    return;
                }
                let settings = effective(&path, dipsw(&srs), &changes(&h_change));
                if let Some(reader) = reader(&settings) {
                    if let Ok(state) = devices.declare(&[Declared::new("nfc", Some(reader))]) {
                        *declared.lock().unwrap() = Some(state);
                    }
                }
            })?;
            Ok((srs, dipsw1))
        })?;
        Ok(Self { cabinet })
    }

    fn update(&mut self, _: Ctx, settings: Settings) -> Result<Update> {
        if let Some((_, dipsw1)) = self.cabinet.get() {
            dipsw1.set(settings.server());
            dprintf!("amdaemon: the new delivery applies the next time the game starts\n");
        }
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_nest_and_keep_their_types() {
        let mut all = serde_json::json!({"credit": {"enable": true, "max_credit": 9}});
        set(&mut all, "allnet_auth.type", &Json::from("1.0"));
        set(&mut all, "net_delivery.use_aws_signature", &Json::from(false));
        set(&mut all, "credit.max_credit", &Json::from(24));
        assert_eq!(all["allnet_auth"]["type"], "1.0");
        assert_eq!(all["net_delivery"]["use_aws_signature"], false);
        assert_eq!(all["credit"], serde_json::json!({"enable": true, "max_credit": 24}));
        assert_eq!(section("allnet_auth.type"), "allnet_auth");
    }

    #[test]
    fn files_apply_by_dip_switches() {
        let sp: Json = serde_json::json!({"condition": {"dipsw": {"value": 0, "mask": 4}}});
        let cvt: Json = serde_json::json!({"condition": {"dipsw": {"value": 4, "mask": 4}}});
        let common: Json = serde_json::json!({"aime": {}});
        assert!(applies(&sp, 0b001) && !applies(&cvt, 0b001));
        assert!(!applies(&sp, 0b111) && applies(&cvt, 0b111));
        assert!(applies(&common, 0) && applies(&common, 0xFF));
    }

    #[test]
    fn later_files_change_what_earlier_ones_say() {
        let mut all = serde_json::json!({"aime": {"enable": true, "high_baudrate": true}});
        merge(
            &mut all,
            serde_json::json!({"aime": {"high_baudrate": false, "unit": [{"port": 4}]}}),
        );
        assert_eq!(all["aime"]["enable"], true);
        assert_eq!(reader(&all), Some(Transport::Serial { port: 4, baud_rate: 38400 }));
    }

    /// amdaemon does not start with a file that turns e-money on and says no more, after one that
    /// has turned it off: `"emoney.resource_path" is empty`.
    #[test]
    fn a_section_that_is_off_is_known_for_nothing_else_and_a_change_has_the_whole_of_it() {
        let dir = std::env::temp_dir().join(format!("srs_amdaemon_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let common = serde_json::json!({
            "allnet_accounting": {"enable": false, "mode": "A"},
            "emoney": {"enable": false, "resource_path": "tfps-res-pro", "log": {"level": 2}},
        });
        std::fs::write(dir.join("config_common.json"), common.to_string()).unwrap();
        // As files of others have it: on, and nothing else.
        let hook = serde_json::json!({"allnet_accounting": {"enable": true}});
        std::fs::write(dir.join("config_hook.json"), hook.to_string()).unwrap();
        let path = dir.join("amdaemon.exe").to_string_lossy().into_owned();

        let none = BTreeMap::new();
        let all = effective(&path, 1, &none);
        assert_eq!(all["allnet_accounting"], serde_json::json!({"enable": true}), "no mode");

        let on: BTreeMap<String, Json> = [("emoney.enable".to_string(), Json::from(true))].into();
        let written = changed_sections(&path, 1, &on);
        let whole = serde_json::json!({
            "emoney": {"enable": true, "resource_path": "tfps-res-pro", "log": {"level": 2}},
        });
        assert_eq!(written, whole, "only the section of the change, and all of it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_program_means_no_command() {
        assert_eq!(command("", 1, &BTreeMap::new()), "");
        assert_eq!(
            command(r"my dir\amdaemon.exe", 1, &BTreeMap::new()),
            r#""my dir\amdaemon.exe" -f"#
        );
    }
}
