//! Built-in game plugins (`game.mai2`, `game.mu3`, `game.chusan`, `game.chuni`): what the inputs
//! of a cabinet are called. Each provides a service (`mai2`, `mu3`, `chusan`, `chuni`) whose
//! states are the hardware they stand for, mapped onto `io4` and `slider` under the caller's own
//! ID, so that plugins pressing buttons by name and those talking to the hardware obey the same
//! priorities.
//!
//! Every game has `test` and `service`, and the input `coin`. Which key presses what is up to input
//! plugins such as `keyboard`.

use srs_plugin::builtin::{Io4, Slider, SLIDER_COLUMNS};
use srs_plugin::plugin::register;
use srs_plugin::{Ctx, Plugin, Registrar, Result};

pub const ALL: [fn(&mut Registrar<'_>); 4] =
    [register::<Mai2Game>, register::<Mu3Game>, register::<ChusanGame>, register::<ChuniGame>];

/// The controls of a cabinet. Becomes a plugin through [`game!`].
trait Game {
    const SERVICE: &'static str;
    const BUTTONS: &'static [ButtonSpec];
    /// Whether there is a lever, like that of O.N.G.E.K.I.
    const LEVER: bool = false;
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
        $game:ident, $name:literal, $service:literal, $ids:expr, $buttons:expr, $uses:ty
        $(, $flag:ident)?
    ) => {
        struct $game;

        impl Game for $game {
            const SERVICE: &'static str = $service;
            const BUTTONS: &'static [ButtonSpec] = $buttons;
            $(const $flag: bool = true;)?
        }

        impl Plugin for $game {
            const NAME: &'static str = $name;
            const GAMES: &'static [&'static str] = &$ids;
            const PROVIDES: &'static [&'static str] = &[$service];
            type Config = ();
            type Uses = $uses;

            fn start(ctx: Ctx, (): (), devices: $uses) -> Result<Self> {
                start::<Self>(ctx, devices)?;
                Ok(Self)
            }
        }
    };
}

game!(Mai2Game, "game.mai2", "mai2", ["SDEZ", "SDGA", "SDGB"], MAI2_BUTTONS, Io4);
game!(Mu3Game, "game.mu3", "mu3", ["SDDT"], MU3_BUTTONS, Io4, LEVER);
game!(ChusanGame, "game.chusan", "chusan", ["SDHD", "SDGS"], CHUNI_IR_BUTTONS, (Io4, Slider));
game!(ChuniGame, "game.chuni", "chuni", ["SDBT"], CHUNI_IR_BUTTONS, Io4);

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

fn start<G: Game>(ctx: Ctx, devices: impl Controls) -> Result<()> {
    let io4 = devices.io4();
    let svc = ctx.provide(G::SERVICE)?;
    io4.set_active_low(active_low_mask(G::BUTTONS))?;
    for spec in G::BUTTONS {
        svc.alias_state(spec.name, io4.switch(spec.group, spec.bit)?.0)?;
    }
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

    fn setup<G: Plugin<Config = ()>>(game_id: &str) -> (TestBus, crate::frame::Io4Board) {
        let t = TestBus::new(game_id, "");
        let ch = crate::emulate::test::init_io4_for_test(&t);
        let board = crate::frame::Io4Board::new(ch);
        let uses = <G::Uses as srs_plugin::Uses>::names();
        if uses.contains(&"slider") {
            crate::emulate::test::init_slider_for_test(&t);
        }
        let (_, ctx) = t.plugin_with(G::NAME, G::PROVIDES, &uses);
        let devices = <G::Uses as srs_plugin::Uses>::get(ctx).unwrap();
        G::start(ctx, (), devices).unwrap();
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
        use srs_plugin::RawDevice;

        let t = TestBus::new("SDHD", "");
        crate::emulate::test::init_io4_for_test(&t);
        let slider = Frame::new(crate::emulate::test::init_slider_for_test(&t));
        let (_, ctx) = t.plugin_with("game.chusan", &["chusan"], &["io4", "slider"]);
        let devices = ctx.service_as::<Io4>().unwrap();
        start::<ChusanGame>(ctx, (devices, ctx.service_as().unwrap())).unwrap();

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
}
