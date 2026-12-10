use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FUNCTION, E_FAIL, S_FALSE, S_OK};
use bus::{Command, CommandNames, Endpoint, RawDevice};
use winhook::iobuf::failed;
use winhook::{dprintf, hr_from_win32};


const IOCTL_HID_SET_OUTPUT_REPORT: u32 = (0x0B << 16) | (101 << 2) | 1;
const IOCTL_HID_GET_INPUT_REPORT: u32 = (0x0B << 16) | (104 << 2) | 2;
const IOCTL_HID_GET_MANUFACTURER_STRING: u32 = (0x0B << 16) | (110 << 2) | 2;
const IOCTL_HID_GET_PRODUCT_STRING: u32 = (0x0B << 16) | (111 << 2) | 2;

/// Opcodes of OUT reports are their command byte. Polling is an IN report and has none.
const OP_POLL: u32 = 0x100;
const OP_SET_COMM_TIMEOUT: u8 = 0x01;
const OP_SET_SAMPLING_COUNT: u8 = 0x02;
const OP_CLEAR_BOARD_STATUS: u8 = 0x03;

const REPORT_LEN: usize = 64;
const OUT_REPORT_ID: u8 = 0x10;

pub const COMMANDS: CommandNames = &[
    (OP_POLL, "poll"),
    (0x01, "set_comm_timeout"),
    (0x02, "set_sampling_count"),
    (0x03, "clear_board_status"),
    (0x04, "set_gpio"),
    (0x05, "set_pwm"),
    (0x41, "set_unique"),
    (0x85, "update_firmware"),
    (IOCTL_HID_GET_MANUFACTURER_STRING, "get_manufacturer"),
    (IOCTL_HID_GET_PRODUCT_STRING, "get_product"),
];

/// The board itself, independent of how the game reaches it.
pub struct Board {
    device: Arc<dyn Endpoint>,
    /// Part of the protocol rather than of any handler. Handed to `poll`, which reports it.
    system_status: AtomicU8,
    /// Reused across `RawDevice::on_read` calls so 1000Hz polling does not allocate.
    poll_buf: Mutex<Vec<u8>>,
}

impl Board {
    pub fn new(device: Arc<dyn Endpoint>) -> Self {
        Self {
            device,
            system_status: AtomicU8::new(0x02),
            poll_buf: Mutex::new(Vec::with_capacity(REPORT_LEN)),
        }
    }

    #[cfg(test)]
    pub fn poll(&self) -> Result<Vec<u8>, HRESULT> {
        let mut report = Vec::new();
        self.poll_into(&mut report)?;
        Ok(report)
    }

    /// Writes the next IN report into `report`, reusing its allocation.
    pub fn poll_into(&self, report: &mut Vec<u8>) -> Result<(), HRESULT> {
        let status = [self.system_status.load(Ordering::Relaxed)];
        let mut cmd = Command::with_buffer(&status, REPORT_LEN, std::mem::take(report));
        let handled = self.device.dispatch(OP_POLL, &mut cmd);
        let error = (!handled && cmd.status != 0).then(|| hr_from_win32(cmd.status));
        *report = cmd.into_out();
        if let Some(hr) = error {
            return Err(hr);
        }
        report.resize(REPORT_LEN, 0);
        Ok(())
    }

    pub fn write_report(&self, data: &[u8]) -> HRESULT {
        let &[OUT_REPORT_ID, opcode, ref payload @ ..] = data else {
            dprintf!("USB I/O(IO4): Unexpected OUT report {data:02x?}\n");
            return E_FAIL;
        };
        let payload = &payload[..payload.len().min(REPORT_LEN - 2)];
        let mut cmd = Command::new(payload, 0);
        let handled = self.device.dispatch(opcode as u32, &mut cmd);
        match opcode {
            OP_SET_COMM_TIMEOUT | OP_SET_SAMPLING_COUNT => {
                self.system_status.store(0x30, Ordering::Relaxed)
            }
            OP_CLEAR_BOARD_STATUS => self.system_status.store(0, Ordering::Relaxed),
            _ => {}
        }
        if !handled {
            dprintf!("USB I/O(IO4): Unknown command 0x{opcode:02x}\n");
            return E_FAIL;
        }
        if cmd.status != 0 {
            return hr_from_win32(cmd.status);
        }
        S_OK
    }
}

impl RawDevice for Board {
    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        if out.len() < REPORT_LEN {
            return Err(hr_from_win32(ERROR_INSUFFICIENT_BUFFER));
        }
        let mut buf = self.poll_buf.lock().unwrap();
        self.poll_into(&mut buf)?;
        let n = buf.len().min(out.len());
        out[..n].copy_from_slice(&buf[..n]);
        Ok(n)
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        self.write_report(data)
    }

    fn on_ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
        match code {
            // Decline so `handle_read` in the hook DLL can handle both sync and overlapped reads.
            IOCTL_HID_GET_INPUT_REPORT => Err(S_FALSE),
            IOCTL_HID_SET_OUTPUT_REPORT => match self.write_report(input) {
                hr if failed(hr) => Err(hr),
                _ => Ok(0),
            },
            _ => {
                let mut cmd = Command::new(input, out.len());
                if !self.device.dispatch(code, &mut cmd) {
                    return Err(hr_from_win32(ERROR_INVALID_FUNCTION));
                }
                if cmd.status != 0 {
                    return Err(hr_from_win32(cmd.status));
                }
                let n = cmd.out.len().min(out.len());
                out[..n].copy_from_slice(&cmd.out[..n]);
                Ok(n)
            }
        }
    }
}

