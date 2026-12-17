use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorKind, MirrorSpec, RawDevice};
use srs_sega as builtin;
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, E_FAIL, S_OK};
use winhook::{dprintf, hr_from_win32};

use super::mirror::{follow, Mirrored, Mirrors};

const IOCTL_HID_GET_MANUFACTURER_STRING: u32 = (0x0B << 16) | (110 << 2) | 2;
const IOCTL_HID_GET_PRODUCT_STRING: u32 = (0x0B << 16) | (111 << 2) | 2;

/// See [`builtin::Io4::POLL`].
const OP_POLL: u32 = builtin::Io4::POLL;
const OP_SET_COMM_TIMEOUT: u8 = 0x01;
const OP_SET_SAMPLING_COUNT: u8 = 0x02;
const OP_CLEAR_BOARD_STATUS: u8 = 0x03;

const REPORT_LEN: usize = 64;
const OUT_REPORT_ID: u8 = 0x10;

pub const COMMANDS: &[(u32, &str)] = &[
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

pub struct Board {
    commands: Dispatcher,
    mirrors: Mirrors,
    system_status: AtomicU8,
    poll_buf: Mutex<[u8; REPORT_LEN]>,
}

impl Board {
    #[cfg(test)]
    pub fn new(commands: Dispatcher) -> Self {
        let mirrors = Mirrors::new(&commands, "", &["poll"]).expect("answer.poll state");
        Self {
            commands,
            mirrors,
            system_status: AtomicU8::new(0x02),
            poll_buf: Mutex::new([0u8; REPORT_LEN]),
        }
    }

    pub fn attach(commands: Dispatcher, device: Device) -> srs_plugin::Result<Arc<Self>> {
        let mirrors = Mirrors::new(&commands, "", &["poll"])?;
        mirrors.bind(&device, &[("poll", MirrorSpec::hid_read())])?;
        let board = Arc::new(Self {
            commands: commands.clone(),
            mirrors,
            system_status: AtomicU8::new(0x02),
            poll_buf: Mutex::new([0u8; REPORT_LEN]),
        });
        follow(&commands, &board)?;
        Ok(board)
    }

    fn clear_snapshot(&self) {
        self.mirrors.release_all();
    }

    fn publish_snapshot_bytes(&self, report: &[u8]) {
        if self.mirrors.enabled() {
            self.mirrors.set("poll", report);
        }
    }

    #[cfg(test)]
    pub fn poll(&self) -> Result<Vec<u8>, HRESULT> {
        let mut report = Vec::new();
        self.poll_into(&mut report)?;
        Ok(report)
    }

    /// Writes the next IN report into `report`, reusing its allocation.
    #[cfg(test)]
    pub fn poll_into(&self, report: &mut Vec<u8>) -> Result<(), HRESULT> {
        report.resize(REPORT_LEN, 0);
        self.poll_slice(&mut report[..REPORT_LEN]).map(|_| ())
    }

    /// False if there is none.
    fn poll_slice(&self, out: &mut [u8]) -> Result<bool, HRESULT> {
        let status = [self.system_status.load(Ordering::Relaxed)];
        let answer = self.commands.dispatch(0, OP_POLL, &status, out, 0, true);
        if answer.status != 0 {
            return Err(hr_from_win32(answer.status));
        }
        out[answer.len..].fill(0);
        Ok(answer.answered)
    }

    fn poll_slice_preview(&self, out: &mut [u8]) -> Result<bool, HRESULT> {
        let status = [self.system_status.load(Ordering::Relaxed)];
        let answer = self.commands.dispatch_mirror_build(0, 0, OP_POLL, &status, out, 0, true);
        if answer.status != 0 {
            return Err(hr_from_win32(answer.status));
        }
        out[answer.len..].fill(0);
        Ok(answer.answered)
    }

    pub fn write_report(&self, data: &[u8]) -> HRESULT {
        let &[OUT_REPORT_ID, opcode, ref payload @ ..] = data else {
            dprintf!("USB I/O(IO4): Unexpected OUT report {data:02x?}\n");
            self.clear_snapshot();
            return E_FAIL;
        };
        let payload = &payload[..payload.len().min(REPORT_LEN - 2)];
        let answer = self.commands.dispatch(0, opcode as u32, payload, &mut [], 0, true);
        match opcode {
            OP_SET_COMM_TIMEOUT | OP_SET_SAMPLING_COUNT => {
                self.system_status.store(0x30, Ordering::Relaxed)
            }
            OP_CLEAR_BOARD_STATUS => self.system_status.store(0, Ordering::Relaxed),
            _ => {}
        }
        if !answer.answered {
            dprintf!("USB I/O(IO4): Unknown command 0x{opcode:02x}\n");
            self.clear_snapshot();
            return E_FAIL;
        }
        if answer.status != 0 {
            self.clear_snapshot();
            return hr_from_win32(answer.status);
        }
        self.sync_mirrors();
        S_OK
    }
}

impl Mirrored for Board {
    fn mirrors(&self) -> &Mirrors {
        &self.mirrors
    }

    fn publish(&self) {
        let mut buf = self.poll_buf.lock().unwrap();
        match self.poll_slice_preview(&mut buf[..]) {
            Ok(true) => self.mirrors.set("poll", &buf[..REPORT_LEN]),
            _ => self.clear_snapshot(),
        }
    }

    fn recorded(&self, event: &MirrorEvent<'_>) {
        if event.kind == MirrorKind::HidRead && event.slot_name == "poll" {
            let status = [self.system_status.load(Ordering::Relaxed)];
            self.mirrors.record(0, 0, OP_POLL, &status, event.reply, 0);
        }
    }
}

impl RawDevice for Board {
    fn on_open(&self) -> HRESULT {
        self.commands.opened(0, true);
        self.sync_mirrors();
        S_OK
    }

    fn on_close(&self) {
        self.commands.opened(0, false);
        self.clear_snapshot();
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        if out.len() < REPORT_LEN {
            return Err(hr_from_win32(ERROR_INSUFFICIENT_BUFFER));
        }
        let mut buf = self.poll_buf.lock().unwrap();
        match self.poll_slice(&mut buf[..]) {
            Ok(true) => {
                out[..REPORT_LEN].copy_from_slice(&buf[..]);
                self.publish_snapshot_bytes(&buf[..REPORT_LEN]);
                Ok(REPORT_LEN)
            }
            Ok(false) => {
                self.clear_snapshot();
                Ok(0)
            }
            Err(hr) => {
                self.clear_snapshot();
                Err(hr)
            }
        }
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        self.write_report(data)
    }

    fn on_ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> Option<Result<usize, HRESULT>> {
        let answer = self.commands.dispatch(0, code, input, out, 0, true);
        if !answer.answered {
            return None;
        }
        if answer.status != 0 {
            return Some(Err(hr_from_win32(answer.status)));
        }
        Some(Ok(answer.len))
    }

    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        self.recorded(event);
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.overflowed(delta, total);
    }
}
