//! `chuniio` DLLs of CHUNITHM: TEST, SERVICE, coins, the air sensors, the slider and the lights.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use dllhost::Arg;
use srs_plugin::builtin::{Button, Io4, Led15093, Slider, SLIDER_CELLS};
use srs_plugin::games::{Chuni, Chusan};
use srs_plugin::{Ctx, Result};

use super::Io;

const OPBTN_TEST: u8 = 0x01;
const OPBTN_SERVICE: u8 = 0x02;
/// The air sensors, from the bottom.
const BEAMS: u8 = 6;
/// The most LEDs of a light board, and the LED bytes of the slider, as the DLLs expect them.
const BOARD_BYTES: usize = 66 * 3;
const SLIDER_BYTES: usize = 32 * 3;

/// `data`, filled up with zeros to `len` bytes.
fn padded(data: &[u8], len: usize) -> Vec<u8> {
    let mut out = data[..data.len().min(len)].to_vec();
    out.resize(len, 0);
    out
}

pub fn attach(io: Io, ctx: Ctx) -> Result<()> {
    io.start("jvs_poll", "jvs_init")?;

    // Both CHUNITHMs have the same cabinet, but each game its own service.
    let poll = io.clone();
    ctx.when(move |ctx, (io4, chusan): (Io4, Chusan)| {
        let beams = (1..=BEAMS).map(|i| chusan.ir(i)).collect::<Result<_>>()?;
        watch(ctx, poll.clone(), io4, beams)
    })?;
    let poll = io.clone();
    ctx.when(move |ctx, (io4, chuni): (Io4, Chuni)| {
        let beams = (1..=BEAMS).map(|i| chuni.ir(i)).collect::<Result<_>>()?;
        watch(ctx, poll.clone(), io4, beams)
    })?;

    if io.has("slider_start") && io.init("slider_init").is_ok() {
        let io = io.clone();
        ctx.when(move |_, slider: Slider| {
            let touch = slider.touch()?;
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
            })
        })?;
    }

    if io.has("led_set_colors") && io.init("led_init").is_ok() {
        let io = io.clone();
        ctx.when(move |_, boards: Led15093| {
            let io = io.clone();
            boards.on_updated(move |board, leds| {
                let colors = padded(leds.as_flattened(), BOARD_BYTES);
                io.call("led_set_colors", &mut [Arg::Int(board.into()), Arg::In(&colors)]);
            })
        })?;
    }

    ctx.log("attached as chuniio");
    Ok(())
}

/// Polls TEST, SERVICE, the air sensors and coins, and hands them to the game.
fn watch(ctx: Ctx, io: Io, io4: Io4, beams: Vec<Button>) -> Result<()> {
    let op = [io4.test()?, io4.service()?];
    ctx.spawn("poll", move |stop| {
        let (mut last, mut coins) = (None, None);
        while stop.sleep(Duration::from_millis(2)) {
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
                    let _ = io4.insert_coin(0, total - before);
                }
                coins = Some(total);
            }
            let now = (now_op[0], now_beams[0]);
            if last == Some(now) {
                continue;
            }
            last = Some(now);
            op[0].set(now.0 & OPBTN_TEST != 0);
            op[1].set(now.0 & OPBTN_SERVICE != 0);
            for (i, beam) in beams.iter().enumerate() {
                beam.set(now.1 & 1 << i != 0);
            }
        }
    })
}
