use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{ERROR_CRC, S_OK};

use srs_plugin::command::Dispatcher;
use srs_plugin::device::RawDevice;
use winhook::{dprintf, hr_from_win32};

pub(super) const FRAME_SYNC: u8 = 0xE0;
const FRAME_ESC: u8 = 0xD0;
const HOST_ADDR: u8 = 0x01;
const BOARD_ADDR: u8 = 0x11;
const STATUS_OK: u8 = 0x01;
const REPORT_OK: u8 = 0x01;
/// The length byte also counts status, opcode and report.
const MAX_REPLY: usize = 252;

const OP_RESET: u8 = 0x10;
const OP_ACK_ON: u8 = 0x7D;
const OP_ACK_OFF: u8 = 0x7E;

pub const COMMANDS: &[(u32, &str)] = &[
    (0x10, "reset"),
    (0x28, "set_input"),
    (0x30, "set_normal_12bit"),
    (0x31, "set_normal_8bit"),
    (0x32, "set_multi_flash_8bit"),
    (0x33, "set_multi_fade_8bit"),
    (0x34, "set_palette_7_normal_led"),
    (0x35, "set_palette_6_flash_led"),
    (0x36, "set_15dc_out"),
    (0x37, "set_15gs_out"),
    (0x38, "set_psc_max"),
    (0x39, "set_fet"),
    (0x3A, "set_gs_palette"),
    (0x3B, "dc_update"),
    (0x3C, "gs_update"),
    (0x3E, "rotate"),
    (0x3F, "set_dc_data"),
    (0x7B, "eeprom_write"),
    (0x7C, "eeprom_read"),
    (0x7D, "ack_on"),
    (0x7E, "ack_off"),
    (0xF0, "get_board_info"),
    (0xF1, "get_board_status"),
    (0xF2, "get_fw_sum"),
    (0xF3, "get_protocol_ver"),
    (0xFD, "to_boot_mode"),
    (0xFE, "fw_update"),
];

/// Takes the next complete frame off `src`, unescaped. After an error, try again. The boards of
/// 837-15093 frame the same way.
pub(super) fn decode_frame(src: &mut Vec<u8>) -> Result<Option<Vec<u8>>, HRESULT> {
    if let Some(pos) = src.iter().position(|&b| b == FRAME_SYNC) {
        if pos > 0 {
            src.drain(..pos);
        }
    } else {
        src.clear();
        return Ok(None);
    }

    let mut out = Vec::with_capacity(64);
    let mut escape = false;

    for (idx, &byte) in src.iter().enumerate() {
        let consumed = idx + 1;
        if idx == 0 {
            out.push(byte);
        } else if byte == FRAME_SYNC {
            src.drain(..idx);
            return Err(hr_from_win32(ERROR_CRC));
        } else if byte == FRAME_ESC {
            escape = true;
            continue;
        } else if escape {
            out.push(byte.wrapping_add(1));
            escape = false;
        } else {
            out.push(byte);
        }

        if out.len() >= 4 {
            let payload_len = out[3] as usize;
            let expected_total = payload_len + 5;
            if out.len() == expected_total {
                let sum: u8 = out[1..out.len() - 1].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
                src.drain(..consumed);
                if sum != *out.last().unwrap() {
                    return Err(hr_from_win32(ERROR_CRC));
                }
                return Ok(Some(out));
            }
        }
    }

    Ok(None)
}

pub(super) fn encode_frame(dest: &mut Vec<u8>, body: &[u8]) {
    debug_assert!(body.len() >= 4 && body[0] == FRAME_SYNC);
    dest.push(FRAME_SYNC);
    let mut checksum = 0u8;
    for &b in &body[1..] {
        checksum = checksum.wrapping_add(b);
        push_escaped(dest, b);
    }
    push_escaped(dest, checksum);
}

fn push_escaped(dest: &mut Vec<u8>, byte: u8) {
    if byte == FRAME_SYNC || byte == FRAME_ESC {
        dest.push(FRAME_ESC);
        dest.push(byte.wrapping_sub(1));
    } else {
        dest.push(byte);
    }
}

/// Commands the board only acknowledges after a reset or `ack_on`.
fn ack_is_optional(opcode: u8) -> bool {
    matches!(opcode, 0x28 | 0x30..=0x3C | 0x3E | 0x3F)
}

pub struct Board {
    commands: Dispatcher,
    unit: u32,
    acks: AtomicBool,
    received: Mutex<Vec<u8>>,
    readable: Mutex<VecDeque<u8>>,
}

impl Board {
    pub fn new(commands: Dispatcher, unit: u32) -> Self {
        Self {
            commands,
            unit,
            acks: AtomicBool::new(false),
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
                Err(hr) => dprintf!("LED 15070: Deframe error 0x{:08x}\n", hr as u32),
            }
        }
    }

    fn run(&self, frame: &[u8], tx: &mut Vec<u8>) {
        let [_, _, _, _, opcode, payload @ .., _] = frame else {
            return;
        };
        let preset_reply = !ack_is_optional(*opcode) || self.acks.load(Ordering::Relaxed);
        let mut out = [0u8; MAX_REPLY];
        let answer = self.commands.dispatch(
            self.unit,
            *opcode as u32,
            payload,
            &mut out,
            STATUS_OK as u32,
            preset_reply,
        );
        match *opcode {
            OP_RESET | OP_ACK_ON => self.acks.store(true, Ordering::Relaxed),
            OP_ACK_OFF => self.acks.store(false, Ordering::Relaxed),
            _ => {}
        }
        if !answer.answered {
            dprintf!("LED 15070: Unhandled command {opcode:02x}\n");
        } else if answer.reply {
            let len = 3 + answer.len as u8;
            let mut body = vec![FRAME_SYNC, HOST_ADDR, BOARD_ADDR, len];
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
pub fn request(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = vec![FRAME_SYNC, BOARD_ADDR, HOST_ADDR, payload.len() as u8 + 1, opcode];
    body.extend(payload);
    let mut wire = Vec::new();
    encode_frame(&mut wire, &body);
    wire
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_with_escape_bytes() {
        let raw = [FRAME_SYNC, 0x11, 0x01, 0x02, 0xD0, 0xE0];
        let mut wire = Vec::new();
        encode_frame(&mut wire, &raw);
        let decoded = decode_frame(&mut wire).unwrap().unwrap();
        assert_eq!(&decoded[..raw.len()], raw);
        assert!(wire.is_empty());
    }

    #[test]
    fn acks_start_after_reset_and_bad_frames_do_not_stall() {
        let t = crate::host::test::TestBus::new("", "");
        let (_, ctx) = t.plugin_with("frame", &["frame"], &[]);
        let board = Board::new(Dispatcher::provide(ctx, "frame", COMMANDS).unwrap(), 0);
        let (_, ctx) = t.plugin_with("handler", &[], &["frame"]);
        let commands = srs_plugin::command::Commands::new(ctx.service("frame").unwrap()).unwrap();
        commands
            .claim(|cmd| match cmd.opcode {
                0x10 | 0x31 | 0xF1 => srs_plugin::Flow::Stop,
                _ => srs_plugin::Flow::Continue,
            })
            .unwrap();
        assert!(board.process(&mut request(0x31, &[0, 1, 2, 3])).is_empty());
        assert!(!board.process(&mut request(0x10, &[])).is_empty());
        assert!(!board.process(&mut request(0x31, &[0, 1, 2, 3])).is_empty());
        assert!(board.process(&mut request(0x77, &[])).is_empty());

        let mut wire = request(0xF1, &[]);
        *wire.last_mut().unwrap() ^= 1;
        wire.extend(request(0xF1, &[]));
        let mut reply = board.process(&mut wire);
        let reply = decode_frame(&mut reply).unwrap().unwrap();
        assert_eq!(reply[4..7], [STATUS_OK, 0xF1, REPORT_OK]);
    }
}
