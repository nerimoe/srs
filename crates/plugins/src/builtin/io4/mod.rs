mod wiring;

use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, E_FAIL, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXSCREEN};

use srs_plugin::{Device, Failed, Handled, Host, Outcome, Request, Result, State};
use winhook::hr_from_win32;

use super::keys::Key;
use wiring::Input;

const MANUFACTURER: &str = "SEGA";
const PRODUCT: &str = concat!(
    "I/O CONTROL BD;",
    "15257;",
    "01;",
    "90;",
    "1831;",
    "6679A;",
    "00;",
    "GOUT=14_",
    "ADIN=8,E_",
    "ROTIN=4_",
    "COININ=2_",
    "SWIN=2,E_",
    "UQ1=41,6"
);

struct Button {
    state: State,
    key: Key,
    group: usize,
    mask: u16,
}

struct Axis {
    state: State,
    mouse: bool,
    channel: usize,
    reversed: bool,
}

/// Everything a poll reports. Reading it never waits for another plugin.
struct Panel {
    buttons: Vec<Button>,
    axes: Vec<Axis>,
    active_low: [u16; 2],
    /// Raw inputs of the board, for what has no name.
    switches: State,
    adcs: Vec<State>,
    spinners: Vec<State>,
    unique: State,
    coins: Arc<[AtomicU16; 2]>,
    coin_key: Key,
    coin_key_down: AtomicBool,
}

/// The value of the plugin loaded last, skipping malformed ones.
fn latest<const N: usize>(state: &State) -> Option<[u8; N]> {
    let mut value = None;
    state.for_each(|data| value = value.or(data.try_into().ok()));
    value
}

/// Horizontal mouse position, scaled to the whole range.
fn mouse_position() -> i16 {
    let mut point = POINT { x: 0, y: 0 };
    let width = unsafe {
        GetCursorPos(&mut point);
        GetSystemMetrics(SM_CXSCREEN).max(1)
    };
    let x = point.x.clamp(0, width) as i64;
    (x * u16::MAX as i64 / width as i64 + i16::MIN as i64) as i16
}

impl Panel {
    fn switches(&self) -> [u16; 2] {
        let mut groups = [0u16; 2];
        self.switches.for_each(|data| {
            if let &[a, b, c, d] = data {
                groups[0] |= u16::from_le_bytes([a, b]);
                groups[1] |= u16::from_le_bytes([c, d]);
            }
        });
        for button in &self.buttons {
            let mut pressed = button.key.down();
            button.state.for_each(|data| pressed |= data.first().is_some_and(|p| *p != 0));
            if pressed {
                groups[button.group] |= button.mask;
            }
        }
        [groups[0] ^ self.active_low[0], groups[1] ^ self.active_low[1]]
    }

    fn adcs(&self) -> [u16; 8] {
        let mut adcs = [0; 8];
        for axis in &self.axes {
            let position = match latest(&axis.state) {
                Some(bytes) => i16::from_le_bytes(bytes),
                None if axis.mouse => mouse_position(),
                None => 0,
            };
            let value = (position as u16) ^ 0x8000;
            adcs[axis.channel] = if axis.reversed { !value } else { value };
        }
        for (adc, state) in adcs.iter_mut().zip(&self.adcs) {
            *adc = latest(state).map_or(*adc, u16::from_le_bytes);
        }
        adcs
    }

    fn spinners(&self) -> [u16; 4] {
        std::array::from_fn(|i| latest(&self.spinners[i]).map_or(0, u16::from_le_bytes))
    }

    fn chutes(&self) -> [u16; 2] {
        let down = self.coin_key.down();
        if !self.coin_key_down.swap(down, Ordering::Relaxed) && down {
            self.coins[0].fetch_add(1, Ordering::Relaxed);
        }
        [0, 1].map(|i| self.coins[i].load(Ordering::Relaxed) << 8)
    }

    /// Request: the system status byte. Reply: the 64-byte IN report.
    fn poll(&self, cmd: &mut Request) -> Outcome {
        let words =
            [&self.adcs()[..], &self.spinners(), &self.chutes(), &self.switches()].concat();
        cmd.reply(&[0x01]);
        for word in words {
            cmd.reply(&word.to_le_bytes());
        }
        cmd.reply(&[cmd.data.first().copied().unwrap_or(0), 0]);
        let mut unique = None;
        self.unique.for_each(|data| _ = unique.get_or_insert_with(|| data.to_vec()));
        cmd.reply(&unique.unwrap_or_default());
        Handled
    }
}

fn reply_utf16(cmd: &mut Request, text: &str) -> Outcome {
    let bytes: Vec<u8> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    if bytes.len() > cmd.capacity() {
        return Failed(hr_from_win32(ERROR_INSUFFICIENT_BUFFER));
    }
    cmd.reply(&bytes);
    Handled
}

pub fn init(host: Host, device: Device) -> Result<()> {
    let config = host.config().section("io4");
    let keyboard = config.section("keyboard");
    let use_keyboard = keyboard.bool("enable", true);
    let key = |name: &str, default: &str| match Key::load(host, &keyboard, name, default) {
        key if use_keyboard => key,
        _ => Key(0),
    };
    let export = host.export("io4")?;

    // Custom wiring replaces that of the game.
    let custom = config.string("wiring", "");
    let text = match custom.is_empty() {
        true => wiring::for_game(host.game_id()),
        false => format!("{}{custom}", wiring::for_game("")),
    };
    let wires = wiring::parse(&text).or_else(|bad| {
        host.log(format!("io4.wiring: cannot understand '{bad}'"));
        wiring::parse("")
    });

    let (mut buttons, mut axes, mut active_low) = (Vec::new(), Vec::new(), [0; 2]);
    for wire in wires.unwrap_or_default() {
        match wire.input {
            Input::Button { group, bit, active_low: low } => {
                let mask = 1 << bit;
                active_low[group] |= if low { mask } else { 0 };
                buttons.push(Button {
                    state: export.state(&format!("button.{}", wire.name))?,
                    key: key(&wire.name, &wire.key),
                    group,
                    mask,
                });
            }
            Input::Axis { channel, reversed } => {
                let source = keyboard.string(&wire.name, &wire.key);
                axes.push(Axis {
                    state: export.state(&format!("axis.{}", wire.name))?,
                    mouse: use_keyboard && source.eq_ignore_ascii_case("mouse"),
                    channel,
                    reversed,
                });
            }
        }
    }

    let coins: Arc<[AtomicU16; 2]> = Arc::default();
    let counter = coins.clone();
    export.input("coin", move |data| {
        if let &[chute @ 0..=1, a, b] = data {
            counter[chute as usize].fetch_add(u16::from_le_bytes([a, b]), Ordering::Relaxed);
        }
    })?;
    let raw = |name: &str, count: usize| -> Result<Vec<State>> {
        (0..count).map(|i| export.state(&format!("{name}.{i}"))).collect()
    };
    let panel = Panel {
        buttons,
        axes,
        active_low,
        switches: export.state("switches")?,
        adcs: raw("adc", 8)?,
        spinners: raw("spinner", 4)?,
        unique: export.state("unique")?,
        coins,
        coin_key: key("coin", "F3"),
        coin_key_down: AtomicBool::new(false),
    };

    device.on_request("poll", move |cmd| panel.poll(cmd))?;
    for (command, event) in [
        ("set_gpio", "gpio_changed"),
        ("set_pwm", "pwm_changed"),
        ("set_unique", "unique_changed"),
    ] {
        let event = export.event(event)?;
        device.on_request(command, move |cmd| {
            event.publish(cmd.data);
            Handled
        })?;
    }
    for command in ["set_comm_timeout", "set_sampling_count", "clear_board_status"] {
        device.on_request(command, |_| Handled)?;
    }
    device.on_request("update_firmware", |_| Failed(E_FAIL))?;
    device.on_request("get_manufacturer", |cmd| reply_utf16(cmd, MANUFACTURER))?;
    device.on_request("get_product", |cmd| reply_utf16(cmd, PRODUCT))
}

#[cfg(test)]
mod tests {
    use srs_plugin::builtin::Io4;

    use super::*;
    use crate::builtin::test::Rig;

    fn rig(game_id: &str, config: &str) -> (Rig<devices::io4::Board>, Io4) {
        let config = format!("[plugin.builtin.io4.keyboard]\nenable = false\n{config}");
        let rig = Rig::new(&config, game_id, devices::io4::Board::new);
        let io4 = rig.host.plugin("builtin").import().unwrap();
        (rig, io4)
    }

    fn words(report: &[u8], at: usize) -> [u16; 2] {
        [0, 2].map(|i| u16::from_le_bytes([report[at + i], report[at + i + 1]]))
    }

    #[test]
    fn named_buttons_follow_the_wiring() {
        let (rig, io4) = rig("SDEZ", "");
        // Nothing pressed: the ring buttons read 1.
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [0xF80D, 0xF80D]);
        let button = io4.button("p1_button1").unwrap();
        button.set(true);
        io4.button("test").unwrap().set(true);
        io4.set_switches([0, 1 << 4]).unwrap();
        let report = rig.device.poll().unwrap();
        assert_eq!((report.len(), report[0]), (64, 1));
        assert_eq!(words(&report, 29), [0xF809 | 1 << 9, 0xF80D | 1 << 4]);
        button.set(false);
        assert_eq!(words(&rig.device.poll().unwrap(), 29)[0], 0xF80D | 1 << 9);
        assert!(io4.button("left1").is_err());
    }

    #[test]
    fn levers_follow_the_wiring() {
        let (rig, io4) = rig("SDDT", "");
        assert_eq!(words(&rig.device.poll().unwrap(), 1)[0], 0x7FFF);
        let lever = io4.axis("lever").unwrap();
        lever.set(i16::MIN);
        assert_eq!(words(&rig.device.poll().unwrap(), 1)[0], 0xFFFF);
        lever.set(100);
        assert_eq!(words(&rig.device.poll().unwrap(), 1)[0], 0x7FFF - 100);
    }

    #[test]
    fn wiring_can_be_given_in_the_config() {
        let (rig, io4) = rig("XXXX", "[plugin.builtin.io4]\nwiring = 'fire=!1.3=X stick=adc1'");
        io4.axis("stick").unwrap().set(i16::MAX);
        let report = rig.device.poll().unwrap();
        assert_eq!((words(&report, 1), words(&report, 29)), ([0, 0xFFFF], [0, 1 << 3]));
        assert!(io4.button("fire").is_ok() && io4.button("service").is_ok());
    }

    #[test]
    fn coins_add_up_and_reports_reach_subscribers() {
        let (rig, io4) = rig("SDEZ", "");
        let log = rig.record("io4", &["gpio_changed"]);
        io4.insert_coin(0, 1).unwrap();
        io4.insert_coin(0, 2).unwrap();
        rig.builtin.flush();
        assert_eq!(words(&rig.device.poll().unwrap(), 25), [3 << 8, 0]);

        let board = &rig.device;
        assert_eq!(board.poll().unwrap()[33], 0x02);
        assert_eq!(board.write_report(&[0x10, 0x04, 7, 8]), 0);
        assert_eq!(rig.recorded(&log), [("gpio_changed".to_string(), vec![7, 8])]);
        assert_eq!(board.write_report(&[0x10, 0x01]), 0);
        assert_eq!(board.poll().unwrap()[33], 0x30);
        for bad in [[0x10, 0x85], [0x10, 0x77], [0x11, 0x04]] {
            assert_eq!(board.write_report(&bad), E_FAIL);
        }
    }

    #[test]
    fn a_plugin_can_replace_poll() {
        let (rig, _) = rig("SDEZ", "");
        let device = rig.host.device("io4").unwrap();
        device
            .on_request("poll", |cmd| {
                cmd.reply(&[1, 0xAB]);
                Handled
            })
            .unwrap();
        assert_eq!(rig.device.poll().unwrap()[..3], [1, 0xAB, 0]);
    }
}
