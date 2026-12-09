use std::sync::atomic::{fence, AtomicU32, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FUNCTION, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED,
    E_FAIL, HANDLE, S_OK,
};
use windows_sys::Win32::System::Threading::{ResetEvent, SetEvent};
use windows_sys::Win32::System::IO::OVERLAPPED;

use bus::{Command, CommandNames, Endpoint};
use winhook::iobuf::failed;
use winhook::iohook::{
    iohook_invoke_next, iohook_open_nul_fd, iohook_push_handler, Irp, IrpOp, STATUS_PENDING_USIZE,
    STATUS_SUCCESS_USIZE,
};
use winhook::setupapi::setupapi_add_phantom_dev;
use winhook::{dprintf, hr_from_win32, hr_to_win32};

use crate::device::{dispatch_ioctl, raw_ioctl};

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

const HID_GUID: GUID = GUID {
    data1: 0x4D1E_55B2,
    data2: 0xF16F,
    data3: 0x11CF,
    data4: [0x88, 0xCB, 0x00, 0x11, 0x11, 0x00, 0x00, 0x30],
};

const IO4_PATH: &str = r"$io4\vid_0ca3";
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
}

impl Board {
    pub fn new(device: Arc<dyn Endpoint>) -> Self {
        Self {
            device,
            system_status: AtomicU8::new(0x02),
        }
    }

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

    /// Next IN report into `report`. Empty if a raw device has nothing to say yet.
    fn read_report(&self, len: usize, report: &mut Vec<u8>) -> Result<(), HRESULT> {
        if let Some(raw) = self.device.raw() {
            report.clear();
            report.resize(len, 0);
            let n = raw.on_read(report)?;
            report.truncate(n);
            return Ok(());
        }
        if len < REPORT_LEN {
            return Err(hr_from_win32(ERROR_INSUFFICIENT_BUFFER));
        }
        self.poll_into(report)
    }

    /// Waits until there is a report, or `keep_waiting` gives up on a silent raw device.
    fn wait_report(
        &self,
        len: usize,
        keep_waiting: impl Fn() -> bool,
        report: &mut Vec<u8>,
    ) -> Result<(), HRESULT> {
        loop {
            self.read_report(len, report)?;
            if !report.is_empty() {
                return Ok(());
            }
            if !keep_waiting() {
                return Err(hr_from_win32(ERROR_OPERATION_ABORTED));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn write_report(&self, data: &[u8]) -> HRESULT {
        if let Some(raw) = self.device.raw() {
            return raw.on_write(data);
        }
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

struct PendingRead {
    ovl: usize,
    buf: usize,
    len: usize,
    session: u32,
}

struct Runtime {
    fd: usize,
    board: Board,
    reads: Mutex<mpsc::Sender<PendingRead>>,
    /// Bumped to abandon pending reads when the game cancels I/O or closes the device.
    session: AtomicU32,
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

pub fn init(device: Arc<dyn Endpoint>) -> HRESULT {
    let fd = match iohook_open_nul_fd() {
        Ok(fd) => fd as usize,
        Err(hr) => return hr,
    };
    let (tx, rx) = mpsc::channel();
    let rt = RUNTIME.get_or_init(|| Runtime {
        fd,
        board: Board::new(device),
        reads: Mutex::new(tx),
        session: AtomicU32::new(0),
    });
    std::thread::spawn(move || {
        // Reused for every report, so polling does not allocate.
        let mut report = Vec::new();
        for read in rx {
            complete_read(rt, read, &mut report);
        }
    });

    setupapi_add_phantom_dev(HID_GUID, IO4_PATH);
    iohook_push_handler(handle_irp)
}

fn complete_read(rt: &Runtime, read: PendingRead, report: &mut Vec<u8>) {
    // The real board reports about once per millisecond.
    std::thread::sleep(Duration::from_millis(1));
    let current = || rt.session.load(Ordering::Acquire) == read.session;
    let result = rt.board.wait_report(read.len, current, report);
    let ovl = read.ovl as *mut OVERLAPPED;
    unsafe {
        let status = match result {
            Ok(()) => {
                let n = report.len().min(read.len);
                std::ptr::copy_nonoverlapping(report.as_ptr(), read.buf as *mut u8, n);
                (*ovl).InternalHigh = n;
                STATUS_SUCCESS_USIZE
            }
            // Our GetOverlappedResult hook hands this to the game as the last error.
            Err(hr) => hr_to_win32(hr) as usize,
        };
        // Once `Internal` is set the game may reuse the OVERLAPPED.
        let event = (*ovl).hEvent;
        fence(Ordering::Release);
        std::ptr::write_volatile(&mut (*ovl).Internal, status);
        if !event.is_null() {
            SetEvent(event);
        }
    }
}

fn handle_irp(irp: &mut Irp) -> HRESULT {
    let Some(rt) = RUNTIME.get() else {
        return iohook_invoke_next(irp);
    };
    let ours = match irp.op {
        IrpOp::Open => irp.open_filename.eq_ignore_ascii_case(IO4_PATH),
        _ => irp.fd as usize == rt.fd,
    };
    if !ours {
        return iohook_invoke_next(irp);
    }

    let raw = rt.board.device.raw();
    match irp.op {
        IrpOp::Open => {
            let hr = raw.map_or(S_OK, |raw| raw.on_open());
            if !failed(hr) {
                dprintf!("USB I/O(IO4): Device opened\n");
                irp.fd = rt.fd as HANDLE;
            }
            hr
        }
        IrpOp::Close => {
            rt.session.fetch_add(1, Ordering::AcqRel);
            if let Some(raw) = raw {
                raw.on_close();
            }
            dprintf!("USB I/O(IO4): Device closed\n");
            S_OK
        }
        IrpOp::Cancel => {
            rt.session.fetch_add(1, Ordering::AcqRel);
            S_OK
        }
        IrpOp::Read => handle_read(rt, irp),
        IrpOp::Write => rt.board.write_report(unsafe { irp.read_write_bytes() }),
        IrpOp::Ioctl => {
            if let Some(hr) = raw.and_then(|raw| raw_ioctl(&*raw, irp)) {
                return hr;
            }
            match irp.ioctl {
                IOCTL_HID_GET_INPUT_REPORT => handle_read(rt, irp),
                IOCTL_HID_SET_OUTPUT_REPORT => {
                    rt.board.write_report(unsafe { irp.read_write_bytes() })
                }
                _ => dispatch_ioctl(&*rt.board.device, irp),
            }
        }
        _ => hr_from_win32(ERROR_INVALID_FUNCTION),
    }
}

fn handle_read(rt: &Runtime, irp: &mut Irp) -> HRESULT {
    let session = rt.session.load(Ordering::Acquire);
    if irp.ovl.is_null() {
        let current = || rt.session.load(Ordering::Acquire) == session;
        let mut report = Vec::new();
        return match rt.board.wait_report(irp.read_len, current, &mut report) {
            Ok(()) => unsafe { irp.write_read_bytes(&report) },
            Err(hr) => hr,
        };
    }
    unsafe {
        (*irp.ovl).Internal = STATUS_PENDING_USIZE;
        (*irp.ovl).InternalHigh = 0;
        if !(*irp.ovl).hEvent.is_null() {
            ResetEvent((*irp.ovl).hEvent);
        }
    }
    let _ = rt.reads.lock().unwrap().send(PendingRead {
        ovl: irp.ovl as usize,
        buf: irp.read_ptr as usize,
        len: irp.read_len,
        session,
    });
    hr_from_win32(ERROR_IO_PENDING)
}
