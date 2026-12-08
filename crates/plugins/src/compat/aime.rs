use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use srs_plugin::abi::{HResult, E_FAIL, S_FALSE, S_OK};
use srs_plugin::builtin::{Card, Nfc, VfdState};
use srs_plugin::{Failed, Handled, Host, Outcome, Pass, Request, Result};

use super::Poller;
use crate::loader::Library;

type UnitFn = unsafe extern "C" fn(u8) -> HResult;
type BytesFn = unsafe extern "C" fn(u8, *const u8, usize) -> HResult;
type GetBytesFn = unsafe extern "C" fn(u8, *mut u8, usize) -> HResult;
type KeyedBytesFn = unsafe extern "C" fn(u8, u8, *const u8, usize) -> HResult;
type GetFelicaFn = unsafe extern "C" fn(u8, *mut u64) -> HResult;
type ReadBlockFn = unsafe extern "C" fn(u8, *const u8, usize, u8, *mut u8, usize) -> HResult;
type TransactFn =
    unsafe extern "C" fn(u8, *const u8, usize, *mut u8, usize, *mut usize) -> HResult;
type SendHexFn = unsafe extern "C" fn(u8, *const u8, usize, *mut u8) -> HResult;
type SetColorFn = unsafe extern "C" fn(u8, u8, u8, u8);
type VfdTextFn = unsafe extern "C" fn(*const u8, usize, *const VfdState);
type VfdStateFn = unsafe extern "C" fn(*const VfdState);

const UNIT: u8 = 0;

fn get_bytes<const N: usize>(f: Option<GetBytesFn>) -> Option<[u8; N]> {
    let mut buf = [0; N];
    (unsafe { f?(UNIT, buf.as_mut_ptr(), N) } == S_OK).then_some(buf)
}

/// For functions that only observe or may veto a command: errors fail it, anything else lets
/// it go on.
fn veto_only(hr: HResult) -> Outcome {
    if hr < 0 {
        Failed(hr)
    } else {
        Pass
    }
}

fn outcome(hr: HResult) -> Outcome {
    match hr {
        S_FALSE => Pass,
        hr if hr < 0 => Failed(hr),
        _ => Handled,
    }
}

pub fn attach(lib: &Library, host: Host) -> Result<bool> {
    macro_rules! sym {
        ($name:literal, $ty:ty) => {
            unsafe { lib.symbol::<$ty>(concat!("aime_io_", $name)) }
        };
    }
    let Some(poll) = sym!("nfc_poll", UnitFn) else {
        return Ok(false);
    };
    let nfc: Nfc = host.plugin("builtin").import()?;
    let device = host.device("nfc")?;

    // Always asked first: some DLLs set up their logging in here.
    if let Some(version) = sym!("get_api_version", unsafe extern "C" fn() -> u16) {
        super::check_version("aimeio", unsafe { version() })?;
    }
    if let Some(init) = sym!("init", unsafe extern "C" fn() -> HResult) {
        super::check_init("aime_io_init", unsafe { init() })?;
    }

    // These DLLs expect one reader function at a time.
    let reader = Arc::new(Mutex::new(()));

    let get_felica = sym!("nfc_get_felica_id", GetFelicaFn);
    let get_aime = sym!("nfc_get_aime_id", GetBytesFn);
    let get_uid = sym!("nfc_get_mifare_uid", GetBytesFn);
    let get_blocks = sym!("nfc_get_mifare_block", GetBytesFn);
    let lock = reader.clone();
    let poller = Poller::new(move || {
        let _guard = lock.lock().unwrap();
        if unsafe { poll(UNIT) } < 0 {
            return None;
        }
        let mut idm = 0u64;
        if get_felica.is_some_and(|f| unsafe { f(UNIT, &mut idm) } == S_OK) {
            let idm = idm.to_be_bytes();
            return Some(Card::Felica { idm, pmm: None });
        }
        if let Some(luid) = get_bytes(get_aime) {
            let uid = get_bytes(get_uid);
            return Some(Card::Aime { luid, uid });
        }
        get_bytes(get_blocks).map(|blocks| Card::Mifare { blocks, uid: None })
    });
    // Whether the card on the reader comes from this DLL.
    let ours = Arc::new(AtomicBool::new(false));
    let has_card = ours.clone();
    device.on_request("poll", move |_| {
        if let Some(card) = poller.next() {
            has_card.store(card.is_some(), Ordering::Relaxed);
            nfc.set_card(card);
        }
        Pass
    })?;

    let on = |command: &str, f: Box<dyn Fn(&mut Request) -> Outcome + Send + Sync>| {
        let lock = reader.clone();
        device.on_request(command, move |cmd| {
            let _guard = lock.lock().unwrap();
            f(cmd)
        })
    };
    for (command, f) in [
        ("radio_on", sym!("nfc_radio_on", UnitFn)),
        ("radio_off", sym!("nfc_radio_off", UnitFn)),
        ("to_update_mode", sym!("nfc_to_update_mode", UnitFn)),
    ] {
        if let Some(f) = f {
            on(command, Box::new(move |_| veto_only(unsafe { f(UNIT) })))?;
        }
    }
    if let Some(f) = sym!("nfc_mifare_set_key", KeyedBytesFn) {
        for (key, command) in [(0, "mifare_set_key_aime"), (1, "mifare_set_key_bana")] {
            let call = move |cmd: &mut Request| {
                veto_only(unsafe { f(UNIT, key, cmd.data.as_ptr(), cmd.data.len()) })
            };
            on(command, Box::new(call))?;
        }
    }
    if let Some(f) = sym!("nfc_send_hex_data", SendHexFn) {
        let call = move |cmd: &mut Request| {
            let mut status = 0;
            let hr = unsafe { f(UNIT, cmd.data.as_ptr(), cmd.data.len(), &mut status) };
            cmd.set_status(status);
            outcome(hr)
        };
        on("send_hex_data", Box::new(call))?;
    }

    // The rest talks to the card itself, so leave it alone if the card is someone else's.
    let on_card = |command: &str, f: Box<dyn Fn(&mut Request) -> Outcome + Send + Sync>| {
        let ours = ours.clone();
        let call = move |cmd: &mut Request| match ours.load(Ordering::Relaxed) {
            true => f(cmd),
            false => Pass,
        };
        on(command, Box::new(call))
    };
    if let Some(f) = sym!("nfc_mifare_select", BytesFn) {
        let call = move |cmd: &mut Request| {
            veto_only(unsafe { f(UNIT, cmd.data.as_ptr(), cmd.data.len()) })
        };
        on_card("mifare_select", Box::new(call))?;
    }
    if let Some(f) = sym!("nfc_mifare_authenticate", KeyedBytesFn) {
        for (key, command) in [(0, "mifare_auth_aime"), (1, "mifare_auth_bana")] {
            let call = move |cmd: &mut Request| {
                veto_only(unsafe { f(UNIT, key, cmd.data.as_ptr(), cmd.data.len()) })
            };
            on_card(command, Box::new(call))?;
        }
    }
    if let Some(f) = sym!("nfc_mifare_read_block", ReadBlockFn) {
        let call = move |cmd: &mut Request| {
            let &[ref uid @ .., block] = cmd.data else {
                return Pass;
            };
            if uid.len() != 4 {
                return Pass;
            }
            let mut data = [0; 16];
            let hr = unsafe { f(UNIT, uid.as_ptr(), 4, block, data.as_mut_ptr(), 16) };
            cmd.reply(&data);
            outcome(hr)
        };
        on_card("mifare_read_block", Box::new(call))?;
    }
    if let Some(f) = sym!("nfc_felica_transact", TransactFn) {
        let call = move |cmd: &mut Request| {
            // 8 bytes of IDm, then the FeliCa packet with its length byte.
            let packet = cmd.data.get(8..).unwrap_or_default();
            if packet.first().is_none_or(|&n| n as usize != packet.len()) {
                return Pass;
            }
            let (mut out, mut n) = (vec![0; cmd.capacity()], 0);
            let (dst, cap) = (out.as_mut_ptr(), out.len());
            let hr = unsafe { f(UNIT, packet.as_ptr(), packet.len(), dst, cap, &mut n) };
            if hr == S_OK && (n == 0 || n > cap) {
                return Failed(E_FAIL);
            }
            cmd.reply(&out[..n.min(cap)]);
            outcome(hr)
        };
        on_card("felica_transact", Box::new(call))?;
    }

    if let Some(f) = sym!("led_set_color", SetColorFn) {
        let lock = reader.clone();
        nfc.on_led_changed(move |r, g, b| {
            let _guard = lock.lock().unwrap();
            unsafe { f(UNIT, r, g, b) }
        })?;
    }
    let (set_text, set_state) = (sym!("vfd_set_text", VfdTextFn), sym!("vfd_set_state", VfdStateFn));
    if set_text.is_some() || set_state.is_some() {
        if let Ok(vfd) = host.plugin("builtin").interface("vfd") {
            vfd.subscribe("text_written", move |data| {
                if let (Some((state, text)), Some(f)) = (VfdState::split_from(data), set_text) {
                    unsafe { f(text.as_ptr(), text.len(), &state) }
                }
            })?;
            vfd.subscribe("state_changed", move |data| {
                if let (Some((state, _)), Some(f)) = (VfdState::split_from(data), set_state) {
                    unsafe { f(&state) }
                }
            })?;
        }
    }

    host.log("attached as aimeio");
    Ok(true)
}
