//! Plays with an Xbox controller. Shows how to feed buttons, coins, and levers through
//! the game services (`mai2`, `mu3`) with labelled writer/publisher connections.
//!
//! Every button can be changed in srs.toml:
//!
//! ```toml
//! [xbox_controller]
//! pad = 0                 # 0 to 3
//! p1_button1 = "RB"       # Up Down Left Right Start Back LS RS LB RB LT RT A B X Y, "" for none
//! ```

use std::collections::BTreeMap;
use std::time::Duration;

use srs_plugin::builtin::Button;
use srs_plugin::games::{Lever, Mai2, Mu3};
use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::{export, Ctx, Event, Interface, Plugin, Result};
use windows_sys::Win32::UI::Input::XboxController::{
    XInputGetState, XINPUT_GAMEPAD, XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE, XINPUT_STATE,
};

struct XboxController;
export!(XboxController);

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
    buttons: Vec<(u32, Button)>,
    lever: Option<Lever>,
    coin: Option<(u32, Event)>,
    last: u32,
}

impl Controller {
    fn new(game: &Interface, bits: &[(&str, u32)], has_lever: bool) -> Result<Self> {
        let (mut buttons, mut coin) = (Vec::new(), None);
        for &(name, bit) in bits {
            if bit == 0 {
                continue;
            }
            let pad_label = PAD.iter().find(|(_, b)| *b == bit).map_or("xbox", |(n, _)| *n);
            match name {
                "coin" => coin = Some((bit, game.publisher("coin", pad_label)?)),
                _ => buttons.push((bit, Button(game.writer(name, pad_label)?))),
            }
        }
        let lever = match has_lever {
            true => Some(Lever(game.writer("lever", "LS")?)),
            false => None,
        };
        Ok(Self { buttons, lever, coin, last: 0 })
    }

    fn update(&mut self, pad: &XINPUT_GAMEPAD) {
        let now = pressed(pad);
        if now != self.last {
            for (bit, button) in &self.buttons {
                button.set(now & bit != 0);
            }
            if let Some((coin_bit, coin_pub)) = &self.coin {
                if now & !self.last & coin_bit != 0 {
                    coin_pub.publish(&[]);
                }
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

/// `[xbox_controller]`
struct Mapping {
    pad: u32,
    mai2: Vec<(&'static str, u32)>,
    mu3: Vec<(&'static str, u32)>,
}

/// `pad`, and a pad button for each button of the game. There are too many to list them in a
/// struct.
impl Config for Mapping {
    fn describe() -> Vec<Setting> {
        let pad = Setting::new("pad", Some(0u32))
            .text("en", "Controller", "0 to 3")
            .text("zh", "手柄", "0 到 3")
            .text("ja", "コントローラー", "0 から 3");
        let mut all = vec![pad];
        let defaults: BTreeMap<_, _> = MU3.iter().chain(MAI2).copied().collect();
        all.extend(
            defaults
                .into_iter()
                .map(|(name, pad)| Setting::new(name, Some(pad.to_string())).hidden()),
        );
        all
    }

    fn read(settings: &Settings) -> Self {
        let buttons = |mapping: &[(&'static str, &str)]| {
            let bit = |&(name, default): &(&'static str, &str)| {
                let set = settings.get::<String>(name).unwrap_or(default.into());
                (name, pad_bit(&set).unwrap_or(0))
            };
            mapping.iter().map(bit).collect()
        };
        Self { pad: settings.get("pad").unwrap_or(0), mai2: buttons(MAI2), mu3: buttons(MU3) }
    }
}

impl Plugin for XboxController {
    const NAME: &'static str = "xbox_controller";
    const GAMES: &'static [&'static str] = &["SDEZ", "SDGA", "SDGB", "SDDT"];
    type Config = Mapping;
    type Uses = ();

    fn start(ctx: Ctx, config: Mapping, (): ()) -> Result<Self> {
        let Mapping { pad, mai2, mu3 } = config;
        // Only one of these games is there.
        ctx.when(move |ctx, game: Mai2| {
            let controller = Controller::new(&game.interface, &mai2, false)?;
            spawn_worker(ctx, pad, controller)
        })?;
        ctx.when(move |ctx, game: Mu3| {
            let controller = Controller::new(&game.interface, &mu3, true)?;
            spawn_worker(ctx, pad, controller)
        })?;
        Ok(Self)
    }
}

fn spawn_worker(ctx: Ctx, pad_index: u32, mut controller: Controller) -> Result<()> {
    // init has to return quickly, so watch the controller on a thread.
    ctx.spawn("pad", move |stop| {
        let mut connected = false;
        let mut pause = Duration::ZERO;
        while stop.sleep(pause) {
            let mut state: XINPUT_STATE = unsafe { std::mem::zeroed() };
            let found = unsafe { XInputGetState(pad_index, &mut state) } == 0;
            if found != connected {
                connected = found;
                ctx.log(if found { "controller connected" } else { "controller disconnected" });
            }
            match found {
                true => controller.update(&state.Gamepad),
                false => controller.release_all(),
            }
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
