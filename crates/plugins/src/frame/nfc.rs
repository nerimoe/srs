use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorSpec, RawDevice};
use srs_plugin::Result as PluginResult;
use srs_sega as builtin;
use winhook::dprintf;

use super::mirror::{follow, Mirrored, Mirrors};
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

pub struct Reader {
    commands: Dispatcher,
    mirrors: Mirrors,
    received: Mutex<Vec<u8>>,
    readable: Mutex<VecDeque<u8>>,
}

impl Reader {
    #[cfg(test)]
    pub fn new(commands: Dispatcher) -> Self {
        let mirrors = Mirrors::detached(&commands);
        Self { commands, mirrors, received: Mutex::default(), readable: Mutex::default() }
    }

    pub fn attach(commands: Dispatcher, device: Device) -> PluginResult<Arc<Self>> {
        let mirrors =
            Mirrors::new(&commands, "", &["card_detect", "led_set", "led_rgb", "led_thinca"])?;
        let framing = super::sdk_framing(sg::FRAMING);
        let led = |opcode: u32| {
            MirrorSpec::write_behind(
                framing,
                &[0, ADDR_LED, 0, opcode as u8],
                &[0x00, 0xFF, 0x00, 0xFF],
            )
        };
        mirrors.bind(
            &device,
            &[
                (
                    "card_detect",
                    MirrorSpec::serial_req(
                        framing,
                        &[5, ADDR_NFC, 0, OP_CARD_DETECT as u8, 0],
                        &[0xFF, 0xFF, 0x00, 0xFF, 0xFF],
                    )
                    .with_exact_len(5)
                    .with_patch(2, 2, 1),
                ),
                ("led_set", led(OP_LED_SET).with_patch(2, 2, 1)),
                ("led_rgb", led(OP_LED_RGB)),
                ("led_thinca", led(OP_LED_THINCA)),
            ],
        )?;
        let reader = Arc::new(Self {
            commands: commands.clone(),
            mirrors,
            received: Mutex::default(),
            readable: Mutex::default(),
        });
        follow(&commands, &reader)?;
        Ok(reader)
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
        let (addr @ (ADDR_NFC | ADDR_LED), seq, code, payload) = sg::split(frame)? else {
            return None;
        };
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
        Some(sg::reply_body(addr, seq, code, status, slice))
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
}

impl Mirrored for Reader {
    fn mirrors(&self) -> &Mirrors {
        &self.mirrors
    }

    fn publish(&self) {
        let m = &self.mirrors;
        m.set("led_set", &sg::reply_body(ADDR_LED, 0, OP_LED_SET as u8, STATUS_OK, &[]));
        m.set("led_rgb", &[]);
        m.set("led_thinca", &[]);
        let mut out = [0u8; MAX_REPLY];
        let answer = self.commands.dispatch_mirror_build(
            0,
            ADDR_NFC as u32,
            OP_CARD_DETECT,
            &[],
            &mut out,
            STATUS_OK as u32,
            true,
        );
        if answer.answered && answer.status == 0 && out[..answer.len] == [0] {
            let idle = sg::reply_body(ADDR_NFC, 0, OP_CARD_DETECT as u8, STATUS_OK, &[0]);
            m.set("card_detect", &idle);
        } else {
            m.release("card_detect");
        }
    }

    fn recorded(&self, event: &MirrorEvent<'_>) {
        let status = event.reply.get(4).copied().unwrap_or(STATUS_OK) as u32;
        let reply = event.reply.get(6..).unwrap_or(&[]);
        if event.write_behind {
            if let Some((addr, _, code, payload)) = sg::split(event.req) {
                self.mirrors.record(0, addr as u32, code as u32, payload, reply, status);
            }
        } else if event.slot_name == "card_detect" {
            self.mirrors.record(0, ADDR_NFC as u32, OP_CARD_DETECT, &[], reply, status);
        }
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
        self.mirrors.release("card_detect");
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
        self.recorded(event);
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.overflowed(delta, total);
    }
}
