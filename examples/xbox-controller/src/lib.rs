//! Plays with an Xbox controller. Shows how to feed buttons and levers through the game
//! services (`mai2`, `mu3`) and `io4`.
//!
//! Every button can be changed in srs.toml:
//!
//! ```toml
//! [plugin.xbox_controller]
//! pad = 0                 # 0 to 3
//! p1_button1 = "RB"       # Up Down Left Right Start Back LS RS LB RB LT RT A B X Y, "" for none
//! ```

use std::time::Duration;

use srs_plugin::builtin::{Button, Io4};
use srs_plugin::games::{Lever, Mai2, Mu3};
use srs_plugin::{Config, Error, Host, Registrar, Result};
use windows_sys::Win32::UI::Input::XboxController::{
    XInputGetState, XINPUT_GAMEPAD, XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE, XINPUT_STATE,
};

srs_plugin::export!(register);

/// Bits of `wButtons`, then two of our own for the triggers.
const PAD: [(&str, u32); 16] = [
    ("Up", 0x0001),
    ("Down", 0x0002),
    ("Left", 0x0004),
    ("Right", 0x0008),
    ("Start", 0x0010),
    ("Back", 0x0020),
    ("LS", 0x0040),
    ("RS", 0x0080),
    ("LB", 0x0100),
    ("RB", 0x0200),
    ("A", 0x1000),
    ("B", 0x2000),
    ("X", 0x4000),
    ("Y", 0x8000),
    ("LT", 0x1_0000),
    ("RT", 0x2_0000),
];

/// The ring from top to bottom: right hand on 1 to 4, left hand on 8 to 5.
const MAI2: &[(&str, &str)] = &[
    ("p1_button1", "RB"),
    ("p1_button2", "Y"),
    ("p1_button3", "B"),
    ("p1_button4", "A"),
    ("p1_button5", "Down"),
    ("p1_button6", "Left"),
    ("p1_button7", "Up"),
    ("p1_button8", "LB"),
    ("p1_select", "Start"),
    ("coin", "Back"),
];

const MU3: &[(&str, &str)] = &[
    ("left1", "Left"),
    ("left2", "Up"),
    ("left3", "Right"),
    ("right1", "X"),
    ("right2", "Y"),
    ("right3", "B"),
    ("left_side", "LB"),
    ("right_side", "RB"),
    ("left_menu", "Back"),
    ("right_menu", "Start"),
    ("coin", "RS"),
];

/// Bit of a pad button. 0 for none.
fn pad_bit(name: &str) -> Option<u32> {
    if name.is_empty() {
        return Some(0);
    }
    PAD.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, bit)| *bit)
}

fn pressed(pad: &XINPUT_GAMEPAD) -> u32 {
    let trigger = |value: u8, bit: u32| if value > 64 { bit } else { 0 };
    pad.wButtons as u32 | trigger(pad.bLeftTrigger, 0x1_0000) | trigger(pad.bRightTrigger, 0x2_0000)
}

/// Left stick, without the part around the center where it never rests quite still.
fn lever(pad: &XINPUT_GAMEPAD) -> i16 {
    let deadzone = XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE as i32;
    let x = pad.sThumbLX as i32;
    let beyond = (x.abs() - deadzone).max(0) * x.signum();
    (beyond * 32767 / (32767 - deadzone)).clamp(-32768, 32767) as i16
}

struct Controller {
    io4: Io4,
    buttons: Vec<(u32, Button)>,
    lever: Option<Lever>,
    coin: u32,
    last: u32,
}

impl Controller {
    fn update(&mut self, pad: &XINPUT_GAMEPAD) {
        let now = pressed(pad);
        if now != self.last {
            for (bit, button) in &self.buttons {
                button.set(now & bit != 0);
            }
            if now & !self.last & self.coin != 0 {
                let _ = self.io4.insert_coin(0, 1);
            }
            self.last = now;
        }
        if let Some(axis) = &self.lever {
            axis.set(lever(pad));
        }
    }

    fn release_all(&mut self) {
        if self.last != 0 {
            for (_, button) in &self.buttons {
                button.set(false);
            }
            self.last = 0;
        }
        if let Some(axis) = &self.lever {
            axis.release();
        }
    }
}

fn register(reg: &mut Registrar) {
    reg.name("xbox_controller").games(&["SDEZ", "SDGA", "SDGB", "SDDT"]);
    let cfg = reg.uses_as::<Config>();
    let io4 = reg.uses_as::<Io4>();
    let mai2 = reg.optional_as::<Mai2>();
    let mu3 = reg.optional_as::<Mu3>();

    reg.on_init(move |host| {
        let config = cfg.get(&host)?.plugin(host.name());
        let pad_index = config.int("pad", 0) as u32;
        let io4 = io4.get(&host)?;

    let is_mu3 = host.game_id() == "SDDT";
    let (mut buttons, mut coin, lever) = (Vec::new(), 0, None);
    if is_mu3 {
        let game = mu3.get(&host).ok_or_else(|| Error("service 'mu3' is not available".into()))?;
        for &(name, default) in MU3 {
            let setting = config.string(name, default);
            let bit = pad_bit(&setting)
                .ok_or_else(|| Error(format!("{name}: there is no pad button '{setting}'")))?;
            match name {
                "coin" => coin = bit,
                _ => buttons.push((bit, game.button(name)?)),
            }
        }
        let _ = lever;
        let mut controller =
            Controller { io4, buttons, lever: Some(game.lever()?), coin, last: 0 };
        spawn_worker(host, pad_index, move |found, pad| {
            if found {
                controller.update(pad);
            } else {
                controller.release_all();
            }
        })
    } else {
        let game = mai2.get(&host).ok_or_else(|| Error("service 'mai2' is not available".into()))?;
        for &(name, default) in MAI2 {
            let setting = config.string(name, default);
            let bit = pad_bit(&setting)
                .ok_or_else(|| Error(format!("{name}: there is no pad button '{setting}'")))?;
            match name {
                "coin" => coin = bit,
                _ => buttons.push((bit, game.button(name)?)),
            }
        }
        let mut controller = Controller { io4, buttons, lever, coin, last: 0 };
        spawn_worker(host, pad_index, move |found, pad| {
            if found {
                controller.update(pad);
            } else {
                controller.release_all();
            }
        })
    }
    });
}

fn spawn_worker(
    host: Host,
    pad_index: u32,
    mut on_tick: impl FnMut(bool, &XINPUT_GAMEPAD) + Send + 'static,
) -> Result<()> {
    // init has to return quickly, so watch the controller on a thread.
    host.spawn("pad", move |stop| {
        let mut connected = false;
        let mut pause = Duration::ZERO;
        while stop.sleep(pause) {
            let mut state: XINPUT_STATE = unsafe { std::mem::zeroed() };
            let found = unsafe { XInputGetState(pad_index, &mut state) } == 0;
            if found != connected {
                connected = found;
                host.log(if found { "controller connected" } else { "controller disconnected" });
            }
            on_tick(found, &state.Gamepad);
            // Looking for a missing controller is slow, so don't do it all the time.
            pause = Duration::from_millis(if found { 2 } else { 1000 });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mappings_use_existing_pad_buttons_once() {
        for mapping in [MAI2, MU3] {
            let mut seen = 0;
            for (name, pad) in mapping {
                let bit = pad_bit(pad).unwrap();
                assert_eq!(seen & bit, 0, "{name}");
                seen |= bit;
            }
        }
        assert_eq!(pad_bit("rb"), Some(0x0200));
        assert_eq!(pad_bit("Z"), None);
    }

    #[test]
    fn lever_covers_the_whole_range() {
        let at = |x| lever(&XINPUT_GAMEPAD { sThumbLX: x, ..unsafe { std::mem::zeroed() } });
        assert_eq!([at(0), at(5000), at(-5000), at(32767)], [0, 0, 0, 32767]);
        assert!(at(-32768) <= -32767 && at(20000) > 0 && at(-20000) < 0);
    }
}
