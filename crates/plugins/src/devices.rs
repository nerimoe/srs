//! Built-in `devices` plugin: the devices of the cabinet, which the game reaches through srs.
//!
//! Plugins that know the cabinet say which devices it has and how the game reaches them, through
//! the state `declare` (see [`srs_plugin::Devices::declare`]); `devices` itself says those of every
//! cabinet. Of what several say about one device, that of the plugin loaded last counts. The player
//! only says which devices srs leaves alone, as there is a real one: `[devices.<id>] enable = false`.
//!
//! The game learns its devices when it starts (`srs`'s hook `handshake`), so changes apply the
//! next time it does. Plugins may claim a device before anybody has declared it.
//!
//! The `Hook("resolve")` of the service runs when a plugin looks up a device: plugins may alias or
//! redirect names, and `devices` makes unused `com<N>` serial ports on demand.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use srs_plugin::device::{Declared, Transport};
use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::srs::Srs;
use srs_plugin::{Ctx, Flow, MergeMode, Plugin, Result, State, Update};
use winhook::dprintf;

/// `[devices]`: the devices that srs leaves alone.
pub struct Disabled(BTreeSet<String>);

/// What a setting is called and what it does in each language: `(language, name, doc)`.
type Texts = [(&'static str, &'static str, &'static str); 3];

fn about(setting: Setting, texts: Texts) -> Setting {
    texts.into_iter().fold(setting, |setting, (lang, name, doc)| setting.text(lang, name, doc))
}

fn section(key: &str, texts: Texts) -> Setting {
    about(Setting::section(key), texts)
}

/// The light boards that some games have, which `auto` writes down.
const LIGHTS: [Texts; 2] = [
    [
        ("en", "Light board 1", "Lights of the cabinet, such as those of the buttons.\nWhen turned off, light plugins receive no light data, and some games report an error without a real board."),
        ("zh", "灯光板 1", "机台的灯光，例如按键灯。\n关闭时灯光插件收不到灯光数据；没有真实灯光板时部分游戏会报错。"),
        ("ja", "ライトボード 1", "ボタンなど筐体のライト。\nオフにするとライトのプラグインはライトのデータを受け取れません。本物のボードがなければエラーになるゲームもあります。"),
    ],
    [
        ("en", "Light board 2", "Lights of the cabinet, such as those of the buttons.\nWhen turned off, light plugins receive no light data, and some games report an error without a real board."),
        ("zh", "灯光板 2", "机台的灯光，例如按键灯。\n关闭时灯光插件收不到灯光数据；没有真实灯光板时部分游戏会报错。"),
        ("ja", "ライトボード 2", "ボタンなど筐体のライト。\nオフにするとライトのプラグインはライトのデータを受け取れません。本物のボードがなければエラーになるゲームもあります。"),
    ],
];

impl Config for Disabled {
    fn describe() -> Vec<Setting> {
        let mut all = vec![
            section("", [
                ("en", "Devices", "The devices the game connects to. By default srs handles all of them.
                    When a device is turned off, srs no longer handles it: the game uses the real device of this PC, or reports an error if there is none.
                    Plugin features that depend on the device stop working. Takes effect when the game starts again."),
                ("zh", "设备", "游戏连接的设备，默认全部由 srs 接管。
                    关闭某台设备后，srs 不再接管它，游戏改用本机的真实设备，没有则报错。
                    依赖该设备的插件功能同时失效。重新启动游戏后生效。"),
                ("ja", "デバイス", "ゲームが接続するデバイス。既定ではすべて srs が処理します。
                    デバイスをオフにすると、srs はそれを処理せず、ゲームはこの PC の本物のデバイスを使います。なければエラーになります。
                    そのデバイスに依存するプラグインの機能は無効になります。ゲームの再起動後に反映されます。"),
            ]),
            section("io4", [
                ("en", "I/O board", "Buttons, coins and lights.
                    Leave it on with a real IO4 board or a compatible one: [real.io4] merges its inputs with those of the keyboard and other plugins.
                    Turn it off only if the game must talk to the real board directly. Keyboard, controller and other input plugins then stop working."),
                ("zh", "I/O 板", "按键、投币和灯光。
                    使用真实 IO4 板或兼容板时无需关闭：[real.io4] 会把它的输入与键盘等插件的输入合并。
                    仅在需要游戏直接与真实板通信时关闭；关闭后键盘、手柄等插件无法输入。"),
                ("ja", "I/O ボード", "ボタン、コイン、ライト。
                    本物の IO4 ボードや互換ボードを使う場合もオンのままにします。[real.io4] がその入力をキーボードなどのプラグインの入力と統合します。
                    ゲームを本物のボードと直接通信させる場合にのみオフにします。オフにすると、キーボードやコントローラーなどのプラグインは入力できません。"),
            ]),
            section("nfc", [
                ("en", "Card reader port", "The COM port the game uses for the card reader.
                    Turn it off only if a reader that talks to the game directly (an original or compatible one) is connected to this port. The scan key, phones and card reader plugins then stop working.
                    Leave it on for readers supported through plugins."),
                ("zh", "读卡器接口", "游戏连接读卡器的 COM 口。
                    仅在该端口接有可直接与游戏通信的读卡器（官方或兼容产品）时关闭；关闭后刷卡键、手机和读卡器插件失效。
                    通过插件支持的读卡器无需关闭。"),
                ("ja", "カードリーダーのポート", "ゲームがカードリーダーに使う COM ポート。
                    ゲームと直接通信できるリーダー（純正品または互換品）をこのポートに接続している場合にのみオフにします。オフにすると、スキャンキー、スマートフォン、カードリーダープラグインは無効になります。
                    プラグインで対応するリーダーの場合はオンのままにします。"),
            ]),
            section("vfd", [
                ("en", "Small display", "The small display above the screen.
                    When turned off, plugins no longer receive its contents, and some games report an error without a real display."),
                ("zh", "小显示屏", "屏幕上方的小显示屏。
                    关闭时插件无法获取显示内容；没有真实显示屏时部分游戏会报错。"),
                ("ja", "小型ディスプレイ", "画面の上にある小さなディスプレイ。
                    オフにするとプラグインは表示内容を受け取れなくなり、本物がなければエラーになるゲームもあります。"),
            ]),
            section("nusec", [
                ("en", "Keychip", "The keychip emulated according to [keychip].
                    When turned off, the game needs a real keychip and does not start without one."),
                ("zh", "Keychip", "按 [keychip] 的设置模拟的 keychip。
                    关闭时游戏需要真实的 keychip，否则无法启动。"),
                ("ja", "キーチップ", "[keychip] で設定するキーチップ。
                    オフにすると、本物のキーチップがなければゲームは起動しません。"),
            ]),
            section("hwmon", [
                ("en", "Temperatures", "The temperature of the board.
                    When turned off, the game needs the SEGA driver and reports an error without it."),
                ("zh", "温度监控", "主板的温度。
                    关闭时游戏需要 SEGA 的驱动，否则报错。"),
                ("ja", "温度", "基板の温度。
                    オフにすると SEGA のドライバーが必要になり、なければエラーになります。"),
            ]),
            section("led15070.0", LIGHTS[0]),
            section("led15070.1", LIGHTS[1]),
            section("led15093.0", LIGHTS[0]),
            section("led15093.1", LIGHTS[1]),
            section("slider", [
                ("en", "Slider", "The CHUNITHM touch slider and its lights.
                    Turn it off only if a real or compatible slider is connected to this port. The keyboard and slider plugins then stop working."),
                ("zh", "滑条", "中二节奏的触摸滑条及其灯光。
                    仅在该端口接有真实滑条或兼容滑条时关闭；关闭后键盘和滑条插件失效。"),
                ("ja", "スライダー", "CHUNITHM のタッチスライダーとそのライト。
                    このポートに本物または互換品のスライダーを接続している場合にのみオフにします。オフにすると、キーボードやスライダーのプラグインは無効になります。"),
            ]),
        ];
        // Devices may have any name, so the others cannot be listed.
        let kind = srs_plugin::abi::VALUE_ANY;
        all.push(Setting { kind, ..Setting::new::<bool>("*", None) });
        all
    }

    fn read(settings: &Settings) -> Self {
        let off = settings.keys().into_iter().filter_map(|key| {
            let id = key.strip_suffix(".enable")?;
            (settings.get::<bool>(&key) == Some(false)).then(|| id.to_string())
        });
        Self(off.collect())
    }
}

/// What every cabinet has.
fn common() -> Vec<(&'static str, Option<Transport>)> {
    let serial = |port| Transport::Serial { port, baud_rate: 115200, throttle_async_read: false };
    vec![
        (
            "io4",
            Some(Transport::Hid { path: r"$io4\vid_0ca3".into(), report_len: 64, period_us: 1000 }),
        ),
        ("nfc", Some(serial(1))),
        ("vfd", Some(serial(2))),
        ("nusec", Some(Transport::Ioctl { path: r"\??\FddDriver".into() })),
        ("hwmon", Some(Transport::Ioctl { path: r"\\.\sghwmonitor".into() })),
    ]
}

/// Which devices there are, and how the game reaches them.
struct Table {
    ctx: Ctx,
    declare: State,
    disabled: BTreeSet<String>,
    /// What has been registered, and how.
    registered: BTreeMap<String, Transport>,
    /// Of those, what has been declared, rather than asked for by name.
    declared: BTreeSet<String>,
}

impl Table {
    /// Reads the core-merged `Keyed` declarations, without those that srs leaves alone.
    fn declared(&self) -> BTreeMap<String, Option<Transport>> {
        let mut all = BTreeMap::new();
        self.declare.value(|data| {
            let Some(data) = data else { return };
            for line in String::from_utf8_lossy(data).lines() {
                match Declared::parse(line) {
                    Some((id, transport)) => {
                        all.insert(id.to_string(), transport);
                    }
                    None if !line.trim().is_empty() => dprintf!("Devices: what is '{line}'?\n"),
                    None => {}
                }
            }
        });
        for id in &self.disabled {
            all.insert(id.clone(), None);
        }
        all
    }

    /// Registers what is declared now. Devices no longer there are no longer reached.
    fn sync(&mut self) {
        let declared = self.declared();
        let ids: BTreeSet<String> = declared.keys().chain(&self.declared).cloned().collect();
        for id in ids {
            let transport = match declared.get(&id) {
                Some(Some(transport)) => transport.clone(),
                // Plugins may still claim it, but the game does not see it.
                _ if self.registered.contains_key(&id) => Transport::Virtual,
                _ => continue,
            };
            self.register(&id, transport);
            self.declared.insert(id);
        }
    }

    fn register(&mut self, id: &str, transport: Transport) {
        if self.registered.get(id) == Some(&transport) {
            return;
        }
        if self.ctx.register_transport(id, &transport).is_ok() {
            // Those the game does not see are many, and of no interest.
            let seen = transport != Transport::Virtual || self.registered.contains_key(id);
            if seen {
                dprintf!("Devices: {}\n", Declared::line(id, Some(&transport)));
            }
            self.registered.insert(id.to_string(), transport);
        }
    }

    /// Makes `name` a device if it may be one: one that is declared, or that a plugin may claim
    /// before it is, or an unused `com<N>`.
    fn resolve(&mut self, name: &str) {
        self.sync();
        if self.registered.contains_key(name) {
            return;
        }
        let port = name.strip_prefix("com").and_then(|n| n.parse::<u32>().ok()).filter(|&n| n > 0);
        let Some(port) = port else {
            self.register(name, Transport::Virtual);
            return;
        };
        let taken = self
            .registered
            .values()
            .any(|transport| matches!(transport, Transport::Serial { port: p, .. } if *p == port));
        match taken {
            true => dprintf!("Devices: COM{port} belongs to a declared device, use its name\n"),
            false => {
                let serial =
                    Transport::Serial { port, baud_rate: 115200, throttle_async_read: false };
                self.register(name, serial);
            }
        }
    }
}

pub struct DeviceTable(Arc<Mutex<Table>>);

impl Plugin for DeviceTable {
    const NAME: &'static str = "devices";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const PROVIDES: &'static [&'static str] = &["devices"];
    type Config = Disabled;
    type Uses = Srs;

    fn start(ctx: Ctx, config: Disabled, srs: Srs) -> Result<Self> {
        let svc = ctx.provide("devices")?;
        let (declare, resolve) = (svc.state("declare", MergeMode::Keyed)?, svc.hook("resolve")?);
        let (registered, declared) = (BTreeMap::new(), BTreeSet::new());
        let table =
            Table { ctx, declare: declare.clone(), disabled: config.0, registered, declared };
        let table = Arc::new(Mutex::new(table));
        // As any plugin would, see `Devices::declare`.
        let common = common().into_iter().map(|(id, t)| Declared::line(id, t.as_ref()));
        declare.set(common.collect::<Vec<_>>().join("\n").as_bytes());
        table.lock().unwrap().sync();
        let by_name = table.clone();
        resolve.attach(move |h| {
            if let Ok(name) = std::str::from_utf8(h.data()) {
                by_name.lock().unwrap().resolve(name);
            }
            Flow::Stop
        })?;
        let before_game = table.clone();
        srs.on_handshake(move || before_game.lock().unwrap().sync())?;
        Ok(Self(table))
    }

    fn update(&mut self, _: Ctx, config: Disabled) -> Result<Update> {
        let mut table = self.0.lock().unwrap();
        table.disabled = config.0;
        table.sync();
        Ok(Update::Applied)
    }
}
