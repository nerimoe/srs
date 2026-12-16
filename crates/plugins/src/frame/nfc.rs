use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use srs_sega as builtin;
use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorSpec, RawDevice};
use srs_plugin::{Result as PluginResult, State};
use winhook::dprintf;

use super::sg;

const ADDR_NFC: u8 = 0x00;
const ADDR_LED: u8 = builtin::Nfc::LED_BOARD as u8;

const OP_CARD_DETECT: u32 = 0x42;
const OP_LED_SET: u32 = 0x80;
const OP_LED_RGB: u32 = 0x81;
const OP_LED_THINCA: u32 = 0x82;

const MAX_REPLY: usize = 249;

pub const STATUS_OK: u8 = 0;
pub const STATUS_INVALID_COMMAND: u8 = 3;

/// Those of the card reader, at address 0, and of its LED board, at [`ADDR_LED`]. They are not
/// the same.
pub const COMMANDS: &[(u32, &str)] = &[
    (0x030, "get_fw_version"),
    (0x032, "get_hw_version"),
    (0x040, "start_polling"),
    (0x041, "stop_polling"),
    (0x042, "card_detect"),
    (0x043, "card_select"),
    (0x044, "card_halt"),
    (0x050, "mifare_key_set_a"),
    (0x051, "mifare_authorize_a"),
    (0x052, "mifare_read"),
    (0x053, "mifare_write"),
    (0x054, "mifare_key_set_b"),
    (0x055, "mifare_authorize_b"),
    (0x060, "to_updater_mode"),
    (0x061, "send_hex_data"),
    (0x062, "to_normal_mode"),
    (0x063, "send_bindata_init"),
    (0x064, "send_bindata_exec"),
    (0x070, "felica_push"),
    (0x071, "nfc_through"),
    (0x80, "led_set"),
    (OP_LED_RGB, "led_rgb"),
    (OP_LED_THINCA, "led_thinca"),
    (0xF0, "led_board_info"),
    (0xF2, "led_firm_sum"),
    (0xF3, "led_send_hex_data"),
    (0xF4, "led_to_boot_mode"),
    (0xF5, "led_to_normal_mode"),
];

struct MirrorStates {
    card_detect: State,
    led_set: State,
    led_rgb: State,
    led_thinca: State,
}

pub struct Reader {
    commands: Dispatcher,
    mirrors: Option<MirrorStates>,
    received: Mutex<Vec<u8>>,
    readable: Mutex<VecDeque<u8>>,
}

/// Claimable NFC raw device backed by a shared [`Reader`].
pub struct RawReader(Arc<Reader>);

impl RawDevice for RawReader {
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

impl Reader {
    #[cfg(test)]
    pub fn new(commands: Dispatcher) -> Self {
        Self { commands, mirrors: None, received: Mutex::default(), readable: Mutex::default() }
    }

    pub fn attach(commands: Dispatcher, device: Device) -> PluginResult<RawReader> {
        let card_detect = commands.answer_state("card_detect")?;
        let led_set = commands.answer_state("led_set")?;
        let led_rgb = commands.answer_state("led_rgb")?;
        let led_thinca = commands.answer_state("led_thinca")?;

        let framing = super::sdk_framing(sg::FRAMING);
        device.mirror(
            "card_detect",
            &MirrorSpec::serial_req(
                framing,
                &[5, ADDR_NFC, 0, OP_CARD_DETECT as u8, 0],
                &[0xFF, 0xFF, 0x00, 0xFF, 0xFF],
            )
            .with_exact_len(5)
            .with_patch(2, 2, 1),
            &card_detect,
        )?;
        device.mirror(
            "led_set",
            &MirrorSpec::write_behind(
                framing,
                &[0, ADDR_LED, 0, OP_LED_SET as u8],
                &[0x00, 0xFF, 0x00, 0xFF],
            )
            .with_patch(2, 2, 1),
            &led_set,
        )?;
        device.mirror(
            "led_rgb",
            &MirrorSpec::write_behind(
                framing,
                &[0, ADDR_LED, 0, OP_LED_RGB as u8],
                &[0x00, 0xFF, 0x00, 0xFF],
            ),
            &led_rgb,
        )?;
        device.mirror(
            "led_thinca",
            &MirrorSpec::write_behind(
                framing,
                &[0, ADDR_LED, 0, OP_LED_THINCA as u8],
                &[0x00, 0xFF, 0x00, 0xFF],
            ),
            &led_thinca,
        )?;

        let reader = Arc::new(Self {
            commands: commands.clone(),
            mirrors: Some(MirrorStates { card_detect, led_set, led_rgb, led_thinca }),
            received: Mutex::default(),
            readable: Mutex::default(),
        });
        let watcher = Arc::downgrade(&reader);
        commands.on_snapshot(move |enabled| {
            if let Some(r) = watcher.upgrade() {
                r.on_snapshot(enabled);
            }
        })?;
        Ok(RawReader(reader))
    }

    fn on_snapshot(&self, enabled: bool) {
        let Some(m) = &self.mirrors else {
            return;
        };
        if !enabled {
            m.card_detect.release();
            m.led_set.release();
            m.led_rgb.release();
            m.led_thinca.release();
            return;
        }
        m.led_set.set(&[6, ADDR_LED, 0, OP_LED_SET as u8, STATUS_OK, 0]);
        m.led_rgb.set(&[]);
        m.led_thinca.set(&[]);
        let mut out = [0u8; MAX_REPLY];
        let ans = self.commands.dispatch_mirror_build(
            0,
            ADDR_NFC as u32,
            OP_CARD_DETECT,
            &[],
            &mut out,
            STATUS_OK as u32,
            true,
        );
        if ans.answered && ans.status == 0 && ans.len == 1 && out[0] == 0 {
            m.card_detect.set(&[7, ADDR_NFC, 0, OP_CARD_DETECT as u8, STATUS_OK, 1, 0]);
        } else {
            m.card_detect.release();
        }
    }

    pub fn process(&self, received: &mut Vec<u8>) -> Vec<u8> {
        let mut tx = Vec::new();
        loop {
            match sg::decode_frame(received) {
                Ok(Some(frame)) => {
                    if let Some(reply) = self.run_frame(&frame, false) {
                        sg::encode_frame(&mut tx, &reply);
                    }
                }
                Ok(None) => break,
                Err(hr) => dprintf!("NFC: Deframe error 0x{:08x}\n", hr as u32),
            }
        }
        tx
    }

    #[cfg(test)]
    pub fn run(&self, frame: &[u8]) -> Option<Vec<u8>> {
        self.run_frame(frame, false)
    }

    fn run_frame(&self, frame: &[u8], prebuild: bool) -> Option<Vec<u8>> {
        let &[_, addr @ (ADDR_NFC | ADDR_LED), seq, code, len, ref payload @ ..] = frame else {
            return None;
        };
        let payload = &payload[..payload.len().min(len as usize)];
        let opcode = code as u32;
        let preset_reply = !(addr == ADDR_LED && matches!(opcode, OP_LED_RGB | OP_LED_THINCA));

        let mut out = [0u8; MAX_REPLY];
        let (addr32, status) = (addr as u32, STATUS_OK as u32);
        let answer = if prebuild {
            self.commands.dispatch_mirror_build(
                0,
                addr32,
                opcode,
                payload,
                &mut out,
                status,
                preset_reply,
            )
        } else {
            self.commands.dispatch_at(0, addr32, opcode, payload, &mut out, status, preset_reply)
        };
        if prebuild || !answer.reply {
            return None;
        }
        let (status, slice) = if answer.answered {
            (answer.status as u8, &out[..answer.len])
        } else {
            dprintf!("NFC {addr:02x}: Unimplemented command {code:02x}\n");
            (STATUS_INVALID_COMMAND, &[][..])
        };
        let n = slice.len() as u8;
        Some([&[6 + n, addr, seq, code, status, n], slice].concat())
    }

    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        let mut received = self.received.lock().unwrap();
        received.extend_from_slice(data);
        loop {
            match sg::decode_frame(&mut received) {
                Ok(Some(frame)) => {
                    let _ = self.run_frame(&frame, true);
                }
                Ok(None) => break,
                Err(hr) => dprintf!("NFC: Deframe error 0x{:08x}\n", hr as u32),
            }
        }
        S_OK
    }

    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        if event.write_behind {
            let &[_, addr, _, code, dlen, ref rest @ ..] = event.req else {
                return;
            };
            let req_payload = &rest[..rest.len().min(dlen as usize)];
            let status = event.reply.get(4).copied().unwrap_or(STATUS_OK) as u32;
            let rep_payload = event.reply.get(6..).unwrap_or(&[]);
            self.commands.record_mirrored(
                0,
                addr as u32,
                code as u32,
                req_payload,
                rep_payload,
                status,
            );
        } else if event.slot_name == "card_detect" {
            let status = event.reply.get(4).copied().unwrap_or(STATUS_OK) as u32;
            let rep_payload = event.reply.get(6..).unwrap_or(&[]);
            self.commands.record_mirrored(
                0,
                ADDR_NFC as u32,
                OP_CARD_DETECT,
                &[],
                rep_payload,
                status,
            );
        }
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.commands.record_mirror_overflow(delta, total);
    }
}

impl RawDevice for Reader {
    fn on_open(&self) -> HRESULT {
        self.received.lock().unwrap().clear();
        self.readable.lock().unwrap().clear();
        self.commands.opened(0, true);
        S_OK
    }

    fn on_close(&self) {
        if let Some(m) = &self.mirrors {
            m.card_detect.release();
        }
        self.commands.opened(0, false);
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
        Reader::on_write_behind(self, data)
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
        Reader::on_mirror_event(self, event);
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        Reader::on_mirror_overflow(self, delta, total);
    }
}
