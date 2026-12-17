use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bus::{ChecksumKind, EscapeMode, FramingMode, WireFraming};
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{ERROR_CRC, S_OK};

use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorSpec, RawDevice};
use srs_plugin::Result as PluginResult;
use winhook::{dprintf, hr_from_win32};

use super::mirror::{follow, Mirrored, Mirrors};

pub(super) const FRAME_SYNC: u8 = 0xE0;

pub(super) const FRAMING: WireFraming = WireFraming {
    mode: FramingMode::Delimited,
    sync: FRAME_SYNC,
    escape: EscapeMode::Sub,
    esc: 0xD0,
    esc_arg: 1,
    include_sync: true,
    len_offset: 3,
    len_bias: 4,
    min_body_len: 4,
    checksum: ChecksumKind::Sum,
    checksum_start: 1,
};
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

/// Takes the next complete frame off `src`, unescaped and without checksum. After an error,
/// try again. The boards of 837-15093 frame the same way.
pub(super) fn decode_frame(src: &mut Vec<u8>) -> Result<Option<Vec<u8>>, HRESULT> {
    FRAMING.take_frame(src).map_err(|()| hr_from_win32(ERROR_CRC))
}

pub(super) fn encode_frame(dest: &mut Vec<u8>, body: &[u8]) {
    let _ = FRAMING.encode_vec(body, dest);
}

/// Opcode and payload of a request, as `decode_frame` returns it.
fn split(frame: &[u8]) -> Option<(u8, &[u8])> {
    let [_, _, _, _, opcode, payload @ ..] = frame else {
        return None;
    };
    Some((*opcode, payload))
}

/// The body of the answer to `opcode`, as the board makes it.
fn reply_body(opcode: u8, status: u8, payload: &[u8]) -> Vec<u8> {
    let mut body =
        vec![FRAME_SYNC, HOST_ADDR, BOARD_ADDR, 3 + payload.len() as u8, status, opcode, REPORT_OK];
    body.extend(payload);
    body
}

/// Commands the board only acknowledges after a reset or `ack_on`.
fn ack_is_optional(opcode: u8) -> bool {
    matches!(opcode, 0x28 | 0x30..=0x3C | 0x3E | 0x3F)
}

pub struct Board {
    commands: Dispatcher,
    unit: u32,
    acks: AtomicBool,
    mirrors: Mirrors,
    received: Mutex<Vec<u8>>,
    readable: Mutex<VecDeque<u8>>,
}

impl Board {
    #[cfg(test)]
    pub fn new(commands: Dispatcher, unit: u32) -> Self {
        let mirrors = Mirrors::detached(&commands);
        Self {
            commands,
            unit,
            acks: AtomicBool::new(false),
            mirrors,
            received: Mutex::new(Vec::new()),
            readable: Mutex::new(VecDeque::new()),
        }
    }

    pub fn attach(commands: Dispatcher, device: Device, unit: u32) -> PluginResult<Arc<Self>> {
        const RANGES: [(&str, u8, u8); 5] = [
            ("set_input", 0x28, 0xFF),
            ("led_30_37", 0x30, 0xF8),
            ("led_38_3b", 0x38, 0xFC),
            ("led_3c", 0x3C, 0xFF),
            ("led_3e_3f", 0x3E, 0xFE),
        ];
        let mirrors = Mirrors::new(&commands, &format!("u{unit}."), &RANGES.map(|r| r.0))?;
        let framing = super::sdk_framing(FRAMING);
        let specs = RANGES.map(|(name, op, op_mask)| {
            let spec = MirrorSpec::write_behind(
                framing,
                &[FRAME_SYNC, 0, 0, 0, op],
                &[0xFF, 0, 0, 0, op_mask],
            );
            (name, spec.with_patch(4, 5, 1))
        });
        mirrors.bind(&device, &specs)?;
        let board = Arc::new(Self {
            commands: commands.clone(),
            unit,
            acks: AtomicBool::new(false),
            mirrors,
            received: Mutex::new(Vec::new()),
            readable: Mutex::new(VecDeque::new()),
        });
        follow(&commands, &board)?;
        Ok(board)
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
        let Some((opcode, payload)) = split(frame) else {
            return;
        };
        let preset_reply = !ack_is_optional(opcode) || self.acks.load(Ordering::Relaxed);
        let mut out = [0u8; MAX_REPLY];
        let answer = self.commands.dispatch(
            self.unit,
            opcode as u32,
            payload,
            &mut out,
            STATUS_OK as u32,
            preset_reply,
        );
        match opcode {
            OP_RESET | OP_ACK_ON => {
                self.acks.store(true, Ordering::Relaxed);
                self.sync_mirrors();
            }
            OP_ACK_OFF => {
                self.acks.store(false, Ordering::Relaxed);
                self.sync_mirrors();
            }
            _ => {}
        }
        if !answer.answered {
            dprintf!("LED 15070: Unhandled command {opcode:02x}\n");
        } else if answer.reply {
            encode_frame(tx, &reply_body(opcode, answer.status as u8, &out[..answer.len]));
        }
    }

    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        let mut received = self.received.lock().unwrap();
        received.extend_from_slice(data);
        loop {
            match decode_frame(&mut received) {
                Ok(Some(frame)) => {
                    let Some((opcode, payload)) = split(&frame) else {
                        continue;
                    };
                    let preset_reply =
                        !ack_is_optional(opcode) || self.acks.load(Ordering::Relaxed);
                    let mut out = [0u8; MAX_REPLY];
                    let _ = self.commands.dispatch_mirror_build(
                        self.unit,
                        0,
                        opcode as u32,
                        payload,
                        &mut out,
                        STATUS_OK as u32,
                        preset_reply,
                    );
                }
                Ok(None) => break,
                Err(hr) => dprintf!("LED 15070: Deframe error 0x{:08x}\n", hr as u32),
            }
        }
        S_OK
    }
}

impl Mirrored for Board {
    fn mirrors(&self) -> &Mirrors {
        &self.mirrors
    }

    fn publish(&self) {
        match self.acks.load(Ordering::Acquire) {
            true => self.mirrors.set_all(&reply_body(0, STATUS_OK, &[])),
            false => self.mirrors.set_all(&[]),
        }
    }

    fn recorded(&self, event: &MirrorEvent<'_>) {
        let Some((opcode, payload)) = split(event.req).filter(|_| event.write_behind) else {
            return;
        };
        let status = event.reply.get(4).copied().unwrap_or(STATUS_OK) as u32;
        self.mirrors.record(self.unit, 0, opcode as u32, payload, &[], status);
    }
}

impl RawDevice for Board {
    fn on_open(&self) -> HRESULT {
        self.received.lock().unwrap().clear();
        self.readable.lock().unwrap().clear();
        self.commands.opened(self.unit, true);
        self.sync_mirrors();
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

    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        Board::on_write_behind(self, data)
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut readable = self.readable.lock().unwrap();
        let n = readable.len().min(out.len());
        for slot in &mut out[..n] {
            *slot = readable.pop_front().unwrap();
        }
        Ok(n)
    }

    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        self.recorded(event);
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.overflowed(delta, total);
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
