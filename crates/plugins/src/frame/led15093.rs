//! The 837-15093 LED boards of CHUNITHM. They frame like 837-15070, but have commands of their
//! own, and answer from the address they were spoken to on.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use srs_plugin::command::Dispatcher;
use srs_plugin::device::RawDevice;
use winhook::dprintf;

use super::led15070::{decode_frame, encode_frame, FRAME_SYNC};

const STATUS_OK: u8 = 0x01;
const REPORT_OK: u8 = 0x01;
/// Where a board is until the game gives it another address.
const BOARD_ADDR: u8 = 0x02;
/// The length byte also counts status, opcode and report.
const MAX_REPLY: usize = 252;

const OP_RESET: u8 = 0x10;
const OP_SET_DISABLE_RESPONSE: u8 = 0x14;
const OP_SET_ID: u8 = 0x18;

pub const COMMANDS: &[(u32, &str)] = &[
    (0x10, "reset"),
    (0x11, "set_timeout"),
    (0x14, "set_disable_response"),
    (0x18, "set_id"),
    (0x19, "clear_id"),
    (0x3F, "set_max_bright"),
    (0x80, "update_led"),
    (0x81, "set_led"),
    (0x82, "set_imm_led"),
    (0x83, "set_fade_led"),
    (0x84, "set_fade_level"),
    (0x85, "set_fade_shift"),
    (0x86, "set_auto_shift"),
    (0xF0, "get_board_info"),
    (0xF1, "get_board_status"),
    (0xF2, "get_fw_sum"),
    (0xF3, "get_protocol_ver"),
    (0xFD, "set_bootmode"),
    (0xFE, "fw_update"),
];

/// Commands that the board answers only while it has not been told to keep quiet.
fn can_be_quiet(opcode: u8) -> bool {
    matches!(opcode, 0x3F | 0x80..=0x86)
}

pub struct Board {
    commands: Dispatcher,
    unit: u32,
    /// Whether the board answers commands about lights. It is told so with `set_disable_response`,
    /// and says what it now does in its answer, which is what counts here.
    responds: AtomicBool,
    addr: AtomicU8,
    received: Mutex<Vec<u8>>,
    readable: Mutex<VecDeque<u8>>,
}

impl Board {
    pub fn new(commands: Dispatcher, unit: u32) -> Self {
        Self {
            commands,
            unit,
            responds: AtomicBool::new(true),
            addr: AtomicU8::new(BOARD_ADDR),
            received: Mutex::new(Vec::new()),
            readable: Mutex::new(VecDeque::new()),
        }
    }

    pub fn process(&self, received: &mut Vec<u8>) -> Vec<u8> {
        let mut tx = Vec::new();
        loop {
            match decode_frame(received) {
                Ok(Some(frame)) => self.run(&frame, &mut tx),
                Ok(None) => return tx,
                Err(hr) => dprintf!("LED 15093: Deframe error 0x{:08x}\n", hr as u32),
            }
        }
    }

    fn run(&self, frame: &[u8], tx: &mut Vec<u8>) {
        let [_, dest, src, _, opcode, payload @ .., _] = frame else {
            return;
        };
        let preset_reply = !can_be_quiet(*opcode) || self.responds.load(Ordering::Relaxed);
        let mut out = [0u8; MAX_REPLY];
        let answer = self.commands.dispatch(
            self.unit,
            *opcode as u32,
            payload,
            &mut out,
            STATUS_OK as u32,
            preset_reply,
        );
        match (*opcode, payload) {
            (OP_RESET, _) => self.responds.store(true, Ordering::Relaxed),
            (OP_SET_DISABLE_RESPONSE, _) if answer.answered && answer.len > 0 => {
                self.responds.store(out[0] == 0, Ordering::Relaxed)
            }
            (OP_SET_ID, [id @ 1..=8, ..]) => self.addr.store(*id, Ordering::Relaxed),
            _ => {}
        }
        if !answer.answered {
            dprintf!("LED 15093: Unhandled command {opcode:02x}\n");
        } else if answer.reply {
            // Spoken to on all addresses, it answers from its own.
            let from = if *dest == 0 { self.addr.load(Ordering::Relaxed) } else { *dest };
            let len = 3 + answer.len as u8;
            let mut body = vec![FRAME_SYNC, *src, from, len];
            body.extend([answer.status as u8, *opcode, REPORT_OK]);
            body.extend(&out[..answer.len]);
            encode_frame(tx, &body);
        }
    }
}

impl RawDevice for Board {
    fn on_open(&self) -> HRESULT {
        self.received.lock().unwrap().clear();
        self.readable.lock().unwrap().clear();
        self.commands.opened(self.unit, true);
        S_OK
    }

    fn on_close(&self) {
        self.commands.opened(self.unit, false);
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        let tx = {
            let mut received = self.received.lock().unwrap();
            received.extend_from_slice(data);
            self.process(&mut received)
        };
        if !tx.is_empty() {
            self.readable.lock().unwrap().extend(tx);
        }
        S_OK
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut readable = self.readable.lock().unwrap();
        let n = readable.len().min(out.len());
        for slot in &mut out[..n] {
            *slot = readable.pop_front().unwrap();
        }
        Ok(n)
    }
}

/// A request as the game sends it, for tests.
#[cfg(test)]
pub fn request(dest: u8, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = vec![FRAME_SYNC, dest, 0x01, payload.len() as u8 + 1, opcode];
    body.extend(payload);
    let mut wire = Vec::new();
    encode_frame(&mut wire, &body);
    wire
}

/// The frame of an answer, unescaped, for tests.
#[cfg(test)]
pub fn answer(wire: &mut Vec<u8>) -> Vec<u8> {
    decode_frame(wire).unwrap().expect("an answer")
}

#[cfg(test)]
mod tests {
    use super::*;
    use srs_plugin::command::Commands;
    use srs_plugin::Flow;

    fn board() -> (crate::host::test::TestBus, Board) {
        let t = crate::host::test::TestBus::new("", "");
        let (_, ctx) = t.plugin_with("frame", &["frame"], &[]);
        let board = Board::new(Dispatcher::provide(ctx, "frame", COMMANDS).unwrap(), 0);
        let (_, ctx) = t.plugin_with("handler", &[], &["frame"]);
        let commands = Commands::new(ctx.service("frame").unwrap()).unwrap();
        commands
            .claim(|cmd| match cmd.opcode {
                // Says whether it keeps quiet now, as the board does.
                0x14 => {
                    let quiet = cmd.data.first().copied().unwrap_or(0);
                    cmd.reply(&[quiet]);
                    Flow::Stop
                }
                0x10 | 0x18 | 0x82 | 0xF1 => Flow::Stop,
                _ => Flow::Continue,
            })
            .unwrap();
        (t, board)
    }

    #[test]
    fn answers_from_its_address_and_keeps_quiet_when_told() {
        let (_t, board) = board();
        let reply = answer(&mut board.process(&mut request(0x02, 0xF1, &[])));
        assert_eq!(reply[1..7], [0x01, 0x02, 3, STATUS_OK, 0xF1, REPORT_OK]);

        assert!(!board.process(&mut request(0x02, 0x82, &[1, 2, 3])).is_empty());
        board.process(&mut request(0x02, 0x14, &[1]));
        assert!(board.process(&mut request(0x02, 0x82, &[1, 2, 3])).is_empty());
        // Status is not about lights, so it is still answered.
        assert!(!board.process(&mut request(0x02, 0xF1, &[])).is_empty());
        board.process(&mut request(0x02, 0x10, &[0xD9]));
        assert!(!board.process(&mut request(0x02, 0x82, &[1, 2, 3])).is_empty());

        board.process(&mut request(0x00, 0x18, &[5]));
        let reply = answer(&mut board.process(&mut request(0x00, 0x10, &[0xD9])));
        assert_eq!(reply[2], 5);
    }
}
