mod sg;

use std::sync::{Arc, OnceLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::E_FAIL;

use bus::{Bus, Command, CommandNames, Device};
use winhook::dprintf;
use winhook::iobuf::failed;
use winhook::iohook::{iohook_invoke_next, iohook_push_handler, Irp};

use crate::device::SerialDevice;

// The reader is two units on one bus. Opcodes are `address << 8 | command`.
const ADDR_NFC: u8 = 0x00;
const ADDR_LED: u8 = 0x08;

const OP_SEND_HEX_DATA: u32 = 0x061;
const OP_RESET: u32 = 0x062;
const OP_SET_LED: u32 = 0x881;

/// The length byte also counts the 6 header bytes.
const MAX_REPLY: usize = 249;
const STATUS_ERROR: u8 = 1;

const COMMANDS: CommandNames = &[
    (0x030, "get_fw_version"),
    (0x032, "get_hw_version"),
    (0x040, "radio_on"),
    (0x041, "radio_off"),
    (0x042, "poll"),
    (0x043, "mifare_select"),
    (0x050, "mifare_set_key_aime"),
    (0x051, "mifare_auth_aime"),
    (0x052, "mifare_read_block"),
    (0x054, "mifare_set_key_bana"),
    (0x055, "mifare_auth_bana"),
    (0x060, "to_update_mode"),
    (OP_SEND_HEX_DATA, "send_hex_data"),
    (OP_RESET, "reset"),
    (0x071, "felica_transact"),
    (0x8F5, "led_reset"),
    (OP_SET_LED, "set_led"),
    (0x8F0, "led_get_info"),
];

pub struct Reader(pub Arc<Device>);

impl Reader {
    pub fn new(bus: &Bus) -> Self {
        Self(bus.add_device("nfc", None, COMMANDS))
    }

    /// Games write exactly one frame at a time.
    fn process(&self, received: &mut Vec<u8>) -> Vec<u8> {
        let mut tx = Vec::new();
        match sg::decode_frame(&std::mem::take(received)) {
            Ok(frame) => {
                if let Some(reply) = self.run(&frame) {
                    sg::encode_frame(&mut tx, &reply);
                }
            }
            Err(hr) => dprintf!("NFC: Deframe error 0x{:08x}\n", hr as u32),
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
        cmd.reply = opcode != OP_SET_LED;
        cmd.status = match opcode {
            OP_RESET => 3,
            // Tells the updater that the reader already has this firmware.
            OP_SEND_HEX_DATA if payload.len() == 0x2B => 0x20,
            _ => 0,
        };
        let hr = self.0.dispatch(opcode, &mut cmd).unwrap_or_else(|| {
            dprintf!("NFC {addr:02x}: Unimplemented command {code:02x}\n");
            E_FAIL
        });
        if !cmd.reply {
            return None;
        }
        let (status, out) = match failed(hr) {
            true => (STATUS_ERROR, &[][..]),
            false => (cmd.status as u8, &cmd.out[..]),
        };
        let n = out.len() as u8;
        Some([&[6 + n, addr, seq, code, status, n], out].concat())
    }
}

static READER: OnceLock<(SerialDevice, Reader)> = OnceLock::new();

pub fn init(port_no: u32, high_baudrate: bool, bus: &Bus) -> HRESULT {
    let reader = Reader::new(bus);
    let baud_rate = if high_baudrate { 115200 } else { 38400 };
    match SerialDevice::new(port_no, baud_rate, reader.0.clone()) {
        Ok(serial) => _ = READER.set((serial, reader)),
        Err(hr) => return hr,
    }
    dprintf!("NFC: enabled on COM{port_no}\n");
    iohook_push_handler(handle_irp)
}

fn handle_irp(irp: &mut Irp) -> HRESULT {
    match READER.get() {
        Some((serial, reader)) if serial.matches(irp) => {
            serial.handle_irp(irp, |received| reader.process(received))
        }
        _ => iohook_invoke_next(irp),
    }
}
