//! Built-in `devices` plugin: reads declarative `[devices.<id>]`
//! entries from the config and registers their raw OS transports via `Ctx::register_transport`.
//!
//! Exposes the `devices` service (`Hook("resolve")`), which resolves device names, allows
//! external plugins to alias/redirect names, and creates unused `com<N>` serial ports on demand.

use std::collections::BTreeSet;
use std::sync::Mutex;

use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::{Ctx, Flow, Plugin, Result, Transport};
use winhook::dprintf;

pub struct DeviceTable;

/// The devices of every cabinet, and any others the config names.
pub struct Declared(Settings);

/// What a setting is called and what it does in each language: `(language, name, doc)`.
type Texts = [(&'static str, &'static str, &'static str); 3];

fn about(setting: Setting, texts: Texts) -> Setting {
    texts.into_iter().fold(setting, |setting, (lang, name, doc)| setting.text(lang, name, doc))
}

fn section(key: &str, texts: Texts) -> Setting {
    about(Setting::section(key), texts)
}

const TYPE: Texts = [
    ("en", "Connection", "serial, hid, ioctl or net."),
    ("zh", "连接方式", "serial、hid、ioctl 或 net。"),
    ("ja", "接続方法", "serial、hid、ioctl、net のいずれか。"),
];
const PATH: Texts = [("en", "Path", ""), ("zh", "路径", ""), ("ja", "パス", "")];
const PORT: Texts = [("en", "COM port", ""), ("zh", "COM 口", ""), ("ja", "COM ポート", "")];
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

impl Config for Declared {
    fn describe() -> Vec<Setting> {
        let text = |key: &str, value: &str| Setting::new(key, Some(value.to_string()));
        let number = |key: &str, value: u32| Setting::new(key, Some(value));
        let kind = |device: &str, value: &str| {
            about(text(&format!("{device}.type"), value), TYPE).advanced()
        };
        let path = |device: &str, value: &str| {
            about(text(&format!("{device}.path"), value), PATH).advanced()
        };
        let port = |device: &str, value: u32| about(number(&format!("{device}.port"), value), PORT);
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
            kind("io4", "hid"),
            path("io4", r"$io4\vid_0ca3"),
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
            kind("nfc", "serial"),
            port("nfc", 1),
            about(number("nfc.baud", 115200), [
                ("en", "Speed", "115200 for current readers, 38400 for older ones."),
                ("zh", "速率", "现行读卡器为 115200，老款为 38400。"),
                ("ja", "速度", "現行のリーダーは 115200、古いものは 38400。"),
            ]).advanced(),
            section("vfd", [
                ("en", "Small display", "The small display above the screen.
                    enable = false: plugins no longer see what it shows, and without a real one some games report an error."),
                ("zh", "小显示屏", "屏幕上方的小显示屏。
                    enable = false 时插件看不到上面显示的内容；没有真实显示屏时，部分游戏会报错。"),
                ("ja", "小型ディスプレイ", "画面の上にある小さなディスプレイ。
                    enable = false にするとプラグインは表示内容を受け取れなくなり、本物がなければエラーになるゲームもあります。"),
            ]),
            kind("vfd", "serial"),
            port("vfd", 2),
            section("nusec", [
                ("en", "Keychip", "The keychip that [srs.keychip] describes.
                    enable = false: without a real keychip, the game does not start."),
                ("zh", "Keychip", "[srs.keychip] 所描述的 keychip。
                    enable = false 时，没有真实的 keychip 游戏就无法启动。"),
                ("ja", "キーチップ", "[srs.keychip] で設定するキーチップ。
                    enable = false にすると、本物のキーチップがなければゲームは起動しません。"),
            ]),
            kind("nusec", "ioctl"),
            path("nusec", r"\??\FddDriver"),
            section("hwmon", [
                ("en", "Temperatures", "How hot the board is.
                    enable = false: the game needs the driver of SEGA, and reports an error without it."),
                ("zh", "温度监控", "主板的温度。
                    enable = false 时游戏需要 SEGA 的驱动，没有就会报错。"),
                ("ja", "温度", "基板の温度。
                    enable = false にすると SEGA のドライバーが必要になり、なければエラーになります。"),
            ]),
            kind("hwmon", "ioctl"),
            path("hwmon", r"\\.\sghwmonitor"),
            section("net", [
                ("en", "Network", "Lets plugins decide which servers the game reaches.
                    enable = false: only [srs.dns] does."),
                ("zh", "网络", "让插件决定游戏连接哪些服务器。
                    enable = false 时只按 [srs.dns] 的设置。"),
                ("ja", "ネットワーク", "ゲームがどのサーバーにつなぐかをプラグインが決められるようにします。
                    enable = false なら [srs.dns] の設定だけが使われます。"),
            ]),
            kind("net", "net"),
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
        Self(settings.clone())
    }
}

impl Plugin for DeviceTable {
    const NAME: &'static str = "devices";
    const PROVIDES: &'static [&'static str] = &["devices"];
    type Config = Declared;
    type Uses = ();

    fn start(ctx: Ctx, config: Declared, (): ()) -> Result<Self> {
        let svc = ctx.provide("devices")?;
        let (registered, used_ports) = register_declared(&config.0, ctx);
        let registered = Mutex::new(registered);
        svc.hook("resolve")?.attach(move |h| {
            let Ok(name) = std::str::from_utf8(h.data()) else {
                return Flow::Stop;
            };
            let mut registered = registered.lock().unwrap();
            if !registered.contains(name) {
                if let Some(port_no) = name.strip_prefix("com").and_then(|n| n.parse::<u32>().ok())
                {
                    if port_no > 0 {
                        if used_ports.contains(&port_no) {
                            dprintf!(
                                "Ports: COM{port_no} belongs to a declared device, use its name\n"
                            );
                        } else {
                            let id = format!("com{port_no}");
                            let _ = ctx.register_transport(
                                &id,
                                &Transport::Serial {
                                    port: port_no,
                                    baud_rate: 115200,
                                    throttle_async_read: false,
                                },
                            );
                            registered.insert(id);
                        }
                    }
                }
            }
            Flow::Stop
        })?;
        Ok(Self)
    }
}

fn register_declared(cfg: &Settings, ctx: Ctx) -> (BTreeSet<String>, Vec<u32>) {
    let mut registered = BTreeSet::new();
    let mut used_ports = Vec::new();

    for type_key in cfg.keys() {
        let Some(id) = type_key.strip_suffix(".type").filter(|id| !id.is_empty()) else {
            continue;
        };
        let device = cfg.section(id);
        if device.get::<bool>("enable") == Some(false) {
            continue;
        }
        let kind_str = device.get::<String>("type").unwrap_or_default();
        let transport = match kind_str.as_str() {
            "serial" => {
                let port = device.get("port").unwrap_or(0);
                if port == 0 {
                    continue;
                }
                let baud_rate = device.get("baud").unwrap_or(115200);
                let throttle_async_read = device.get("throttle_async_read").unwrap_or(false);
                used_ports.push(port);
                Transport::Serial { port, baud_rate, throttle_async_read }
            }
            "hid" => {
                let path = device.get::<String>("path").unwrap_or_default();
                if path.is_empty() {
                    continue;
                }
                Transport::Hid { path }
            }
            "ioctl" => {
                let path = device.get::<String>("path").unwrap_or_default();
                if path.is_empty() {
                    continue;
                }
                Transport::Ioctl { path }
            }
            "net" => Transport::Net,
            other => {
                dprintf!("Devices: unknown type '{other}' for '{id}'\n");
                continue;
            }
        };

        if ctx.register_transport(id, &transport).is_ok() {
            registered.insert(id.to_string());
        }
    }

    (registered, used_ports)
}
