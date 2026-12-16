use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dllhost::Arg;
use srs_plugin::builtin::{Card, Nfc, VfdState};
use srs_plugin::{Ctx, Result};

use super::Io;

const POLL_RETRY: Duration = Duration::from_millis(50);

const UNIT: u32 = 0;
const S_OK: u32 = 0;

/// What a function that fills in `N` bytes for the reader gives, if it says it did.
fn get_bytes<const N: usize>(io: &Io, function: &str) -> Option<[u8; N]> {
    let mut buf = [0; N];
    let args = &mut [Arg::Int(UNIT), Arg::Out(&mut buf), Arg::Int(N as u32)];
    (io.call(function, args)? == S_OK).then_some(buf)
}

pub fn attach(io: Io, ctx: Ctx) -> Result<()> {
    io.start("nfc_poll", "init")?;

    // These DLLs expect one reader function at a time.
    let reader = Arc::new(Mutex::new(()));

    enum PollMsg {
        Polling(bool),
        CardRead,
    }

    let nfc_io = io.clone();
    ctx.when(move |ctx, nfc: Nfc| {
        let (io, led_io) = (nfc_io.clone(), nfc_io.clone());
        let my_id = ctx.id();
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
        let poll_nfc = nfc.clone();
        // Runs on a worker thread: polls immediately on START_POLLING (within the ~300ms window
        // before CARD_DETECT), retries while polling with no card so cards tapped later are noticed,
        // and re-polls after CARD_DETECT reads our card so one-shot/removed cards clear cleanly.
        ctx.spawn("poll", move |stop| {
            let poll_once = || {
                let _guard = lock.lock().unwrap();
                if io.hr("nfc_poll", &mut [Arg::Int(UNIT)]).is_none_or(|hr| hr < 0) {
                    return None;
                }
                let mut idm = [0u8; 8];
                let felica = &mut [Arg::Int(UNIT), Arg::Out(&mut idm)];
                if io.call("nfc_get_felica_id", felica) == Some(S_OK) {
                    Some(Card::felica(u64::from_le_bytes(idm).to_be_bytes(), None))
                } else if let Some(luid) = get_bytes(&io, "nfc_get_aime_id") {
                    let uid = get_bytes::<4>(&io, "nfc_get_mifare_uid");
                    Some(Card::aime_with_uid(luid, uid.as_ref().map_or(&[], |u| u.as_slice())))
                } else {
                    let blocks = get_bytes::<32>(&io, "nfc_get_mifare_block");
                    blocks.map(|blocks| Card::mifare_blocks(&[], blocks))
                }
            };

            let mut polling = false;
            let mut active: Option<Card> = None;
            let mut card_writer: Option<srs_plugin::State> = None;
            loop {
                let msg = match rx.recv_timeout(POLL_RETRY) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                if stop.is_set() {
                    return;
                }
                // Only look for new cards while there is none.
                if msg.is_none() && !(polling && active.is_none()) {
                    continue;
                }

                match msg {
                    Some(PollMsg::Polling(false)) => {
                        polling = false;
                        let _guard = lock.lock().unwrap();
                        io.call("nfc_radio_off", &mut [Arg::Int(UNIT)]);
                        drop(_guard);
                        if active.take().is_some() {
                            card_writer.take();
                        }
                        continue;
                    }
                    Some(PollMsg::Polling(true)) => {
                        polling = true;
                        let _guard = lock.lock().unwrap();
                        io.call("nfc_radio_on", &mut [Arg::Int(UNIT)]);
                    }
                    Some(PollMsg::CardRead) if !polling => continue,
                    Some(PollMsg::CardRead) | None => {}
                }

                let next = poll_once();
                if next != active {
                    active = next;
                    match active {
                        Some(card) => {
                            if card_writer.is_none() {
                                card_writer = poll_nfc.state_as("card", "aimeio").ok();
                            }
                            if let Some(writer) = &card_writer {
                                writer.set(&card.to_bytes());
                            }
                        }
                        None => {
                            card_writer.take();
                        }
                    }
                }
            }
        })?;

        if led_io.has("led_set_color") {
            let (io, lock) = (led_io.clone(), reader.clone());
            nfc.on_led_changed(move |r, g, b| {
                let _guard = lock.lock().unwrap();
                let rgb = [r, g, b].map(u32::from);
                let args =
                    &mut [Arg::Int(UNIT), Arg::Int(rgb[0]), Arg::Int(rgb[1]), Arg::Int(rgb[2])];
                io.call("led_set_color", args);
            })?;
        }
        Ok(())
    })?;
    if io.has("vfd_set_text") || io.has("vfd_set_state") {
        ctx.when_service("vfd", move |_, vfd| {
            let text_io = io.clone();
            vfd.state("vfd.text.written")?.subscribe(false, move |u| {
                let Some(data) = u.data else { return };
                if let Some((state, text)) = VfdState::split_from(data) {
                    let args = &mut [
                        Arg::In(text),
                        Arg::Int(text.len() as u32),
                        Arg::In(state.as_bytes()),
                    ];
                    text_io.call("vfd_set_text", args);
                }
            })?;
            let io = io.clone();
            vfd.state("vfd.state.changed")?.subscribe(false, move |u| {
                let Some(data) = u.data else { return };
                if let Some((state, _)) = VfdState::split_from(data) {
                    io.call("vfd_set_state", &mut [Arg::In(state.as_bytes())]);
                }
            })?;
            Ok(())
        })?;
    }

    ctx.log("attached as aimeio");
    Ok(())
}
