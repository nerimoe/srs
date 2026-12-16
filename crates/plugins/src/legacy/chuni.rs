//! `chuniio` DLLs of CHUNITHM: TEST, SERVICE, coins, the air sensors, the slider and the lights.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use dllhost::Arg;
use srs_plugin::builtin::{Button, Io4, Led15093, Slider, SLIDER_CELLS};
use srs_plugin::games::{ButtonMask, Chuni, Chusan};
use srs_plugin::{Ctx, Result};

use super::Io;

const OPBTN_TEST: u8 = 0x01;
const OPBTN_SERVICE: u8 = 0x02;
/// The most LEDs of a light board, and the LED bytes of the slider, as the DLLs expect them.
const BOARD_BYTES: usize = 66 * 3;
const SLIDER_BYTES: usize = 32 * 3;

/// `data`, filled up with zeros to `len` bytes.
fn padded(data: &[u8], len: usize) -> Vec<u8> {
    let mut out = data[..data.len().min(len)].to_vec();
    out.resize(len, 0);
    out
}

/// Legacy `chuniio` v1.0 (`api_version < 0x0101`, or missing `chuni_io_get_api_version`)
/// swaps each adjacent IR beam pair relative to v1.1+ and CHUSAN IO4 order.
fn normalize_ir_beams(beams: u8, api_version: u16) -> u8 {
    let b = beams & 0x3F;
    if api_version < 0x0101 {
        ((b & 0x15) << 1) | ((b & 0x2A) >> 1)
    } else {
        b
    }
}

pub fn attach(io: Io, ctx: Ctx) -> Result<()> {
    let api_version = io.start("jvs_poll", "jvs_init")?;
    if api_version < 0x0101 {
        ctx.log(format!("using v1.0 IR beam order (api 0x{api_version:04x})"));
    }

    // Both CHUNITHMs have the same cabinet, but each game its own service.
    let poll = io.clone();
    ctx.when(move |ctx, (io4, chusan): (Io4, Chusan)| {
        let irs = ButtonMask(chusan.interface.state_as("buttons", "chuniio")?);
        let coin = chusan.interface.state_as("coin", "chuniio")?;
        watch(ctx, poll.clone(), io4, irs, coin, api_version)
    })?;
    let poll = io.clone();
    ctx.when(move |ctx, (io4, chuni): (Io4, Chuni)| {
        let irs = ButtonMask(chuni.interface.state_as("buttons", "chuniio")?);
        let coin = chuni.interface.state_as("coin", "chuniio")?;
        watch(ctx, poll.clone(), io4, irs, coin, api_version)
    })?;

    if io.has("slider_start") && io.init("slider_init").is_ok() {
        let io = io.clone();
        ctx.when(move |_, slider: Slider| {
            let touch = slider.state_as("touch", "chuniio")?;
            let last = Mutex::new([0u8; SLIDER_CELLS]);
            io.on_callback(Arc::new(move |cells| {
                let Ok(cells) = <[u8; SLIDER_CELLS]>::try_from(cells) else { return };
                let mut last = last.lock().unwrap();
                if *last != cells {
                    *last = cells;
                    touch.set(&cells);
                }
            }));
            io.call("slider_start", &mut [Arg::Callback(SLIDER_CELLS)]);
            let io = io.clone();
            slider.on_lights(move |leds| {
                let colors = padded(leds.as_flattened(), SLIDER_BYTES);
                io.call("slider_set_leds", &mut [Arg::In(&colors)]);
            })?;
            Ok(())
        })?;
    }

    if io.has("led_set_colors") && io.init("led_init").is_ok() {
        let io = io.clone();
        ctx.when(move |_, boards: Led15093| {
            let io = io.clone();
            boards.on_updated(move |board, leds| {
                let colors = padded(leds.as_flattened(), BOARD_BYTES);
                io.call("led_set_colors", &mut [Arg::Int(board.into()), Arg::In(&colors)]);
            })?;
            Ok(())
        })?;
    }

    ctx.log("attached as chuniio");
    Ok(())
}

/// Polls TEST, SERVICE, the air sensors and coins, and hands them to the game.
fn watch(
    ctx: Ctx,
    io: Io,
    io4: Io4,
    irs: ButtonMask,
    coin: srs_plugin::State,
    api_version: u16,
) -> Result<()> {
    let op =
        [Button(io4.state_as("test", "chuniio")?), Button(io4.state_as("service", "chuniio")?)];
    ctx.spawn("poll", move |stop| {
        let (mut last, mut coins) = (None, None);
        let mut tick = stop.every(Duration::from_millis(1));
        while tick.wait() {
            let (mut now_op, mut now_beams) = ([0u8], [0u8]);
            if io.call("jvs_poll", &mut [Arg::Out(&mut now_op), Arg::Out(&mut now_beams)]).is_none()
            {
                continue;
            }
            // The DLL counts coins; each new one goes in.
            let mut total = [0u8; 2];
            if io.call("jvs_read_coin_counter", &mut [Arg::Out(&mut total)]).is_some() {
                let total = u16::from_le_bytes(total);
                if let Some(before) = coins.filter(|&before| total > before) {
                    let [a, b] = (total - before).to_le_bytes();
                    coin.set(&[0, a, b]);
                }
                coins = Some(total);
            }
            let op_bits = now_op[0] & (OPBTN_TEST | OPBTN_SERVICE);
            let now = (op_bits, normalize_ir_beams(now_beams[0], api_version));
            if last == Some(now) {
                continue;
            }
            if last.is_none_or(|prev| prev.0 != now.0) {
                op[0].set(now.0 & OPBTN_TEST != 0);
                op[1].set(now.0 & OPBTN_SERVICE != 0);
            }
            if last.is_none_or(|prev| prev.1 != now.1) {
                irs.set(now.1 as u32);
            }
            last = Some(now);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::normalize_ir_beams;

    #[test]
    fn v1_ir_beams_swap_adjacent_pairs_and_v1_1_plus_keep_order() {
        for bit in 0..6u8 {
            let swapped = bit ^ 1;
            assert_eq!(normalize_ir_beams(1 << bit, 0x0100), 1 << swapped);
            assert_eq!(normalize_ir_beams(1 << bit, 0x0001), 1 << swapped);
            assert_eq!(normalize_ir_beams(1 << bit, 0x0101), 1 << bit);
            assert_eq!(normalize_ir_beams(1 << bit, 0x0102), 1 << bit);
        }
        assert_eq!(normalize_ir_beams(0b00_01_01, 0x0100), 0b00_10_10);
        assert_eq!(normalize_ir_beams(0b10_01_11, 0x0100), 0b01_10_11);
        assert_eq!(normalize_ir_beams(0xFF, 0x0100), 0x3F);
        assert_eq!(normalize_ir_beams(0xFF, 0x0101), 0x3F);
    }
}
