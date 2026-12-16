use std::time::Duration;

use dllhost::Arg;
use srs_plugin::builtin::{Button, Io4};
use srs_plugin::games::{ButtonMask, Mai2};
use srs_plugin::{Ctx, Result};

use super::Io;

const OPBTN_TEST: u8 = 0x01;
const OPBTN_SERVICE: u8 = 0x02;
const OPBTN_COIN: u8 = 0x04;

pub fn attach(io: Io, ctx: Ctx) -> Result<()> {
    io.start("poll", "init")?;
    let poll_io = io.clone();
    ctx.when(move |ctx, (io4, mai2): (Io4, Mai2)| {
        let op =
            [Button(io4.state_as("test", "mai2io")?), Button(io4.state_as("service", "mai2io")?)];
        let coin = mai2.interface.state_as("coin", "mai2io")?;
        let buttons = ButtonMask(mai2.interface.state_as("buttons", "mai2io")?);
        let io = poll_io.clone();
        ctx.spawn("poll", move |stop| {
            let mut last = (0u8, 0u16, 0u16);
            let mut tick = stop.every(Duration::from_millis(1));
            while tick.wait() {
                if io.hr("poll", &mut []).is_none_or(|hr| hr < 0) {
                    continue;
                }
                let (mut now_op, mut now_p1, mut now_p2) = ([0u8], [0u8; 2], [0u8; 2]);
                io.call("get_opbtns", &mut [Arg::Out(&mut now_op)]);
                io.call("get_gamebtns", &mut [Arg::Out(&mut now_p1), Arg::Out(&mut now_p2)]);
                let (now_op, now_p1, now_p2) =
                    (now_op[0], u16::from_le_bytes(now_p1), u16::from_le_bytes(now_p2));
                if now_op & OPBTN_COIN != 0 {
                    coin.set(&[]);
                }
                let op_bits = now_op & (OPBTN_TEST | OPBTN_SERVICE);
                let now = (op_bits, now_p1, now_p2);
                if last != now {
                    if last.0 != op_bits {
                        op[0].set(now_op & OPBTN_TEST != 0);
                        op[1].set(now_op & OPBTN_SERVICE != 0);
                    }
                    if last.1 != now_p1 || last.2 != now_p2 {
                        buttons.set((now_p1 as u32 & 0x1FF) | ((now_p2 as u32 & 0x1FF) << 9));
                    }
                    last = now;
                }
            }
        })
    })?;

    let leds = [
        ("led15070.fet.updated", "led_set_fet_output"),
        ("led15070.dc.updated", "led_dc_update"),
        ("led15070.gs.updated", "led_gs_update"),
    ];
    let leds: Vec<_> = leds.into_iter().filter(|(_, f)| io.has(f)).collect();
    if !leds.is_empty() && io.init("led_init").is_ok() {
        let io = io.clone();
        ctx.when_service("led15070", move |_, boards| {
            for &(state_name, function) in &leds {
                let io = io.clone();
                boards.state(state_name)?.subscribe(false, move |u| {
                    let Some(data) = u.data else { return };
                    if let Some((&board, colors)) = data.split_first() {
                        io.call(function, &mut [Arg::Int(board.into()), Arg::In(colors)]);
                    }
                })?;
            }
            Ok(())
        })?;
    }
    if io.has("led_cam_set") {
        let io = io.clone();
        ctx.when(move |_, io4: Io4| {
            let io = io.clone();
            io4.on_gpio_changed(move |data| {
                let &[a, b, ..] = data else { return };
                let lamps = [a & 0x20, a & 0x04, b & 0x80, b & 0x40];
                let state = (0..4).filter(|&i| lamps[i] != 0).fold(0, |s, i| s | 1 << i);
                io.call("led_cam_set", &mut [Arg::Int(state)]);
            })?;
            Ok(())
        })?;
    }
    if io.has("led_billboard_set") {
        let io = io.clone();
        ctx.when(move |_, io4: Io4| {
            let io = io.clone();
            io4.state("io4.unique.changed")?.subscribe(false, move |u| {
                let Some(data) = u.data else { return };
                let &[_, _, r1, r2, g1, g2, b1, b2, ..] = data else {
                    return;
                };
                for (board, rgb) in [(0, [r1, g1, b1]), (1, [r2, g2, b2])] {
                    io.call("led_billboard_set", &mut [Arg::Int(board), Arg::In(&rgb)]);
                }
            })?;
            Ok(())
        })?;
    }

    ctx.log("attached as mai2io");
    Ok(())
}
