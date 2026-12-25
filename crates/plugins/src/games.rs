//! Built-in game plugins (`game.mai2`, `game.mu3`, `game.chusan`, `game.chuni`): what they know of
//! their cabinet.
//!
//! - What its controls are called. Each provides a service (`mai2`, `mu3`, `chusan`, `chuni`) whose
//!   members are self-describing references onto `io4` and `slider` under the caller's own identity
//!   and priority. Every game also exposes cabinet `test`, `service`, and `coin` controls.
//! - Which devices it has beyond those of every cabinet, and where (to `devices`), its DIP
//!   switches (to `srs`), what amdaemon needs changed for it to run outside a shop (to
//!   `amdaemon`), and whether the game talks to devices itself (to `launch`).
//! - What it looks like, for pages (to `webui`), see [`crate::panels`].
//!
//! CHUNITHM comes in two kinds of cabinet, `[game.chusan] cabinet`, which tell all of that apart.

use crate::panels;
use srs_plugin::control::Control;
use srs_plugin::device::{Declared, Devices, Transport};
use srs_plugin::game_files::{GameFiles, Place};
use srs_plugin::plugin::register;
use srs_plugin::srs::{DipSwitch, Display, Srs};
use srs_plugin::{
    config, Ctx, Import, Interface, Plugin, RefTransform, Registrar, Result, State, When,
};
use srs_sega::{Adc, Io4, Slider, SLIDER_COLUMNS};

pub const ALL: [fn(&mut Registrar<'_>); 4] =
    [register::<Mai2Game>, register::<Mu3Game>, register::<ChusanGame>, register::<ChuniGame>];

/// The controls of a cabinet. Becomes a plugin through [`game!`].
trait Game {
    const SERVICE: &'static str;
    const BUTTONS: &'static [ButtonSpec];
    /// Whether there is a lever, like that of O.N.G.E.K.I.
    const LEVER: bool = false;
    /// Ordering offset after the game's own controls (`cabinet` group follows).
    const CABINET_ORDER: u16;
    type Config;
    /// The devices whose controls the game has. Its service is there while they are: the plugin
    /// of the game says itself which devices the cabinet has, and the user may leave one to the
    /// game.
    type Controls: Controls;
    fn cabinet(config: &Self::Config) -> Cabinet;
    /// The cabinet as pages show it, see [`panels`].
    fn panel() -> String;
}

/// What a game knows of its cabinet beyond the controls.
#[derive(Clone)]
struct Cabinet {
    /// Beyond those of every cabinet.
    devices: Vec<Declared>,
    dipsw: &'static [(u8, bool)],
    /// The files of the game for amdaemon, in the order that the game has them read in. Which of
    /// them are for this cabinet, `amdaemon` tells.
    files: &'static [&'static str],
    /// For amdaemon, `key = <JSON>`.
    changes: &'static [&'static str],
    /// The devices that the game opens itself, where it leaves all else to amdaemon: it gets
    /// these of srs and nothing more. `None` for a game that needs all of srs, as amdaemon does.
    game_devices: Option<&'static [&'static str]>,
    /// What its boards of model 15093 say they are, where the game does not take the usual
    /// one: see the state `board` of `led15093`.
    led15093: Option<&'static str>,
    /// The model of its card reader, where it is not the current one: see the state `model` of
    /// `nfc`.
    reader: Option<u8>,
    shows: Shows,
}

/// How a game is made to show as `display` of `srs` says. The plugin of a game knows which way
/// its game takes.
#[derive(Clone, Copy)]
enum Shows {
    /// It is told as it starts: a game made with Unity, which is this big on a cabinet, for when
    /// nobody says another size.
    Unity(u32, u32),
    /// The hook in its process changes its windows: a game with Direct3D 9.
    D3d9,
}

/// What a game made with Unity is started with to show as `display` says, at `size` unless that
/// says another one.
fn unity_args(display: &Display, size: (u32, u32)) -> String {
    let (width, height) = display.size.unwrap_or(size);
    let window = match (display.windowed, display.framed) {
        (false, _) => "-screen-fullscreen 1",
        (true, true) => "-screen-fullscreen 0",
        (true, false) => "-screen-fullscreen 0 -popupwindow",
    };
    // Unity counts monitors from 1.
    let monitor = match display.monitor {
        0 => String::new(),
        n => format!(" -monitor {}", n + 1),
    };
    format!("{window} -screen-width {width} -screen-height {height}{monitor}")
}

/// `launch`, with a type so that it can be asked for together with others.
#[derive(Clone, Copy)]
pub(crate) struct Launch(pub(crate) Interface);

impl Import for Launch {
    const INTERFACE: &'static str = "launch";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self(interface))
    }
}

/// The files for amdaemon that the games of ALLS come with.
const AMDAEMON_FILES: &[&str] = &["config_common.json", "config_server.json", "config_client.json"];
/// Those of CHUNITHM, which has two kinds of cabinet.
const CHUSAN_FILES: &[&str] = &[
    "config_common.json",
    "config_server.json",
    "config_client.json",
    "config_cvt.json",
    "config_sp.json",
];

/// What amdaemon needs changed for a game to run outside a shop. Later games authenticate in a
/// way that servers outside SEGA don't know, unless told to use the old one, which segatools
/// tells them as well. A later amdaemon takes the old way only without the AWS signature on what
/// the server of the shop hands out: `"allnet_auth.type" and "net_delivery.use_aws_signature" are
/// inconsistent`, and it does not go on. An earlier one does not know that key and takes no
/// notice of it.
const OUTSIDE_A_SHOP: &[&str] =
    &[r#"allnet_auth.type = "1.0""#, "net_delivery.use_aws_signature = false"];

/// Where lights and the like are.
fn serial(port: u32) -> Option<Transport> {
    Some(Transport::Serial { port, baud_rate: 115200 })
}

/// A light board of the cabinet, under the name that the user knows it by. Of several of a
/// `kind`, the first is number 0 to those that take its lights.
fn lights(id: &str, kind: &str, port: u32) -> Declared {
    Declared::new(id, serial(port)).kind(kind)
}

/// The devices whose controls a game has.
trait Controls: srs_plugin::Uses + 'static {
    fn io4(&self) -> Io4;
    fn slider(&self) -> Option<Slider> {
        None
    }
}

impl Controls for Io4 {
    fn io4(&self) -> Io4 {
        *self
    }
}

impl Controls for (Io4, Slider) {
    fn io4(&self) -> Io4 {
        self.0
    }
    fn slider(&self) -> Option<Slider> {
        Some(self.1)
    }
}

macro_rules! game {
    (
        $game:ident, $name:literal, $service:literal, $ids:expr, $buttons:expr,
        $cabinet_order:expr, $uses:ty, $config:ty, $files:expr, $panel:path, $cabinet:expr
        $(, $flag:ident)?
    ) => {
        struct $game(#[allow(dead_code)] When<Handles>);

        impl Game for $game {
            const SERVICE: &'static str = $service;
            const BUTTONS: &'static [ButtonSpec] = $buttons;
            const CABINET_ORDER: u16 = $cabinet_order;
            $(const $flag: bool = true;)?
            type Config = $config;
            type Controls = $uses;
            fn cabinet(config: &$config) -> Cabinet {
                let cabinet: fn(&$config) -> Cabinet = $cabinet;
                cabinet(config)
            }
            fn panel() -> String {
                $panel()
            }
        }

        impl Plugin for $game {
            const NAME: &'static str = $name;
            const CATEGORY: srs_plugin::Category = srs_sega::category::GAME;
            const GAMES: &'static [&'static str] = &$ids;
            const PROVIDES: &'static [&'static str] = &[$service];
            const GAME_FILES: &'static [GameFiles] = &[$files];
            type Config = $config;
            // The controls need the devices that they are of, see `Game::Controls`: saying
            // what the cabinet has needs none, and comes first.
            type Uses = ();

            fn start(ctx: Ctx, config: $config, (): ()) -> Result<Self> {
                Ok(Self(start::<Self>(ctx, Self::cabinet(&config))?))
            }
        }
    };
}

/// The version in the data that comes with a game made with Unity.
const UNITY_VERSION: &[&str] = &["version/major", "version/minor", "version/release"];
const CHUNITHM_VERSION: &[&str] = &["version.vermajor", "version.verminor", "version.verrelease"];
const CHUNITHM_ID: &[Place] = &[Place::Conf { file: "project.conf", keys: &["project.gameid"] }];
const CHUNITHM_VERSIONS: &[Place] = &[
    Place::Conf { file: "project.conf", keys: CHUNITHM_VERSION },
    Place::Conf { file: "../data/A000/data.conf", keys: CHUNITHM_VERSION },
];

game!(
    Mai2Game,
    "game.mai2",
    "mai2",
    ["SDEZ", "SDGA", "SDGB"],
    MAI2_BUTTONS,
    18,
    Io4,
    (),
    GameFiles {
        exe: "Sinmai.exe",
        args: "",
        platform: "ACA1",
        // The regions share the name of the exe.
        id: &[Place::Literal { file: "Sinmai_Data/Managed/Assembly-CSharp.dll" }],
        version: &[Place::Xml {
            file: "Sinmai_Data/StreamingAssets/A000/DataConfig.xml",
            keys: UNITY_VERSION,
        }],
    },
    panels::mai2,
    |()| {
        Cabinet {
            devices: vec![lights("led_1p", "led15070", 21), lights("led_2p", "led15070", 23)],
            dipsw: &[],
            files: AMDAEMON_FILES,
            changes: OUTSIDE_A_SHOP,
            // The game drives the lights of the buttons and of the cabinet itself.
            game_devices: Some(&["led_1p", "led_2p"]),
            led15093: None,
            reader: None,
            shows: Shows::Unity(2160, 1920),
        }
    }
);
game!(
    Mu3Game,
    "game.mu3",
    "mu3",
    ["SDDT"],
    MU3_BUTTONS,
    11,
    Io4,
    (),
    GameFiles {
        exe: "mu3.exe",
        args: "",
        platform: "ACA1",
        id: &[],
        version: &[Place::Xml {
            file: "mu3_Data/StreamingAssets/GameData/A000/DataConfig.xml",
            keys: UNITY_VERSION,
        }],
    },
    panels::mu3,
    |()| {
        Cabinet {
            // The board of the lights of the side buttons, which the game drives itself.
            devices: vec![lights("led", "led15093", 3)],
            dipsw: &[],
            files: AMDAEMON_FILES,
            changes: OUTSIDE_A_SHOP,
            game_devices: Some(&["led"]),
            // The game calls the firmware of any other out of date.
            led15093: Some("15093-06\t6710A\t6709 \tA0\tAA53"),
            reader: None,
            shows: Shows::Unity(1080, 1920),
        }
    },
    LEVER
);
game!(
    ChusanGame,
    "game.chusan",
    "chusan",
    ["SDHD", "SDGS"],
    CHUNI_IR_BUTTONS,
    22,
    (Io4, Slider),
    ChusanSettings,
    GameFiles {
        exe: "ChusanApp.exe",
        args: "",
        platform: "ACA2",
        id: CHUNITHM_ID,
        version: CHUNITHM_VERSIONS,
    },
    panels::chusan,
    ChusanSettings::cabinet
);
game!(
    ChuniGame,
    "game.chuni",
    "chuni",
    ["SDBT"],
    CHUNI_IR_BUTTONS,
    6,
    Io4,
    (),
    GameFiles {
        exe: "chuniApp.exe",
        args: "",
        platform: "ACA1",
        id: CHUNITHM_ID,
        version: CHUNITHM_VERSIONS,
    },
    panels::chuni,
    |()| {
        Cabinet {
            devices: vec![],
            dipsw: &[],
            // It has no amdaemon.
            files: &[],
            changes: &[],
            game_devices: None,
            led15093: None,
            // The first model.
            reader: Some(1),
            shows: Shows::D3d9,
        }
    }
);

config! {
    #[name(en = "CHUNITHM", zh = "中二节奏", ja = "CHUNITHM")]
    #[doc(
        en = "The layout and the controls of the CHUNITHM cabinet.",
        zh = "中二节奏的机台布局和操作。",
        ja = "CHUNITHM の筐体の配置と操作。",
    )]
    struct ChusanSettings {
        #[name(en = "Kind of cabinet", zh = "机台类型", ja = "筐体の種類")]
        #[doc(
            en = "sp: 120 Hz, with the VFD and e-money. cvt: 60 Hz, without either.
                  Determines the DIP switches, the ports of the light boards and the configuration amdaemon uses. Takes effect when the game starts again.",
            zh = "sp：120 Hz，带 VFD 和电子支付。cvt：60 Hz，两者皆无。
                  决定 DIP 开关、灯光板端口和 amdaemon 使用的配置。重新启动游戏后生效。",
            ja = "sp：120 Hz、VFD と電子マネーあり。cvt：60 Hz、どちらもなし。
                  DIP スイッチ、ライトボードのポート、amdaemon が使う設定を決定します。ゲームの再起動後に反映されます。",
        )]
        cabinet: String = "sp",
    }
}

impl ChusanSettings {
    fn cabinet(&self) -> Cabinet {
        let cvt = self.cabinet.trim().eq_ignore_ascii_case("cvt");
        let ports = if cvt { [2, 3] } else { [20, 21] };
        // The left one has the left half of the billboard and the left air tower.
        let mut devices = vec![
            lights("led_left", "led15093", ports[0]),
            lights("led_right", "led15093", ports[1]),
            Declared::new("slider", serial(1)),
        ];
        if cvt {
            devices.push(Declared::new("vfd", None));
        }
        let dipsw: &[(u8, bool)] =
            if cvt { &[(2, true), (3, true)] } else { &[(2, false), (3, false)] };
        Cabinet {
            devices,
            dipsw,
            files: CHUSAN_FILES,
            changes: OUTSIDE_A_SHOP,
            game_devices: None,
            led15093: None,
            // The CVT cabinet has the model before the current one.
            reader: cvt.then_some(2),
            shows: Shows::D3d9,
        }
    }
}

type GroupTexts = &'static [(&'static str, &'static str)];

const GROUP_1P: GroupTexts = &[("en", "Player 1"), ("zh", "1P 玩家"), ("ja", "1P")];
const GROUP_2P: GroupTexts = &[("en", "Player 2"), ("zh", "2P 玩家"), ("ja", "2P")];
const GROUP_CABINET: GroupTexts = &[("en", "Cabinet"), ("zh", "机台"), ("ja", "筐体")];
const GROUP_IR: GroupTexts = &[("en", "AIR Sensors"), ("zh", "红外感应"), ("ja", "AIR センサー")];
const GROUP_SLIDER: GroupTexts = &[("en", "Slider"), ("zh", "滑条"), ("ja", "スライダー")];
const GROUP_LEVER: GroupTexts = &[("en", "Lever"), ("zh", "摇杆"), ("ja", "レバー")];

struct ButtonSpec {
    name: &'static str,
    group: usize,
    bit: u8,
    active_low: bool,
    section: &'static str,
    section_texts: GroupTexts,
    order: u16,
    en: &'static str,
    zh: &'static str,
    ja: &'static str,
}

macro_rules! btn {
    ($name:literal, $group:expr, $bit:expr, $al:expr, $sec:literal, $sec_texts:expr, $ord:expr, $en:literal, $zh:literal, $ja:literal) => {
        ButtonSpec {
            name: $name,
            group: $group,
            bit: $bit,
            active_low: $al,
            section: $sec,
            section_texts: $sec_texts,
            order: $ord,
            en: $en,
            zh: $zh,
            ja: $ja,
        }
    };
}

const MAI2_BUTTONS: &[ButtonSpec] = &[
    btn!("p1_button1", 0, 2, true, "1P", GROUP_1P, 0, "P1 Button 1", "1P 按键 1", "1P ボタン 1"),
    btn!("p1_button2", 0, 3, true, "1P", GROUP_1P, 1, "P1 Button 2", "1P 按键 2", "1P ボタン 2"),
    btn!("p1_button3", 0, 0, true, "1P", GROUP_1P, 2, "P1 Button 3", "1P 按键 3", "1P ボタン 3"),
    btn!("p1_button4", 0, 15, true, "1P", GROUP_1P, 3, "P1 Button 4", "1P 按键 4", "1P ボタン 4"),
    btn!("p1_button5", 0, 14, true, "1P", GROUP_1P, 4, "P1 Button 5", "1P 按键 5", "1P ボタン 5"),
    btn!("p1_button6", 0, 13, true, "1P", GROUP_1P, 5, "P1 Button 6", "1P 按键 6", "1P ボタン 6"),
    btn!("p1_button7", 0, 12, true, "1P", GROUP_1P, 6, "P1 Button 7", "1P 按键 7", "1P ボタン 7"),
    btn!("p1_button8", 0, 11, true, "1P", GROUP_1P, 7, "P1 Button 8", "1P 按键 8", "1P ボタン 8"),
    btn!("p1_select", 0, 1, false, "1P", GROUP_1P, 8, "P1 Select", "1P 选择键", "1P セレクト"),
    btn!("p2_button1", 1, 2, true, "2P", GROUP_2P, 9, "P2 Button 1", "2P 按键 1", "2P ボタン 1"),
    btn!("p2_button2", 1, 3, true, "2P", GROUP_2P, 10, "P2 Button 2", "2P 按键 2", "2P ボタン 2"),
    btn!("p2_button3", 1, 0, true, "2P", GROUP_2P, 11, "P2 Button 3", "2P 按键 3", "2P ボタン 3"),
    btn!("p2_button4", 1, 15, true, "2P", GROUP_2P, 12, "P2 Button 4", "2P 按键 4", "2P ボタン 4"),
    btn!("p2_button5", 1, 14, true, "2P", GROUP_2P, 13, "P2 Button 5", "2P 按键 5", "2P ボタン 5"),
    btn!("p2_button6", 1, 13, true, "2P", GROUP_2P, 14, "P2 Button 6", "2P 按键 6", "2P ボタン 6"),
    btn!("p2_button7", 1, 12, true, "2P", GROUP_2P, 15, "P2 Button 7", "2P 按键 7", "2P ボタン 7"),
    btn!("p2_button8", 1, 11, true, "2P", GROUP_2P, 16, "P2 Button 8", "2P 按键 8", "2P ボタン 8"),
    btn!("p2_select", 1, 4, false, "2P", GROUP_2P, 17, "P2 Select", "2P 选择键", "2P セレクト"),
];

const MU3_BUTTONS: &[ButtonSpec] = &[
    btn!("left1", 0, 0, false, "1P", GROUP_1P, 0, "Left 1", "左 1", "左 1"),
    btn!("left2", 0, 5, false, "1P", GROUP_1P, 1, "Left 2", "左 2", "左 2"),
    btn!("left3", 0, 4, false, "1P", GROUP_1P, 2, "Left 3", "左 3", "左 3"),
    btn!("right1", 0, 1, false, "1P", GROUP_1P, 3, "Right 1", "右 1", "右 1"),
    btn!("right2", 1, 0, false, "1P", GROUP_1P, 4, "Right 2", "右 2", "右 2"),
    btn!("right3", 0, 15, false, "1P", GROUP_1P, 5, "Right 3", "右 3", "右 3"),
    btn!("left_side", 1, 15, true, "1P", GROUP_1P, 6, "Left Side", "左侧键", "左サイド"),
    btn!("right_side", 0, 14, true, "1P", GROUP_1P, 7, "Right Side", "右侧键", "右サイド"),
    btn!("left_menu", 1, 14, false, "1P", GROUP_1P, 8, "Left Menu", "左菜单", "左メニュー"),
    btn!("right_menu", 0, 13, false, "1P", GROUP_1P, 9, "Right Menu", "右菜单", "右メニュー"),
];

const CHUNI_IR_BUTTONS: &[ButtonSpec] = &[
    btn!("ir1", 0, 13, true, "ir", GROUP_IR, 0, "AIR 1", "红外 1", "AIR 1"),
    btn!("ir2", 1, 13, true, "ir", GROUP_IR, 1, "AIR 2", "红外 2", "AIR 2"),
    btn!("ir3", 0, 12, true, "ir", GROUP_IR, 2, "AIR 3", "红外 3", "AIR 3"),
    btn!("ir4", 1, 12, true, "ir", GROUP_IR, 3, "AIR 4", "红外 4", "AIR 4"),
    btn!("ir5", 0, 11, true, "ir", GROUP_IR, 4, "AIR 5", "红外 5", "AIR 5"),
    btn!("ir6", 1, 11, true, "ir", GROUP_IR, 5, "AIR 6", "红外 6", "AIR 6"),
];

fn active_low_mask(specs: &[ButtonSpec]) -> [u16; 2] {
    let mut masks = [0u16; 2];
    for spec in specs {
        if spec.active_low {
            masks[spec.group] |= 1 << spec.bit;
        }
    }
    masks
}

/// Tells the others what the game knows of its cabinet, whenever they are there.
fn describe(ctx: Ctx, cabinet: Cabinet) -> Result<()> {
    let known = cabinet.clone();
    ctx.when(move |_, devices: Devices| devices.declare(&known.devices))?;
    ctx.when(move |_, srs: Srs| {
        cabinet
            .dipsw
            .iter()
            .map(|&(n, on)| {
                let sw = srs.dipsw(n)?;
                sw.set(on);
                Ok(sw)
            })
            .collect::<Result<Vec<DipSwitch>>>()
    })?;
    let said = [("files", cabinet.files.join("\n")), ("change", cabinet.changes.join("\n"))];
    ctx.when_service("amdaemon", move |_, amdaemon| {
        let said = said.iter().filter(|(_, text)| !text.is_empty());
        let tell = said.map(|(name, text)| {
            let state = amdaemon.state(name)?;
            state.set(text.as_bytes());
            Ok(state)
        });
        tell.collect::<Result<Vec<State>>>()
    })?;
    if let Some(devices) = cabinet.game_devices {
        ctx.when_service("launch", move |_, launch| {
            let state = launch.state("game_devices")?;
            state.set(devices.join("\n").as_bytes());
            Ok(state)
        })?;
    }
    if let Some(board) = cabinet.led15093 {
        ctx.when_service("led15093", move |_, boards| {
            let state = boards.state("board")?;
            state.set(board.as_bytes());
            Ok(state)
        })?;
    }
    if let Some(model) = cabinet.reader {
        ctx.when_service("nfc", move |_, reader| {
            let state = reader.state("model")?;
            state.set(model.to_string().as_bytes());
            Ok(state)
        })?;
    }
    // How the game shows is what plugins say of it (`display` of `srs`), as the game takes it.
    match cabinet.shows {
        Shows::Unity(width, height) => {
            ctx.when(move |_, (srs, launch): (Srs, Launch)| {
                let args = launch.0.state("game_args")?;
                let tell = move || match srs.display() {
                    Ok(Some(display)) => {
                        _ = args.set(unity_args(&display, (width, height)).as_bytes())
                    }
                    _ => args.release(),
                };
                tell();
                srs.state("display")?.subscribe(false, move |_| tell())
            })?;
        }
        Shows::D3d9 => {
            ctx.when(move |_, srs: Srs| {
                let tell = move || _ = srs.set_d3d9_window(srs.display().ok().flatten().as_ref());
                tell();
                srs.state("display")?.subscribe(false, move |_| tell())
            })?;
        }
    }
    Ok(())
}

/// What a game keeps of its controls while they are there.
struct Handles {
    #[allow(dead_code)]
    active_low: State,
    #[allow(dead_code)]
    lever_default: Option<Adc>,
}

fn start<G: Game>(ctx: Ctx, cabinet: Cabinet) -> Result<When<Handles>> {
    describe(ctx, cabinet)?;
    ctx.when_service("webui", |_, webui| {
        let state = webui.state("panels")?;
        state.set(G::panel().as_bytes());
        Ok(state)
    })?;
    ctx.when(|ctx, devices: G::Controls| controls::<G>(ctx, devices))
}

/// The service of the game, with its controls on the devices that they are of.
fn controls<G: Game>(ctx: Ctx, devices: impl Controls) -> Result<Handles> {
    let io4 = devices.io4();
    let svc = ctx.provide(G::SERVICE)?;
    let active_low = io4.set_active_low(active_low_mask(G::BUTTONS))?;

    for spec in G::BUTTONS {
        let target_name = format!("switch.{}.{}", spec.group, spec.bit);
        svc.control(
            spec.name,
            io4.target(&target_name),
            RefTransform::Identity,
            Control::button()
                .group(spec.section)
                .group_texts(spec.section_texts)
                .order(spec.order)
                .text("en", spec.en, "")
                .text("zh", spec.zh, "")
                .text("ja", spec.ja, ""),
        )?;
    }

    let base = G::CABINET_ORDER;
    svc.control(
        "test",
        io4.target("test"),
        RefTransform::Identity,
        Control::button()
            .group("cabinet")
            .group_texts(GROUP_CABINET)
            .order(base)
            .text("en", "Test", "")
            .text("zh", "测试", "")
            .text("ja", "テスト", ""),
    )?;
    svc.control(
        "service",
        io4.target("service"),
        RefTransform::Identity,
        Control::button()
            .group("cabinet")
            .group_texts(GROUP_CABINET)
            .order(base + 1)
            .text("en", "Service", "")
            .text("zh", "服务", "")
            .text("ja", "サービス", ""),
    )?;
    svc.control(
        "coin",
        io4.target("coin"),
        RefTransform::Identity,
        Control::button()
            .group("cabinet")
            .group_texts(GROUP_CABINET)
            .order(base + 2)
            .text("en", "Insert coin", "")
            .text("zh", "投币", "")
            .text("ja", "コイン投入", ""),
    )?;

    let lever_default = if G::LEVER {
        svc.control(
            "lever",
            io4.target("adc.0"),
            RefTransform::IntConvert { offset: 32768, invert: true },
            Control::axis()
                .group("lever")
                .group_texts(GROUP_LEVER)
                .order(10)
                .text("en", "Lever", "")
                .text("zh", "摇杆", "")
                .text("ja", "レバー", ""),
        )?;
        // Center fallback under our own low priority; any plugin writing `mu3.lever` or
        // `io4.adc.0` overrides it automatically and falls back cleanly on `release()`.
        let adc0 = io4.adc(0)?;
        adc0.set(lever_to_adc(0));
        Some(adc0)
    } else {
        None
    };

    if let Some(slider) = devices.slider() {
        svc.reference("touch", slider.target("touch"), RefTransform::Identity)?;
        // The upper and the lower cell of each column, from the left.
        let parts = [(".up", ", upper", " 上", " 上"), (".down", ", lower", " 下", " 下")];
        for column in 1..=SLIDER_COLUMNS {
            for (at, (part, en, zh, ja)) in parts.into_iter().enumerate() {
                svc.control(
                    &format!("slider.{column}{part}"),
                    slider.target(&format!("column.{column}{part}")),
                    RefTransform::Identity,
                    Control::pressure()
                        .group("slider")
                        .group_texts(GROUP_SLIDER)
                        .order((5 + column * 2 + at) as u16)
                        .text("en", &format!("Slider {column}{en}"), "")
                        .text("zh", &format!("滑条 {column}{zh}"), "")
                        .text("ja", &format!("スライダー {column}{ja}"), ""),
                )?;
            }
        }
    }
    Ok(Handles { active_low, lever_default })
}

fn lever_to_adc(position: i16) -> u16 {
    !((position as u16) ^ 0x8000)
}

#[cfg(test)]
fn adc_to_lever(adc: u16) -> i16 {
    ((!adc) ^ 0x8000) as i16
}

#[cfg(test)]
mod tests {
    use srs_plugin::control::{ControlKind, Level};
    use srs_plugin::srs::Display;
    use srs_sega::games::{Chuni, Chusan, Mai2, Mu3};
    use srs_sega::Io4;

    use super::*;
    use crate::host::test::TestBus;

    fn words(report: &[u8], at: usize) -> [u16; 2] {
        [0, 2].map(|i| u16::from_le_bytes([report[at + i], report[at + i + 1]]))
    }

    fn setup<G: Plugin + Game>(game_id: &str) -> (TestBus, crate::frame::Io4Board, Handles) {
        let t = TestBus::new(game_id, "");
        let ch = crate::emulate::test::init_io4_for_test(&t);
        let board = crate::frame::Io4Board::new(ch);
        let uses = <G::Controls as srs_plugin::Uses>::names();
        if uses.contains(&"slider") {
            crate::emulate::test::init_slider_for_test(&t);
        }
        let (_, ctx) = t.plugin_with(G::NAME, G::PROVIDES, &uses);
        let devices = <G::Controls as srs_plugin::Uses>::get(ctx).unwrap();
        let game = controls::<G>(ctx, devices).unwrap();
        (t, board, game)
    }

    #[test]
    fn a_game_made_with_unity_is_started_to_show_as_display_says() {
        let cabinet =
            Display { windowed: true, framed: false, size: None, monitor: 0, dpi_aware: true };
        assert_eq!(
            super::unity_args(&cabinet, (1080, 1920)),
            "-screen-fullscreen 0 -popupwindow -screen-width 1080 -screen-height 1920"
        );
        let own = Display { framed: true, size: Some((540, 960)), monitor: 1, ..cabinet };
        assert_eq!(
            super::unity_args(&own, (1080, 1920)),
            "-screen-fullscreen 0 -screen-width 540 -screen-height 960 -monitor 2"
        );
        let whole = Display { windowed: false, ..cabinet };
        assert!(super::unity_args(&whole, (2160, 1920)).starts_with("-screen-fullscreen 1 "));
        // What a plugin says of it is read as it was said.
        for display in [cabinet, own, whole] {
            assert_eq!(Display::of_lines(&display.lines()), Some(display));
        }
        assert_eq!(Display::of_lines(""), None);
    }

    #[test]
    fn game_tables_have_unique_names_and_bits() {
        for (name, specs) in
            [("mai2", MAI2_BUTTONS), ("mu3", MU3_BUTTONS), ("chusan", CHUNI_IR_BUTTONS)]
        {
            for (i, a) in specs.iter().enumerate() {
                for b in &specs[..i] {
                    assert_ne!(a.name, b.name, "{name}: duplicate name");
                    assert_ne!((a.group, a.bit), (b.group, b.bit), "{name}: duplicate bit");
                }
            }
        }
    }

    #[test]
    fn what_the_dashboard_shows_is_there() {
        fn check<G: Plugin + Game>(id: &str) {
            let (t, _board, _g) = setup::<G>(id);
            let (_, viewer) = t.plugin("viewer");
            let graph = viewer.graph();
            let (_, panel) =
                G::panel().split_once(' ').map(|(a, b)| (a.to_string(), b.to_string())).unwrap();
            let panel: serde_json::Value = serde_json::from_str(&panel).unwrap();
            let mut controls = Vec::new();
            for shape in panel["shapes"].as_array().unwrap() {
                let shows = shape["shows"].as_array().into_iter().flatten().map(|s| &s["id"]);
                for id in shows.chain([&shape["control"]]).filter_map(|id| id.as_str()) {
                    assert!(graph.find(id).is_some(), "there is no {id}");
                }
                controls.extend(shape["control"].as_str().map(String::from));
            }
            // All of the game's own, once.
            for spec in G::BUTTONS {
                let name = format!("{}.{}", G::SERVICE, spec.name);
                assert_eq!(controls.iter().filter(|c| **c == name).count(), 1, "{name}");
            }
        }
        check::<Mai2Game>("SDEZ");
        check::<Mu3Game>("SDDT");
        check::<ChusanGame>("SDHD");
        check::<ChuniGame>("SDBT");
    }

    #[test]
    fn game_controls_describe_player_inputs_and_hide_internal_refs() {
        let (t, _board, _g) = setup::<ChusanGame>("SDHD");
        let (_, viewer) = t.plugin("viewer");
        let graph = viewer.graph();
        assert_eq!(graph.find("chusan.ir1").unwrap().control().unwrap().level, Level::Normal);
        assert_eq!(
            graph
                .find("chusan.ir1")
                .unwrap()
                .control()
                .unwrap()
                .pick_group_text("zh")
                .unwrap()
                .name,
            "红外感应"
        );
        assert_eq!(
            graph.find("chusan.slider.1.up").unwrap().control().unwrap().kind,
            ControlKind::Pressure
        );
        assert_eq!(graph.find("chusan.coin").unwrap().kind, srs_plugin::graph::MemberKind::State);
        assert_eq!(graph.find("chusan.coin").unwrap().control().unwrap().kind, ControlKind::Button);
        assert!(graph.find("chusan.buttons").is_none());
        assert!(graph.find("chusan.touch").unwrap().control().is_none());
    }

    #[test]
    fn mai2_controls_map_active_low_ring_buttons() {
        let (t, board, _g) = setup::<Mai2Game>("SDEZ");
        let (_, user) = t.plugin_with("pad", &[], &["mai2"]);
        let mai2 = user.service_as::<Mai2>().unwrap();
        assert_eq!(words(&board.poll().unwrap(), 29), [0xF80D, 0xF80D]);

        let b1 = mai2.p1_button(1).unwrap();
        b1.set(true);
        assert_eq!(words(&board.poll().unwrap(), 29)[0], 0xF809);
        b1.set(false);
        assert_eq!(words(&board.poll().unwrap(), 29)[0], 0xF80D);
    }

    #[test]
    fn mu3_lever_roundtrips_bidirectionally_and_preserves_priority() {
        for pos in [i16::MIN, -12345, -1, 0, 100, 12345, i16::MAX] {
            assert_eq!(adc_to_lever(lever_to_adc(pos)), pos);
        }
        let (t, board, _g) = setup::<Mu3Game>("SDDT");
        // Default center value (0x7FFF) from mu3 plugin.
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x7FFF);

        let (_, raw_plug) = t.plugin_with("raw_plug", &[], &["io4"]);
        let (_, xbox_plug) = t.plugin_with("xbox_plug", &[], &["mu3"]);
        let raw_adc0 = raw_plug.service_as::<Io4>().unwrap().adc(0).unwrap();
        let lever = xbox_plug.service_as::<Mu3>().unwrap().lever().unwrap();

        raw_adc0.set(0x1111);
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x1111);

        lever.set(i16::MIN);
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0xFFFF);
        assert_eq!(lever.0.value(|d| i16::from_le_bytes(d.unwrap().try_into().unwrap())), i16::MIN);

        lever.set(100);
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x7FFF - 100);
        assert_eq!(lever.0.value(|d| i16::from_le_bytes(d.unwrap().try_into().unwrap())), 100);

        lever.release();
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x1111);
        raw_adc0.release();
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x7FFF);
    }

    #[test]
    fn chusan_and_chuni_ir_beams_are_active_low() {
        let (t, board, _g) = setup::<ChusanGame>("SDHD");
        let (_, user) = t.plugin_with("slider", &[], &["chusan"]);
        let chuni = user.service_as::<Chusan>().unwrap();
        assert_eq!(words(&board.poll().unwrap(), 29), [0x3800, 0x3800]);
        let _ir1 = chuni.ir(1).unwrap();
        let _ir2 = chuni.ir(2).unwrap();
        _ir1.set(true);
        _ir2.set(true);
        assert_eq!(words(&board.poll().unwrap(), 29), [0x1800, 0x1800]);

        let (t2, board2, _g2) = setup::<ChuniGame>("SDBT");
        let (_, user2) = t2.plugin_with("slider", &[], &["chuni"]);
        let chuni_old = user2.service_as::<Chuni>().unwrap();
        let _ir1_old = chuni_old.ir(1).unwrap();
        _ir1_old.set(true);
        assert_eq!(words(&board2.poll().unwrap(), 29), [0x1800, 0x3800]);
    }

    #[test]
    fn chusan_touch_is_that_of_the_slider() {
        use crate::frame::slider::{frames, request, Slider as Frame};
        use srs_plugin::device::RawDevice;

        let t = TestBus::new("SDHD", "");
        crate::emulate::test::init_io4_for_test(&t);
        let slider = Frame::new(crate::emulate::test::init_slider_for_test(&t));
        let (_, ctx) = t.plugin_with("game.chusan", &["chusan"], &["io4", "slider"]);
        let devices = ctx.service_as::<Io4>().unwrap();
        let _g = controls::<ChusanGame>(ctx, (devices, ctx.service_as().unwrap())).unwrap();

        let (_, user) = t.plugin_with("user", &[], &["chusan"]);
        let chusan = user.service_as::<Chusan>().unwrap();
        let mut cells = [0u8; srs_sega::SLIDER_CELLS];
        cells[5] = 200;
        let _touch = chusan.touch().unwrap();
        _touch.set(&cells);
        let _s1 = [chusan.slider_up(1).unwrap(), chusan.slider_down(1).unwrap()];
        _s1.iter().for_each(|cell| {
            cell.set(&[128]);
        });
        slider.process(&request(0x03, &[]));
        let mut out = [0u8; 64];
        let n = slider.on_read(&mut out).unwrap();
        cells[30..32].fill(128);
        assert_eq!(frames(&out[..n])[0].1, cells);
    }

    #[test]
    fn buttons_read_at_once_are_written_one_by_one_in_the_order_of_the_game() {
        let names = |specs: &[ButtonSpec]| specs.iter().map(|s| s.name).collect::<Vec<_>>();
        assert_eq!(names(MAI2_BUTTONS), Mai2::BUTTONS);
        assert_eq!(names(MU3_BUTTONS), srs_sega::Mu3::BUTTONS);

        let (t, board, _g) = setup::<Mai2Game>("SDEZ");
        let (_, user) = t.plugin_with("pad", &[], &["mai2"]);
        let mai2 = user.service_as::<Mai2>().unwrap();
        let mut buttons = mai2.buttons("dll").unwrap();
        buttons.set((1 << 0) | (1 << 7) | (1 << 17));
        assert_eq!(words(&board.poll().unwrap(), 29), [0xF80D ^ 0x0804, 0xF80D ^ 0x0010]);
        // Each is a source of the button it is, and so can be told apart from the others.
        let pressed = |name: &str| mai2.button(name).unwrap().0.value(|d| d == Some(&[1][..]));
        assert!(pressed("p1_button1") && pressed("p1_button8") && pressed("p2_select"));
        assert!(!pressed("p1_button2"));
        buttons.set(1 << 1);
        assert_eq!(words(&board.poll().unwrap(), 29), [0xF80D ^ 0x0008, 0xF80D]);
        buttons.release();
        assert_eq!(words(&board.poll().unwrap(), 29), [0xF80D, 0xF80D]);

        let (t2, board2, _g2) = setup::<ChusanGame>("SDHD");
        let (_, user2) = t2.plugin_with("slider", &[], &["chusan"]);
        let chusan = user2.service_as::<Chusan>().unwrap();
        let mut irs = chusan.irs("").unwrap();
        irs.set(0x0011); // ir1 + ir5
        assert_eq!(words(&board2.poll().unwrap(), 29), [0x3800 ^ 0x2800, 0x3800]);
    }
}
