mod sg;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use bus::{Command, CommandNames, Endpoint, RawDevice};
use winhook::dprintf;
use winhook::iohook::{iohook_invoke_next, iohook_push_handler, Irp};

use crate::device::SerialDevice;

// The reader is two units on one bus. Opcodes are `address << 8 | command`.
const ADDR_NFC: u8 = 0x00;
const ADDR_LED: u8 = 0x08;

const OP_LED_RGB: u32 = 0x881;
const OP_LED_THINCA: u32 = 0x882;

/// The length byte also counts the 6 header bytes.
const MAX_REPLY: usize = 249;

/// SEGA `eResponceCode` values (from AiMeNFCRW.h).
pub const STATUS_OK: u8 = 0;
pub const STATUS_CARD_ERROR: u8 = 1;
pub const STATUS_NO_ACCEPT: u8 = 2;
pub const STATUS_INVALID_COMMAND: u8 = 3;
pub const STATUS_INVALID_DATA: u8 = 4;
pub const STATUS_SEND_FIN: u8 = 8;
pub const STATUS_NEW_READER: u8 = 0x10;
pub const STATUS_NEW_READER3: u8 = 0x20;

/// SEGA `eNFCCommandList` (AiMeNFCRW.h). Opcodes are `address << 8 | command`.
pub const COMMANDS: CommandNames = &[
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
    (0x880, "led_set"),
    (OP_LED_RGB, "led_rgb"),
    (OP_LED_THINCA, "led_thinca"),
    (0x8F0, "led_board_info"),
    (0x8F2, "led_firm_sum"),
    (0x8F3, "led_send_hex_data"),
    (0x8F4, "led_to_boot_mode"),
    (0x8F5, "led_to_normal_mode"),
];

pub struct Reader {
    device: Arc<dyn Endpoint>,
    received: Mutex<Vec<u8>>,
    readable: Mutex<VecDeque<u8>>,
}

impl Reader {
    pub fn new(device: Arc<dyn Endpoint>) -> Self {
        Self {
            device,
            received: Mutex::default(),
            readable: Mutex::default(),
        }
    }

    /// Streams all complete frames out of `received`, leaving any trailing partial frame buffered.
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

    /// Runs a decoded frame: length, address, sequence number, command, payload length, payload.
    pub fn run(&self, frame: &[u8]) -> Option<Vec<u8>> {
        let &[_, addr @ (ADDR_NFC | ADDR_LED), seq, code, len, ref payload @ ..] = frame else {
            return None;
        };
        let payload = &payload[..payload.len().min(len as usize)];
        let opcode = (addr as u32) << 8 | code as u32;

        let mut cmd = Command::new(payload, MAX_REPLY);
        cmd.reply = !matches!(opcode, OP_LED_RGB | OP_LED_THINCA);
        cmd.status = STATUS_OK as u32;

        let handled = self.device.dispatch(opcode, &mut cmd);
        if !cmd.reply {
            return None;
        }
        let (status, out) = if handled {
            (cmd.status as u8, &cmd.out[..])
        } else {
            dprintf!("NFC {addr:02x}: Unimplemented command {code:02x}\n");
            (STATUS_INVALID_COMMAND, &[][..])
        };
        let n = out.len() as u8;
        Some([&[6 + n, addr, seq, code, status, n], out].concat())
    }
}

impl RawDevice for Reader {
    fn on_write(&self, data: &[u8]) -> HRESULT {
        let mut received = self.received.lock().unwrap();
        received.extend_from_slice(data);
        let reply = self.process(&mut received);
        if !reply.is_empty() {
            self.readable.lock().unwrap().extend(reply);
        }
        S_OK
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut readable = self.readable.lock().unwrap();
        let n = out.len().min(readable.len());
        for slot in &mut out[..n] {
            *slot = readable.pop_front().unwrap();
        }
        Ok(n)
    }
}

static READER: OnceLock<SerialDevice> = OnceLock::new();

pub fn init(port_no: u32, high_baudrate: bool, device: Arc<dyn Endpoint>) -> HRESULT {
    let baud_rate = if high_baudrate { 115200 } else { 38400 };
    match SerialDevice::new(port_no, baud_rate, device) {
        Ok(serial) => _ = READER.set(serial),
        Err(hr) => return hr,
    }
    dprintf!("NFC: enabled on COM{port_no}\n");
    iohook_push_handler(handle_irp)
}

fn handle_irp(irp: &mut Irp) -> HRESULT {
    match READER.get() {
        Some(serial) if serial.matches(irp) => serial.handle_irp(irp),
        _ => iohook_invoke_next(irp),
    }
}
