use std::ffi::c_void;
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Devices::Communication::{
    ClearCommError, EscapeCommFunction, GetCommModemStatus, GetCommState, GetCommTimeouts,
    PurgeComm, SetCommMask, SetCommState, SetCommTimeouts, SetupComm, WaitCommEvent, COMMTIMEOUTS,
    COMSTAT, DCB,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, BOOL, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING,
    ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE, HMODULE, INVALID_HANDLE_VALUE, S_OK,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileA, CreateFileW, GetFileType, ReadFile, SetFilePointer, SetFilePointerEx, WriteFile,
    FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{SetEvent, WaitForSingleObject, INFINITE};
use windows_sys::Win32::System::IO::{
    CancelIo, CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};

use crate::ansi::ansi_to_wide;
use crate::iobuf::{hr_from_win32, hr_to_win32, succeeded, IoBuf};
use crate::path::path_transform;
use crate::pe::{hook_table_apply, HookSymbol};
use crate::procaddr::proc_addr_table_push;
use crate::serial::{
    IOCTL_SERIAL_CLR_DTR, IOCTL_SERIAL_CLR_RTS, IOCTL_SERIAL_GET_BAUD_RATE,
    IOCTL_SERIAL_GET_COMMSTATUS, IOCTL_SERIAL_GET_LINE_CONTROL, IOCTL_SERIAL_GET_MODEMSTATUS,
    IOCTL_SERIAL_GET_TIMEOUTS, IOCTL_SERIAL_PURGE, IOCTL_SERIAL_SET_BAUD_RATE,
    IOCTL_SERIAL_SET_DTR, IOCTL_SERIAL_SET_LINE_CONTROL, IOCTL_SERIAL_SET_QUEUE_SIZE,
    IOCTL_SERIAL_SET_RTS, IOCTL_SERIAL_SET_TIMEOUTS, IOCTL_SERIAL_SET_WAIT_MASK,
    IOCTL_SERIAL_WAIT_ON_MASK,
};

pub const E_PENDING: HRESULT = 0x8000_000Au32 as i32;

pub const STATUS_PENDING_USIZE: usize = 0x0000_0103;
pub const STATUS_SUCCESS_USIZE: usize = 0x0000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrpOp {
    Open,
    Close,
    Read,
    Write,
    Ioctl,
    Seek,
    Ftype,
    Cancel,
}

pub struct Irp {
    pub op: IrpOp,
    pub next_handler: usize,
    pub fd: HANDLE,
    pub open_filename: String,
    pub open_access: u32,
    pub open_share: u32,
    pub open_security: *const c_void,
    pub open_template: HANDLE,
    pub open_creation: u32,
    pub open_flags: u32,
    /// What `GetLastError` says after a file was opened: Windows says there whether a file that
    /// was to be made was there already, and programs go by it.
    pub open_last_error: u32,
    pub ovl: *mut OVERLAPPED,
    pub ioctl: u32,
    pub read_ptr: *mut u8,
    pub read_len: usize,
    pub read_pos: usize,
    pub write_ptr: *const u8,
    pub write_len: usize,
    pub write_pos: usize,
    pub file_type: u32,
    pub seek_offset: i64,
    pub seek_origin: u32,
    pub seek_pos: u64,
}

impl Irp {
    pub fn new(op: IrpOp) -> Self {
        Self {
            op,
            next_handler: 0,
            fd: ptr::null_mut(),
            open_filename: String::new(),
            open_access: 0,
            open_share: 0,
            open_security: ptr::null(),
            open_template: ptr::null_mut(),
            open_creation: 0,
            open_flags: 0,
            open_last_error: ERROR_SUCCESS,
            ovl: ptr::null_mut(),
            ioctl: 0,
            read_ptr: ptr::null_mut(),
            read_len: 0,
            read_pos: 0,
            write_ptr: ptr::null(),
            write_len: 0,
            write_pos: 0,
            file_type: 0,
            seek_offset: 0,
            seek_origin: 0,
            seek_pos: 0,
        }
    }

    pub unsafe fn read_iobuf(&mut self) -> IoBuf<'_> {
        let slice = if self.read_ptr.is_null() || self.read_len == 0 {
            &mut []
        } else {
            std::slice::from_raw_parts_mut(self.read_ptr, self.read_len)
        };
        IoBuf { bytes: slice, pos: self.read_pos }
    }

    pub unsafe fn write_read_bytes(&mut self, data: &[u8]) -> HRESULT {
        let mut buf = self.read_iobuf();
        let hr = buf.write(data);
        self.read_pos = buf.pos;
        hr
    }

    pub unsafe fn read_write_bytes(&self) -> &[u8] {
        if self.write_ptr.is_null() || self.write_len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(
                self.write_ptr.add(self.write_pos),
                self.write_len - self.write_pos,
            )
        }
    }
}

pub type IrpHandlerFn = fn(&mut Irp) -> HRESULT;

static HANDLERS: OnceLock<Mutex<Vec<IrpHandlerFn>>> = OnceLock::new();
static VIRTUAL_FDS: OnceLock<Mutex<Vec<usize>>> = OnceLock::new();
static INIT: OnceLock<()> = OnceLock::new();

static mut NEXT_CREATE_FILE_A: *const c_void = ptr::null();
static mut NEXT_CREATE_FILE_W: *const c_void = ptr::null();
static mut NEXT_CLOSE_HANDLE: *const c_void = ptr::null();
static mut NEXT_READ_FILE: *const c_void = ptr::null();
static mut NEXT_WRITE_FILE: *const c_void = ptr::null();
static mut NEXT_DEVICE_IO_CONTROL: *const c_void = ptr::null();
static mut NEXT_GET_FILE_TYPE: *const c_void = ptr::null();
static mut NEXT_SET_FILE_POINTER: *const c_void = ptr::null();
static mut NEXT_SET_FILE_POINTER_EX: *const c_void = ptr::null();
static mut NEXT_GET_OVERLAPPED_RESULT: *const c_void = ptr::null();
static mut NEXT_CANCEL_IO: *const c_void = ptr::null();
static mut NEXT_CANCEL_IO_EX: *const c_void = ptr::null();
static mut NEXT_GET_COMM_STATE: *const c_void = ptr::null();
static mut NEXT_SET_COMM_STATE: *const c_void = ptr::null();
static mut NEXT_GET_COMM_TIMEOUTS: *const c_void = ptr::null();
static mut NEXT_SET_COMM_TIMEOUTS: *const c_void = ptr::null();
static mut NEXT_CLEAR_COMM_ERROR: *const c_void = ptr::null();
static mut NEXT_PURGE_COMM: *const c_void = ptr::null();
static mut NEXT_SETUP_COMM: *const c_void = ptr::null();
static mut NEXT_ESCAPE_COMM_FUNCTION: *const c_void = ptr::null();
static mut NEXT_GET_COMM_MODEM_STATUS: *const c_void = ptr::null();
static mut NEXT_SET_COMM_MASK: *const c_void = ptr::null();
static mut NEXT_WAIT_COMM_EVENT: *const c_void = ptr::null();

fn handlers() -> &'static Mutex<Vec<IrpHandlerFn>> {
    HANDLERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn virtual_fds() -> &'static Mutex<Vec<usize>> {
    VIRTUAL_FDS.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn is_virtual_fd(fd: HANDLE) -> bool {
    if fd.is_null() || fd == INVALID_HANDLE_VALUE {
        return false;
    }
    let val = fd as usize;
    virtual_fds().lock().map(|g| g.contains(&val)).unwrap_or(false)
}

fn register_virtual_fd(fd: HANDLE) {
    let val = fd as usize;
    if let Ok(mut g) = virtual_fds().lock() {
        if !g.contains(&val) {
            g.push(val);
        }
    }
}

/// Opens a genuine OS `NUL` handle to act as a unique kernel-valid virtual device FD.
pub fn iohook_open_nul_fd() -> Result<HANDLE, HRESULT> {
    iohook_init();
    unsafe {
        let nul: Vec<u16> = "NUL\0".encode_utf16().collect();
        let real_create: unsafe extern "system" fn(
            *const u16,
            u32,
            u32,
            *const c_void,
            u32,
            u32,
            HANDLE,
        ) -> HANDLE = std::mem::transmute(NEXT_CREATE_FILE_W);

        let fd = real_create(
            nul.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        );
        if fd == INVALID_HANDLE_VALUE || fd.is_null() {
            return Err(hr_from_win32(GetLastError()));
        }
        register_virtual_fd(fd);
        Ok(fd)
    }
}

pub fn iohook_push_handler(handler: IrpHandlerFn) -> HRESULT {
    iohook_init();
    if let Ok(mut g) = handlers().lock() {
        g.push(handler);
    }
    S_OK
}

/// Invokes the next handler in the IRP chain, or dispatches to real Win32 I/O at the end.
pub fn iohook_invoke_next(irp: &mut Irp) -> HRESULT {
    let next_fn = {
        let guard = match handlers().lock() {
            Ok(g) => g,
            Err(_) => return hr_from_win32(windows_sys::Win32::Foundation::ERROR_GEN_FAILURE),
        };
        if irp.next_handler < guard.len() {
            let f = guard[irp.next_handler];
            irp.next_handler += 1;
            Some(f)
        } else {
            None
        }
    };

    if let Some(handler) = next_fn {
        handler(irp)
    } else {
        dispatch_real_irp(irp)
    }
}

fn dispatch_real_irp(irp: &mut Irp) -> HRESULT {
    unsafe {
        match irp.op {
            IrpOp::Open => {
                let real_create: unsafe extern "system" fn(
                    *const u16,
                    u32,
                    u32,
                    *const c_void,
                    u32,
                    u32,
                    HANDLE,
                ) -> HANDLE = std::mem::transmute(NEXT_CREATE_FILE_W);
                let moved = path_transform(&irp.open_filename);
                let path = moved.as_ref().unwrap_or(&irp.open_filename);
                let w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
                let fd = real_create(
                    w.as_ptr(),
                    irp.open_access,
                    irp.open_share,
                    irp.open_security,
                    irp.open_creation,
                    irp.open_flags,
                    irp.open_template,
                );
                if fd == INVALID_HANDLE_VALUE {
                    hr_from_win32(GetLastError())
                } else {
                    irp.open_last_error = GetLastError();
                    crate::watch::opened(path, irp.open_access, fd);
                    irp.fd = fd;
                    S_OK
                }
            }
            IrpOp::Close => {
                let real_close: unsafe extern "system" fn(HANDLE) -> BOOL =
                    std::mem::transmute(NEXT_CLOSE_HANDLE);
                if real_close(irp.fd) != 0 {
                    S_OK
                } else {
                    hr_from_win32(GetLastError())
                }
            }
            IrpOp::Read => {
                let real_read: unsafe extern "system" fn(
                    HANDLE,
                    *mut c_void,
                    u32,
                    *mut u32,
                    *mut OVERLAPPED,
                ) -> BOOL = std::mem::transmute(NEXT_READ_FILE);
                let mut nread: u32 = 0;
                let ok = real_read(
                    irp.fd,
                    irp.read_ptr as *mut c_void,
                    irp.read_len as u32,
                    if irp.ovl.is_null() { &mut nread } else { ptr::null_mut() },
                    irp.ovl,
                );
                if ok != 0 {
                    irp.read_pos = nread as usize;
                    S_OK
                } else {
                    hr_from_win32(GetLastError())
                }
            }
            IrpOp::Write => {
                let real_write: unsafe extern "system" fn(
                    HANDLE,
                    *const c_void,
                    u32,
                    *mut u32,
                    *mut OVERLAPPED,
                ) -> BOOL = std::mem::transmute(NEXT_WRITE_FILE);
                let mut nwritten: u32 = 0;
                let ok = real_write(
                    irp.fd,
                    irp.write_ptr as *const c_void,
                    irp.write_len as u32,
                    if irp.ovl.is_null() { &mut nwritten } else { ptr::null_mut() },
                    irp.ovl,
                );
                if ok != 0 {
                    irp.write_pos = nwritten as usize;
                    S_OK
                } else {
                    hr_from_win32(GetLastError())
                }
            }
            IrpOp::Ioctl => {
                let real_ioctl: unsafe extern "system" fn(
                    HANDLE,
                    u32,
                    *const c_void,
                    u32,
                    *mut c_void,
                    u32,
                    *mut u32,
                    *mut OVERLAPPED,
                ) -> BOOL = std::mem::transmute(NEXT_DEVICE_IO_CONTROL);
                let mut nbytes: u32 = 0;
                let ok = real_ioctl(
                    irp.fd,
                    irp.ioctl,
                    irp.write_ptr as *const c_void,
                    irp.write_len as u32,
                    irp.read_ptr as *mut c_void,
                    irp.read_len as u32,
                    &mut nbytes,
                    irp.ovl,
                );
                if ok != 0 {
                    irp.read_pos = nbytes as usize;
                    S_OK
                } else {
                    hr_from_win32(GetLastError())
                }
            }
            IrpOp::Ftype => {
                let real_ftype: unsafe extern "system" fn(HANDLE) -> u32 =
                    std::mem::transmute(NEXT_GET_FILE_TYPE);
                irp.file_type = real_ftype(irp.fd);
                S_OK
            }
            IrpOp::Seek => {
                let real_seek: unsafe extern "system" fn(HANDLE, i64, *mut i64, u32) -> BOOL =
                    std::mem::transmute(NEXT_SET_FILE_POINTER_EX);
                let mut new_pos: i64 = 0;
                if real_seek(irp.fd, irp.seek_offset, &mut new_pos, irp.seek_origin) != 0 {
                    irp.seek_pos = new_pos as u64;
                    S_OK
                } else {
                    hr_from_win32(GetLastError())
                }
            }
            IrpOp::Cancel => S_OK,
        }
    }
}

fn dispatch_irp(irp: &mut Irp) -> HRESULT {
    irp.next_handler = 0;
    iohook_invoke_next(irp)
}

unsafe fn wstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

unsafe fn complete_sync_ovl(ovl: *mut OVERLAPPED, transferred: usize) {
    if !ovl.is_null() {
        std::ptr::addr_of_mut!((*ovl).InternalHigh).write_unaligned(transferred);
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        std::ptr::addr_of_mut!((*ovl).Internal).write_unaligned(STATUS_SUCCESS_USIZE);
        let h_event = std::ptr::addr_of!((*ovl).hEvent).read_unaligned();
        if !h_event.is_null() {
            SetEvent(h_event);
        }
    }
}

unsafe extern "system" fn hook_create_file_a(
    filename: *const u8,
    access: u32,
    share_mode: u32,
    sec: *const c_void,
    creation: u32,
    flags: u32,
    template: HANDLE,
) -> HANDLE {
    if filename.is_null() {
        let next: unsafe extern "system" fn(
            *const u8,
            u32,
            u32,
            *const c_void,
            u32,
            u32,
            HANDLE,
        ) -> HANDLE = std::mem::transmute(NEXT_CREATE_FILE_A);
        return next(filename, access, share_mode, sec, creation, flags, template);
    }

    let wide = ansi_to_wide(filename);
    hook_create_file_w(wide.as_ptr(), access, share_mode, sec, creation, flags, template)
}

unsafe extern "system" fn hook_create_file_w(
    filename: *const u16,
    access: u32,
    share_mode: u32,
    sec: *const c_void,
    creation: u32,
    flags: u32,
    template: HANDLE,
) -> HANDLE {
    if filename.is_null() {
        let next: unsafe extern "system" fn(
            *const u16,
            u32,
            u32,
            *const c_void,
            u32,
            u32,
            HANDLE,
        ) -> HANDLE = std::mem::transmute(NEXT_CREATE_FILE_W);
        return next(filename, access, share_mode, sec, creation, flags, template);
    }

    let mut irp = Irp::new(IrpOp::Open);
    irp.open_filename = wstr_to_string(filename);
    irp.open_access = access;
    irp.open_share = share_mode;
    irp.open_security = sec;
    irp.open_template = template;
    irp.open_creation = creation;
    irp.open_flags = flags;

    let hr = dispatch_irp(&mut irp);
    if succeeded(hr) {
        SetLastError(irp.open_last_error);
        irp.fd
    } else {
        SetLastError(hr_to_win32(hr));
        INVALID_HANDLE_VALUE
    }
}

unsafe extern "system" fn hook_close_handle(fd: HANDLE) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE) -> BOOL =
            std::mem::transmute(NEXT_CLOSE_HANDLE);
        crate::watch::closed(fd);
        return next(fd);
    }

    let mut irp = Irp::new(IrpOp::Close);
    irp.fd = fd;
    let hr = dispatch_irp(&mut irp);
    if succeeded(hr) {
        SetLastError(ERROR_SUCCESS);
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_read_file(
    fd: HANDLE,
    buf: *mut c_void,
    nbytes: u32,
    nread: *mut u32,
    ovl: *mut OVERLAPPED,
) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(
            HANDLE,
            *mut c_void,
            u32,
            *mut u32,
            *mut OVERLAPPED,
        ) -> BOOL = std::mem::transmute(NEXT_READ_FILE);
        return next(fd, buf, nbytes, nread, ovl);
    }

    let mut irp = Irp::new(IrpOp::Read);
    irp.fd = fd;
    irp.read_ptr = buf as *mut u8;
    irp.read_len = nbytes as usize;
    irp.ovl = ovl;

    let hr = dispatch_irp(&mut irp);
    if hr == hr_from_win32(ERROR_IO_PENDING) || hr == E_PENDING {
        if !nread.is_null() {
            *nread = 0;
        }
        SetLastError(ERROR_IO_PENDING);
        return 0;
    }

    if succeeded(hr) {
        if !nread.is_null() {
            *nread = irp.read_pos as u32;
        }
        complete_sync_ovl(ovl, irp.read_pos);
        SetLastError(ERROR_SUCCESS);
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_write_file(
    fd: HANDLE,
    buf: *const c_void,
    nbytes: u32,
    nwritten: *mut u32,
    ovl: *mut OVERLAPPED,
) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(
            HANDLE,
            *const c_void,
            u32,
            *mut u32,
            *mut OVERLAPPED,
        ) -> BOOL = std::mem::transmute(NEXT_WRITE_FILE);
        let done = next(fd, buf, nbytes, nwritten, ovl);
        if done != 0 {
            crate::watch::written(fd);
        }
        return done;
    }

    let mut irp = Irp::new(IrpOp::Write);
    irp.fd = fd;
    irp.write_ptr = buf as *const u8;
    irp.write_len = nbytes as usize;
    irp.ovl = ovl;

    let hr = dispatch_irp(&mut irp);
    if hr == hr_from_win32(ERROR_IO_PENDING) || hr == E_PENDING {
        if !nwritten.is_null() {
            *nwritten = 0;
        }
        SetLastError(ERROR_IO_PENDING);
        return 0;
    }

    if succeeded(hr) {
        let written = if irp.write_pos > 0 { irp.write_pos } else { irp.write_len };
        if !nwritten.is_null() {
            *nwritten = written as u32;
        }
        complete_sync_ovl(ovl, written);
        SetLastError(ERROR_SUCCESS);
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_device_io_control(
    fd: HANDLE,
    code: u32,
    in_buf: *const c_void,
    in_len: u32,
    out_buf: *mut c_void,
    out_len: u32,
    bytes_returned: *mut u32,
    ovl: *mut OVERLAPPED,
) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(
            HANDLE,
            u32,
            *const c_void,
            u32,
            *mut c_void,
            u32,
            *mut u32,
            *mut OVERLAPPED,
        ) -> BOOL = std::mem::transmute(NEXT_DEVICE_IO_CONTROL);
        return next(fd, code, in_buf, in_len, out_buf, out_len, bytes_returned, ovl);
    }

    let mut irp = Irp::new(IrpOp::Ioctl);
    irp.fd = fd;
    irp.ioctl = code;
    irp.write_ptr = in_buf as *const u8;
    irp.write_len = in_len as usize;
    irp.read_ptr = out_buf as *mut u8;
    irp.read_len = out_len as usize;
    irp.ovl = ovl;

    let hr = dispatch_irp(&mut irp);
    if hr == hr_from_win32(ERROR_IO_PENDING) || hr == E_PENDING {
        SetLastError(ERROR_IO_PENDING);
        return 0;
    }

    if succeeded(hr) {
        if !bytes_returned.is_null() {
            *bytes_returned = irp.read_pos as u32;
        }
        complete_sync_ovl(ovl, irp.read_pos);
        SetLastError(ERROR_SUCCESS);
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_get_overlapped_result(
    fd: HANDLE,
    ovl: *mut OVERLAPPED,
    transferred: *mut u32,
    wait: BOOL,
) -> BOOL {
    if !is_virtual_fd(fd) || ovl.is_null() {
        let next: unsafe extern "system" fn(HANDLE, *mut OVERLAPPED, *mut u32, BOOL) -> BOOL =
            std::mem::transmute(NEXT_GET_OVERLAPPED_RESULT);
        return next(fd, ovl, transferred, wait);
    }

    loop {
        let status = std::ptr::read_volatile(&(*ovl).Internal);
        if status != STATUS_PENDING_USIZE {
            if !transferred.is_null() {
                *transferred = std::ptr::read_volatile(&(*ovl).InternalHigh) as u32;
            }
            if status == STATUS_SUCCESS_USIZE {
                SetLastError(ERROR_SUCCESS);
                return 1;
            } else {
                SetLastError(status as u32);
                return 0;
            }
        }

        if wait == 0 {
            SetLastError(ERROR_IO_INCOMPLETE);
            return 0;
        }

        let ev = (*ovl).hEvent;
        if !ev.is_null() {
            let res = WaitForSingleObject(ev, INFINITE);
            if res != WAIT_OBJECT_0 {
                SetLastError(GetLastError());
                return 0;
            }
        } else {
            std::thread::yield_now();
        }
    }
}

unsafe extern "system" fn hook_cancel_io(fd: HANDLE) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE) -> BOOL = std::mem::transmute(NEXT_CANCEL_IO);
        return next(fd);
    }
    let mut irp = Irp::new(IrpOp::Cancel);
    irp.fd = fd;
    let hr = dispatch_irp(&mut irp);
    if succeeded(hr) {
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_cancel_io_ex(fd: HANDLE, ovl: *const OVERLAPPED) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, *const OVERLAPPED) -> BOOL =
            std::mem::transmute(NEXT_CANCEL_IO_EX);
        return next(fd, ovl);
    }
    let mut irp = Irp::new(IrpOp::Cancel);
    irp.fd = fd;
    irp.ovl = ovl as *mut OVERLAPPED;
    let hr = dispatch_irp(&mut irp);
    if succeeded(hr) {
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_get_file_type(fd: HANDLE) -> u32 {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE) -> u32 =
            std::mem::transmute(NEXT_GET_FILE_TYPE);
        return next(fd);
    }
    let mut irp = Irp::new(IrpOp::Ftype);
    irp.fd = fd;
    let hr = dispatch_irp(&mut irp);
    if succeeded(hr) && irp.file_type != 0 {
        irp.file_type
    } else {
        windows_sys::Win32::Storage::FileSystem::FILE_TYPE_CHAR
    }
}

unsafe extern "system" fn hook_set_file_pointer(
    fd: HANDLE,
    dist: i32,
    dist_high: *mut i32,
    method: u32,
) -> u32 {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, i32, *mut i32, u32) -> u32 =
            std::mem::transmute(NEXT_SET_FILE_POINTER);
        return next(fd, dist, dist_high, method);
    }
    let hi = if dist_high.is_null() { 0i64 } else { *dist_high as i64 };
    let mut irp = Irp::new(IrpOp::Seek);
    irp.fd = fd;
    irp.seek_offset = (hi << 32) | (dist as u32 as i64);
    irp.seek_origin = method;
    let hr = dispatch_irp(&mut irp);
    if succeeded(hr) {
        if !dist_high.is_null() {
            *dist_high = (irp.seek_pos >> 32) as i32;
        }
        SetLastError(ERROR_SUCCESS);
        irp.seek_pos as u32
    } else {
        SetLastError(hr_to_win32(hr));
        u32::MAX
    }
}

unsafe extern "system" fn hook_set_file_pointer_ex(
    fd: HANDLE,
    dist: i64,
    new_pos: *mut i64,
    method: u32,
) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, i64, *mut i64, u32) -> BOOL =
            std::mem::transmute(NEXT_SET_FILE_POINTER_EX);
        return next(fd, dist, new_pos, method);
    }
    let mut irp = Irp::new(IrpOp::Seek);
    irp.fd = fd;
    irp.seek_offset = dist;
    irp.seek_origin = method;
    let hr = dispatch_irp(&mut irp);
    if succeeded(hr) {
        if !new_pos.is_null() {
            *new_pos = irp.seek_pos as i64;
        }
        SetLastError(ERROR_SUCCESS);
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

// --- Serial Comm Win32 API -> IOCTL_SERIAL_* bridge ---

#[repr(C)]
pub struct SerialStatus {
    pub errors: u32,
    pub hold_reasons: u32,
    pub amount_in_in_queue: u32,
    pub amount_in_out_queue: u32,
    pub eof_received: u8,
    pub wait_for_immediate: u8,
}

unsafe fn call_virtual_ioctl(
    fd: HANDLE,
    ioctl: u32,
    in_slice: &[u8],
    out_slice: &mut [u8],
) -> HRESULT {
    let mut irp = Irp::new(IrpOp::Ioctl);
    irp.fd = fd;
    irp.ioctl = ioctl;
    irp.write_ptr = in_slice.as_ptr();
    irp.write_len = in_slice.len();
    irp.read_ptr = out_slice.as_mut_ptr();
    irp.read_len = out_slice.len();
    dispatch_irp(&mut irp)
}

unsafe extern "system" fn hook_get_comm_state(fd: HANDLE, dcb: *mut DCB) -> BOOL {
    if !is_virtual_fd(fd) || dcb.is_null() {
        let next: unsafe extern "system" fn(HANDLE, *mut DCB) -> BOOL =
            std::mem::transmute(NEXT_GET_COMM_STATE);
        return next(fd, dcb);
    }
    let mut baud: u32 = 115200;
    let mut baud_bytes = [0u8; 4];
    if succeeded(call_virtual_ioctl(fd, IOCTL_SERIAL_GET_BAUD_RATE, &[], &mut baud_bytes)) {
        baud = u32::from_le_bytes(baud_bytes);
    }
    let mut lc = [0u8; 3];
    let _ = call_virtual_ioctl(fd, IOCTL_SERIAL_GET_LINE_CONTROL, &[], &mut lc);
    (*dcb).DCBlength = std::mem::size_of::<DCB>() as u32;
    (*dcb).BaudRate = baud;
    (*dcb).StopBits = lc[0];
    (*dcb).Parity = lc[1];
    (*dcb).ByteSize = if lc[2] == 0 { 8 } else { lc[2] };
    SetLastError(ERROR_SUCCESS);
    1
}

unsafe extern "system" fn hook_set_comm_state(fd: HANDLE, dcb: *const DCB) -> BOOL {
    if !is_virtual_fd(fd) || dcb.is_null() {
        let next: unsafe extern "system" fn(HANDLE, *const DCB) -> BOOL =
            std::mem::transmute(NEXT_SET_COMM_STATE);
        return next(fd, dcb);
    }
    let baud = (*dcb).BaudRate.to_le_bytes();
    let _ = call_virtual_ioctl(fd, IOCTL_SERIAL_SET_BAUD_RATE, &baud, &mut []);
    let lc = [(*dcb).StopBits, (*dcb).Parity, (*dcb).ByteSize];
    let _ = call_virtual_ioctl(fd, IOCTL_SERIAL_SET_LINE_CONTROL, &lc, &mut []);
    SetLastError(ERROR_SUCCESS);
    1
}

unsafe extern "system" fn hook_get_comm_timeouts(fd: HANDLE, to: *mut COMMTIMEOUTS) -> BOOL {
    if !is_virtual_fd(fd) || to.is_null() {
        let next: unsafe extern "system" fn(HANDLE, *mut COMMTIMEOUTS) -> BOOL =
            std::mem::transmute(NEXT_GET_COMM_TIMEOUTS);
        return next(fd, to);
    }
    let mut out = [0u8; std::mem::size_of::<COMMTIMEOUTS>()];
    let hr = call_virtual_ioctl(fd, IOCTL_SERIAL_GET_TIMEOUTS, &[], &mut out);
    if succeeded(hr) {
        ptr::copy_nonoverlapping(out.as_ptr(), to as *mut u8, out.len());
        SetLastError(ERROR_SUCCESS);
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_set_comm_timeouts(fd: HANDLE, to: *const COMMTIMEOUTS) -> BOOL {
    if !is_virtual_fd(fd) || to.is_null() {
        let next: unsafe extern "system" fn(HANDLE, *const COMMTIMEOUTS) -> BOOL =
            std::mem::transmute(NEXT_SET_COMM_TIMEOUTS);
        return next(fd, to);
    }
    let input = std::slice::from_raw_parts(to as *const u8, std::mem::size_of::<COMMTIMEOUTS>());
    let hr = call_virtual_ioctl(fd, IOCTL_SERIAL_SET_TIMEOUTS, input, &mut []);
    if succeeded(hr) {
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_clear_comm_error(
    fd: HANDLE,
    errors: *mut u32,
    stat: *mut COMSTAT,
) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, *mut u32, *mut COMSTAT) -> BOOL =
            std::mem::transmute(NEXT_CLEAR_COMM_ERROR);
        return next(fd, errors, stat);
    }
    let mut raw = [0u8; std::mem::size_of::<SerialStatus>()];
    let hr = call_virtual_ioctl(fd, IOCTL_SERIAL_GET_COMMSTATUS, &[], &mut raw);
    if succeeded(hr) {
        let ss = &*(raw.as_ptr() as *const SerialStatus);
        if !errors.is_null() {
            *errors = ss.errors;
        }
        if !stat.is_null() {
            ptr::write_bytes(stat, 0, 1);
            (*stat).cbInQue = ss.amount_in_in_queue;
            (*stat).cbOutQue = ss.amount_in_out_queue;
        }
        SetLastError(ERROR_SUCCESS);
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_purge_comm(fd: HANDLE, flags: u32) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, u32) -> BOOL =
            std::mem::transmute(NEXT_PURGE_COMM);
        return next(fd, flags);
    }
    let hr = call_virtual_ioctl(fd, IOCTL_SERIAL_PURGE, &flags.to_le_bytes(), &mut []);
    if succeeded(hr) {
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_setup_comm(fd: HANDLE, in_q: u32, out_q: u32) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, u32, u32) -> BOOL =
            std::mem::transmute(NEXT_SETUP_COMM);
        return next(fd, in_q, out_q);
    }
    let mut q = [0u8; 8];
    q[0..4].copy_from_slice(&in_q.to_le_bytes());
    q[4..8].copy_from_slice(&out_q.to_le_bytes());
    let hr = call_virtual_ioctl(fd, IOCTL_SERIAL_SET_QUEUE_SIZE, &q, &mut []);
    if succeeded(hr) {
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_escape_comm_function(fd: HANDLE, func: u32) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, u32) -> BOOL =
            std::mem::transmute(NEXT_ESCAPE_COMM_FUNCTION);
        return next(fd, func);
    }
    let ioctl = match func {
        5 => IOCTL_SERIAL_SET_DTR,
        6 => IOCTL_SERIAL_CLR_DTR,
        3 => IOCTL_SERIAL_SET_RTS,
        4 => IOCTL_SERIAL_CLR_RTS,
        _ => return 1,
    };
    let hr = call_virtual_ioctl(fd, ioctl, &[], &mut []);
    if succeeded(hr) {
        1
    } else {
        SetLastError(hr_to_win32(hr));
        0
    }
}

unsafe extern "system" fn hook_get_comm_modem_status(fd: HANDLE, status: *mut u32) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, *mut u32) -> BOOL =
            std::mem::transmute(NEXT_GET_COMM_MODEM_STATUS);
        return next(fd, status);
    }
    let mut out = [0u8; 4];
    let _ = call_virtual_ioctl(fd, IOCTL_SERIAL_GET_MODEMSTATUS, &[], &mut out);
    if !status.is_null() {
        *status = u32::from_le_bytes(out);
    }
    1
}

unsafe extern "system" fn hook_set_comm_mask(fd: HANDLE, mask: u32) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, u32) -> BOOL =
            std::mem::transmute(NEXT_SET_COMM_MASK);
        return next(fd, mask);
    }
    let _ = call_virtual_ioctl(fd, IOCTL_SERIAL_SET_WAIT_MASK, &mask.to_le_bytes(), &mut []);
    1
}

unsafe extern "system" fn hook_wait_comm_event(
    fd: HANDLE,
    evt_mask: *mut u32,
    ovl: *mut OVERLAPPED,
) -> BOOL {
    if !is_virtual_fd(fd) {
        let next: unsafe extern "system" fn(HANDLE, *mut u32, *mut OVERLAPPED) -> BOOL =
            std::mem::transmute(NEXT_WAIT_COMM_EVENT);
        return next(fd, evt_mask, ovl);
    }
    let mut out = [0u8; 4];
    let _ = call_virtual_ioctl(fd, IOCTL_SERIAL_WAIT_ON_MASK, &[], &mut out);
    if !evt_mask.is_null() {
        *evt_mask = u32::from_le_bytes(out);
    }
    complete_sync_ovl(ovl, 4);
    1
}

pub(crate) fn iohook_init() {
    INIT.get_or_init(|| unsafe {
        let k32: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(k32.as_ptr());
        if !hmod.is_null() {
            macro_rules! resolve {
                ($slot:ident, $name:literal, $fallback:expr) => {
                    $slot = GetProcAddress(hmod, concat!($name, "\0").as_ptr())
                        .map(|f| f as *const c_void)
                        .unwrap_or($fallback as *const c_void);
                };
            }
            resolve!(NEXT_CREATE_FILE_A, "CreateFileA", CreateFileA);
            resolve!(NEXT_CREATE_FILE_W, "CreateFileW", CreateFileW);
            resolve!(NEXT_CLOSE_HANDLE, "CloseHandle", CloseHandle);
            resolve!(NEXT_READ_FILE, "ReadFile", ReadFile);
            resolve!(NEXT_WRITE_FILE, "WriteFile", WriteFile);
            resolve!(NEXT_DEVICE_IO_CONTROL, "DeviceIoControl", DeviceIoControl);
            resolve!(NEXT_GET_FILE_TYPE, "GetFileType", GetFileType);
            resolve!(NEXT_SET_FILE_POINTER, "SetFilePointer", SetFilePointer);
            resolve!(NEXT_SET_FILE_POINTER_EX, "SetFilePointerEx", SetFilePointerEx);
            resolve!(NEXT_GET_OVERLAPPED_RESULT, "GetOverlappedResult", GetOverlappedResult);
            resolve!(NEXT_CANCEL_IO, "CancelIo", CancelIo);
            resolve!(NEXT_CANCEL_IO_EX, "CancelIoEx", CancelIoEx);
            resolve!(NEXT_GET_COMM_STATE, "GetCommState", GetCommState);
            resolve!(NEXT_SET_COMM_STATE, "SetCommState", SetCommState);
            resolve!(NEXT_GET_COMM_TIMEOUTS, "GetCommTimeouts", GetCommTimeouts);
            resolve!(NEXT_SET_COMM_TIMEOUTS, "SetCommTimeouts", SetCommTimeouts);
            resolve!(NEXT_CLEAR_COMM_ERROR, "ClearCommError", ClearCommError);
            resolve!(NEXT_PURGE_COMM, "PurgeComm", PurgeComm);
            resolve!(NEXT_SETUP_COMM, "SetupComm", SetupComm);
            resolve!(NEXT_ESCAPE_COMM_FUNCTION, "EscapeCommFunction", EscapeCommFunction);
            resolve!(NEXT_GET_COMM_MODEM_STATUS, "GetCommModemStatus", GetCommModemStatus);
            resolve!(NEXT_SET_COMM_MASK, "SetCommMask", SetCommMask);
            resolve!(NEXT_WAIT_COMM_EVENT, "WaitCommEvent", WaitCommEvent);
        }

        iohook_apply_hooks(ptr::null_mut());
        // Code that looks the functions up at run time.
        proc_addr_table_push(ptr::null_mut(), "kernel32.dll", &hook_symbols());
    });
}

fn hook_symbols() -> [HookSymbol; 23] {
    [
        HookSymbol::new(
            "CreateFileA",
            hook_create_file_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_CREATE_FILE_A)),
        ),
        HookSymbol::new(
            "CreateFileW",
            hook_create_file_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_CREATE_FILE_W)),
        ),
        HookSymbol::new(
            "CloseHandle",
            hook_close_handle as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_CLOSE_HANDLE)),
        ),
        HookSymbol::new(
            "ReadFile",
            hook_read_file as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_READ_FILE)),
        ),
        HookSymbol::new(
            "WriteFile",
            hook_write_file as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_WRITE_FILE)),
        ),
        HookSymbol::new(
            "DeviceIoControl",
            hook_device_io_control as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_DEVICE_IO_CONTROL)),
        ),
        HookSymbol::new(
            "GetFileType",
            hook_get_file_type as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_FILE_TYPE)),
        ),
        HookSymbol::new(
            "SetFilePointer",
            hook_set_file_pointer as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_SET_FILE_POINTER)),
        ),
        HookSymbol::new(
            "SetFilePointerEx",
            hook_set_file_pointer_ex as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_SET_FILE_POINTER_EX)),
        ),
        HookSymbol::new(
            "GetOverlappedResult",
            hook_get_overlapped_result as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_OVERLAPPED_RESULT)),
        ),
        HookSymbol::new(
            "CancelIo",
            hook_cancel_io as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_CANCEL_IO)),
        ),
        HookSymbol::new(
            "CancelIoEx",
            hook_cancel_io_ex as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_CANCEL_IO_EX)),
        ),
        HookSymbol::new(
            "GetCommState",
            hook_get_comm_state as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_COMM_STATE)),
        ),
        HookSymbol::new(
            "SetCommState",
            hook_set_comm_state as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_SET_COMM_STATE)),
        ),
        HookSymbol::new(
            "GetCommTimeouts",
            hook_get_comm_timeouts as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_COMM_TIMEOUTS)),
        ),
        HookSymbol::new(
            "SetCommTimeouts",
            hook_set_comm_timeouts as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_SET_COMM_TIMEOUTS)),
        ),
        HookSymbol::new(
            "ClearCommError",
            hook_clear_comm_error as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_CLEAR_COMM_ERROR)),
        ),
        HookSymbol::new(
            "PurgeComm",
            hook_purge_comm as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_PURGE_COMM)),
        ),
        HookSymbol::new(
            "SetupComm",
            hook_setup_comm as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_SETUP_COMM)),
        ),
        HookSymbol::new(
            "EscapeCommFunction",
            hook_escape_comm_function as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_ESCAPE_COMM_FUNCTION)),
        ),
        HookSymbol::new(
            "GetCommModemStatus",
            hook_get_comm_modem_status as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_COMM_MODEM_STATUS)),
        ),
        HookSymbol::new(
            "SetCommMask",
            hook_set_comm_mask as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_SET_COMM_MASK)),
        ),
        HookSymbol::new(
            "WaitCommEvent",
            hook_wait_comm_event as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_WAIT_COMM_EVENT)),
        ),
    ]
}

/// Hooks `target`, or every loaded module if null.
pub fn iohook_apply_hooks(target: HMODULE) {
    unsafe {
        hook_table_apply(target, "kernel32.dll", &hook_symbols());
    }
}
