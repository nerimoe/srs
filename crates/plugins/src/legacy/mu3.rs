//! `mu3io` DLLs of O.N.G.E.K.I.: buttons, menu, side and lever.

use std::time::Duration;

use srs_plugin::abi::HResult;
use srs_plugin::builtin::{Button, Io4};
use srs_plugin::games::Mu3;
use srs_plugin::{Ctx, Error, Result};

use crate::loader::Library;

type InitFn = unsafe extern "C" fn() -> HResult;
type OpButtonsFn = unsafe extern "C" fn(*mut u8);
type GameButtonsFn = unsafe extern "C" fn(*mut u8, *mut u8);
type LeverFn = unsafe extern "C" fn(*mut i16);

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
pub fn attach(lib: &Library, ctx: Ctx) -> Result<()> {
    macro_rules! sym {
        ($name:literal, $ty:ty) => {
            unsafe { lib.symbol::<$ty>(concat!("mu3_io_", $name)) }
        };
    }
    let Some(poll) = sym!("poll", InitFn) else {
        return Err(Error("mu3_io_poll is missing".into()));
    };
    if let Some(version) = sym!("get_api_version", unsafe extern "C" fn() -> u16) {
        super::check_version("mu3io", unsafe { version() })?;
    }
    if let Some(init) = sym!("init", InitFn) {
        super::check_init("mu3_io_init", unsafe { init() })?;
    }

    let get_op = sym!("get_opbtns", OpButtonsFn);
    let get_game = sym!("get_gamebtns", GameButtonsFn);
    let get_lever = sym!("get_lever", LeverFn);
    ctx.when(move |ctx, (io4, mu3): (Io4, Mu3)| {
        let op = [io4.test()?, io4.service()?];
        let (left, right, lever) = (side(&mu3, "left")?, side(&mu3, "right")?, mu3.lever()?);
        ctx.spawn("poll", move |stop| {
            let mut last = None;
            while stop.sleep(Duration::from_millis(2)) {
                if unsafe { poll() } < 0 {
                    continue;
                }
                let (mut now_op, mut now_left, mut now_right, mut now_lever) =
                    (0u8, 0u8, 0u8, 0i16);
                unsafe {
                    if let Some(f) = get_op {
                        f(&mut now_op);
                    }
                    if let Some(f) = get_game {
                        f(&mut now_left, &mut now_right);
                    }
                    if let Some(f) = get_lever {
                        f(&mut now_lever);
                    }
                }
                let now = (now_op, now_left, now_right, now_lever);
                if last == Some(now) {
                    continue;
                }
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
                if get_lever.is_some() {
                    lever.set(now_lever);
                }
            }
        })
    })?;

    ctx.log("attached as mu3io");
    Ok(())
}
