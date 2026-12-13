//! `mu3io` DLLs of O.N.G.E.K.I.: buttons, menu, side and lever.

use std::time::Duration;

use dllhost::Arg;
use srs_plugin::builtin::{Button, Io4};
use srs_plugin::games::Mu3;
use srs_plugin::{Ctx, Result};

use super::Io;

const OPBTN_TEST: u8 = 0x01;
const OPBTN_SERVICE: u8 = 0x02;
const OPBTN_COIN: u8 = 0x04;

/// Bits of a side's mask, from bit 0 up.
const BUTTONS: [&str; 5] = ["1", "2", "3", "_side", "_menu"];

fn side(mu3: &Mu3, side: &str) -> Result<Vec<Button>> {
    BUTTONS.iter().map(|b| mu3.button(&format!("{side}{b}"))).collect()
}

fn set_buttons(buttons: &[Button], mask: u8) {
    for (i, button) in buttons.iter().enumerate() {
        button.set(mask & 1 << i != 0);
    }
}

/// The DLL is set up right away, whatever the game: it may need that for the other things it does,
/// such as reading cards. Buttons and the lever go to the game once there is `mu3`.
pub fn attach(io: Io, ctx: Ctx) -> Result<()> {
    io.start("poll", "init")?;
    let has_lever = io.has("get_lever");
    ctx.when(move |ctx, (io4, mu3): (Io4, Mu3)| {
        let op = [io4.test()?, io4.service()?];
        let (left, right, lever) = (side(&mu3, "left")?, side(&mu3, "right")?, mu3.lever()?);
        let io = io.clone();
        ctx.spawn("poll", move |stop| {
            let mut last = None;
            while stop.sleep(Duration::from_millis(2)) {
                if io.hr("poll", &mut []).is_none_or(|hr| hr < 0) {
                    continue;
                }
                let (mut now_op, mut now_left, mut now_right, mut now_lever) =
                    ([0u8], [0u8], [0u8], [0u8; 2]);
                io.call("get_opbtns", &mut [Arg::Out(&mut now_op)]);
                io.call("get_gamebtns", &mut [Arg::Out(&mut now_left), Arg::Out(&mut now_right)]);
                io.call("get_lever", &mut [Arg::Out(&mut now_lever)]);
                let now = (now_op[0], now_left[0], now_right[0], i16::from_le_bytes(now_lever));
                if last == Some(now) {
                    continue;
                }
                let (now_op, now_left, now_right, now_lever) = now;
                // A coin is a press, however long the button is held.
                let was_coin = last.is_some_and(|(op, ..)| op & OPBTN_COIN != 0);
                if now_op & OPBTN_COIN != 0 && !was_coin {
                    let _ = io4.insert_coin(0, 1);
                }
                last = Some(now);
                let (test, service) = (now_op & OPBTN_TEST != 0, now_op & OPBTN_SERVICE != 0);
                set_buttons(&op, test as u8 | (service as u8) << 1);
                set_buttons(&left, now_left);
                set_buttons(&right, now_right);
                if has_lever {
                    lever.set(now_lever);
                }
            }
        })
    })?;

    ctx.log("attached as mu3io");
    Ok(())
}
