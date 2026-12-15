//! Built-in game plugins (`game.mai2`, `game.mu3`, `game.chusan`, `game.chuni`): what they know of
//! their cabinet.
//!
//! - What its inputs are called. Each provides a service (`mai2`, `mu3`, `chusan`, `chuni`) whose
//!   states are the hardware they stand for, mapped onto `io4` and `slider` under the caller's own
//!   ID, so that plugins pressing buttons by name and those talking to the hardware obey the same
//!   priorities. Every game has `test` and `service`, and the input `coin`. Which key presses what
//!   is up to input plugins such as `keyboard`.
//! - Which devices it has beyond those of every cabinet, and where (to `devices`), its DIP
//!   switches (to `srs`), what amdaemon needs changed for it to run outside a shop (to
//!   `amdaemon`), and whether the game talks to devices itself (to `launch`).
//!
//! CHUNITHM comes in two kinds of cabinet, `[game.chusan] cabinet`, which tell all of that apart.

use srs_plugin::builtin::{Io4, Slider, Srs, SLIDER_COLUMNS};
use srs_plugin::device::{Devices, Transport};
use srs_plugin::plugin::register;
use srs_plugin::{config, Ctx, Plugin, Registrar, Result};

pub const ALL: [fn(&mut Registrar<'_>); 4] =
    [register::<Mai2Game>, register::<Mu3Game>, register::<ChusanGame>, register::<ChuniGame>];

/// The controls of a cabinet. Becomes a plugin through [`game!`].
trait Game {
    const SERVICE: &'static str;
    const BUTTONS: &'static [ButtonSpec];
    /// Whether there is a lever, like that of O.N.G.E.K.I.
    const LEVER: bool = false;
    type Config;
    fn cabinet(config: &Self::Config) -> Cabinet;
}

/// What a game knows of its cabinet beyond the controls.
#[derive(Clone)]
struct Cabinet {
    /// Beyond those of every cabinet.
    devices: Vec<(&'static str, Option<Transport>)>,
    dipsw: &'static [(u8, bool)],
    /// For amdaemon, `key = <JSON>`.
    changes: &'static [&'static str],
    /// Whether the game talks to devices itself, too, and so needs srs as well as amdaemon.
    game_hook: bool,
}

/// Where lights and the like are.
fn serial(port: u32) -> Option<Transport> {
    Some(Transport::Serial { port, baud_rate: 115200, throttle_async_read: true })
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
        $game:ident, $name:literal, $service:literal, $ids:expr, $buttons:expr, $uses:ty,
        $config:ty, $cabinet:expr $(, $flag:ident)?
    ) => {
        struct $game;

        impl Game for $game {
            const SERVICE: &'static str = $service;
            const BUTTONS: &'static [ButtonSpec] = $buttons;
            $(const $flag: bool = true;)?
            type Config = $config;
            fn cabinet(config: &$config) -> Cabinet {
                let cabinet: fn(&$config) -> Cabinet = $cabinet;
                cabinet(config)
            }
        }

        impl Plugin for $game {
            const NAME: &'static str = $name;
            const GAMES: &'static [&'static str] = &$ids;
            const PROVIDES: &'static [&'static str] = &[$service];
            type Config = $config;
            type Uses = $uses;

            fn start(ctx: Ctx, config: $config, devices: $uses) -> Result<Self> {
                start::<Self>(ctx, Self::cabinet(&config), devices)?;
                Ok(Self)
            }
        }
    };
}

game!(Mai2Game, "game.mai2", "mai2", ["SDEZ", "SDGA", "SDGB"], MAI2_BUTTONS, Io4, (), |()| {
    Cabinet {
        devices: vec![("led15070.0", serial(21)), ("led15070.1", serial(23))],
        dipsw: &[],
        changes: &[],
        game_hook: false,
    }
});
game!(
    Mu3Game,
    "game.mu3",
    "mu3",
    ["SDDT"],
    MU3_BUTTONS,
    Io4,
    (),
    |()| {
        Cabinet {
            devices: vec![("led15070.0", serial(20)), ("led15070.1", serial(21))],
            dipsw: &[],
            changes: &[],
            game_hook: false,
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
    (Io4, Slider),
    ChusanSettings,
    ChusanSettings::cabinet
);
game!(ChuniGame, "game.chuni", "chuni", ["SDBT"], CHUNI_IR_BUTTONS, Io4, (), |()| {
    Cabinet { devices: vec![], dipsw: &[], changes: &[], game_hook: true }
});

config! {
    #[name(en = "CHUNITHM", zh = "中二节奏", ja = "CHUNITHM")]
    #[doc(
        en = "What the cabinet of CHUNITHM is like. The controls are called chusan.ir1 to chusan.ir6 and chusan.slider.1 to chusan.slider.16, from the left.",
        zh = "中二节奏的机台是什么样的。操作的名字是 chusan.ir1 到 chusan.ir6，以及从左往右的 chusan.slider.1 到 chusan.slider.16。",
        ja = "CHUNITHM の筐体がどういうものか。操作の名前は chusan.ir1 から chusan.ir6、左から chusan.slider.1 から chusan.slider.16 です。",
    )]
    struct ChusanSettings {
        #[name(en = "Kind of cabinet", zh = "机台类型", ja = "筐体の種類")]
        #[doc(
            en = "sp: at 120 Hz, with the small display and e-money. cvt: at 60 Hz, without them.
                  The DIP switches, where the lights are and which settings amdaemon uses follow from it. Takes effect when the game starts again.",
            zh = "sp：120 Hz，有小显示屏和电子支付。cvt：60 Hz，没有这两样。
                  DIP 开关、灯光板的位置以及 amdaemon 使用哪套设置都由它决定。重新启动游戏后生效。",
            ja = "sp：120 Hz で、小型ディスプレイと電子マネーがあります。cvt：60 Hz で、それらはありません。
                  DIP スイッチ、ライトの場所、amdaemon がどの設定を使うかはこれで決まります。ゲームの再起動後に反映されます。",
        )]
        cabinet: String = "sp",
    }
}

/// CHUNITHM 2.55 authenticates in a way that servers outside SEGA don't know, unless told to use
/// the old one, which also needs the AWS signature off. Its e-money needs a reader that srs has
/// no answer for yet. Accounting and the ABaaS log go to SEGA, which such servers are not.
const CHUSAN_CHANGES: &[&str] = &[
    r#"allnet_auth.type = "1.0""#,
    "net_delivery.use_aws_signature = false",
    "emoney.enable = false",
    "allnet_accounting.enable = false",
    "abaas_log.enable = false",
];

impl ChusanSettings {
    fn cabinet(&self) -> Cabinet {
        let cvt = self.cabinet.trim().eq_ignore_ascii_case("cvt");
        let lights = if cvt { [2, 3] } else { [20, 21] };
        let mut devices = vec![
            ("led15093.0", serial(lights[0])),
            ("led15093.1", serial(lights[1])),
            ("slider", serial(1)),
        ];
        if cvt {
            devices.push(("vfd", None));
        }
        let dipsw: &[(u8, bool)] =
            if cvt { &[(2, true), (3, true)] } else { &[(2, false), (3, false)] };
        Cabinet { devices, dipsw, changes: CHUSAN_CHANGES, game_hook: true }
    }
}

struct ButtonSpec {
    name: &'static str,
    group: usize,
    bit: u8,
    active_low: bool,
}

const MAI2_BUTTONS: &[ButtonSpec] = &[
    ButtonSpec { name: "p1_button1", group: 0, bit: 2, active_low: true },
    ButtonSpec { name: "p1_button2", group: 0, bit: 3, active_low: true },
    ButtonSpec { name: "p1_button3", group: 0, bit: 0, active_low: true },
    ButtonSpec { name: "p1_button4", group: 0, bit: 15, active_low: true },
    ButtonSpec { name: "p1_button5", group: 0, bit: 14, active_low: true },
    ButtonSpec { name: "p1_button6", group: 0, bit: 13, active_low: true },
    ButtonSpec { name: "p1_button7", group: 0, bit: 12, active_low: true },
    ButtonSpec { name: "p1_button8", group: 0, bit: 11, active_low: true },
    ButtonSpec { name: "p1_select", group: 0, bit: 1, active_low: false },
    ButtonSpec { name: "p2_button1", group: 1, bit: 2, active_low: true },
    ButtonSpec { name: "p2_button2", group: 1, bit: 3, active_low: true },
    ButtonSpec { name: "p2_button3", group: 1, bit: 0, active_low: true },
    ButtonSpec { name: "p2_button4", group: 1, bit: 15, active_low: true },
    ButtonSpec { name: "p2_button5", group: 1, bit: 14, active_low: true },
    ButtonSpec { name: "p2_button6", group: 1, bit: 13, active_low: true },
    ButtonSpec { name: "p2_button7", group: 1, bit: 12, active_low: true },
    ButtonSpec { name: "p2_button8", group: 1, bit: 11, active_low: true },
    ButtonSpec { name: "p2_select", group: 1, bit: 4, active_low: false },
];

const MU3_BUTTONS: &[ButtonSpec] = &[
    ButtonSpec { name: "left1", group: 0, bit: 0, active_low: false },
    ButtonSpec { name: "left2", group: 0, bit: 5, active_low: false },
    ButtonSpec { name: "left3", group: 0, bit: 4, active_low: false },
    ButtonSpec { name: "right1", group: 0, bit: 1, active_low: false },
    ButtonSpec { name: "right2", group: 1, bit: 0, active_low: false },
    ButtonSpec { name: "right3", group: 0, bit: 15, active_low: false },
    ButtonSpec { name: "left_side", group: 1, bit: 15, active_low: true },
    ButtonSpec { name: "right_side", group: 0, bit: 14, active_low: true },
    ButtonSpec { name: "left_menu", group: 1, bit: 14, active_low: false },
    ButtonSpec { name: "right_menu", group: 0, bit: 13, active_low: false },
];

const CHUNI_IR_BUTTONS: &[ButtonSpec] = &[
    ButtonSpec { name: "ir1", group: 0, bit: 13, active_low: true },
    ButtonSpec { name: "ir2", group: 1, bit: 13, active_low: true },
    ButtonSpec { name: "ir3", group: 0, bit: 12, active_low: true },
    ButtonSpec { name: "ir4", group: 1, bit: 12, active_low: true },
    ButtonSpec { name: "ir5", group: 0, bit: 11, active_low: true },
    ButtonSpec { name: "ir6", group: 1, bit: 11, active_low: true },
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
        for &(n, on) in cabinet.dipsw {
            srs.dipsw(n)?.set(on);
        }
        Ok(())
    })?;
    let changes = cabinet.changes.join("\n");
    if !changes.is_empty() {
        ctx.when_service("amdaemon", move |_, amdaemon| {
            amdaemon.state("change")?.set(changes.as_bytes());
            Ok(())
        })?;
    }
    let game_hook = [u8::from(cabinet.game_hook)];
    ctx.when_service("launch", move |_, launch| {
        launch.state("game_hook")?.set(&game_hook);
        Ok(())
    })?;
    Ok(())
}

fn start<G: Game>(ctx: Ctx, cabinet: Cabinet, devices: impl Controls) -> Result<()> {
    describe(ctx, cabinet)?;
    let io4 = devices.io4();
    let svc = ctx.provide(G::SERVICE)?;
    io4.set_active_low(active_low_mask(G::BUTTONS))?;
    for spec in G::BUTTONS {
        svc.alias_state(spec.name, io4.switch(spec.group, spec.bit)?.0)?;
    }
    let buttons = G::BUTTONS;
    svc.map_state("buttons", io4.switches()?, move |data| {
        let &[a, b, c, d] = data else { return None };
        let mask = u32::from_le_bytes([a, b, c, d]);
        let mut groups = [0u16; 2];
        for (i, spec) in buttons.iter().enumerate() {
            if mask & (1u32 << i) != 0 {
                groups[spec.group] |= 1 << spec.bit;
            }
        }
        let [g0a, g0b] = groups[0].to_le_bytes();
        let [g1a, g1b] = groups[1].to_le_bytes();
        Some(vec![g0a, g0b, g1a, g1b])
    })?;
    svc.alias_state("test", io4.test()?.0)?;
    svc.alias_state("service", io4.service()?.0)?;
    // `[chute: u8, count: u16]` as `io4` has it, or nothing for one coin.
    svc.input("coin", move |data| {
        let (chute, count) = match *data {
            [chute, a, b] => (chute, u16::from_le_bytes([a, b])),
            _ => (0, 1),
        };
        let _ = io4.insert_coin(chute, count);
    })?;

    if G::LEVER {
        let adc0 = io4.adc(0)?;
        svc.map_state("lever", adc0.0, |data| {
            let [a, b] = *data else {
                return None;
            };
            Some(lever_to_adc(i16::from_le_bytes([a, b])).to_le_bytes().to_vec())
        })?;
        // Center fallback under our own low priority; any user plugin writing `mu3.lever` or
        // `io4.adc.0` overrides it automatically and falls back cleanly on `release()`.
        adc0.set(lever_to_adc(0));
    }
    if let Some(slider) = devices.slider() {
        svc.alias_state("touch", slider.touch()?)?;
        for column in 1..=SLIDER_COLUMNS as u8 {
            svc.alias_state(&format!("slider.{column}"), slider.column(column)?)?;
        }
    }
    Ok(())
}

fn lever_to_adc(position: i16) -> u16 {
    !((position as u16) ^ 0x8000)
}

#[cfg(test)]
mod tests {
    use srs_plugin::builtin::Io4;
    use srs_plugin::games::{Chuni, Chusan, Mai2, Mu3};

    use super::*;
    use crate::host::test::TestBus;

    fn words(report: &[u8], at: usize) -> [u16; 2] {
        [0, 2].map(|i| u16::from_le_bytes([report[at + i], report[at + i + 1]]))
    }

    fn setup<G: Plugin>(game_id: &str) -> (TestBus, crate::frame::Io4Board) {
        let t = TestBus::new(game_id, "");
        let ch = crate::emulate::test::init_io4_for_test(&t);
        let board = crate::frame::Io4Board::new(ch);
        let uses = <G::Uses as srs_plugin::Uses>::names();
        if uses.contains(&"slider") {
            crate::emulate::test::init_slider_for_test(&t);
        }
        let (_, ctx) = t.plugin_with(G::NAME, G::PROVIDES, &uses);
        let devices = <G::Uses as srs_plugin::Uses>::get(ctx).unwrap();
        let config = <G::Config as srs_plugin::settings::Config>::read(&ctx.settings());
        G::start(ctx, config, devices).unwrap();
        (t, board)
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
    fn plugins_know_the_names_of_the_buttons() {
        let names = |specs: &[ButtonSpec]| specs.iter().map(|b| b.name).collect::<Vec<_>>();
        assert_eq!(names(MAI2_BUTTONS), Mai2::BUTTONS);
        assert_eq!(names(MU3_BUTTONS), Mu3::BUTTONS);
    }

    #[test]
    fn mai2_controls_map_active_low_ring_buttons() {
        let (t, board) = setup::<Mai2Game>("SDEZ");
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
    fn mu3_lever_preserves_caller_priority_over_raw_adc0_and_releases_to_center() {
        let (t, board) = setup::<Mu3Game>("SDDT");
        // Default center value (0x7FFF) from mu3 plugin.
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x7FFF);

        let (_, raw_plug) = t.plugin_with("raw_plug", &[], &["io4"]);
        let (_, xbox_plug) = t.plugin_with("xbox_plug", &[], &["mu3"]);
        let raw_adc0 = raw_plug.service_as::<Io4>().unwrap().adc(0).unwrap();
        let lever = xbox_plug.service_as::<Mu3>().unwrap().lever().unwrap();

        // Lower-priority raw_plug sets adc.0; higher-priority xbox_plug writes via mu3.lever.
        // Mapped state keeps xbox_plug's higher plugin ID, so xbox_plug wins without inversion!
        raw_adc0.set(0x1111);
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x1111);

        lever.set(i16::MIN);
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0xFFFF);
        lever.set(100);
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x7FFF - 100);

        // Releasing lever hands control back to raw_plug, then releasing raw_plug falls back to center.
        lever.release();
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x1111);
        raw_adc0.release();
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x7FFF);
    }

    #[test]
    fn chusan_and_chuni_ir_beams_are_active_low() {
        let (t, board) = setup::<ChusanGame>("SDHD");
        let (_, user) = t.plugin_with("slider", &[], &["chusan"]);
        let chuni = user.service_as::<Chusan>().unwrap();
        // No beam broken -> bits 11..=13 are 1 on both groups.
        assert_eq!(words(&board.poll().unwrap(), 29), [0x3800, 0x3800]);
        chuni.ir(1).unwrap().set(true);
        chuni.ir(2).unwrap().set(true);
        assert_eq!(words(&board.poll().unwrap(), 29), [0x1800, 0x1800]);
        let (t2, board2) = setup::<ChuniGame>("SDBT");
        let (_, user2) = t2.plugin_with("slider", &[], &["chuni"]);
        let chuni_old = user2.service_as::<Chuni>().unwrap();
        chuni_old.ir(1).unwrap().set(true);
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
        let cabinet = super::ChusanSettings { cabinet: "sp".into() }.cabinet();
        start::<ChusanGame>(ctx, cabinet, (devices, ctx.service_as().unwrap())).unwrap();

        let (_, user) = t.plugin_with("user", &[], &["chusan"]);
        let chusan = user.service_as::<Chusan>().unwrap();
        let mut cells = [0u8; srs_plugin::builtin::SLIDER_CELLS];
        cells[5] = 200;
        chusan.touch().unwrap().set(&cells);
        // The leftmost column is the last two cells.
        chusan.slider(1).unwrap().set(&[128]);
        slider.process(&request(0x03, &[]));
        let mut out = [0u8; 64];
        let n = slider.on_read(&mut out).unwrap();
        cells[30..32].fill(128);
        assert_eq!(frames(&out[..n])[0].1, cells);
    }

    #[test]
    fn atomic_button_masks_match_individual_buttons() {
        let (t, board) = setup::<Mai2Game>("SDEZ");
        let (_, user) = t.plugin_with("pad", &[], &["mai2"]);
        let mai2 = user.service_as::<Mai2>().unwrap();
        let mask = mai2.buttons().unwrap();
        // Press p1_button1 (bit 0) + p1_button8 (bit 7) + p2_select (bit 17)
        mask.set((1 << 0) | (1 << 7) | (1 << 17));
        assert_eq!(words(&board.poll().unwrap(), 29), [0xF80D ^ 0x0804, 0xF80D ^ 0x0010]);
        mask.release();
        assert_eq!(words(&board.poll().unwrap(), 29), [0xF80D, 0xF80D]);

        let (t2, board2) = setup::<ChusanGame>("SDHD");
        let (_, user2) = t2.plugin_with("slider", &[], &["chusan"]);
        let chusan = user2.service_as::<Chusan>().unwrap();
        let irs = chusan.irs().unwrap();
        irs.set(0x0011); // ir1 + ir5
        assert_eq!(words(&board2.poll().unwrap(), 29), [0x3800 ^ 0x2800, 0x3800]);
    }
}
