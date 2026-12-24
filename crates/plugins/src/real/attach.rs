//! Built-in `real`: which devices of the cabinet have a real one plugged into this PC, as the user
//! says in `[real]`, each by the name that the device has in `devices`.
//!
//! It speaks with no device itself. The plugins that do (`real.io4`, `real.led15070` and the
//! like) say which kinds they speak with (state `kinds`), and get those of their kind that the
//! user has (state `attached`): none of them has to tell several devices of a kind apart, or has
//! a setting of its own for where they are.
//!
//! - `State`: `kinds` (`MergeMode::Keyed`), one kind per line, set by each plugin that speaks
//!   with real devices of it
//! - `State`: `attached`, the devices of which the user has a real one, one per line as in
//!   `declare` of `devices`, with where the real one is in place of where the game looks for it
//!
//! There is a setting for each device that the cabinet has and that some plugin speaks with: the
//! number of its port for one on a serial port, 0 for none, and on or off for one that is found
//! by what it is, such as the IO4.

use std::collections::BTreeSet;

use srs_plugin::device::{Declared, Devices, Transport};
use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::{Ctx, MergeMode, Plugin, Registrar, Result, State};

pub fn register(reg: &mut Registrar<'_>) {
    srs_plugin::plugin::register::<Real>(reg);
}

/// `[real]`: a setting for each device, see [`sync`].
pub struct Wanted;

impl Config for Wanted {
    fn describe() -> Vec<Setting> {
        let section = Setting::section("")
            .text(
                "en",
                "Real devices",
                "The devices of the cabinet of which a real one is connected to this PC. The game keeps talking to the device that srs emulates, and srs uses the real one as well: the inputs of a real IO4 are merged with those of the keyboard and other plugins, and the lights go to real light boards too.
                 Each setting below is for one device, under its name in [devices], which must stay on.",
            )
            .text(
                "zh",
                "实体设备",
                "机台上接在本机的实体设备。游戏仍然和 srs 模拟的设备通信，srs 同时使用实体设备：实体 IO4 的输入与键盘等插件的输入合并，灯光同时发给实体灯光板。
                 下面每项对应一台设备，名称与 [devices] 中的相同，该设备在 [devices] 中须保持开启。",
            )
            .text(
                "ja",
                "実機デバイス",
                "この PC に接続した筐体の実機デバイス。ゲームは srs がエミュレートしたデバイスと通信し続け、srs は実機も使います。実機 IO4 の入力はキーボードなどのプラグインの入力と統合され、ライトは実機ライトボードにも送られます。
                 以下の各項目は 1 台のデバイスに対応し、名前は [devices] と同じです。そのデバイスは [devices] で有効のままにします。",
            );
        let on = Setting::new("enable", Some(true))
            .text("en", "On", "")
            .text("zh", "启用", "")
            .text("ja", "有効", "");
        // One for each device, under its name: see `sync`.
        let mut any = Setting::new::<bool>("*", None).hidden();
        any.kind = srs_plugin::abi::VALUE_ANY;
        vec![section, on, any]
    }

    fn read(_: &Settings) -> Self {
        Self
    }
}

/// The setting of a device on a serial port, which the game looks for on `port`.
fn port_setting(id: &str, port: u32) -> Setting {
    Setting::new(id, Some(0u32))
        .text(
            "en",
            &format!("Serial port of {id}"),
            &format!("The COM port number of the real device. 0: there is none. On the cabinet it is COM{port}."),
        )
        .text(
            "zh",
            &format!("{id} 的串口号"),
            &format!("实体设备所在的 COM 口号。0 表示不使用。机台上为 COM{port}。"),
        )
        .text(
            "ja",
            &format!("{id} のシリアルポート"),
            &format!("実機デバイスの COM ポート番号。0 なら使いません。筐体では COM{port} です。"),
        )
}

/// The setting of a device that is found by what it is.
fn found_setting(id: &str) -> Setting {
    Setting::new(id, Some(true))
        .text("en", id, "Uses the real device when it is connected to this PC.")
        .text("zh", id, "实体设备接在本机时使用它。")
        .text("ja", id, "実機デバイスがこの PC に接続されていれば使います。")
}

/// Tells the user of a setting for each device that the cabinet has and some plugin speaks with,
/// and tells those plugins which of the devices have a real one, and where.
fn sync(ctx: Ctx, devices: &Devices, kinds: &State, attached: &State) {
    let spoken: BTreeSet<String> = kinds.value(|data| {
        let text = String::from_utf8_lossy(data.unwrap_or_default());
        text.lines().map(|kind| kind.trim().to_string()).collect()
    });
    let settings = ctx.settings();
    let (mut described, mut lines) = (Vec::new(), Vec::new());
    for device in devices.declared() {
        let (kind, unit) = device.of();
        if !spoken.contains(kind) {
            continue;
        }
        let real = match &device.transport {
            Some(Transport::Serial { port, baud_rate }) => {
                described.push(port_setting(&device.id, *port));
                let at = settings.get::<u32>(&device.id).unwrap_or(0);
                (at != 0).then_some(Transport::Serial { port: at, baud_rate: *baud_rate })
            }
            Some(found @ Transport::Hid { .. }) => {
                described.push(found_setting(&device.id));
                settings.get::<bool>(&device.id).unwrap_or(true).then(|| found.clone())
            }
            // One that the cabinet does not have, or that nothing here can be plugged in for.
            _ => None,
        };
        if let Some(real) = real {
            let kind = Some((kind.to_string(), unit));
            lines.push(Declared { id: device.id.clone(), kind, transport: Some(real) }.line());
        }
    }
    let _ = ctx.describe_settings(&described);
    attached.set(lines.join("\n").as_bytes());
}

struct Real;

impl Plugin for Real {
    const NAME: &'static str = "real";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const PROVIDES: &'static [&'static str] = &["real"];
    type Config = Wanted;
    type Uses = Devices;

    fn start(ctx: Ctx, _: Wanted, devices: Devices) -> Result<Self> {
        let svc = ctx.provide("real")?;
        let kinds = svc.state("kinds", MergeMode::Keyed)?;
        let attached = svc.state("attached", MergeMode::Latest)?;
        // The plugin of the game may declare its devices at any time, and plugins that speak
        // with real ones come and go.
        let (again_kinds, again_attached) = (kinds.clone(), attached.clone());
        let again = move || sync(ctx, &devices, &again_kinds, &again_attached);
        let declared = again.clone();
        devices.interface().state("declare")?.subscribe(false, move |_| declared())?;
        kinds.subscribe(false, move |_| again())?;
        sync(ctx, &devices, &kinds, &attached);
        Ok(Self)
    }
}
