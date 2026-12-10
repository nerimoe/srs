//! Built-in game namespace plugins (`mai2`, `mu3`, `chusan`, `chuni`).
//!
//! Each game plugin provides a global service (`mai2`, `mu3`, `chusan`, `chuni`) whose states are mapped directly onto
//! `io4` hardware channels under the calling plugin's own ID, so game-level plugins and
//! raw hardware plugins obey load-order priority cleanly with zero inversion.

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXSCREEN};

use srs_plugin::builtin::{Adc, Button, Io4};
use srs_plugin::{Config, Host, ProvideHandle, Registrar, Result};

use crate::emulate::handler::keys::Key;

pub struct GamePlugin {
    #[cfg_attr(not(test), allow(dead_code))]
    pub name: &'static str,
    pub register: fn(&mut Registrar<'_>),
}

pub const ALL: &[GamePlugin] = &[
    GamePlugin { name: "game.mai2", register: register_mai2 },
    GamePlugin { name: "game.mu3", register: register_mu3 },
    GamePlugin { name: "game.chusan", register: register_chusan },
    GamePlugin { name: "game.chuni", register: register_chuni },
];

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
    ButtonSpec { name: "p2_select", group: 1, bit: 4, active_low: false, default_key: "NumpadMultiply" },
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

fn wire_buttons(
    host: Host,
    svc: ProvideHandle,
    cfg: &Config,
    io4: &Io4,
    specs: &[ButtonSpec],
) -> Result<(srs_plugin::Export, Vec<(Key, Button)>)> {
    let export = svc.open(&host)?;
    let keyboard = cfg.plugin(host.name()).section("keyboard");
    let use_keyboard = keyboard.bool("enable", true);

    io4.set_active_low(active_low_mask(specs))?;

    let mut keys = Vec::new();
    for spec in specs {
        let switch = io4.switch(spec.group, spec.bit)?;
        export.alias_state(spec.name, switch.0)?;
        let key = Key::load(host, &keyboard.hidden(), spec.name, spec.default_key);
        if use_keyboard && key.0 != 0 {
            keys.push((key, switch));
        }
    }
    Ok((export, keys))
}

fn spawn_keyboard_poll(
    name: &str,
    keys: Vec<(Key, Button)>,
    mouse_lever: Option<Adc>,
) -> Result<()> {
    if keys.is_empty() && mouse_lever.is_none() {
        return Ok(());
    }
    std::thread::Builder::new()
        .name(format!("{name}-kb"))
        .spawn(move || {
            let mut last_keys = vec![false; keys.len()];
            let mut last_adc = None;
            loop {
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
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        })?;
    Ok(())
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

fn register_mai2(reg: &mut Registrar<'_>) {
    reg.name("game.mai2").games(&["SDEZ", "SDGA", "SDGB"]);
    let svc = reg.provides("game.mai2");
    let cfg = reg.uses_as::<Config>();
    let io4 = reg.optional_as::<Io4>();
    reg.on_init(move |host| {
        let Some(io4) = io4.get(&host) else {
            return Ok(());
        };
        let cfg = cfg.get(&host)?;
        init_mai2(host, svc, &cfg, io4)
    });
}

fn register_mu3(reg: &mut Registrar<'_>) {
    reg.name("game.mu3").games(&["SDDT"]);
    let svc = reg.provides("game.mu3");
    let cfg = reg.uses_as::<Config>();
    let io4 = reg.optional_as::<Io4>();
    reg.on_init(move |host| {
        let Some(io4) = io4.get(&host) else {
            return Ok(());
        };
        let cfg = cfg.get(&host)?;
        init_mu3(host, svc, &cfg, io4)
    });
}

fn register_chusan(reg: &mut Registrar<'_>) {
    reg.name("game.chusan").games(&["SDHD", "SDGS"]);
    let svc = reg.provides("game.chusan");
    let cfg = reg.uses_as::<Config>();
    let io4 = reg.optional_as::<Io4>();
    reg.on_init(move |host| {
        let Some(io4) = io4.get(&host) else {
            return Ok(());
        };
        let cfg = cfg.get(&host)?;
        init_chuni_ir(host, "chusan", svc, &cfg, io4)
    });
}

fn init_mai2(host: Host, svc: ProvideHandle, cfg: &Config, io4: Io4) -> Result<()> {
    let (_, keys) = wire_buttons(host, svc, cfg, &io4, MAI2_BUTTONS)?;
    spawn_keyboard_poll("mai2", keys, None)
}

fn init_mu3(host: Host, svc: ProvideHandle, cfg: &Config, io4: Io4) -> Result<()> {
    let (export, keys) = wire_buttons(host, svc, cfg, &io4, MU3_BUTTONS)?;

    let adc0 = io4.adc(0)?;
    export.map_state("lever", adc0.0, |data| {
        let [a, b] = *data else {
            return None;
        };
        Some(lever_to_adc(i16::from_le_bytes([a, b])).to_le_bytes().to_vec())
    })?;

    // Center fallback under mu3's own low plugin ID; any user plugin writing `mu3.lever`
    // or `io4.adc.0` overrides it automatically and falls back cleanly on `release()`.
    adc0.set(lever_to_adc(0));

    let keyboard = cfg.plugin(host.name()).section("keyboard");
    let use_keyboard = keyboard.bool("enable", true);
    let lever_src = keyboard.string("lever", "Mouse");
    let mouse_lever = (use_keyboard && lever_src.eq_ignore_ascii_case("mouse")).then_some(adc0);
    spawn_keyboard_poll("mu3", keys, mouse_lever)
}

fn register_chuni(reg: &mut Registrar<'_>) {
    reg.name("game.chuni").games(&["SDBT"]);
    let svc = reg.provides("game.chuni");
    let cfg = reg.uses_as::<Config>();
    let io4 = reg.optional_as::<Io4>();
    reg.on_init(move |host| {
        let Some(io4) = io4.get(&host) else {
            return Ok(());
        };
        let cfg = cfg.get(&host)?;
        init_chuni_ir(host, "chuni", svc, &cfg, io4)
    });
}

fn init_chuni_ir(host: Host, name: &str, svc: ProvideHandle, cfg: &Config, io4: Io4) -> Result<()> {
    let (_, keys) = wire_buttons(host, svc, cfg, &io4, CHUNI_IR_BUTTONS)?;
    spawn_keyboard_poll(name, keys, None)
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

    fn setup(game_id: &str, game_plugin: &GamePlugin, extra: &str) -> (TestBus, crate::emulate::protocol::io4::Board) {
        use srs_plugin::{Import, ServiceHandle};

        let config = format!(
            "[plugin.emulate.handler.io4.keyboard]\nenable = false\n\
             [plugin.{}.keyboard]\nenable = false\n{extra}",
            game_plugin.name
        );
        let t = TestBus::new(game_id, &config);
        let board = crate::emulate::protocol::io4::Board::new(t.bus.add_device("io4", None, crate::emulate::protocol::io4::COMMANDS));
        crate::emulate::handler::test::init_io4_for_test(&t);
        let (_, game_host) = t.plugin_with(game_plugin.name, &[game_plugin.name], &["config", "emulate.handler.io4"]);
        let cfg = Config::new(game_host.resolve(ServiceHandle(1)).unwrap()).unwrap();
        let io4 = Io4::new(game_host.resolve(ServiceHandle(2)).unwrap()).unwrap();
        match game_plugin.name {
            "game.mai2" => init_mai2(game_host, ProvideHandle(1), &cfg, io4).unwrap(),
            "game.mu3" => init_mu3(game_host, ProvideHandle(1), &cfg, io4).unwrap(),
            "game.chusan" => init_chuni_ir(game_host, "chusan", ProvideHandle(1), &cfg, io4).unwrap(),
            "game.chuni" => init_chuni_ir(game_host, "chuni", ProvideHandle(1), &cfg, io4).unwrap(),
            other => panic!("unknown game plugin {other}"),
        }
        (t, board)
    }

    #[test]
    fn game_tables_have_valid_unique_keys_and_bits() {
        for (name, specs) in [
            ("mai2", MAI2_BUTTONS),
            ("mu3", MU3_BUTTONS),
            ("chusan", CHUNI_IR_BUTTONS),
        ] {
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
    fn mai2_controls_map_active_low_ring_buttons() {
        let (t, board) = setup("SDEZ", &ALL[0], "");
        let (_, user) = t.plugin_with("pad", &[], &["game.mai2"]);
        let mai2 = <Mai2 as srs_plugin::Import>::new(user.resolve(srs_plugin::ServiceHandle(1)).unwrap()).unwrap();
        assert_eq!(words(&board.poll().unwrap(), 29), [0xF80D, 0xF80D]);

        let b1 = mai2.p1_button(1).unwrap();
        b1.set(true);
        assert_eq!(words(&board.poll().unwrap(), 29)[0], 0xF809);
        b1.set(false);
        assert_eq!(words(&board.poll().unwrap(), 29)[0], 0xF80D);
    }

    #[test]
    fn mu3_lever_preserves_caller_priority_over_raw_adc0_and_releases_to_center() {
        let (t, board) = setup("SDDT", &ALL[1], "");
        // Default center value (0x7FFF) from mu3 plugin.
        assert_eq!(words(&board.poll().unwrap(), 1)[0], 0x7FFF);

        let (_, raw_plug) = t.plugin_with("raw_plug", &[], &["emulate.handler.io4"]);
        let (_, xbox_plug) = t.plugin_with("xbox_plug", &[], &["game.mu3"]);
        let raw_adc0 =
            <Io4 as srs_plugin::Import>::new(raw_plug.resolve(srs_plugin::ServiceHandle(1)).unwrap())
                .unwrap()
                .adc(0)
                .unwrap();
        let lever = <Mu3 as srs_plugin::Import>::new(xbox_plug.resolve(srs_plugin::ServiceHandle(1)).unwrap()).unwrap().lever().unwrap();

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
        let (t, board) = setup("SDHD", &ALL[2], "");
        let (_, user) = t.plugin_with("slider", &[], &["game.chusan"]);
        let chuni = <Chusan as srs_plugin::Import>::new(user.resolve(srs_plugin::ServiceHandle(1)).unwrap()).unwrap();
        // No beam broken -> bits 11..=13 are 1 on both groups.
        assert_eq!(words(&board.poll().unwrap(), 29), [0x3800, 0x3800]);
        chuni.ir(1).unwrap().set(true);
        chuni.ir(2).unwrap().set(true);
        assert_eq!(words(&board.poll().unwrap(), 29), [0x1800, 0x1800]);
        let (t2, board2) = setup("SDBT", &ALL[3], "");
        let (_, user2) = t2.plugin_with("slider", &[], &["game.chuni"]);
        let chuni_old = <Chuni as srs_plugin::Import>::new(user2.resolve(srs_plugin::ServiceHandle(1)).unwrap()).unwrap();
        chuni_old.ir(1).unwrap().set(true);
        assert_eq!(words(&board2.poll().unwrap(), 29), [0x1800, 0x3800]);
    }
}
