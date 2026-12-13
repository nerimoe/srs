use std::time::Duration;

use dllhost::Arg;
use srs_plugin::builtin::{Button, Io4};
use srs_plugin::games::Mai2;
use srs_plugin::{Ctx, Result};

use super::Io;

const OPBTN_TEST: u8 = 0x01;
const OPBTN_SERVICE: u8 = 0x02;
const OPBTN_COIN: u8 = 0x04;

/// Bits of the mai2io button mask.
const BUTTONS: [&str; 9] = [
    "button1", "button2", "button3", "button4", "button5", "button6", "button7", "button8",
    "select",
];

/// Buttons of one mask, from bit 0 up.
fn buttons(mai2: &Mai2, names: &[String]) -> Result<Vec<Button>> {
    names.iter().map(|name| mai2.button(name)).collect()
}

fn set_buttons(buttons: &[Button], mask: u16) {
    for (i, button) in buttons.iter().enumerate() {
        button.set(mask & 1 << i != 0);
    }
}

pub fn attach(io: Io, ctx: Ctx) -> Result<()> {
    io.start("poll", "init")?;
    let poll_io = io.clone();
    ctx.when(move |ctx, (io4, mai2): (Io4, Mai2)| {
        let op = [io4.test()?, io4.service()?];
        let players = ["p1", "p2"].map(|p| buttons(&mai2, &BUTTONS.map(|b| format!("{p}_{b}"))));
        let [p1, p2] = players;
        let (p1, p2) = (p1?, p2?);
        let io = poll_io.clone();
        ctx.spawn("poll", move |stop| {
            let mut last = (0u8, 0u16, 0u16);
            while stop.sleep(Duration::from_millis(2)) {
                if io.hr("poll", &mut []).is_none_or(|hr| hr < 0) {
                    continue;
                }
                let (mut now_op, mut now_p1, mut now_p2) = ([0u8], [0u8; 2], [0u8; 2]);
                io.call("get_opbtns", &mut [Arg::Out(&mut now_op)]);
                io.call("get_gamebtns", &mut [Arg::Out(&mut now_p1), Arg::Out(&mut now_p2)]);
                let (now_op, now_p1, now_p2) =
                    (now_op[0], u16::from_le_bytes(now_p1), u16::from_le_bytes(now_p2));
                // mai2io reports each coin for exactly one poll.
                if now_op & OPBTN_COIN != 0 {
                    let _ = io4.insert_coin(0, 1);
                }
                let now = (now_op & (OPBTN_TEST | OPBTN_SERVICE), now_p1, now_p2);
                if last != now {
                    last = now;
                    let (test, service) = (now_op & OPBTN_TEST != 0, now_op & OPBTN_SERVICE != 0);
                    set_buttons(&op, test as u16 | (service as u16) << 1);
                    set_buttons(&p1, now_p1);
                    set_buttons(&p2, now_p2);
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
            for &(event, function) in &leds {
                let io = io.clone();
                boards.subscribe(event, move |data| {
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
            })
        })?;
    }
    if io.has("led_billboard_set") {
        let io = io.clone();
        ctx.when(move |_, io4: Io4| {
            let io = io.clone();
            io4.subscribe("io4.unique.changed", move |data| {
                let &[_, _, r1, r2, g1, g2, b1, b2, ..] = data else {
                    return;
                };
                for (board, rgb) in [(0, [r1, g1, b1]), (1, [r2, g2, b2])] {
                    io.call("led_billboard_set", &mut [Arg::Int(board), Arg::In(&rgb)]);
                }
            })
        })?;
    }

    ctx.log("attached as mai2io");
    Ok(())
}
