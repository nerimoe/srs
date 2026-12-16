use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use srs_sega as builtin;
use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorKind, MirrorSpec, RawDevice};
use srs_plugin::State;
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FUNCTION, E_FAIL, S_OK,
};
use winhook::iobuf::failed;
use winhook::{dprintf, hr_from_win32};

const IOCTL_HID_SET_OUTPUT_REPORT: u32 = (0x0B << 16) | (101 << 2) | 1;
const IOCTL_HID_GET_INPUT_REPORT: u32 = (0x0B << 16) | (104 << 2) | 2;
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
    answer_poll: State,
    snapshot_enabled: AtomicBool,
    system_status: AtomicU8,
    poll_buf: Mutex<[u8; REPORT_LEN]>,
}

/// Claimable IO4 raw device handle backed by a shared [`Board`].
pub struct RawBoard(Arc<Board>);

impl RawDevice for RawBoard {
    fn on_open(&self) -> HRESULT {
        self.0.on_open()
    }

    fn on_close(&self) {
        self.0.on_close();
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        self.0.on_write(data)
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        self.0.on_read(out)
    }

    fn on_ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> Option<Result<usize, HRESULT>> {
        self.0.on_ioctl(code, input, out)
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
    pub fn new(commands: Dispatcher) -> Self {
        let answer_poll = commands.answer_state("poll").expect("answer.poll state");
        Self {
            commands,
            answer_poll,
            snapshot_enabled: AtomicBool::new(false),
            system_status: AtomicU8::new(0x02),
            poll_buf: Mutex::new([0u8; REPORT_LEN]),
        }
    }

    pub fn attach(commands: Dispatcher, device: Device) -> srs_plugin::Result<RawBoard> {
        let answer_poll = commands.answer_state("poll")?;
        device.mirror("poll", &MirrorSpec::hid_read(), &answer_poll)?;
        let board = Arc::new(Self {
            commands: commands.clone(),
            answer_poll,
            snapshot_enabled: AtomicBool::new(false),
            system_status: AtomicU8::new(0x02),
            poll_buf: Mutex::new([0u8; REPORT_LEN]),
        });
        let watcher = Arc::downgrade(&board);
        commands.on_snapshot(move |enabled| {
            if let Some(board) = watcher.upgrade() {
                board.on_snapshot(enabled);
            }
        })?;
        Ok(RawBoard(board))
    }

    fn clear_snapshot(&self) {
        self.answer_poll.release();
    }

    fn publish_snapshot_bytes(&self, report: &[u8]) {
        if self.snapshot_enabled.load(Ordering::Acquire) {
            self.answer_poll.set(report);
        }
    }

    fn on_snapshot(&self, enabled: bool) {
        self.snapshot_enabled.store(enabled, Ordering::Release);
        if enabled {
            self.refresh_snapshot();
        } else {
            self.clear_snapshot();
        }
    }

    fn refresh_snapshot(&self) {
        if !self.snapshot_enabled.load(Ordering::Acquire) {
            self.clear_snapshot();
            return;
        }
        let mut buf = self.poll_buf.lock().unwrap();
        match self.poll_slice_preview(&mut buf[..]) {
            Ok(true) => {
                if self.snapshot_enabled.load(Ordering::Acquire) {
                    self.answer_poll.set(&buf[..REPORT_LEN]);
                }
            }
            _ => self.clear_snapshot(),
        }
    }

    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        if event.kind == MirrorKind::HidRead && event.slot_name == "poll" {
            let status = [self.system_status.load(Ordering::Relaxed)];
            self.commands.record_mirrored(0, 0, OP_POLL, &status, event.reply, 0);
        }
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.commands.record_mirror_overflow(delta, total);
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
        self.refresh_snapshot();
        S_OK
    }
}

impl RawDevice for Board {
    fn on_open(&self) -> HRESULT {
        self.commands.opened(0, true);
        self.refresh_snapshot();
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
        match code {
            IOCTL_HID_GET_INPUT_REPORT => None,
            IOCTL_HID_SET_OUTPUT_REPORT => Some(match self.write_report(input) {
                hr if failed(hr) => Err(hr),
                _ => Ok(0),
            }),
            _ => {
                let answer = self.commands.dispatch(0, code, input, out, 0, true);
                if !answer.answered {
                    return Some(Err(hr_from_win32(ERROR_INVALID_FUNCTION)));
                }
                if answer.status != 0 {
                    return Some(Err(hr_from_win32(answer.status)));
                }
                Some(Ok(answer.len))
            }
        }
    }
}
