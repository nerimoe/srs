use std::collections::VecDeque;
use std::sync::Mutex;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use srs_plugin::builtin;
use srs_plugin::command::Dispatcher;
use srs_plugin::device::RawDevice;
use winhook::dprintf;

use super::sg;

const ADDR_NFC: u8 = 0x00;
const ADDR_LED: u8 = builtin::Nfc::LED_BOARD as u8;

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
    received: Mutex<Vec<u8>>,
    readable: Mutex<VecDeque<u8>>,
}

impl Reader {
    pub fn new(commands: Dispatcher) -> Self {
        Self { commands, received: Mutex::default(), readable: Mutex::default() }
    }

    pub fn process(&self, received: &mut Vec<u8>) -> Vec<u8> {
        let mut tx = Vec::new();
        loop {
            match sg::decode_frame(received) {
                Ok(Some(frame)) => {
                    if let Some(reply) = self.run(&frame) {
                        sg::encode_frame(&mut tx, &reply);
                    }
                }
                Ok(None) => break,
                Err(hr) => dprintf!("NFC: Deframe error 0x{:08x}\n", hr as u32),
            }
        }
        tx
    }

    pub fn run(&self, frame: &[u8]) -> Option<Vec<u8>> {
        let &[_, addr @ (ADDR_NFC | ADDR_LED), seq, code, len, ref payload @ ..] = frame else {
            return None;
        };
        let payload = &payload[..payload.len().min(len as usize)];
        let opcode = code as u32;
        let preset_reply = !(addr == ADDR_LED && matches!(opcode, OP_LED_RGB | OP_LED_THINCA));

        let mut out = [0u8; MAX_REPLY];
        let (addr32, status) = (addr as u32, STATUS_OK as u32);
        let answer =
            self.commands.dispatch_at(0, addr32, opcode, payload, &mut out, status, preset_reply);
        if !answer.reply {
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
}

impl RawDevice for Reader {
    fn on_open(&self) -> HRESULT {
        self.received.lock().unwrap().clear();
        self.readable.lock().unwrap().clear();
        self.commands.opened(0, true);
        S_OK
    }

    fn on_close(&self) {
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

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut readable = self.readable.lock().unwrap();
        let n = readable.len().min(out.len());
        for slot in &mut out[..n] {
            *slot = readable.pop_front().unwrap();
        }
        Ok(n)
    }
}
