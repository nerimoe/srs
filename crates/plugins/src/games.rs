//! Built-in game namespace plugins (`mai2`, `mu3`, `chusan`, `chuni`).
//!
//! Each game plugin provides a global service (`mai2`, `mu3`, `chusan`, `chuni`) whose states are mapped directly onto
//! `io4` hardware channels under the calling plugin's own ID, so game-level plugins and
//! raw hardware plugins obey load-order priority cleanly with zero inversion. The `touch` of
//! `chusan` is that of `slider` in the same way.

use std::marker::PhantomData;

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXSCREEN};

use srs_plugin::builtin::{Adc, Button, Io4, Slider, SLIDER_CELLS};
use srs_plugin::plugin::register;
use srs_plugin::settings::{Config, IntoSetting, Setting, Settings};
use srs_plugin::{Ctx, Plugin, Registrar, Result, State};

use crate::emulate::keys::Key;

pub const ALL: [fn(&mut Registrar<'_>); 4] =
    [register::<Mai2Game>, register::<Mu3Game>, register::<ChusanGame>, register::<ChuniGame>];

/// The controls of a cabinet. Becomes a plugin through [`game!`].
trait Game {
    const SERVICE: &'static str;
    const BUTTONS: &'static [ButtonSpec];
    /// Whether there is a lever, like that of O.N.G.E.K.I.
    const LEVER: bool = false;
    /// Whether there is a slider, like that of CHUNITHM.
    const SLIDER: bool = false;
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

/// Keys of the slider from the left, each for a column of two cells.
const SLIDER_KEYS: [&str; 16] =
    ["Z", "S", "X", "D", "C", "F", "V", "G", "B", "H", "N", "J", "M", "K", "0xBC", "L"];
/// How hard a key presses.
const KEY_PRESSURE: u8 = 128;

/// `[<name>.keyboard]`
struct Keyboard<G> {
    enable: bool,
    keys: Vec<Key>,
    lever: Option<String>,
    slider: Vec<Key>,
    game: PhantomData<fn() -> G>,
}

impl<G: Game> Config for Keyboard<G> {
    fn describe() -> Vec<Setting> {
        let mut all = vec![
            Setting::section("keyboard")
                .text("en", "Keyboard", "Plays the game with the keyboard.")
                .text("zh", "键盘", "用键盘玩这款游戏。")
                .text("ja", "キーボード", "キーボードでこのゲームを遊びます。"),
            Setting::new("keyboard.enable", Some(true))
                .text("en", "On", "")
                .text("zh", "启用", "")
                .text("ja", "有効", ""),
        ];
        if G::LEVER {
            let lever = Setting::new("keyboard.lever", Some("Mouse".to_string()));
            all.push(
                lever
                    .text("en", "Lever", "\"Mouse\" to move it with the mouse, \"\" for none.")
                    .text("zh", "摇杆", "\"Mouse\" 用鼠标左右移动来控制，\"\" 表示不用。")
                    .text(
                        "ja",
                        "レバー",
                        "\"Mouse\" ならマウスで動かします。\"\" なら使いません。",
                    ),
            );
        }
        all.extend(G::BUTTONS.iter().map(|b| {
            let default: Key = b.default_key.into_setting();
            Setting::new(format!("keyboard.{}", b.name), Some(default)).hidden()
        }));
        if G::SLIDER {
            all.extend(SLIDER_KEYS.iter().enumerate().map(|(i, key)| {
                let default: Key = key.into_setting();
                Setting::new(format!("keyboard.slider{}", i + 1), Some(default)).hidden()
            }));
        }
        all
    }

    fn read(settings: &Settings) -> Self {
        let keyboard = settings.section("keyboard");
        let key = |b: &ButtonSpec| keyboard.get(b.name).unwrap_or(b.default_key.into_setting());
        Self {
            enable: keyboard.get("enable").unwrap_or(true),
            keys: G::BUTTONS.iter().map(key).collect(),
            lever: G::LEVER.then(|| keyboard.get("lever").unwrap_or("Mouse".into())),
            slider: match G::SLIDER {
                true => (0..16)
                    .map(|i| {
                        let default = SLIDER_KEYS[i].into_setting();
                        keyboard.get(&format!("slider{}", i + 1)).unwrap_or(default)
                    })
                    .collect(),
                false => Vec::new(),
            },
            game: PhantomData,
        }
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
            type Config = Keyboard<Self>;
            type Uses = $uses;

            fn start(ctx: Ctx, config: Keyboard<Self>, devices: $uses) -> Result<Self> {
                start(ctx, config, devices)?;
                Ok(Self)
            }
        }
    };
}

game!(Mai2Game, "game.mai2", "mai2", ["SDEZ", "SDGA", "SDGB"], MAI2_BUTTONS, Io4);
game!(Mu3Game, "game.mu3", "mu3", ["SDDT"], MU3_BUTTONS, Io4, LEVER);
game!(
    ChusanGame,
    "game.chusan",
    "chusan",
    ["SDHD", "SDGS"],
    CHUNI_IR_BUTTONS,
    (Io4, Slider),
    SLIDER
);
game!(ChuniGame, "game.chuni", "chuni", ["SDBT"], CHUNI_IR_BUTTONS, Io4);

struct ButtonSpec {
    name: &'static str,
    group: usize,
    bit: u8,
    active_low: bool,
    default_key: &'static str,
}

const MAI2_BUTTONS: &[ButtonSpec] = &[
    ButtonSpec { name: "p1_button1", group: 0, bit: 2, active_low: true, default_key: "W" },
    ButtonSpec { name: "p1_button2", group: 0, bit: 3, active_low: true, default_key: "E" },
    ButtonSpec { name: "p1_button3", group: 0, bit: 0, active_low: true, default_key: "D" },
    ButtonSpec { name: "p1_button4", group: 0, bit: 15, active_low: true, default_key: "C" },
    ButtonSpec { name: "p1_button5", group: 0, bit: 14, active_low: true, default_key: "X" },
    ButtonSpec { name: "p1_button6", group: 0, bit: 13, active_low: true, default_key: "Z" },
    ButtonSpec { name: "p1_button7", group: 0, bit: 12, active_low: true, default_key: "A" },
    ButtonSpec { name: "p1_button8", group: 0, bit: 11, active_low: true, default_key: "Q" },
    ButtonSpec { name: "p1_select", group: 0, bit: 1, active_low: false, default_key: "3" },
    ButtonSpec { name: "p2_button1", group: 1, bit: 2, active_low: true, default_key: "Numpad8" },
    ButtonSpec { name: "p2_button2", group: 1, bit: 3, active_low: true, default_key: "Numpad9" },
    ButtonSpec { name: "p2_button3", group: 1, bit: 0, active_low: true, default_key: "Numpad6" },
    ButtonSpec { name: "p2_button4", group: 1, bit: 15, active_low: true, default_key: "Numpad3" },
    ButtonSpec { name: "p2_button5", group: 1, bit: 14, active_low: true, default_key: "Numpad2" },
    ButtonSpec { name: "p2_button6", group: 1, bit: 13, active_low: true, default_key: "Numpad1" },
    ButtonSpec { name: "p2_button7", group: 1, bit: 12, active_low: true, default_key: "Numpad4" },
    ButtonSpec { name: "p2_button8", group: 1, bit: 11, active_low: true, default_key: "Numpad7" },
    ButtonSpec {
        name: "p2_select",
        group: 1,
        bit: 4,
        active_low: false,
        default_key: "NumpadMultiply",
    },
];

const MU3_BUTTONS: &[ButtonSpec] = &[
    ButtonSpec { name: "left1", group: 0, bit: 0, active_low: false, default_key: "A" },
    ButtonSpec { name: "left2", group: 0, bit: 5, active_low: false, default_key: "S" },
    ButtonSpec { name: "left3", group: 0, bit: 4, active_low: false, default_key: "D" },
    ButtonSpec { name: "right1", group: 0, bit: 1, active_low: false, default_key: "J" },
    ButtonSpec { name: "right2", group: 1, bit: 0, active_low: false, default_key: "K" },
    ButtonSpec { name: "right3", group: 0, bit: 15, active_low: false, default_key: "L" },
    ButtonSpec { name: "left_side", group: 1, bit: 15, active_low: true, default_key: "Q" },
    ButtonSpec { name: "right_side", group: 0, bit: 14, active_low: true, default_key: "E" },
    ButtonSpec { name: "left_menu", group: 1, bit: 14, active_low: false, default_key: "U" },
    ButtonSpec { name: "right_menu", group: 0, bit: 13, active_low: false, default_key: "O" },
];

const CHUNI_IR_BUTTONS: &[ButtonSpec] = &[
    ButtonSpec { name: "ir1", group: 0, bit: 13, active_low: true, default_key: "1" },
    ButtonSpec { name: "ir2", group: 1, bit: 13, active_low: true, default_key: "2" },
    ButtonSpec { name: "ir3", group: 0, bit: 12, active_low: true, default_key: "3" },
    ButtonSpec { name: "ir4", group: 1, bit: 12, active_low: true, default_key: "4" },
    ButtonSpec { name: "ir5", group: 0, bit: 11, active_low: true, default_key: "5" },
    ButtonSpec { name: "ir6", group: 1, bit: 11, active_low: true, default_key: "6" },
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

fn start<G: Game>(ctx: Ctx, config: Keyboard<G>, devices: impl Controls) -> Result<()> {
    let io4 = devices.io4();
    let svc = ctx.provide(G::SERVICE)?;
    io4.set_active_low(active_low_mask(G::BUTTONS))?;
    let mut keys = Vec::new();
    for (spec, key) in G::BUTTONS.iter().zip(&config.keys) {
        let switch = io4.switch(spec.group, spec.bit)?;
        svc.alias_state(spec.name, switch.0)?;
        if config.enable && key.0 != 0 {
            keys.push((*key, switch));
        }
    }

    let mut mouse_lever = None;
    if let Some(lever) = config.lever {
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
        mouse_lever = (config.enable && lever.eq_ignore_ascii_case("mouse")).then_some(adc0);
    }
    let mut slider = None;
    if let Some(device) = devices.slider() {
        let touch = svc.alias_state("touch", device.touch()?)?;
        let bound = config.slider.iter().any(|key| key.0 != 0);
        slider = (config.enable && bound).then(|| (config.slider.clone(), touch));
    }
    spawn_keyboard_poll(ctx, keys, mouse_lever, slider)
}

/// Cells of the slider that the keys press, as the slider reports them: from the right, the
/// upper one of a column first.
fn slider_cells(keys: &[Key]) -> [u8; SLIDER_CELLS] {
    let mut cells = [0u8; SLIDER_CELLS];
    for (column, _) in keys.iter().enumerate().filter(|(_, key)| key.down()) {
        let at = (15 - column) * 2;
        cells[at..at + 2].fill(KEY_PRESSURE);
    }
    cells
}

fn spawn_keyboard_poll(
    ctx: Ctx,
    keys: Vec<(Key, Button)>,
    mouse_lever: Option<Adc>,
    slider: Option<(Vec<Key>, State)>,
) -> Result<()> {
    if keys.is_empty() && mouse_lever.is_none() && slider.is_none() {
        return Ok(());
    }
    ctx.spawn("keyboard", move |stop| {
        let mut last_keys = vec![false; keys.len()];
        let mut last_adc = None;
        let mut last_cells = [0u8; SLIDER_CELLS];
        while stop.sleep(std::time::Duration::from_millis(2)) {
            for ((key, button), last) in keys.iter().zip(&mut last_keys) {
                let down = key.down();
                if down != *last {
                    *last = down;
                    button.set(down);
                }
            }
            if let Some(adc) = mouse_lever {
                let val = lever_to_adc(mouse_position());
                if last_adc != Some(val) {
                    last_adc = Some(val);
                    adc.set(val);
                }
            }
            if let Some((keys, touch)) = &slider {
                let cells = slider_cells(keys);
                if last_cells != cells {
                    last_cells = cells;
                    touch.set(&cells);
                }
            }
        }
    })
}

fn lever_to_adc(position: i16) -> u16 {
    !((position as u16) ^ 0x8000)
}

fn mouse_position() -> i16 {
    let mut point = POINT { x: 0, y: 0 };
    let width = unsafe {
        GetCursorPos(&mut point);
        GetSystemMetrics(SM_CXSCREEN).max(1)
    };
    let x = point.x.clamp(0, width) as i64;
    (x * u16::MAX as i64 / width as i64 + i16::MIN as i64) as i16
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
        let config = format!(
            "[emulate.io4.keyboard]\nenable = false\n\
             [{}.keyboard]\nenable = false\n",
            G::NAME
        );
        let t = TestBus::new(game_id, &config);
        let ch = crate::emulate::test::init_io4_for_test(&t);
        let board = crate::frame::Io4Board::new(ch);
        let uses = <G::Uses as srs_plugin::Uses>::names();
        if uses.contains(&"slider") {
            crate::emulate::test::init_slider_for_test(&t);
        }
        let (_, ctx) = t.plugin_with(G::NAME, G::PROVIDES, &uses);
        let devices = <G::Uses as srs_plugin::Uses>::get(ctx).unwrap();
        G::start(ctx, G::Config::read(&ctx.settings()), devices).unwrap();
        (t, board)
    }

    #[test]
    fn game_tables_have_valid_unique_keys_and_bits() {
        for (name, specs) in
            [("mai2", MAI2_BUTTONS), ("mu3", MU3_BUTTONS), ("chusan", CHUNI_IR_BUTTONS)]
        {
            for (i, a) in specs.iter().enumerate() {
                assert!(Key::parse(a.default_key).is_some(), "{name}.{}: bad key", a.name);
                for b in &specs[..i] {
                    assert_ne!(a.name, b.name, "{name}: duplicate name");
                    assert_ne!((a.group, a.bit), (b.group, b.bit), "{name}: duplicate bit");
                    assert_ne!(a.default_key, b.default_key, "{name}: duplicate default key");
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

        let t = TestBus::new("SDHD", "[game.chusan.keyboard]\nenable = false\n");
        crate::emulate::test::init_io4_for_test(&t);
        let slider = Frame::new(crate::emulate::test::init_slider_for_test(&t));
        let (_, ctx) = t.plugin_with("game.chusan", &["chusan"], &["io4", "slider"]);
        let devices = ctx.service_as::<Io4>().unwrap();
        start::<ChusanGame>(
            ctx,
            Keyboard::read(&ctx.settings()),
            (devices, ctx.service_as().unwrap()),
        )
        .unwrap();

        let (_, user) = t.plugin_with("user", &[], &["chusan"]);
        let mut cells = [0u8; SLIDER_CELLS];
        cells[5] = 200;
        user.service_as::<Chusan>().unwrap().touch().unwrap().set(&cells);
        slider.process(&request(0x03, &[]));
        let mut out = [0u8; 64];
        let n = slider.on_read(&mut out).unwrap();
        assert_eq!(frames(&out[..n])[0].1, cells);
    }
}
