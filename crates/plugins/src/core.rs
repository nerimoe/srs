//! The service `srs`: what srs.exe itself knows, for plugins such as `launch` and `auto`. Its
//! settings, `[srs.*]`, are for the hook in the game.
//!
//! - `State`: `config`, `plugins`, `version`, `commit`, `command`, `hooks` and `dlls` (one per
//!   line), `debug` (`1` or nothing), `describe` (`1` when srs only says what plugins say, and starts
//!   nothing)
//! - `State`: `exit`, with a `u32` exit code (`MergeMode::Latest`)
//! - `State`: `srs.hook.ready`, when a process with the hook has read its settings (`MergeMode::Latest`)
//! - `State`: `language` of what srs writes to the config, e.g. `zh`
//! - `State`: `game_id` and `platform_id`, as `[srs.platform]` has them
//! - `State`: `srs.games`, what games look like on disk, as their plugins say
//!   (`Plugin::GAME_FILES`), whether they run or not, see "Games" in `docs/plugins.md`
//! - `State`: `game_version`, such as `2.55.00`, set by whoever knows the game, such as `auto`.
//!   Not set if nobody does
//! - `State`: `registry` (`MergeMode::Keyed`), values that games find in the registry of Windows in
//!   place of what is really there, one per line, see `srs_plugin::srs::RegValue`. The hook gets
//!   them when a game starts, and knows none by itself
//! - `State`: `paths` (`MergeMode::Keyed`), where games find files and folders instead of where
//!   they look, one `<from> <to>` per line, see `Srs::set_paths`. The same goes for them
//! - `State`: `names` (`MergeMode::Keyed`), where the names that games look up lead instead, one
//!   `<name> <where>` per line, see `Srs::set_names`. The same goes for them
//! - `State`: `addresses` (`MergeMode::Keyed`), where connections of games to an address go instead,
//!   one `<from> <to>` per line, see `Srs::set_addresses`. The same goes for them
//! - `State`: `ignored` (`MergeMode::Latest`), the sources that states do not hear, one
//!   `<state> <plugin> [<label>]` per line, see [`bus::Ignore`]. Those of every plugin count, and
//!   at once
//! - `State`: `network` (`MergeMode::Keyed`), the network that games believe the PC to be in, see
//!   `Srs::set_network`. The same goes for it
//! - `State`: `pc` (`MergeMode::Keyed`), what else the PC is like to games: its name, its time and
//!   what they may do to it, see `Srs::set_pc`. The same goes for it
//! - `State`: `functions` (`MergeMode::Keyed`), what functions of DLLs answer games, see
//!   `Srs::set_functions`. The same goes for them
//! - `State`: `srs.settings.declared`, what running plugins say about their settings: a TOML array
//!   of `[key, default, comment]` for settings and `[table, comment]` for sections (`MergeMode::Latest`)
//! - `Hook`: `tables`, which changes the seven above as all plugins together have them, before a game
//!   gets them: lines of `<table> <line>`, see `Srs::on_tables`
//! - `Hook`: `handshake`, run when a process with the hook connects, before it learns its devices
//!   and settings, for those who tell it something then, such as `devices`
//! - `State`: `setup`, `1` if srs was started to set it up and not to play (`srs.exe --setup`)
//! - `State`: `dipsw.1` to `dipsw.8`, the DIP switches of the cabinet, `[1]` for on and `[0]` for
//!   off. Plugins that know the cabinet set them; the plugin `system` gives them to the game when it
//!   connects, so a change applies the next time the game starts, as on a real cabinet. Unset ones
//!   are off, but for switch 1, which is on.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use srs_plugin::settings::{Config as _, Section};
use srs_plugin::srs::Tables;
use srs_plugin::{config, Ctx, Hook, MergeMode, Plugin, Result, State, Update};
use winhook::dprintf;
use winhook::toml::TomlValue;

use crate::config;
use crate::instances::{Declared, Spec, Updatable};

/// What srs.exe was started with.
#[derive(Clone, Default)]
pub struct Core {
    pub config: PathBuf,
    /// Where plugins are unless the config or `SRS_PLUGINS` say otherwise: `srs_plugins` next to
    /// srs.exe.
    pub plugins: PathBuf,
    pub version: String,
    pub commit: String,
    /// What to start, from the command line. Empty for whatever the config says.
    pub command: String,
    /// The DLLs that connect a process to srs, one for each kind of process (x64 and x86).
    pub hooks: Vec<String>,
    /// More DLLs to load into every process.
    pub dlls: Vec<String>,
    pub debug: bool,
    /// Only to say what plugins say, see `srs.exe --describe`. Nothing is started.
    pub describe: bool,
    /// Not to play but to set srs up, see `srs.exe --setup`: no game is started.
    pub setup: bool,
    /// Ends srs with an exit code.
    pub exit: Option<Arc<dyn Fn(u32) + Send + Sync>>,
}

/// The name of the folder of plugins. Not `plugins`, which MelonLoader and others have, too.
pub const PLUGINS: &str = "srs_plugins";

/// The DIP switches there are.
pub const DIPSW: u8 = 8;

static HOOKS: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Where plugins are: `SRS_PLUGINS`, else `setting` (`[srs] plugins`), else next to srs.exe.
pub(crate) fn plugins(core: &Core, setting: &str) -> PathBuf {
    if let Some(dir) = std::env::var_os("SRS_PLUGINS") {
        return dir.into();
    }
    if !setting.trim().is_empty() {
        return setting.trim().into();
    }
    if !core.plugins.as_os_str().is_empty() {
        return core.plugins.clone();
    }
    PLUGINS.into()
}

/// The x86 hook, which also hosts x86 DLLs of segatools.
pub(crate) fn x86_hook() -> Option<PathBuf> {
    let hooks = HOOKS.read().unwrap();
    hooks
        .iter()
        .find(|hook| winhook::pe::Arch::of_dll(hook) == Some(winhook::pe::Arch::X86))
        .map(PathBuf::from)
}

pub(crate) fn set_hooks(hooks: &[String]) {
    if !hooks.is_empty() {
        *HOOKS.write().unwrap() = hooks.to_vec();
    }
}

/// What plugins tell games of the cabinet: a state of `srs` each, which a game gets as it starts.
const TABLES: [&str; 8] =
    ["registry", "paths", "names", "addresses", "network", "pc", "functions", "watched"];

struct SrsHandles {
    hook_ready: State,
    file_written: State,
    settings_declared: State,
    settings_unused: State,
    settings_renamed: State,
    /// One for each of [`TABLES`].
    said: [State; TABLES.len()],
    updatable: State,
    handshake: Hook,
    tables: Hook,
}

/// Bridge between the host and the running `srs` plugin's SDK handles.
pub(crate) struct CoreBridge {
    core: Core,
    handles: Mutex<Option<SrsHandles>>,
    /// What `srs.games` says, see [`games_text`].
    games: Mutex<String>,
    /// Where plugins meet. Without it nothing is ignored, see [`Self::ignore`].
    bus: Option<&'static bus::Bus>,
}

/// What the games of `plugins` look like on disk, those of plugins that count more first: for each
/// a line `game <plugin>`, its `ids` and its `service`, and what the plugin says.
pub(crate) fn games_text(plugins: &[Spec]) -> String {
    let mut plugins: Vec<&Spec> = plugins.iter().filter(|p| !p.games.is_empty()).collect();
    plugins.sort_by_key(|p| std::cmp::Reverse(p.order));
    let mut text = String::new();
    for plugin in plugins {
        for files in &plugin.game_files {
            let service = plugin.provides.first().map_or("", String::as_str);
            text.push_str(&format!("game {}\nids {}\n", plugin.name, plugin.games.join(" ")));
            text.push_str(&format!("service {service}\n{}\n", files.trim()));
        }
    }
    text
}

impl CoreBridge {
    pub(crate) fn new(core: Core) -> Self {
        set_hooks(&core.hooks);
        Self { core, handles: Mutex::default(), games: Mutex::default(), bus: None }
    }

    pub(crate) fn on(mut self, bus: &'static bus::Bus) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Tells the bus which sources states do not hear, from the lines of `ignored`.
    fn ignore(&self, lines: &[String]) {
        let Some(bus) = self.bus else { return };
        let mut rules = Vec::new();
        for line in lines {
            let mut words = line.split_whitespace();
            let (Some(state), Some(plugin)) = (words.next(), words.next()) else {
                if !line.trim().is_empty() {
                    dprintf!(
                        "srs: '{line}' names no source to ignore: <state> <plugin> [<label>]\n"
                    );
                }
                continue;
            };
            let label: Vec<&str> = words.collect();
            let rule = bus::Ignore {
                state: state.into(),
                plugin: plugin.into(),
                label: (!label.is_empty()).then(|| label.join(" ")),
            };
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
        if bus.ignored() != rules {
            bus.set_ignored(rules);
        }
    }

    /// Keeps what `plugins` say of their games for when `srs` starts.
    pub(crate) fn know_games(&self, plugins: &[Spec]) {
        *self.games.lock().unwrap() = games_text(plugins);
    }

    pub(crate) fn plugins_dir(&self, setting: &str) -> PathBuf {
        plugins(&self.core, setting)
    }

    /// Lets plugins tell a process with the hook what it needs to know, before it asks.
    pub(crate) fn handshake(&self) {
        let hook = self.handles.lock().unwrap().as_ref().map(|h| h.handshake);
        if let Some(hook) = hook {
            hook.run(&[]);
        }
    }

    /// What a process with the hook gets: the settings of `srs`, and what plugins say of the
    /// cabinet.
    pub(crate) fn hook_settings(&self, mut settings: config::Values) -> config::Values {
        let handles = self.handles.lock().unwrap();
        let said = handles.as_ref().map(|h| (h.said.clone(), h.tables));
        drop(handles);
        // One thing per line. Some plugins change what others say.
        if let Some((states, hook)) = said {
            let mut tables = Tables::default();
            for (name, state) in TABLES.iter().zip(&states) {
                let text = state.value(|v| String::from_utf8_lossy(v.unwrap_or(&[])).into_owned());
                for line in text.lines().filter(|l| !l.trim().is_empty()) {
                    tables.push(name, line);
                }
            }
            if !hook.is_empty() {
                tables = Tables::decode(&hook.run(&tables.encode()).1);
            }
            for name in TABLES {
                let lines = tables.lines(name).iter().cloned().map(TomlValue::Str).collect();
                settings.insert(name.into(), TomlValue::Array(lines));
            }
        }
        settings
    }

    /// Tells plugins that a process with the hook has read its settings.
    pub(crate) fn hook_ready(&self) {
        let state = self.handles.lock().unwrap().as_ref().map(|h| h.hook_ready.clone());
        if let Some(state) = state {
            state.set(&[]);
        }
    }

    /// Tells plugins that a process with the hook has written to a file that they watch.
    pub(crate) fn file_written(&self, path: &str) {
        let state = self.handles.lock().unwrap().as_ref().map(|h| h.file_written.clone());
        if let Some(state) = state {
            state.set(path.as_bytes());
        }
    }

    /// Tells plugins, such as `auto`, what running plugins say about their settings: what they are
    /// called and what they do, in `lang`, and their defaults.
    /// The keys of the config that nothing uses, one per line. Before `settings_declared`, which
    /// is what `auto` waits for.
    pub(crate) fn settings_unused(&self, keys: &[String]) {
        let state = self.handles.lock().unwrap().as_ref().map(|h| h.settings_unused.clone());
        if let Some(state) = state {
            state.set(keys.join("\n").as_bytes());
        }
    }

    /// The sections that have another name now, one per line: the former name, a tab, the name.
    /// Before `settings_declared`, too.
    pub(crate) fn settings_renamed(&self, renamed: &[(String, String)]) {
        let state = self.handles.lock().unwrap().as_ref().map(|h| h.settings_renamed.clone());
        if let Some(state) = state {
            let lines: Vec<String> =
                renamed.iter().map(|(old, new)| format!("{old}\t{new}")).collect();
            state.set(lines.join("\n").as_bytes());
        }
    }

    pub(crate) fn settings_declared(&self, declared: &[Declared]) {
        let state = self.handles.lock().unwrap().as_ref().map(|h| h.settings_declared.clone());
        let Some(state) = state else { return };
        let items = declared.iter().map(|item| match item {
            Declared::Setting { key, value, comment } => TomlValue::Array(vec![
                TomlValue::Str(key.clone()),
                value.clone(),
                TomlValue::Str(comment.clone()),
            ]),
            Declared::Section { table, comment } => TomlValue::Array(vec![
                TomlValue::Str(table.clone()),
                TomlValue::Str(comment.clone()),
            ]),
        });
        state.set(&TomlValue::Array(items.collect()).encode());
    }

    /// Tells plugins, such as `update`, which plugins say where their updates are: one per line,
    /// name, version, update URL and DLL, separated by tabs.
    pub(crate) fn plugins_updatable(&self, plugins: &[Updatable]) {
        let state = self.handles.lock().unwrap().as_ref().map(|h| h.updatable.clone());
        let Some(state) = state else { return };
        let mut text = String::new();
        for plugin in plugins {
            let path = plugin.path.to_string_lossy();
            let fields = [&plugin.name, &plugin.version, &plugin.url, &*path];
            // Nothing that would end a field early.
            if fields.iter().any(|f| f.contains(['\t', '\n', '\r'])) {
                continue;
            }
            text.push_str(&fields.join("\t"));
            text.push('\n');
        }
        state.set(text.as_bytes());
    }
}

config! {
    #[name(en = "srs", zh = "srs", ja = "srs")]
    #[doc(
        en = "The settings of srs itself. Changes take effect when the game starts again.",
        zh = "srs 本身的设置。修改后在重新启动游戏时生效。",
        ja = "srs 本体の設定。変更はゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Language", zh = "语言", ja = "言語")]
        #[doc(
            en = "The language of the notes in the config file and of the web pages: en, zh or ja. Empty for that of Windows.
                  The notes in the config file are written anew whenever srs starts. Comments of your own stay, unless they are above a setting that srs knows.",
            zh = "配置文件中的说明和网页界面使用的语言：en、zh 或 ja。留空则跟随 Windows。
                  配置文件中的说明在每次启动时重新生成。自行添加的注释会保留，位于已知设置上方的除外。",
            ja = "設定ファイルの説明と Web 画面の言語：en、zh、ja のいずれか。空欄なら Windows に合わせます。
                  設定ファイルの説明は起動のたびに書き直されます。自分で書いたコメントは、既知の設定の上にあるもの以外は残ります。",
        )]
        language: String = "",
        #[name(en = "Plugin folder", zh = "插件文件夹", ja = "プラグインのフォルダー")]
        #[doc(
            en = "The folder that contains the plugins. Relative paths start at the game's folder. Empty: srs_plugins next to srs.exe. Takes effect when srs starts again.",
            zh = "存放插件的文件夹，相对路径以游戏所在目录为基准。留空则为 srs.exe 同目录下的 srs_plugins。重新启动 srs 后生效。",
            ja = "プラグインを置くフォルダー。相対パスはゲームのフォルダーが基準です。空欄なら srs.exe と同じ場所の srs_plugins。srs の再起動後に反映されます。",
        )]
        plugins: String = "",
        #[name(en = "Ignored sources", zh = "不采用的来源", ja = "無視する入力元")]
        #[doc(
            en = "Ignores values set by a plugin, one \"<name> <plugin>\" per entry. For example, \"chusan.test legacy\" prevents the segatools IO DLLs from pressing Test without affecting the keyboard. With a third word, only values the plugin sets under that label are ignored. `srs.exe --describe` shows the source of each value. Takes effect at once.",
            zh = "忽略指定插件给出的值，每条格式为 \"<名字> <插件>\"。例如 \"chusan.test legacy\" 使 segatools 的 IO DLL 无法按下 Test，键盘不受影响。加上第三项时，只忽略该插件以此标签给出的值。各值的来源可用 `srs.exe --describe` 查看。立即生效。",
            ja = "プラグインが出す値を使わないようにします。1 件ずつ \"<名前> <プラグイン>\" と書きます：\"chusan.test legacy\" なら segatools の IO DLL は Test を押せず、キーボードからは押せます。3 語目を書くと、そのラベルで出された値だけが対象です。誰が何を出しているかは `srs.exe --describe` で確認できます。すぐに反映されます。",
        )]
        ignore: Vec<String> = [] as [&str; 0],
        platform: Section<PlatformSettings>,
        gfx: Section<Gfx>,
        openssl: Section<Openssl>,
    }
}

config! {
    #[name(en = "Game", zh = "游戏", ja = "ゲーム")]
    #[doc(
        en = "The game and the type of cabinet. Detected and filled in by the auto plugin.",
        zh = "游戏和机台的型号，由 auto 插件自动识别并填写。",
        ja = "ゲームと筐体の種類。auto プラグインが自動で検出して記入します。",
    )]
    struct PlatformSettings {
        #[name(en = "Game ID", zh = "游戏 ID", ja = "ゲーム ID")]
        #[doc(
            en = "A four-letter code, e.g. SDEZ for maimai DX. The game reports an error if it does not match.",
            zh = "四位代码，例如 maimai DX 为 SDEZ。与游戏不符时游戏会报错。",
            ja = "4 文字のコード。例えば maimai DX は SDEZ。ゲームと合わないとエラーになります。",
        )]
        #[advanced]
        game_id: String = "",
        #[name(en = "Platform ID", zh = "平台 ID", ja = "プラットフォーム ID")]
        #[doc(
            en = "The type of cabinet, e.g. ACA1 for ALLS HX.",
            zh = "机台类型，例如 ALLS HX 为 ACA1。",
            ja = "筐体の種類。例えば ALLS HX は ACA1。",
        )]
        #[advanced]
        platform_id: String = "ACA1",
    }
}

config! {
    #[name(en = "Graphics", zh = "画面显示", ja = "グラフィック")]
    #[doc(
        en = "Window and display settings for Direct3D 9 games such as CHUNITHM. No effect on other games.",
        zh = "CHUNITHM 等 Direct3D 9 游戏的窗口和显示设置，对其他游戏无效。",
        ja = "CHUNITHM など Direct3D 9 ゲームのウィンドウと表示の設定。ほかのゲームには影響しません。",
    )]
    struct Gfx {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "When turned off, srs leaves the game window and Direct3D 9 untouched, for use with a third-party graphics mod.",
            zh = "关闭后不接管游戏窗口和 Direct3D 9，适用于改用第三方画面插件的情况。",
            ja = "オフにするとゲームのウィンドウと Direct3D 9 に介入しません。外部の画面 mod を使う場合に適しています。",
        )]
        #[advanced]
        enable: bool = true,
        #[name(en = "Windowed", zh = "窗口化", ja = "ウィンドウモード")]
        #[doc(
            en = "Forces the game into windowed mode instead of exclusive fullscreen.",
            zh = "强制游戏以窗口模式运行，而不是独占全屏。",
            ja = "排他フルスクリーンではなくウィンドウモードで起動します。",
        )]
        windowed: bool = false,
        #[name(en = "Window border", zh = "窗口边框", ja = "ウィンドウ枠")]
        #[doc(
            en = "Adds a title bar and border when windowed is enabled. Off: borderless window.",
            zh = "窗口化时保留标题栏和边框；关闭则为无边框窗口。",
            ja = "ウィンドウモード時にタイトルバーと枠を付けます。オフなら枠なしになります。",
        )]
        framed: bool = true,
        #[name(en = "Monitor", zh = "显示器编号", ja = "モニター番号")]
        #[doc(
            en = "The display the game uses. 0 is the primary display.",
            zh = "游戏使用的显示器，0 为主显示器。",
            ja = "ゲームが使うディスプレイ。0 はメインディスプレイです。",
        )]
        monitor: u32 = 0,
        #[name(en = "DPI aware", zh = "DPI 感知", ja = "DPI スケーリング無効化")]
        #[doc(
            en = "Marks the game DPI-aware so Windows desktop scaling does not stretch or blur it.",
            zh = "开启后按 1:1 物理像素显示，避免 Windows 桌面缩放把画面拉大或变糊。",
            ja = "Windows のデスクトップ倍率で引き伸ばされたりぼやけたりしないようにします。",
        )]
        #[advanced]
        dpi_aware: bool = true,
    }
}

config! {
    #[name(en = "OpenSSL fix", zh = "OpenSSL 修复", ja = "OpenSSL の修正")]
    #[doc(
        en = "The OpenSSL bundled with some games fails on newer Intel CPUs, which prevents them from going online. This works around the problem.",
        zh = "部分游戏自带的 OpenSSL 在较新的 Intel CPU 上出错，导致无法联网。开启后规避该问题。",
        ja = "一部のゲームに付属する OpenSSL は新しい Intel CPU で失敗し、オンラインに接続できません。オンにするとこの問題を回避します。",
    )]
    struct Openssl {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Applies only on affected CPUs.",
            zh = "仅在受影响的 CPU 上生效。",
            ja = "該当する CPU でのみ有効です。",
        )]
        #[advanced]
        enable: bool = true,
        #[name(en = "On any CPU", zh = "所有 CPU 都启用", ja = "どの CPU でも")]
        #[advanced]
        force_override: bool = false,
    }
}

pub struct Srs {
    /// What `[srs] ignore` has, among what other plugins add.
    ignored: State,
    language: State,
    /// The IDs of the game and of the kind of cabinet.
    game: [State; 2],
    #[allow(dead_code)]
    states: Vec<State>,
    bridge: Option<Arc<CoreBridge>>,
}

impl Drop for Srs {
    fn drop(&mut self) {
        if let Some(bridge) = &self.bridge {
            *bridge.handles.lock().unwrap() = None;
            bridge.ignore(&[]);
        }
    }
}

impl Srs {
    fn start_with(ctx: Ctx, settings: Settings, bridge: Option<Arc<CoreBridge>>) -> Result<Self> {
        let core = bridge.as_ref().map(|b| b.core.clone()).unwrap_or_default();
        let games = bridge.as_ref().map(|b| b.games.lock().unwrap().clone()).unwrap_or_default();
        let svc = ctx.provide("srs")?;
        let language = svc.state("language", MergeMode::Highest)?;
        language.set(config::language(&settings.language).as_bytes());
        let game = [
            svc.state("game_id", MergeMode::Highest)?,
            svc.state("platform_id", MergeMode::Highest)?,
        ];
        game[0].set(settings.platform.game_id.as_bytes());
        game[1].set(settings.platform.platform_id.as_bytes());
        let said = TABLES.map(|name| svc.state(name, MergeMode::Keyed));
        let said: Vec<State> = said.into_iter().collect::<Result<_>>()?;
        let said = said.try_into().unwrap_or_else(|_| unreachable!("one for each table"));
        let ignored = svc.state("ignored", MergeMode::Latest)?;
        if let Some(bridge) = bridge.clone() {
            // What every plugin names, together.
            let all = ignored.clone();
            ignored.subscribe(false, move |_| {
                let mut lines = Vec::new();
                all.sources(|source| {
                    lines.extend(String::from_utf8_lossy(source.data).lines().map(String::from));
                });
                bridge.ignore(&lines);
            })?;
        }
        ignored.set(settings.ignore.join("\n").as_bytes());
        // Before any other plugin starts, so that nothing of what they set is heard meanwhile.
        if let Some(bridge) = &bridge {
            bridge.ignore(&settings.ignore);
        }
        let mut states = Vec::new();
        for (name, val) in [
            ("config", core.config.to_string_lossy().as_bytes().to_vec()),
            ("plugins", plugins(&core, &settings.plugins).to_string_lossy().as_bytes().to_vec()),
            (
                "version",
                if core.version.is_empty() { env!("CARGO_PKG_VERSION") } else { &core.version }
                    .as_bytes()
                    .to_vec(),
            ),
            ("commit", core.commit.as_bytes().to_vec()),
            ("srs.games", games.into_bytes()),
            ("command", core.command.as_bytes().to_vec()),
            ("hooks", core.hooks.join("\n").as_bytes().to_vec()),
            ("dlls", core.dlls.join("\n").as_bytes().to_vec()),
            ("debug", if core.debug { b"1".to_vec() } else { Vec::new() }),
            ("setup", if core.setup { b"1".to_vec() } else { Vec::new() }),
            ("describe", if core.describe { b"1".to_vec() } else { Vec::new() }),
        ] {
            let st = svc.state(name, MergeMode::Highest)?;
            st.set(&val);
            states.push(st);
        }
        states.push(svc.state("game_version", MergeMode::Highest)?);
        let hook_ready = svc.state("srs.hook.ready", MergeMode::Latest)?;
        let file_written = svc.state("srs.file.written", MergeMode::Latest)?;
        let settings_declared = svc.state("srs.settings.declared", MergeMode::Latest)?;
        let settings_unused = svc.state("srs.settings.unused", MergeMode::Latest)?;
        let settings_renamed = svc.state("srs.settings.renamed", MergeMode::Latest)?;
        let updatable = svc.state("srs.plugins.updatable", MergeMode::Latest)?;
        let handshake = svc.hook("handshake")?;
        let tables = svc.hook("tables")?;
        for n in 1..=DIPSW {
            states.push(svc.state(&format!("dipsw.{n}"), MergeMode::Highest)?);
        }
        svc.state("exit", MergeMode::Latest)?.subscribe(false, move |u| {
            let Some(data) = u.data else { return };
            let code = data.try_into().map_or(0, u32::from_le_bytes);
            match &core.exit {
                Some(exit) => exit(code),
                None => dprintf!("srs: asked to exit with {code}, but nobody listens\n"),
            }
        })?;
        if let Some(bridge) = &bridge {
            *bridge.handles.lock().unwrap() = Some(SrsHandles {
                hook_ready,
                file_written,
                settings_declared,
                settings_unused,
                settings_renamed,
                said,
                updatable,
                handshake,
                tables,
            });
        }
        Ok(Self { ignored, language, game, states, bridge })
    }
}

pub(crate) fn spec(order: bus::PluginOrder, bridge: Arc<CoreBridge>) -> Spec {
    crate::loader::collect_builtin(order, |reg| {
        srs_plugin::plugin::register::<Srs>(reg);
        reg.on_init(move |ctx| {
            let running: Arc<Mutex<Option<Srs>>> = Arc::default();
            let last = Arc::clone(&running);
            ctx.on_stop(move || drop(last.lock().unwrap().take()));
            let plugin =
                Srs::start_with(ctx, Settings::read(&ctx.settings()), Some(Arc::clone(&bridge)))?;
            *running.lock().unwrap() = Some(plugin);
            ctx.on_update(move || match running.lock().unwrap().as_mut() {
                Some(plugin) => plugin.update(ctx, Settings::read(&ctx.settings())),
                None => Ok(Update::Restart),
            })
        });
    })
}

impl Plugin for Srs {
    const NAME: &'static str = "srs";
    const CATEGORY: srs_plugin::Category = srs_sega::category::SRS;
    const PROVIDES: &'static [&'static str] = &["srs"];
    type Config = Settings;
    type Uses = ();

    /// The hook gets its settings when a game process starts, and the others don't change.
    fn update(&mut self, _: Ctx, settings: Settings) -> Result<Update> {
        self.ignored.set(settings.ignore.join("\n").as_bytes());
        self.language.set(config::language(&settings.language).as_bytes());
        self.game[0].set(settings.platform.game_id.as_bytes());
        self.game[1].set(settings.platform.platform_id.as_bytes());
        dprintf!("srs: new [srs.*] settings apply to game processes that start from now on\n");
        Ok(Update::Applied)
    }

    fn start(ctx: Ctx, settings: Settings, (): ()) -> Result<Self> {
        Self::start_with(ctx, settings, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bus::{Bus, Member};

    #[test]
    fn hook_ready_sets_state_unconditionally_and_bridge_clears_on_stop() {
        let dir = std::env::temp_dir().join(format!("srs_core_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("srs.toml");
        std::fs::write(&cfg, "").unwrap();

        let bus: &'static Bus = Box::leak(Box::default());
        let host = crate::Host::new(bus, Core { config: cfg, ..Default::default() });
        let ctx = host.context();
        let bridge = CoreBridge::new(Core::default());
        let bridge = Arc::new(bridge);
        ctx.instances.add([spec(bus::PluginOrder::builtin(0, 0), Arc::clone(&bridge))]);
        ctx.instances.configure_quietly(ctx);

        // No subscriber is attached yet; hook_ready must still set the State unconditionally.
        bridge.hook_ready();
        let ready = match bus.service("srs").unwrap().member("srs.hook.ready").unwrap() {
            Member::State(s) => s,
            Member::Hook(_) => panic!("expected State"),
        };
        assert!(!ready.has_subscribers());
        assert_eq!(ready.value_bytes().as_deref(), Some(&[][..]));

        ctx.instances.stop_all(ctx);
        assert!(bridge.handles.lock().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The plugins from DLLs that say where their updates are reach `update` through `srs`, each
    /// DLL once.
    #[test]
    fn sources_named_in_the_settings_or_by_plugins_are_not_heard() {
        use crate::loader::builtin_spec;

        let dir = std::env::temp_dir().join(format!("srs_core_ignore_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("srs.toml");
        std::fs::write(&cfg, "[srs]\nignore = [\"board.test dll\"]\n").unwrap();
        let bus: &'static Bus = Box::leak(Box::default());
        let host = crate::Host::new(bus, Core { config: cfg, ..Default::default() });
        let ctx = host.context();
        let bridge = Arc::new(CoreBridge::new(Core::default()).on(bus));

        let board = builtin_spec(|reg| {
            reg.name("board").provides("board").on_init(|ctx| {
                let svc = ctx.provide("board")?;
                std::mem::forget(svc.state("test", MergeMode::Or)?);
                std::mem::forget(svc.state("coin", MergeMode::Or)?);
                Ok(())
            });
        });
        // Sets both, and stays as it is.
        let presses = |name: &'static str, also: &'static str| {
            builtin_spec(move |reg| {
                reg.name(name).uses("board").uses("srs").on_init(move |ctx| {
                    let board = ctx.service("board")?;
                    for state in ["test", "coin"] {
                        let state = Box::leak(Box::new(board.state_as(state, "io")?));
                        state.set(&[1]);
                    }
                    if !also.is_empty() {
                        let ignored = Box::leak(Box::new(ctx.service("srs")?.state("ignored")?));
                        ignored.set(also.as_bytes());
                    }
                    Ok(())
                });
            })
        };
        ctx.instances.add([
            spec(bus::PluginOrder::builtin(0, 0), Arc::clone(&bridge)),
            board,
            presses("dll", ""),
            presses("pad", "board.coin pad io\nboard.coin dll other"),
        ]);
        ctx.instances.configure_quietly(ctx);

        let value = |name: &str| {
            let Some(Member::State(state)) = bus.service("board").unwrap().member(name) else {
                panic!("no {name}")
            };
            let mut heard = Vec::new();
            state.for_each_source(|s| heard.push(s.plugin_name.to_str().unwrap().to_string()));
            heard.sort();
            heard
        };
        assert_eq!(value("test"), ["pad"]);
        // What a plugin names counts once srs has learnt of it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while value("coin") != ["dll"] {
            assert!(std::time::Instant::now() < deadline, "{:?}", value("coin"));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(value("test"), ["pad"]);
        ctx.instances.stop_all(ctx);
        assert_eq!(bus.ignored(), []);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plugins_learn_which_plugins_say_where_their_updates_are() {
        use crate::loader::{builtin_spec, Source};
        use srs_plugin::srs::{Srs as SrsService, Updatable};

        let dir = std::env::temp_dir().join(format!("srs_core_updatable_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("srs.toml");
        std::fs::write(&cfg, "[ext2]\nuse = \"ext\"\n").unwrap();
        let bus: &'static Bus = Box::leak(Box::default());
        let host = crate::Host::new(bus, Core { config: cfg, ..Default::default() });
        let ctx = host.context();
        let bridge = Arc::new(CoreBridge::new(Core::default()));

        let from_dll = |name: &str, url: &str, position: usize| {
            let url = url.to_string();
            let mut spec = builtin_spec(|reg| {
                reg.name(name).version("1.2.3").on_init(|_| Ok(()));
                if !url.is_empty() {
                    reg.update_url(&url);
                }
            });
            spec.order = bus::PluginOrder::external(0, position);
            spec.source = Some(Source { path: dir.join(format!("{name}.dll")), stamp: None });
            spec
        };
        let srs: Arc<std::sync::OnceLock<SrsService>> = Arc::default();
        let reader = {
            let srs = Arc::clone(&srs);
            builtin_spec(move |reg| {
                reg.name("reader").uses("srs").on_init(move |ctx| {
                    let _ = srs.set(ctx.service_as::<SrsService>()?);
                    Ok(())
                });
            })
        };
        ctx.instances.add([
            spec(bus::PluginOrder::builtin(0, 0), Arc::clone(&bridge)),
            from_dll("ext", "https://example.com/ext.json", 0),
            from_dll("plain", "", 1),
            reader,
        ]);
        ctx.instances.configure_quietly(ctx);
        bridge.plugins_updatable(&ctx.instances.updatable());

        let srs = srs.get().expect("reader runs");
        let ext = [Updatable {
            name: "ext".into(),
            version: "1.2.3".into(),
            url: "https://example.com/ext.json".into(),
            path: dir.join("ext.dll").to_string_lossy().into_owned(),
        }];
        // Not `ext2`, another instance of the same DLL, nor `plain`, which says nothing.
        assert_eq!(srs.updatable().unwrap(), ext);
        // Nor what another plugin says, which would name the file that is replaced.
        let forged = "ext\t9.9.9\thttps://example.com/ext.json\tC:\\Windows\\ext.dll\n";
        srs.interface.state("srs.plugins.updatable").unwrap().set(forged.as_bytes());
        assert_eq!(srs.updatable().unwrap(), ext);

        ctx.instances.stop_all(ctx);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
