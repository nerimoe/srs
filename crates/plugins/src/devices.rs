//! Built-in `devices` plugin: the devices of the cabinet, which the game reaches through srs.
//!
//! Plugins that know the cabinet say which devices it has and how the game reaches them, through
//! the state `declare` (see [`srs_plugin::Devices::declare`]); `devices` itself says those of every
//! cabinet. Of what several say about one device, that of the plugin loaded last counts. The player
//! only says which devices srs leaves alone, as there is a real one: `<id> = false` in `[devices]`,
//! where there is a setting for each device that is declared, and nothing else. Once a game
//! starts, as plugins may declare devices until then, `devices` says what else is there
//! (`Ctx::unused_settings`): a name that is not that of a device is turned off in the config,
//! where it stays until someone declares that device, and what is no name at all, such as a key
//! of a table, is removed.
//!
//! For each kind of device of which the cabinet has one that srs handles, there is a service
//! `raw.<kind>`, such as `raw.nfc`, while that is so: whoever speaks with devices of that kind
//! uses it, and so does not run for a cabinet that has none, or whose user has the game talk to
//! the real ones. The devices are its hooks, each under its name and for one plugin alone: whoever
//! attaches to one has the device, see [`srs_plugin::device::Device`]. Its state `devices` lists
//! them, one per line as in `declare`.
//!
//! The game learns its devices when it starts (`srs`'s hook `handshake`), so changes apply the
//! next time it does. A device that nobody has declared is no device: a plugin that wants one of
//! its own, such as a COM port that the game opens, declares it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use srs_plugin::device::{Declared, Transport};
use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::srs::Srs;
use srs_plugin::{Ctx, Export, MergeMode, Plugin, Result, State, Update};
use winhook::dprintf;

/// `[devices]`: every key that the player has set there, which is to be the name of a device, and
/// whether srs is to handle that one: not if it is `false`.
pub struct Named(BTreeMap<String, bool>);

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

impl Config for Named {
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
        let names = settings.keys().into_iter();
        let names = names.filter(|key| !crate::config::RESERVED.contains(&key.as_str()));
        let handled = |name: &String| settings.get::<bool>(name) != Some(false);
        Self(names.map(|name| (name.clone(), handled(&name))).collect())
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

/// A kind of which srs handles a device.
struct Offered {
    /// `raw.<kind>`
    service: Export,
    /// Its state `devices`
    listed: State,
    /// Its devices, and how the game reaches each: not at all (`Transport::Virtual`) for one that
    /// srs handles no longer while the service stays.
    devices: BTreeMap<String, Transport>,
}

/// Which devices there are, and how the game reaches them.
struct Table {
    ctx: Ctx,
    declare: State,
    named: BTreeMap<String, bool>,
    /// The keys that the player has been told are those of no device.
    told: BTreeSet<String>,
    offered: BTreeMap<String, Offered>,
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
        for (id, _) in self.named.iter().filter(|(_, on)| !**on) {
            if let Some(device) = all.get_mut(id) {
                device.transport = None;
            }
        }
        all
    }

    /// Says which keys in `[devices]` are not the name of a device that anyone has declared, and
    /// tells the player of each once: such a setting does nothing. A name may be that of a device
    /// again, so it is kept aside; anything else is nothing that a device can be called.
    fn refuse(&mut self) {
        let declared: BTreeSet<String> = self.declare.value(|data| {
            let text = String::from_utf8_lossy(data.unwrap_or_default());
            text.lines().filter_map(Declared::parse).map(|device| device.id).collect()
        });
        let unknown = self.named.keys().filter(|key| !declared.contains(*key));
        let (dropped, aside): (Vec<&str>, Vec<&str>) =
            unknown.map(String::as_str).partition(|key| key.contains('.'));
        let devices = declared.iter().map(String::as_str).collect::<Vec<_>>().join(", ");
        for key in aside.iter().chain(&dropped).filter(|key| !self.told.contains(**key)) {
            dprintf!(
                "Devices: WARNING: there is no device '{key}', so '{key}' in [devices] does \
                 nothing: the devices are {devices}\n"
            );
        }
        self.told.extend(aside.iter().chain(&dropped).map(|key| key.to_string()));
        let _ = self.ctx.unused_settings(&aside, &dropped);
    }

    /// The devices that srs handles now, by their kind, each with its number among them.
    fn handled(&self) -> BTreeMap<String, Vec<Declared>> {
        let mut kinds: BTreeMap<String, Vec<Declared>> = BTreeMap::new();
        for device in self.devices().into_values().filter(|device| device.transport.is_some()) {
            let (kind, unit) = device.of();
            let (kind, id) = (kind.to_string(), device.id.clone());
            let numbered = Declared { id, kind: Some((kind.clone(), unit)), ..device };
            kinds.entry(kind).or_default().push(numbered);
        }
        kinds
    }

    /// Makes the devices of the kinds that are offered what they are now: reached as declared,
    /// and not at all those that srs handles no longer.
    fn sync(&mut self) {
        let handled = self.handled();
        for (kind, offered) in &mut self.offered {
            let now = handled.get(kind).map(Vec::as_slice).unwrap_or_default();
            let ids: BTreeSet<&String> =
                now.iter().map(|device| &device.id).chain(offered.devices.keys()).collect();
            let mut changed = Vec::new();
            for id in ids {
                let transport = now.iter().find(|device| device.id == *id);
                let transport =
                    transport.and_then(|d| d.transport.clone()).unwrap_or(Transport::Virtual);
                if offered.devices.get(id) != Some(&transport) {
                    changed.push((id.clone(), transport));
                }
            }
            for (id, transport) in changed {
                match offered.service.device(&id, &transport) {
                    Ok(_) => {
                        dprintf!(
                            "Devices: {}\n",
                            Declared::new(&id, Some(transport.clone())).line()
                        );
                        offered.devices.insert(id, transport);
                    }
                    Err(why) => dprintf!("Devices: {id}: {}\n", why.0),
                }
            }
        }
    }

    /// Provides `raw.<kind>` for each kind of which srs handles a device now, with those
    /// devices, and takes back those of which it handles none any more.
    fn offer(&mut self) {
        let handled = self.handled();
        let gone: Vec<String> =
            self.offered.keys().filter(|kind| !handled.contains_key(*kind)).cloned().collect();
        for kind in gone {
            if let Some(offered) = self.offered.remove(&kind) {
                let _ = offered.service.withdraw();
            }
        }
        let new: Vec<&String> =
            handled.keys().filter(|kind| !self.offered.contains_key(*kind)).collect();
        for kind in new {
            let service = self.ctx.provide(&format!("raw.{kind}"));
            let offered = service.and_then(|service| {
                let listed = service.state("devices", MergeMode::Latest)?;
                Ok(Offered { service, listed, devices: BTreeMap::new() })
            });
            match offered {
                Ok(offered) => _ = self.offered.insert(kind.clone(), offered),
                Err(why) => dprintf!("Devices: raw.{kind}: {}\n", why.0),
            }
        }
        // The devices are there before whoever takes them reads which there are.
        self.sync();
        for (kind, devices) in handled {
            if let Some(offered) = self.offered.get(&kind) {
                let lines: Vec<String> = devices.iter().map(Declared::line).collect();
                offered.listed.set(lines.join("\n").as_bytes());
            }
        }
    }
}

pub struct DeviceTable(Arc<Mutex<Table>>);

impl Plugin for DeviceTable {
    const NAME: &'static str = "devices";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const PROVIDES: &'static [&'static str] = &["devices", "raw.*"];
    type Config = Named;
    type Uses = Srs;

    fn start(ctx: Ctx, config: Named, srs: Srs) -> Result<Self> {
        let svc = ctx.provide("devices")?;
        let declare = svc.state("declare", MergeMode::Keyed)?;
        let (declare_, named, told) = (declare.clone(), config.0, BTreeSet::new());
        let table = Table { ctx, declare: declare_, named, told, offered: BTreeMap::new() };
        let table = Arc::new(Mutex::new(table));
        // As any plugin would, see `Devices::declare`.
        let common = common().into_iter().map(|(id, t)| Declared::new(id, t).line());
        declare.set(common.collect::<Vec<_>>().join("\n").as_bytes());
        table.lock().unwrap().offer();
        // The plugin of the game may declare its devices at any time.
        let (declared, known) = (declare.clone(), table.clone());
        declare.subscribe(false, move |_| {
            describe(ctx, &declared);
            known.lock().unwrap().offer();
        })?;
        describe(ctx, &declare);
        let before_game = table.clone();
        // What the user has turned on or off since counts from here on: for this game. Whoever
        // declares devices has done so by now.
        srs.on_handshake(move || {
            let mut table = before_game.lock().unwrap();
            table.refuse();
            table.offer();
        })?;
        Ok(Self(table))
    }

    fn update(&mut self, _: Ctx, config: Named) -> Result<Update> {
        let mut table = self.0.lock().unwrap();
        table.named = config.0;
        table.sync();
        Ok(Update::Applied)
    }
}
