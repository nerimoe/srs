//! `mu3io` DLLs of O.N.G.E.K.I.: buttons, menu, side and lever.

use std::time::Duration;

use dllhost::Arg;
use srs_plugin::builtin::{Button, Io4};
use srs_plugin::games::{ButtonMask, Lever, Mu3};
use srs_plugin::{Ctx, Result};

use super::Io;

const OPBTN_TEST: u8 = 0x01;
const OPBTN_SERVICE: u8 = 0x02;
const OPBTN_COIN: u8 = 0x04;

/// The DLL is set up right away, whatever the game: it may need that for the other things it does,
/// such as reading cards. Buttons and the lever go to the game once there is `mu3`.
pub fn attach(io: Io, ctx: Ctx) -> Result<()> {
    io.start("poll", "init")?;
    let has_lever = io.has("get_lever");
    ctx.when(move |ctx, (io4, mu3): (Io4, Mu3)| {
        let op =
            [Button(io4.state_as("test", "mu3io")?), Button(io4.state_as("service", "mu3io")?)];
        let coin_pub = mu3.interface.state_as("coin", "mu3io")?;
        let buttons = ButtonMask(mu3.interface.state_as("buttons", "mu3io")?);
        let lever = Lever(mu3.interface.state_as("lever", "mu3io")?);
        let io = io.clone();
        ctx.spawn("poll", move |stop| {
            let mut last = None;
            let mut tick = stop.every(Duration::from_millis(1));
            while tick.wait() {
                if io.hr("poll", &mut []).is_none_or(|hr| hr < 0) {
                    continue;
                }
                let (mut now_op, mut now_left, mut now_right, mut now_lever) =
                    ([0u8], [0u8], [0u8], [0u8; 2]);
                io.call("get_opbtns", &mut [Arg::Out(&mut now_op)]);
                io.call("get_gamebtns", &mut [Arg::Out(&mut now_left), Arg::Out(&mut now_right)]);
                io.call("get_lever", &mut [Arg::Out(&mut now_lever)]);
                let op_bits = now_op[0] & (OPBTN_TEST | OPBTN_SERVICE);
                let now = (
                    op_bits,
                    now_op[0] & OPBTN_COIN != 0,
                    now_left[0],
                    now_right[0],
                    i16::from_le_bytes(now_lever),
                );
                if last == Some(now) {
                    continue;
                }
                let (op_bits, coin, now_left, now_right, now_lever) = now;
                // A coin is a press, however long the button is held.
                let was_coin = last.is_some_and(|(_, c, ..)| c);
                if coin && !was_coin {
                    coin_pub.set(&[]);
                }
                if last.is_none_or(|prev| prev.0 != op_bits) {
                    op[0].set(op_bits & OPBTN_TEST != 0);
                    op[1].set(op_bits & OPBTN_SERVICE != 0);
                }
                if last.is_none_or(|prev| prev.2 != now_left || prev.3 != now_right) {
                    let mask = (now_left as u32 & 0x07)
                        | ((now_right as u32 & 0x07) << 3)
                        | (((now_left as u32 >> 3) & 1) << 6)
                        | (((now_right as u32 >> 3) & 1) << 7)
                        | (((now_left as u32 >> 4) & 1) << 8)
                        | (((now_right as u32 >> 4) & 1) << 9);
                    buttons.set(mask);
                }
                if has_lever && last.is_none_or(|prev| prev.4 != now_lever) {
                    lever.set(now_lever);
                }
                last = Some(now);
            }
        })
    })?;

    ctx.log("attached as mu3io");
    Ok(())
}
