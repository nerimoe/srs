//! The service `srs`: what srs.exe itself knows, for plugins such as `launch` and `auto`. Its
//! settings, `[srs.*]`, are for the hook in the game.
//!
//! - `State`: `config`, `plugins`, `version`, `commit`, `command`, `hooks` and `dlls` (one per
//!   line), `debug` (`1` or nothing), `describe` (`1` when srs only says what plugins say, and starts
//!   nothing)
//! - `State`: `exit`, with a `u32` exit code (`MergeMode::Latest`)
//! - `State`: `srs.hook.ready`, when a process with the hook has read its settings (`MergeMode::Latest`)
//! - `State`: `language` of what srs writes to the config, e.g. `zh`
//! - `State`: `srs.settings.declared`, what running plugins say about their settings: a TOML array
//!   of `[key, default, comment]` for settings and `[table, comment]` for sections (`MergeMode::Latest`)
//! - `Hook`: `handshake`, run when a process with the hook connects, before it learns its devices
//!   and settings, for those who tell it something then, such as `devices`
//! - `State`: `dipsw.1` to `dipsw.8`, the DIP switches of the cabinet, `[1]` for on and `[0]` for
//!   off. Plugins that know the cabinet set them; the hook reads them when it connects, so a change
//!   applies the next time the game starts, as on a real cabinet. Unset ones are off, but for
//!   switch 1, which is on.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use srs_plugin::settings::{Config as _, Section};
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

struct SrsHandles {
    hook_ready: State,
    settings_declared: State,
    updatable: State,
    handshake: Hook,
    dipsw: Vec<State>,
}

/// Bridge between the host and the running `srs` plugin's SDK handles.
pub(crate) struct CoreBridge {
    core: Core,
    handles: Mutex<Option<SrsHandles>>,
}

impl CoreBridge {
    pub(crate) fn new(core: Core) -> Self {
        set_hooks(&core.hooks);
        Self { core, handles: Mutex::default() }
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
        let dipsw = self.handles.lock().unwrap().as_ref().map(|h| h.dipsw.clone());
        if let Some(dipsw) = dipsw {
            for (idx, state) in dipsw.iter().enumerate() {
                state.value(|value| {
                    if let Some(value) = value {
                        let on = value.first().is_some_and(|&b| b != 0);
                        settings.insert(format!("system.dipsw{}", idx + 1), TomlValue::Bool(on));
                    }
                });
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

    /// Tells plugins, such as `auto`, what running plugins say about their settings: what they are
    /// called and what they do, in `lang`, and their defaults.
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
        en = "The settings of srs itself, mostly for the game. They apply when the game starts again.",
        zh = "srs 本身的设置，大多是给游戏用的。改动后重新启动游戏才生效。",
        ja = "srs 本体の設定で、ほとんどはゲーム向けです。変更はゲームを再起動すると反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Language of this file", zh = "本文件的语言", ja = "このファイルの言語")]
        #[doc(
            en = "The language of what srs writes to this file: en, zh or ja. Empty for that of Windows.
                  srs writes all of it anew whenever it starts. Comments of your own stay, unless they are above a setting that srs knows.",
            zh = "srs 往这个文件里写说明时用的语言：en、zh 或 ja。留空则跟随 Windows。
                  每次启动 srs 都会重新写一遍所有说明。你自己写的注释会保留，写在 srs 认识的设置上方的除外。",
            ja = "srs がこのファイルに書く説明の言語：en、zh、ja のいずれか。空欄なら Windows に合わせます。
                  srs は起動のたびに説明をすべて書き直します。自分で書いたコメントは、srs が知っている設定の上にあるもの以外は残ります。",
        )]
        language: String = "",
        #[name(en = "Plugin folder", zh = "插件文件夹", ja = "プラグインのフォルダー")]
        #[doc(
            en = "Where srs looks for plugins, from where the game is. Empty for srs_plugins next to srs.exe. Takes effect when srs starts again.",
            zh = "srs 寻找插件的文件夹，相对路径从游戏所在目录算起。留空则为 srs.exe 旁边的 srs_plugins。重新启动 srs 后生效。",
            ja = "srs がプラグインを探すフォルダー。相対パスはゲームのある場所から。空欄なら srs.exe の隣の srs_plugins。srs の再起動後に反映されます。",
        )]
        plugins: String = "",
        platform: Section<PlatformSettings>,
        keychip: Section<Keychip>,
        vfs: Section<Vfs>,
        dns: Section<Dns>,
        netenv: Section<Netenv>,
        pcbid: Section<Pcbid>,
        system: Section<System>,
        clock: Section<Clock>,
        amvideo: Section<Amvideo>,
        gfx: Section<Gfx>,
        misc: Section<Misc>,
        openssl: Section<Openssl>,
        dvd: Section<Dvd>,
    }
}

config! {
    #[name(en = "Game", zh = "游戏", ja = "ゲーム")]
    #[doc(
        en = "Which game and which kind of cabinet this is. auto fills them in from the game.",
        zh = "这是哪款游戏、哪种机台。由 auto 根据游戏自动填写。",
        ja = "どのゲームで、どの筐体か。auto がゲームから自動で記入します。",
    )]
    struct PlatformSettings {
        #[name(en = "Game ID", zh = "游戏 ID", ja = "ゲーム ID")]
        #[doc(
            en = "Four letters, e.g. SDEZ for maimai DX. The game stops with an error if it does not match.",
            zh = "四位代码，例如 maimai DX 是 SDEZ。和游戏不符时游戏会报错。",
            ja = "4 文字のコード。例えば maimai DX は SDEZ。ゲームと合わないとエラーになります。",
        )]
        #[advanced]
        game_id: String = "",
        #[name(en = "Platform ID", zh = "平台 ID", ja = "プラットフォーム ID")]
        #[doc(
            en = "The kind of cabinet, e.g. ACA1 for ALLS HX.",
            zh = "机台类型，例如 ALLS HX 是 ACA1。",
            ja = "筐体の種類。例えば ALLS HX は ACA1。",
        )]
        #[advanced]
        platform_id: String = "ACA1",
    }
}

config! {
    #[name(en = "Keychip", zh = "Keychip（加密狗）", ja = "キーチップ")]
    #[doc(
        en = "The keychip of the cabinet. Online, servers tell cabinets apart by its serial number.",
        zh = "机台的 keychip。联网时，服务器靠它的序列号区分各台机器。",
        ja = "筐体のキーチップ。オンラインでは、サーバーはそのシリアル番号で筐体を見分けます。",
    )]
    struct Keychip {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Off: the game looks for a real keychip, and does not start without one.",
            zh = "关闭后游戏会寻找真实的 keychip，没有就无法启动。",
            ja = "オフにするとゲームは本物のキーチップを探し、なければ起動しません。",
        )]
        #[advanced]
        enable: bool = true,
        #[name(en = "Serial number", zh = "序列号", ja = "シリアル番号")]
        #[doc(
            en = "Such as A69E-01A88888888. Servers may give you one of your own.",
            zh = "例如 A69E-01A88888888。服务器可能会给你一个专用的序列号。",
            ja = "A69E-01A88888888 のような形式。サーバーから専用のものをもらうこともあります。",
        )]
        id: String = "A69E-01A88888888",
        #[name(en = "Other game ID", zh = "另行指定游戏 ID", ja = "別のゲーム ID")]
        #[doc(
            en = "Empty for that of [srs.platform]. Anything the game does not expect only leads to an error.",
            zh = "留空则使用 [srs.platform] 的。填和游戏不符的值只会让游戏报错。",
            ja = "空欄なら [srs.platform] のもの。ゲームが想定しない値はエラーになるだけです。",
        )]
        #[advanced]
        game_id: String = "",
        #[name(en = "Other platform ID", zh = "另行指定平台 ID", ja = "別のプラットフォーム ID")]
        #[doc(
            en = "Empty for that of [srs.platform].",
            zh = "留空则使用 [srs.platform] 的。",
            ja = "空欄なら [srs.platform] のもの。",
        )]
        #[advanced]
        platform_id: String = "",
        #[name(en = "Network of the shop", zh = "店铺网段", ja = "店舗のネットワーク")]
        #[doc(
            en = "The network the game believes to be in. The same for every cabinet of a shop.",
            zh = "游戏认为自己所在的局域网。同一店铺的机台要相同。",
            ja = "ゲームが自分のいると思うネットワーク。同じ店舗の筐体はすべて同じにします。",
        )]
        #[advanced]
        subnet: String = "192.168.100.0",
        #[name(en = "Region", zh = "地区", ja = "地域")]
        #[doc(
            en = "1 Japan, 2 USA, 4 export (Asia), 8 China. Most games go by another setting instead.",
            zh = "1 日本，2 美国，4 出口版（亚洲），8 中国。多数游戏实际以别处的设置为准。",
            ja = "1 日本、2 アメリカ、4 輸出版（アジア）、8 中国。多くのゲームは別の設定に従います。",
        )]
        #[advanced]
        region: u32 = 1,
        #[name(en = "System flags", zh = "系统标志", ja = "システムフラグ")]
        #[doc(
            en = "Their meaning is unclear. Changing them has no effect on almost any game.",
            zh = "含义不明。对绝大多数游戏，改了都没有效果。",
            ja = "意味ははっきりしていません。ほとんどのゲームでは変えても効果がありません。",
        )]
        #[advanced]
        system_flag: u32 = 0x64,
    }
}

config! {
    #[name(en = "Game data folders", zh = "游戏数据文件夹", ja = "ゲームデータのフォルダー")]
    #[doc(
        en = "The folders that the game takes for the drives of a cabinet, next to the game.",
        zh = "游戏当作机台各个盘使用的文件夹，相对于游戏所在的位置。",
        ja = "ゲームが筐体のドライブとして使うフォルダー。ゲームのある場所からの相対パスです。",
    )]
    struct Vfs {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Off: the game looks for the drives of a cabinet, and usually does not find its data.",
            zh = "关闭后游戏会去找机台上的盘，通常就找不到数据了。",
            ja = "オフにするとゲームは筐体のドライブを探し、たいていデータが見つからなくなります。",
        )]
        #[advanced]
        enable: bool = true,
        #[name(en = "amfs", zh = "amfs", ja = "amfs")]
        #[doc(
            en = "System files of the cabinet, such as ICF1.",
            zh = "机台的系统文件，例如 ICF1。",
            ja = "ICF1 などの筐体のシステムファイル。",
        )]
        amfs: String = "",
        #[name(en = "option", zh = "option", ja = "option")]
        #[doc(
            en = "Updates and events, such as A000 or A001.",
            zh = "更新和活动数据，例如 A000、A001。",
            ja = "A000、A001 などのアップデートやイベントのデータ。",
        )]
        option: String = "",
        #[name(en = "appdata", zh = "appdata", ja = "appdata")]
        #[doc(
            en = "Where the game keeps what it saves.",
            zh = "游戏保存数据的地方。",
            ja = "ゲームが保存するデータの置き場所。",
        )]
        appdata: String = "",
    }
}

config! {
    #[name(en = "Servers", zh = "服务器", ja = "サーバー")]
    #[doc(
        en = "Where the game goes online.",
        zh = "游戏联网时连接的地方。",
        ja = "ゲームがオンラインで接続する先。",
    )]
    struct Dns {
        #[name(en = "Server", zh = "服务器", ja = "サーバー")]
        #[doc(
            en = "The address of the server for everything the game does online. Your server tells you what to put here.",
            zh = "游戏所有联网功能都连到这个地址。填你所用服务器提供的地址。",
            ja = "ゲームのオンライン機能すべての接続先。使うサーバーから案内されたアドレスを書きます。",
        )]
        default: String = "127.0.0.1",
        #[name(en = "Router", zh = "路由器", ja = "ルーター")]
        #[doc(
            en = "Only for tenporouter.loc. Empty for the server above.",
            zh = "仅用于 tenporouter.loc。留空则使用上面的服务器。",
            ja = "tenporouter.loc 専用。空欄なら上のサーバー。",
        )]
        #[advanced]
        router: String = "",
        #[name(en = "Startup", zh = "启动认证", ja = "起動時の認証")]
        #[doc(
            en = "Only for naominet.jp. Empty for the server above.",
            zh = "仅用于 naominet.jp。留空则使用上面的服务器。",
            ja = "naominet.jp 専用。空欄なら上のサーバー。",
        )]
        #[advanced]
        startup: String = "",
        #[name(en = "Billing", zh = "计费", ja = "課金")]
        #[doc(
            en = "Only for ib.naominet.jp. Empty for the server above.",
            zh = "仅用于 ib.naominet.jp。留空则使用上面的服务器。",
            ja = "ib.naominet.jp 専用。空欄なら上のサーバー。",
        )]
        #[advanced]
        billing: String = "",
        #[name(en = "Aime", zh = "Aime", ja = "Aime")]
        #[doc(
            en = "Only for aime.naominet.jp, where cards are looked up. Empty for the server above.",
            zh = "仅用于 aime.naominet.jp，也就是查询卡片的地方。留空则使用上面的服务器。",
            ja = "aime.naominet.jp（カードの照会先）専用。空欄なら上のサーバー。",
        )]
        #[advanced]
        aimedb: String = "",
    }
}

config! {
    #[name(en = "Network of the shop", zh = "店内网络", ja = "店内ネットワーク")]
    #[doc(
        en = "Makes the game believe that it is in the network of a shop. Without it, most games report a network error.",
        zh = "让游戏以为自己接在店铺的局域网里。没有它，多数游戏会报网络错误。",
        ja = "ゲームに店舗のネットワークにいると思わせます。これがないと多くのゲームはネットワークエラーになります。",
    )]
    struct Netenv {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Off: the game sees the actual network of this PC.",
            zh = "关闭后游戏看到的是这台电脑真实的网络。",
            ja = "オフにするとゲームはこの PC の実際のネットワークを見ます。",
        )]
        #[advanced]
        enable: bool = true,
        #[name(en = "Number of this cabinet", zh = "本机编号", ja = "この筐体の番号")]
        #[doc(
            en = "The last part of its address, e.g. 11 for 192.168.100.11. Different for each cabinet that plays together.",
            zh = "本机地址的最后一段，例如 11 即 192.168.100.11。一起联机的每台机器都要不同。",
            ja = "アドレスの最後の部分。例えば 11 なら 192.168.100.11。一緒に遊ぶ筐体ごとに変えます。",
        )]
        addr_suffix: u8 = 11,
        #[name(en = "Number of the router", zh = "路由器编号", ja = "ルーターの番号")]
        #[doc(
            en = "The last part of the address of the router of the shop.",
            zh = "店内路由器地址的最后一段。",
            ja = "店舗のルーターのアドレスの最後の部分。",
        )]
        #[advanced]
        router_suffix: u8 = 254,
        #[name(en = "MAC address", zh = "MAC 地址", ja = "MAC アドレス")]
        #[doc(
            en = "Empty for that of the network card.",
            zh = "留空则使用网卡的。",
            ja = "空欄ならネットワークカードのもの。",
        )]
        #[advanced]
        mac_addr: String = "",
        #[name(en = "Pass on broadcasts", zh = "转发广播", ja = "ブロードキャストを転送")]
        #[doc(
            en = "Sends what the game says to every cabinet of the shop to the broadcast address below, so that cabinets on your network find each other.",
            zh = "把游戏发给店内所有机台的消息转发到下面的广播地址，让你网络里的机台能互相找到。",
            ja = "ゲームが店内の全筐体に送るものを下のブロードキャストアドレスへ送り、ネットワーク内の筐体が互いを見つけられるようにします。",
        )]
        #[advanced]
        redirect_broadcast: bool = true,
        #[name(en = "Broadcast address", zh = "广播地址", ja = "ブロードキャストアドレス")]
        #[doc(
            en = "Empty for that of the actual network.",
            zh = "留空则使用真实网络的。",
            ja = "空欄なら実際のネットワークのもの。",
        )]
        #[advanced]
        broadcast: String = "",
    }
}

config! {
    #[name(en = "Board", zh = "主板", ja = "基板")]
    #[doc(
        en = "The serial number of the board of the cabinet.",
        zh = "机台主板的序列号。",
        ja = "筐体の基板のシリアル番号。",
    )]
    struct Pcbid {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[advanced]
        enable: bool = true,
        #[name(en = "Serial number", zh = "序列号", ja = "シリアル番号")]
        #[doc(
            en = "Such as ACAE01A99999999.",
            zh = "例如 ACAE01A99999999。",
            ja = "ACAE01A99999999 のような形式。",
        )]
        #[advanced]
        serial_no: String = "ACAE01A99999999",
    }
}

config! {
    #[name(en = "Cabinet", zh = "机台", ja = "筐体")]
    #[doc(
        en = "Settings of the board of the cabinet. Its DIP switches follow from the kind of cabinet and from [amdaemon] delivery.",
        zh = "机台主板的设置。主板上的 DIP 开关由机台类型和 [amdaemon] 的 delivery 决定。",
        ja = "筐体の基板の設定。基板の DIP スイッチは筐体の種類と [amdaemon] の delivery で決まります。",
    )]
    struct System {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[advanced]
        enable: bool = true,
        #[name(en = "Free play", zh = "免费游玩", ja = "フリープレイ")]
        #[doc(
            en = "Play without coins.",
            zh = "不用投币即可游玩。",
            ja = "コインなしで遊べます。",
        )]
        freeplay: bool = false,
    }
}

config! {
    #[name(en = "Clock", zh = "时钟", ja = "時計")]
    struct Clock {
        #[name(en = "Japanese time", zh = "日本时区", ja = "日本時間")]
        #[doc(
            en = "Makes the game believe that it is in Japan. Games of SEGA misbehave in other time zones.",
            zh = "让游戏以为自己在日本。SEGA 的游戏在其他时区会出现各种问题。",
            ja = "ゲームに日本にいると思わせます。SEGA のゲームは他のタイムゾーンでは不具合が出ます。",
        )]
        #[advanced]
        timezone: bool = true,
        #[name(en = "Skip maintenance", zh = "跳过维护时间", ja = "メンテナンスを飛ばす")]
        #[doc(
            en = "Squeezes each day into 19 hours, so that the game never gets to its daily maintenance. The time in the game is wrong then.",
            zh = "把每天压缩成 19 小时，让游戏永远不进入每日维护时段。代价是游戏里的时间不准。",
            ja = "1 日を 19 時間に縮め、ゲームが毎日のメンテナンス時間に入らないようにします。その分ゲーム内の時刻はずれます。",
        )]
        timewarp: bool = false,
        #[name(en = "Let the game set the clock", zh = "允许游戏改时间", ja = "時計の変更を許可")]
        #[doc(
            en = "Lets the game change the clock and the time zone of Windows.",
            zh = "允许游戏修改 Windows 的时间和时区。",
            ja = "ゲームが Windows の時刻とタイムゾーンを変更できるようにします。",
        )]
        #[advanced]
        writeable: bool = false,
    }
}

config! {
    #[name(en = "Screen", zh = "屏幕", ja = "画面")]
    #[doc(
        en = "Stands in for the part of the cabinet that sets the resolution and the orientation of the screen (amvideo.dll).",
        zh = "代替机台上负责设置屏幕分辨率和方向的组件（amvideo.dll）。",
        ja = "画面の解像度と向きを設定する筐体の部品（amvideo.dll）の代わりをします。",
    )]
    struct Amvideo {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Off: the game needs the real amvideo.dll for your graphics card, and the settings in the registry that go with it.",
            zh = "关闭后游戏需要和你的显卡对应的真实 amvideo.dll，以及配套的注册表设置。",
            ja = "オフにすると、グラフィックカードに合った本物の amvideo.dll と、対応するレジストリ設定が必要になります。",
        )]
        #[advanced]
        enable: bool = true,
    }
}

config! {
    #[name(en = "Graphics", zh = "画面显示", ja = "グラフィック")]
    #[doc(
        en = "Windowed mode and display settings for D3D9 games such as CHUNITHM. No effect on games whose executable is not hooked.",
        zh = "用于 CHUNITHM 等 D3D9 游戏的窗口化与显示设置；对不挂载游戏本体的游戏无效。",
        ja = "CHUNITHM などの D3D9 ゲーム向けのウィンドウ化・表示設定。ゲーム本体をフックしないタイトルには影響しません。",
    )]
    struct Gfx {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Off: leaves window creation and Direct3D9 untouched, e.g. when using an external graphics mod.",
            zh = "关闭后完全不接管游戏窗口和 Direct3D9（例如改用第三方画面插件时）。",
            ja = "オフにするとウィンドウ作成と Direct3D9 に介入しません（外部の画面 mod を使う場合など）。",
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
            en = "Adapter index to run on (0 = primary display).",
            zh = "使用的显示器适配器编号（0 为主显示器）。",
            ja = "使用するモニター（アダプター）番号（0 = メインディスプレイ）。",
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
    #[name(en = "System of the cabinet", zh = "机台系统", ja = "筐体のシステム")]
    #[doc(
        en = "Settings that the game expects from the system of a cabinet.",
        zh = "游戏期望机台系统提供的各项设置。",
        ja = "ゲームが筐体のシステムに期待する設定。",
    )]
    struct Misc {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Off: the game may stop with an error, as it does not find what it expects.",
            zh = "关闭后游戏可能因为找不到所需的设置而报错。",
            ja = "オフにすると、期待する設定が見つからずゲームがエラーになることがあります。",
        )]
        #[advanced]
        enable: bool = true,
        #[name(en = "Let the game restart Windows", zh = "允许游戏重启电脑", ja = "Windows の再起動を許可")]
        #[doc(
            en = "Games sometimes restart the cabinet, e.g. after maintenance. Off: that is stopped.",
            zh = "游戏有时会重启机台，例如维护之后。关闭时会拦下来。",
            ja = "ゲームはメンテナンス後などに筐体を再起動することがあります。オフならそれを止めます。",
        )]
        allow_reboot: bool = false,
    }
}

config! {
    #[name(en = "OpenSSL fix", zh = "OpenSSL 修复", ja = "OpenSSL の修正")]
    #[doc(
        en = "On newer Intel CPUs, the OpenSSL of some games fails and they cannot go online. This works around it.",
        zh = "在较新的 Intel CPU 上，部分游戏自带的 OpenSSL 会出错导致无法联网，这里会绕过这个问题。",
        ja = "新しい Intel CPU では、一部のゲームの OpenSSL が失敗してオンラインにつながりません。それを回避します。",
    )]
    struct Openssl {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(
            en = "Only does something on the CPUs that need it.",
            zh = "只在需要的 CPU 上起作用。",
            ja = "必要な CPU でのみ働きます。",
        )]
        #[advanced]
        enable: bool = true,
        #[name(en = "On any CPU", zh = "所有 CPU 都启用", ja = "どの CPU でも")]
        #[advanced]
        force_override: bool = false,
    }
}

config! {
    #[name(en = "DVD drive", zh = "光驱", ja = "DVD ドライブ")]
    #[doc(
        en = "Hides DVD drives from the game, which may otherwise try to use them.",
        zh = "对游戏隐藏光驱，否则游戏可能会去使用它。",
        ja = "ゲームから DVD ドライブを隠します。隠さないとゲームが使おうとすることがあります。",
    )]
    struct Dvd {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[advanced]
        enable: bool = true,
    }
}

pub struct Srs {
    language: State,
    #[allow(dead_code)]
    states: Vec<State>,
    bridge: Option<Arc<CoreBridge>>,
}

impl Drop for Srs {
    fn drop(&mut self) {
        if let Some(bridge) = &self.bridge {
            *bridge.handles.lock().unwrap() = None;
        }
    }
}

impl Srs {
    fn start_with(ctx: Ctx, settings: Settings, bridge: Option<Arc<CoreBridge>>) -> Result<Self> {
        let core = bridge.as_ref().map(|b| b.core.clone()).unwrap_or_default();
        let svc = ctx.provide("srs")?;
        let language = svc.state("language", MergeMode::Highest)?;
        language.set(config::language(&settings.language).as_bytes());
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
            ("command", core.command.as_bytes().to_vec()),
            ("hooks", core.hooks.join("\n").as_bytes().to_vec()),
            ("dlls", core.dlls.join("\n").as_bytes().to_vec()),
            ("debug", if core.debug { b"1".to_vec() } else { Vec::new() }),
            ("describe", if core.describe { b"1".to_vec() } else { Vec::new() }),
        ] {
            let st = svc.state(name, MergeMode::Highest)?;
            st.set(&val);
            states.push(st);
        }
        let hook_ready = svc.state("srs.hook.ready", MergeMode::Latest)?;
        let settings_declared = svc.state("srs.settings.declared", MergeMode::Latest)?;
        let updatable = svc.state("srs.plugins.updatable", MergeMode::Latest)?;
        let handshake = svc.hook("handshake")?;
        let mut dipsw = Vec::with_capacity(DIPSW as usize);
        for n in 1..=DIPSW {
            dipsw.push(svc.state(&format!("dipsw.{n}"), MergeMode::Highest)?);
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
            *bridge.handles.lock().unwrap() =
                Some(SrsHandles { hook_ready, settings_declared, updatable, handshake, dipsw });
        }
        Ok(Self { language, states, bridge })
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
    const PROVIDES: &'static [&'static str] = &["srs"];
    type Config = Settings;
    type Uses = ();

    /// The hook gets its settings when a game process starts, and the others don't change.
    fn update(&mut self, _: Ctx, settings: Settings) -> Result<Update> {
        self.language.set(config::language(&settings.language).as_bytes());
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
