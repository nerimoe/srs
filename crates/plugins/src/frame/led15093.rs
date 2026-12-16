//! The 837-15093 LED boards of CHUNITHM. They frame like 837-15070, but have commands of their
//! own, and answer from the address they were spoken to on.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorSpec, RawDevice};
use srs_plugin::{Result as PluginResult, State};
use winhook::dprintf;

use super::led15070::{decode_frame, encode_frame, FRAME_SYNC, FRAMING};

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
    snapshot_enabled: AtomicBool,
    device: Option<Device>,
    wb_states: Mutex<Vec<(&'static str, bool, u8, u8, State)>>,
    received: Mutex<Vec<u8>>,
    readable: Mutex<VecDeque<u8>>,
}

/// Claimable LED15093 raw device backed by a shared [`Board`].
pub struct RawBoard(Arc<Board>);

impl RawDevice for RawBoard {
    fn on_open(&self) -> HRESULT {
        self.0.on_open()
    }
    fn on_close(&self) {
        self.0.on_close()
    }
    fn on_write(&self, data: &[u8]) -> HRESULT {
        self.0.on_write(data)
    }
    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        self.0.on_write_behind(data)
    }
    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        self.0.on_read(out)
    }
    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        self.0.on_mirror_event(event);
    }
    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.0.on_mirror_overflow(delta, total);
    }
}

impl Board {
    #[cfg(test)]
    pub fn new(commands: Dispatcher, unit: u32) -> Self {
        Self {
            commands,
            unit,
            responds: AtomicBool::new(true),
            addr: AtomicU8::new(BOARD_ADDR),
            snapshot_enabled: AtomicBool::new(false),
            device: None,
            wb_states: Mutex::default(),
            received: Mutex::new(Vec::new()),
            readable: Mutex::new(VecDeque::new()),
        }
    }

    pub fn attach(commands: Dispatcher, device: Device, unit: u32) -> PluginResult<RawBoard> {
        let defs: [(&'static str, bool, u8, u8); 6] = [
            ("u_3f", false, 0x3F, 0xFF),
            ("u_80_83", false, 0x80, 0xFC),
            ("u_84_85", false, 0x84, 0xFE),
            ("b_3f", true, 0x3F, 0xFF),
            ("b_80_83", true, 0x80, 0xFC),
            ("b_84_85", true, 0x84, 0xFE),
        ];
        let mut states = Vec::with_capacity(defs.len());
        for (name, broadcast, op, mask) in defs {
            let st = commands.answer_state(&format!("u{unit}.{name}"))?;
            states.push((name, broadcast, op, mask, st));
        }
        let board = Arc::new(Self {
            commands: commands.clone(),
            unit,
            responds: AtomicBool::new(true),
            addr: AtomicU8::new(BOARD_ADDR),
            snapshot_enabled: AtomicBool::new(false),
            device: Some(device),
            wb_states: Mutex::new(states),
            received: Mutex::new(Vec::new()),
            readable: Mutex::new(VecDeque::new()),
        });
        board.bind_mirrors()?;
        let watcher = Arc::downgrade(&board);
        commands.on_snapshot(move |enabled| {
            if let Some(b) = watcher.upgrade() {
                b.on_snapshot(enabled);
            }
        })?;
        Ok(RawBoard(board))
    }

    fn bind_mirrors(&self) -> PluginResult<()> {
        let Some(device) = self.device else {
            return Ok(());
        };
        let addr = self.addr.load(Ordering::Acquire);
        let states = self.wb_states.lock().unwrap();
        let framing = super::sdk_framing(FRAMING);
        for (name, broadcast, op, op_mask, st) in &*states {
            let dest = if *broadcast { 0 } else { addr };
            let spec = MirrorSpec::write_behind(
                framing,
                &[FRAME_SYNC, dest, 0, 0, *op],
                &[0xFF, 0xFF, 0, 0, *op_mask],
            )
            .with_patch(2, 1, 1)
            .with_patch(4, 5, 1);
            device.mirror(name, &spec, st)?;
        }
        Ok(())
    }

    fn on_snapshot(&self, enabled: bool) {
        self.snapshot_enabled.store(enabled, Ordering::Release);
        self.sync_mirrors();
    }

    fn sync_mirrors(&self) {
        let states = self.wb_states.lock().unwrap();
        if states.is_empty() {
            return;
        }
        if !self.snapshot_enabled.load(Ordering::Acquire) {
            for (_, _, _, _, st) in &*states {
                st.release();
            }
            return;
        }
        let addr = self.addr.load(Ordering::Acquire);
        if self.responds.load(Ordering::Acquire) {
            let ack = [FRAME_SYNC, 0, addr, 3, STATUS_OK, 0, REPORT_OK];
            for (_, _, _, _, st) in &*states {
                st.set(&ack);
            }
        } else {
            for (_, _, _, _, st) in &*states {
                st.set(&[]);
            }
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
        let [_, dest, src, _, opcode, payload @ ..] = frame else {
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
        let mut dirty = false;
        match (*opcode, payload) {
            (OP_RESET, _) => {
                self.responds.store(true, Ordering::Relaxed);
                dirty = true;
            }
            (OP_SET_DISABLE_RESPONSE, _) if answer.answered && answer.len > 0 => {
                self.responds.store(out[0] == 0, Ordering::Relaxed);
                dirty = true;
            }
            (OP_SET_ID, [id @ 1..=8, ..]) => {
                self.addr.store(*id, Ordering::Relaxed);
                let _ = self.bind_mirrors();
                dirty = true;
            }
            _ => {}
        }
        if dirty {
            self.sync_mirrors();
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

    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        let mut received = self.received.lock().unwrap();
        received.extend_from_slice(data);
        loop {
            match decode_frame(&mut received) {
                Ok(Some(frame)) => {
                    let [_, _, _, _, opcode, payload @ ..] = &frame[..] else {
                        continue;
                    };
                    let preset_reply =
                        !can_be_quiet(*opcode) || self.responds.load(Ordering::Relaxed);
                    let mut out = [0u8; MAX_REPLY];
                    let _ = self.commands.dispatch_mirror_build(
                        self.unit,
                        0,
                        *opcode as u32,
                        payload,
                        &mut out,
                        STATUS_OK as u32,
                        preset_reply,
                    );
                }
                Ok(None) => break,
                Err(hr) => dprintf!("LED 15093: Deframe error 0x{:08x}\n", hr as u32),
            }
        }
        S_OK
    }

    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        if !event.write_behind {
            return;
        }
        let &[_, _, _, _, opcode, ref payload @ ..] = event.req else {
            return;
        };
        let status = event.reply.get(4).copied().unwrap_or(STATUS_OK) as u32;
        self.commands.record_mirrored(self.unit, 0, opcode as u32, payload, &[], status);
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.commands.record_mirror_overflow(delta, total);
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
        Board::on_mirror_event(self, event);
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        Board::on_mirror_overflow(self, delta, total);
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
