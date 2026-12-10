use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use srs_plugin::abi::{HResult, S_OK};
use srs_plugin::builtin::{Card, Nfc, VfdState};
use srs_plugin::{Host, OptionalHandle, Result, TypedService};

use crate::loader::Library;

const POLL_RETRY: Duration = Duration::from_millis(50);

type UnitFn = unsafe extern "C" fn(u8) -> HResult;
type GetBytesFn = unsafe extern "C" fn(u8, *mut u8, usize) -> HResult;
type GetFelicaFn = unsafe extern "C" fn(u8, *mut u64) -> HResult;
type SetColorFn = unsafe extern "C" fn(u8, u8, u8, u8);
type VfdTextFn = unsafe extern "C" fn(*const u8, usize, *const VfdState);
type VfdStateFn = unsafe extern "C" fn(*const VfdState);

const UNIT: u8 = 0;

fn get_bytes<const N: usize>(f: Option<GetBytesFn>) -> Option<[u8; N]> {
    let mut buf = [0; N];
    (unsafe { f?(UNIT, buf.as_mut_ptr(), N) } == S_OK).then_some(buf)
}

pub fn attach(
    lib: &Library,
    host: Host,
    nfc_handle: TypedService<Nfc>,
    vfd_handle: Option<OptionalHandle>,
) -> Result<bool> {
    macro_rules! sym {
        ($name:literal, $ty:ty) => {
            unsafe { lib.symbol::<$ty>(concat!("aime_io_", $name)) }
        };
    }
    let Some(poll) = sym!("nfc_poll", UnitFn) else {
        return Ok(false);
    };
    let nfc = nfc_handle.get(&host)?;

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
    let radio_on = sym!("nfc_radio_on", UnitFn);
    let radio_off = sym!("nfc_radio_off", UnitFn);
    let my_id = host.id();

    enum PollMsg {
        Polling(bool),
        CardRead,
    }

    let (tx, rx) = mpsc::channel();
    let tx_poll = tx.clone();
    nfc.on_polling_changed(move |polling| {
        let _ = tx_poll.send(PollMsg::Polling(polling));
    })?;

    nfc.on_card_read(move |ev| {
        if ev.source == my_id {
            let _ = tx.send(PollMsg::CardRead);
        }
    })?;

    let lock = reader.clone();
    // Runs on a worker thread: polls immediately on START_POLLING (within the ~300ms window
    // before CARD_DETECT), retries while polling with no card so cards tapped later are noticed,
    // and re-polls after CARD_DETECT reads our card so one-shot/removed cards clear cleanly.
    std::thread::Builder::new()
        .name("legacy-aime-poll".into())
        .spawn(move || {
            let poll_once = || {
                let _guard = lock.lock().unwrap();
                if unsafe { poll(UNIT) } < 0 {
                    return None;
                }
                let mut idm = 0u64;
                if get_felica.is_some_and(|f| unsafe { f(UNIT, &mut idm) } == S_OK) {
                    Some(Card::felica(idm.to_be_bytes(), None))
                } else if let Some(luid) = get_bytes(get_aime) {
                    let uid = get_bytes::<4>(get_uid);
                    Some(Card::aime_with_uid(luid, uid.as_ref().map_or(&[], |u| u.as_slice())))
                } else {
                    get_bytes::<32>(get_blocks).map(|blocks| Card::mifare_blocks(&[], blocks))
                }
            };

            let mut polling = false;
            let mut active: Option<Card> = None;
            loop {
                let msg = if polling && active.is_none() {
                    match rx.recv_timeout(POLL_RETRY) {
                        Ok(msg) => Some(msg),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                } else {
                    match rx.recv() {
                        Ok(msg) => Some(msg),
                        Err(_) => return,
                    }
                };

                match msg {
                    Some(PollMsg::Polling(false)) => {
                        polling = false;
                        if let Some(f) = radio_off {
                            let _guard = lock.lock().unwrap();
                            unsafe { _ = f(UNIT) };
                        }
                        if active.take().is_some() {
                            nfc.release_card();
                        }
                        continue;
                    }
                    Some(PollMsg::Polling(true)) => {
                        polling = true;
                        if let Some(f) = radio_on {
                            let _guard = lock.lock().unwrap();
                            unsafe { _ = f(UNIT) };
                        }
                    }
                    Some(PollMsg::CardRead) if !polling => continue,
                    Some(PollMsg::CardRead) | None => {}
                }

                let next = poll_once();
                if next != active {
                    active = next;
                    nfc.set_card(active);
                }
            }
        })?;

    if let Some(f) = sym!("led_set_color", SetColorFn) {
        let lock = reader.clone();
        nfc.on_led_changed(move |r, g, b| {
            let _guard = lock.lock().unwrap();
            unsafe { f(UNIT, r, g, b) }
        })?;
    }
    let (set_text, set_state) = (sym!("vfd_set_text", VfdTextFn), sym!("vfd_set_state", VfdStateFn));
    if set_text.is_some() || set_state.is_some() {
        if let Some(vfd) = vfd_handle.and_then(|h| h.get(&host)) {
            vfd.subscribe("vfd.text.written", move |data| {
                if let (Some((state, text)), Some(f)) = (VfdState::split_from(data), set_text) {
                    unsafe { f(text.as_ptr(), text.len(), &state) }
                }
            })?;
            vfd.subscribe("vfd.state.changed", move |data| {
                if let (Some((state, _)), Some(f)) = (VfdState::split_from(data), set_state) {
                    unsafe { f(&state) }
                }
            })?;
        }
    }

    host.log("attached as aimeio");
    Ok(true)
}
