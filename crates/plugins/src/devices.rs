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
        ("en", "Light board 1", "Lights of the cabinet, such as those of the buttons.\nenable = false: light plugins get no lights, and without a real board some games report an error."),
        ("zh", "灯光板 1", "机台的灯光，例如按键灯。\nenable = false 时灯光插件拿不到灯光；没有真实灯光板时，部分游戏会报错。"),
        ("ja", "ライトボード 1", "ボタンなど筐体のライト。\nenable = false にするとライトのプラグインは何も受け取れず、本物がなければエラーになるゲームもあります。"),
    ],
    [
        ("en", "Light board 2", "Lights of the cabinet, such as those of the buttons.\nenable = false: light plugins get no lights, and without a real board some games report an error."),
        ("zh", "灯光板 2", "机台的灯光，例如按键灯。\nenable = false 时灯光插件拿不到灯光；没有真实灯光板时，部分游戏会报错。"),
        ("ja", "ライトボード 2", "ボタンなど筐体のライト。\nenable = false にするとライトのプラグインは何も受け取れず、本物がなければエラーになるゲームもあります。"),
    ],
];

impl Config for Disabled {
    fn describe() -> Vec<Setting> {
        let mut all = vec![
            section("", [
                ("en", "Devices", "The devices that the game talks to, all of which srs takes care of.
                    enable = false for one of them: srs leaves it alone, and the game uses the real one of this PC, or reports an error without one.
                    What goes through it stops working. Takes effect when the game starts again."),
                ("zh", "设备", "游戏要连接的设备，全部由 srs 接管。
                    某台设备写 enable = false：srs 不再接管它，游戏会使用这台电脑上真实的设备，没有就会报错。
                    经过这台设备的功能都会失效。重新启动游戏后生效。"),
                ("ja", "デバイス", "ゲームがやり取りするデバイスで、すべて srs が引き受けます。
                    いずれかに enable = false：srs はそれに関わらず、ゲームはこの PC の本物のデバイスを使い、なければエラーになります。
                    そのデバイスを通る機能は働かなくなります。ゲームの再起動後に反映されます。"),
            ]),
            section("io4", [
                ("en", "I/O board", "Buttons, coins and lights.
                    enable = false only for a real IO4 board, or one that works like it. The keyboard, controllers and other plugins cannot press buttons then."),
                ("zh", "I/O 板", "按键、投币和灯光。
                    只有使用真实的 IO4 板或兼容板时才写 enable = false。那之后键盘、手柄等插件都无法按键。"),
                ("ja", "I/O ボード", "ボタン、コイン、ライト。
                    enable = false にするのは本物の IO4 ボードか互換ボードを使うときだけです。その場合キーボードやコントローラーなどのプラグインではボタンを押せません。"),
            ]),
            section("nfc", [
                ("en", "Card reader port", "The COM port that the game reaches the card reader on.
                    enable = false only for a reader that talks to the game by itself (an original one, or one that works like it) on this port. The scan key, phones and card reader plugins do nothing then.
                    Readers that come as plugins need none of this."),
                ("zh", "读卡器接口", "游戏连接读卡器用的 COM 口。
                    只有当读卡器本身就能直接和游戏通信（官方读卡器或兼容的），并接在这个口上时，才写 enable = false。那之后刷卡键、手机和读卡器插件都不再起作用。
                    以插件方式支持的读卡器不用改这里。"),
                ("ja", "カードリーダーのポート", "ゲームがカードリーダーとつながる COM ポート。
                    enable = false にするのは、それ自体でゲームと通信できるリーダー（純正品か互換品）をこのポートにつなぐときだけです。その場合スキャンキー、スマホ、カードリーダーのプラグインは働きません。
                    プラグインで動くリーダーはここを変える必要はありません。"),
            ]),
            section("vfd", [
                ("en", "Small display", "The small display above the screen.
                    enable = false: plugins no longer see what it shows, and without a real one some games report an error."),
                ("zh", "小显示屏", "屏幕上方的小显示屏。
                    enable = false 时插件看不到上面显示的内容；没有真实显示屏时，部分游戏会报错。"),
                ("ja", "小型ディスプレイ", "画面の上にある小さなディスプレイ。
                    enable = false にするとプラグインは表示内容を受け取れなくなり、本物がなければエラーになるゲームもあります。"),
            ]),
            section("nusec", [
                ("en", "Keychip", "The keychip that [srs.keychip] describes.
                    enable = false: without a real keychip, the game does not start."),
                ("zh", "Keychip", "[srs.keychip] 所描述的 keychip。
                    enable = false 时，没有真实的 keychip 游戏就无法启动。"),
                ("ja", "キーチップ", "[srs.keychip] で設定するキーチップ。
                    enable = false にすると、本物のキーチップがなければゲームは起動しません。"),
            ]),
            section("hwmon", [
                ("en", "Temperatures", "How hot the board is.
                    enable = false: the game needs the driver of SEGA, and reports an error without it."),
                ("zh", "温度监控", "主板的温度。
                    enable = false 时游戏需要 SEGA 的驱动，没有就会报错。"),
                ("ja", "温度", "基板の温度。
                    enable = false にすると SEGA のドライバーが必要になり、なければエラーになります。"),
            ]),
            section("net", [
                ("en", "Network", "Lets plugins decide which servers the game reaches.
                    enable = false: the game sees the actual network, and the actual servers."),
                ("zh", "网络", "让插件决定游戏连接哪些服务器。
                    enable = false 时游戏看到的是真实的网络和真实的服务器。"),
                ("ja", "ネットワーク", "ゲームがどのサーバーにつなぐかをプラグインが決められるようにします。
                    enable = false にすると、ゲームは実際のネットワークと本物のサーバーを見ます。"),
            ]),
            section("led15070.0", LIGHTS[0]),
            section("led15070.1", LIGHTS[1]),
            section("led15093.0", LIGHTS[0]),
            section("led15093.1", LIGHTS[1]),
            section("slider", [
                ("en", "Slider", "The touch slider of CHUNITHM, and its lights.
                    enable = false only for a real slider, or one that works like it, on this port. The keyboard and slider plugins do nothing then."),
                ("zh", "滑条", "中二节奏的触摸滑条，以及它的灯光。
                    只有在这个口上接了真实滑条或兼容滑条时才写 enable = false。那之后键盘和滑条插件都不再起作用。"),
                ("ja", "スライダー", "CHUNITHM のタッチスライダーとそのライト。
                    enable = false にするのは、このポートに本物か互換品のスライダーをつなぐときだけです。その場合キーボードやスライダーのプラグインは働きません。"),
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
        ("net", Some(Transport::Net)),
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
