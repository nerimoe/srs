//! Built-in `devices` plugin: the devices of the cabinet, which the game reaches through srs.
//!
//! Plugins that know the cabinet say which devices it has and how the game reaches them, through
//! the state `declare` (see [`srs_plugin::Devices::declare`]); `devices` itself says those of every
//! cabinet. Of what several say about one device, that of the plugin loaded last counts. The player
//! only says which devices srs leaves alone, as there is a real one: `<id> = false` in `[devices]`,
//! where there is a setting for each device that is declared.
//!
//! For each kind of device of which the cabinet has one that srs handles, there is a service
//! `raw.<kind>`, such as `raw.nfc`, while that is so: whoever speaks with devices of that kind
//! uses it, and so does not run for a cabinet that has none, or whose user has the game talk to
//! the real ones. Its state `devices` lists them, one per line as in `declare`.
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
use srs_plugin::{Ctx, Export, Flow, MergeMode, Plugin, Result, State, Update};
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

/// What a device that every cabinet has is called and what turning it off does.
fn known(id: &str) -> Option<Texts> {
    Some(match id {
        "io4" => [
            ("en", "IO4", "Buttons, coins and lights.
                Leave it on with a real IO4 or a compatible one: [real] merges its inputs with those of the keyboard and other plugins.
                Turn it off only if the game must talk to the real board directly. Keyboard, controller and other input plugins then stop working."),
            ("zh", "IO4", "按键、投币和灯光。
                使用真实 IO4 或兼容板时无需关闭：[real] 会把它的输入与键盘等插件的输入合并。
                仅在需要游戏直接与真实板通信时关闭；关闭后键盘、手柄等插件无法输入。"),
            ("ja", "IO4", "ボタン、コイン、ライト。
                本物の IO4 や互換ボードを使う場合もオンのままにします。[real] がその入力をキーボードなどのプラグインの入力と統合します。
                ゲームを本物のボードと直接通信させる場合にのみオフにします。オフにすると、キーボードやコントローラーなどのプラグインは入力できません。"),
        ],
        "nfc" => [
            ("en", "Card reader port", "The COM port the game uses for the card reader.
                Turn it off only if a reader that talks to the game directly (an original or compatible one) is connected to this port. The scan key, phones and card reader plugins then stop working.
                Leave it on for readers supported through plugins."),
            ("zh", "读卡器接口", "游戏连接读卡器的 COM 口。
                仅在该端口接有可直接与游戏通信的读卡器（官方或兼容产品）时关闭；关闭后刷卡键、手机和读卡器插件失效。
                通过插件支持的读卡器无需关闭。"),
            ("ja", "カードリーダーのポート", "ゲームがカードリーダーに使う COM ポート。
                ゲームと直接通信できるリーダー（純正品または互換品）をこのポートに接続している場合にのみオフにします。オフにすると、スキャンキー、スマートフォン、カードリーダープラグインは無効になります。
                プラグインで対応するリーダーの場合はオンのままにします。"),
        ],
        "vfd" => [
            ("en", "VFD", "The character display (VFD) above the screen.
                When turned off, plugins no longer receive its contents, and some games report an error without a real display."),
            ("zh", "VFD", "屏幕上方的字符显示屏（VFD）。
                关闭时插件无法获取显示内容；没有真实显示屏时部分游戏会报错。"),
            ("ja", "VFD", "画面の上にある文字表示器（VFD）。
                オフにするとプラグインは表示内容を受け取れなくなり、本物がなければエラーになるゲームもあります。"),
        ],
        "nusec" => [
            ("en", "Keychip", "The keychip emulated according to [keychip].
                When turned off, the game needs a real keychip and does not start without one."),
            ("zh", "Keychip", "按 [keychip] 的设置模拟的 keychip。
                关闭时游戏需要真实的 keychip，否则无法启动。"),
            ("ja", "キーチップ", "[keychip] で設定するキーチップ。
                オフにすると、本物のキーチップがなければゲームは起動しません。"),
        ],
        "hwmon" => [
            ("en", "Temperatures", "The temperature of the board.
                When turned off, the game needs the SEGA driver and reports an error without it."),
            ("zh", "温度监控", "主板的温度。
                关闭时游戏需要 SEGA 的驱动，否则报错。"),
            ("ja", "温度", "基板の温度。
                オフにすると SEGA のドライバーが必要になり、なければエラーになります。"),
        ],
        _ => return None,
    })
}

/// The setting of the device `id`: on while srs handles it.
fn setting(id: &str) -> Setting {
    let on = Setting::new(id, Some(true));
    match known(id) {
        Some(texts) => about(on, texts),
        None => on
            .text("en", id, "When turned off, the game uses the real device of this PC, or reports an error if there is none. Plugin features that depend on it stop working.")
            .text("zh", id, "关闭时游戏改用本机的实体设备，没有则报错；依赖它的插件功能同时失效。")
            .text("ja", id, "オフにすると、ゲームはこの PC の本物のデバイスを使い、なければエラーになります。それに依存するプラグインの機能は無効になります。"),
    }
}

/// Tells the user, in the config, of a setting for each device that the cabinet has.
fn describe(ctx: Ctx, declare: &State) {
    let devices: Vec<Declared> = declare.value(|data| {
        let text = String::from_utf8_lossy(data.unwrap_or_default());
        text.lines().filter_map(Declared::parse).collect()
    });
    let there = devices.iter().filter(|device| device.transport.is_some());
    let _ = ctx.describe_settings(&there.map(|device| setting(&device.id)).collect::<Vec<_>>());
}

impl Config for Disabled {
    fn describe() -> Vec<Setting> {
        let mut all = vec![
            section("", [
                ("en", "Devices", "The devices the game connects to. By default srs handles all of them.
                    Each setting below is one device. When a device is turned off (false), srs no longer handles it: the game uses the real device of this PC, or reports an error if there is none.
                    Plugin features that depend on the device stop working. Takes effect when the game starts again."),
                ("zh", "设备", "游戏连接的设备，默认全部由 srs 接管。
                    下面每项是一台设备。把某台设备关闭（设为 false）后，srs 不再接管它，游戏改用本机的真实设备，没有则报错。
                    依赖该设备的插件功能同时失效。重新启动游戏后生效。"),
                ("ja", "デバイス", "ゲームが接続するデバイス。既定ではすべて srs が処理します。
                    以下の各項目は 1 台のデバイスです。デバイスをオフ（false）にすると、srs はそれを処理せず、ゲームはこの PC の本物のデバイスを使います。なければエラーになります。
                    そのデバイスに依存するプラグインの機能は無効になります。ゲームの再起動後に反映されます。"),
            ]),
        ];
        // One for each device that is declared, under its name: see `describe`.
        let kind = srs_plugin::abi::VALUE_ANY;
        all.push(Setting { kind, ..Setting::new::<bool>("*", None) });
        all
    }

    fn read(settings: &Settings) -> Self {
        let off = settings.keys().into_iter().filter(|key| {
            let device = !key.contains('.') && !crate::config::RESERVED.contains(&key.as_str());
            device && settings.get::<bool>(key) == Some(false)
        });
        Self(off.collect())
    }
}

/// What every cabinet has.
fn common() -> Vec<(&'static str, Option<Transport>)> {
    let serial = |port| Transport::Serial { port, baud_rate: 115200 };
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
    /// The kinds of which srs handles a device, each with its service and the state that lists
    /// its devices.
    offered: BTreeMap<String, (Export, State)>,
}

impl Table {
    /// Reads the core-merged `Keyed` declarations. Those that srs leaves alone are there as
    /// devices that the cabinet does not have.
    fn devices(&self) -> BTreeMap<String, Declared> {
        let mut all = BTreeMap::new();
        self.declare.value(|data| {
            let Some(data) = data else { return };
            for line in String::from_utf8_lossy(data).lines() {
                match Declared::parse(line) {
                    Some(device) => {
                        all.insert(device.id.clone(), device);
                    }
                    None if !line.trim().is_empty() => dprintf!("Devices: what is '{line}'?\n"),
                    None => {}
                }
            }
        });
        for id in &self.disabled {
            match all.get_mut(id) {
                Some(device) => device.transport = None,
                None => _ = all.insert(id.clone(), Declared::new(id, None)),
            }
        }
        all
    }

    fn declared(&self) -> BTreeMap<String, Option<Transport>> {
        self.devices().into_iter().map(|(id, device)| (id, device.transport)).collect()
    }

    /// Provides `raw.<kind>` for each kind of which srs handles a device now, with those
    /// devices, and takes back those of which it handles none any more.
    fn offer(&mut self) {
        let mut kinds: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for device in self.devices().into_values().filter(|device| device.transport.is_some()) {
            let (kind, unit) = device.of();
            let (kind, id) = (kind.to_string(), device.id.clone());
            let numbered = Declared { id, kind: Some((kind.clone(), unit)), ..device };
            kinds.entry(kind).or_default().push(numbered.line());
        }
        let gone: Vec<String> =
            self.offered.keys().filter(|kind| !kinds.contains_key(*kind)).cloned().collect();
        for kind in gone {
            if let Some((service, _)) = self.offered.remove(&kind) {
                let _ = service.withdraw();
            }
        }
        for (kind, devices) in kinds {
            if !self.offered.contains_key(&kind) {
                let service = self.ctx.provide(&format!("raw.{kind}"));
                let listed = service.and_then(|service| {
                    Ok((service, service.state("devices", MergeMode::Latest)?))
                });
                match listed {
                    Ok(offered) => _ = self.offered.insert(kind.clone(), offered),
                    Err(why) => dprintf!("Devices: raw.{kind}: {}\n", why.0),
                }
            }
            if let Some((_, listed)) = self.offered.get(&kind) {
                listed.set(devices.join("\n").as_bytes());
            }
        }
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
                dprintf!("Devices: {}\n", Declared::new(id, Some(transport.clone())).line());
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
                let serial = Transport::Serial { port, baud_rate: 115200 };
                self.register(name, serial);
            }
        }
    }
}

pub struct DeviceTable(Arc<Mutex<Table>>);

impl Plugin for DeviceTable {
    const NAME: &'static str = "devices";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const PROVIDES: &'static [&'static str] = &["devices", "raw.*"];
    type Config = Disabled;
    type Uses = Srs;

    fn start(ctx: Ctx, config: Disabled, srs: Srs) -> Result<Self> {
        let svc = ctx.provide("devices")?;
        let (declare, resolve) = (svc.state("declare", MergeMode::Keyed)?, svc.hook("resolve")?);
        let (registered, declared, offered) = (BTreeMap::new(), BTreeSet::new(), BTreeMap::new());
        let (declare_, disabled) = (declare.clone(), config.0);
        let table = Table { ctx, declare: declare_, disabled, registered, declared, offered };
        let table = Arc::new(Mutex::new(table));
        // As any plugin would, see `Devices::declare`.
        let common = common().into_iter().map(|(id, t)| Declared::new(id, t).line());
        declare.set(common.collect::<Vec<_>>().join("\n").as_bytes());
        table.lock().unwrap().sync();
        table.lock().unwrap().offer();
        // The plugin of the game may declare its devices at any time.
        let (declared, known) = (declare.clone(), table.clone());
        declare.subscribe(false, move |_| {
            describe(ctx, &declared);
            let mut table = known.lock().unwrap();
            table.sync();
            table.offer();
        })?;
        describe(ctx, &declare);
        let by_name = table.clone();
        resolve.attach(move |h| {
            if let Ok(name) = std::str::from_utf8(h.data()) {
                by_name.lock().unwrap().resolve(name);
            }
            Flow::Stop
        })?;
        let before_game = table.clone();
        // What the user has turned on or off since counts from here on: for this game.
        srs.on_handshake(move || {
            let mut table = before_game.lock().unwrap();
            table.sync();
            table.offer();
        })?;
        Ok(Self(table))
    }

    fn update(&mut self, _: Ctx, config: Disabled) -> Result<Update> {
        let mut table = self.0.lock().unwrap();
        table.disabled = config.0;
        table.sync();
        Ok(Update::Applied)
    }
}
