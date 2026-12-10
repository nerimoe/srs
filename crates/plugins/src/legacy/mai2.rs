use std::time::Duration;

use srs_plugin::abi::HResult;
use srs_plugin::builtin::{Button, Io4};
use srs_plugin::games::Maimai;
use srs_plugin::{Host, OptionalHandle, Result, TypedService};

use crate::loader::Library;

type InitFn = unsafe extern "C" fn() -> HResult;
type OpButtonsFn = unsafe extern "C" fn(*mut u8);
type GameButtonsFn = unsafe extern "C" fn(*mut u16, *mut u16);
type LedFn = unsafe extern "C" fn(u8, *const u8);
type CamFn = unsafe extern "C" fn(u8);

const OPBTN_TEST: u8 = 0x01;
const OPBTN_SERVICE: u8 = 0x02;
const OPBTN_COIN: u8 = 0x04;

/// Bits of the mai2io button mask.
const BUTTONS: [&str; 9] = [
    "button1", "button2", "button3", "button4", "button5", "button6", "button7", "button8", "select",
];

/// Buttons of one mask, from bit 0 up.
fn buttons(maimai: &Maimai, names: &[String]) -> Result<Vec<Button>> {
    names.iter().map(|name| maimai.button(name)).collect()
}

fn set_buttons(buttons: &[Button], mask: u16) {
    for (i, button) in buttons.iter().enumerate() {
        button.set(mask & 1 << i != 0);
    }
}

pub fn attach(
    lib: &Library,
    host: Host,
    io4_handle: TypedService<Io4>,
    maimai_handle: TypedService<Maimai>,
    led_handle: Option<OptionalHandle>,
) -> Result<bool> {
    macro_rules! sym {
        ($name:literal, $ty:ty) => {
            unsafe { lib.symbol::<$ty>(concat!("mai2_io_", $name)) }
        };
    }
    let Some(poll) = sym!("poll", InitFn) else {
        return Ok(false);
    };
    let io4 = io4_handle.get(&host)?;
    let maimai = maimai_handle.get(&host)?;
    let op = [io4.test()?, io4.service()?];
    let players = ["p1", "p2"].map(|p| buttons(&maimai, &BUTTONS.map(|b| format!("{p}_{b}"))));
    let [p1, p2] = players;
    let (p1, p2) = (p1?, p2?);

    // Always asked first: some DLLs set up their logging in here.
    if let Some(version) = sym!("get_api_version", unsafe extern "C" fn() -> u16) {
        super::check_version("mai2io", unsafe { version() })?;
    }
    if let Some(init) = sym!("init", InitFn) {
        super::check_init("mai2_io_init", unsafe { init() })?;
    }

    let get_op = sym!("get_opbtns", OpButtonsFn);
    let get_game = sym!("get_gamebtns", GameButtonsFn);
    std::thread::Builder::new()
        .name("legacy-mai2-poll".into())
        .spawn(move || {
            let mut last = (0u8, 0u16, 0u16);
            loop {
                unsafe {
                    if poll() >= 0 {
                        let (mut now_op, mut now_p1, mut now_p2) = (0u8, 0u16, 0u16);
                        if let Some(f) = get_op {
                            f(&mut now_op);
                        }
                        if let Some(f) = get_game {
                            f(&mut now_p1, &mut now_p2);
                        }
                        // mai2io reports each coin for exactly one poll.
                        if now_op & OPBTN_COIN != 0 {
                            let _ = io4.insert_coin(0, 1);
                        }
                        let now = (now_op & (OPBTN_TEST | OPBTN_SERVICE), now_p1, now_p2);
                        if last != now {
                            last = now;
                            let (test, service) =
                                (now_op & OPBTN_TEST != 0, now_op & OPBTN_SERVICE != 0);
                            set_buttons(&op, test as u16 | (service as u16) << 1);
                            set_buttons(&p1, now_p1);
                            set_buttons(&p2, now_p2);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })?;

    let leds_ok = sym!("led_init", InitFn).is_none_or(|f| unsafe { f() } >= 0);
    let leds = [
        ("led15070.fet.updated", sym!("led_set_fet_output", LedFn)),
        ("led15070.dc.updated", sym!("led_dc_update", LedFn)),
        ("led15070.gs.updated", sym!("led_gs_update", LedFn)),
    ];
    if leds_ok && leds.iter().any(|(_, f)| f.is_some()) {
        if let Some(boards) = led_handle.and_then(|h| h.get(&host)) {
            for (event, f) in leds {
                if let Some(f) = f {
                    boards.subscribe(event, move |data| unsafe { f(data[0], data[1..].as_ptr()) })?;
                }
            }
        }
    }
    if let Some(f) = sym!("led_cam_set", CamFn) {
        io4.on_gpio_changed(move |data| {
            let &[a, b, ..] = data else { return };
            let lamps = [a & 0x20, a & 0x04, b & 0x80, b & 0x40];
            let state = (0..4).filter(|&i| lamps[i] != 0).fold(0, |s, i| s | 1 << i);
            unsafe { f(state) }
        })?;
    }
    if let Some(f) = sym!("led_billboard_set", LedFn) {
        io4.interface.subscribe("io4.unique.changed", move |data| {
            let &[_, _, r1, r2, g1, g2, b1, b2, ..] = data else {
                return;
            };
            unsafe {
                f(0, [r1, g1, b1].as_ptr());
                f(1, [r2, g2, b2].as_ptr());
            }
        })?;
    }

    host.log("attached as mai2io");
    Ok(true)
}
