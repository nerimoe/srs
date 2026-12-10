//! Cross-process transport between devices in game processes and the bus in `srs.exe`.
//!
//! Each device in each game process gets its own message-mode named pipe and server thread, so
//! commands of one device stay in order and a stuck handler never delays other devices. All wire
//! fields are fixed-size little-endian integers so 32-bit and 64-bit processes speak the same
//! protocol.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_MORE_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    E_FAIL, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, S_FALSE, S_OK,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, SetNamedPipeHandleState, TransactNamedPipe, WaitNamedPipeW,
    PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use winhook::dprintf;

use crate::command::Command;
use crate::device::{Device, Endpoint, RawDevice, Transport};
use crate::Bus;

/// Buffer size for the stack fast path. Larger messages fall back to the heap via `ERROR_MORE_DATA`.
const INLINE_BUF: usize = 4096;
const PIPE_BUF: u32 = 65536;
const MAX_MESSAGE: usize = 16 * 1024 * 1024;

// Control / handshake operations (first message on a new pipe connection).
const OP_HELLO: u8 = 1;
const OP_USED_KEYS: u8 = 2;
const OP_ATTACH: u8 = 3;

// Device operations on an attached pipe.
const MSG_DISPATCH: u8 = 10;
const MSG_RAW_OPEN: u8 = 11;
const MSG_RAW_CLOSE: u8 = 12;
const MSG_RAW_WRITE: u8 = 13;
const MSG_RAW_READ: u8 = 14;
const MSG_RAW_IOCTL: u8 = 15;

// Flags in `MSG_DISPATCH` reply header.
const FLAG_HANDLED: u8 = 1 << 0;
const FLAG_REPLY: u8 = 1 << 1;

// Flags in `OP_HELLO` device entries.
pub const DEV_FLAG_CLAIMED: u8 = 1 << 0;

/// Info about a device registered on `srs.exe`, learned during the initial handshake.
#[derive(Debug, Clone)]
pub struct DeviceSummary {
    pub id: String,
    pub claimed: bool,
    pub transport: Transport,
}

/// Callback invoked when a hook reports the config keys it read.
pub type UsedKeysFn = Arc<dyn Fn(Vec<String>) + Send + Sync>;

/// Message buffer that avoids heap allocations for normal-sized commands.
enum MsgBuf {
    Inline([u8; INLINE_BUF], usize),
    Heap(Vec<u8>),
}

impl MsgBuf {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline(buf, len) => &buf[..*len],
            Self::Heap(vec) => vec,
        }
    }
}

struct PipeHandle(HANDLE);
unsafe impl Send for PipeHandle {}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Self-relative `SECURITY_DESCRIPTOR` restricting access to the current user only.
struct UserSecurity {
    sd: *mut c_void,
}
unsafe impl Send for UserSecurity {}
unsafe impl Sync for UserSecurity {}

impl UserSecurity {
    fn current_user() -> Result<Self, String> {
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(format!("OpenProcessToken failed: {}", GetLastError()));
            }
            let _token = PipeHandle(token);

            let mut len = 0u32;
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len);
            if len == 0 {
                return Err(format!("GetTokenInformation(size) failed: {}", GetLastError()));
            }
            let mut buf = vec![0u8; len as usize];
            if GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
                return Err(format!("GetTokenInformation failed: {}", GetLastError()));
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);

            let mut sid_ptr: *mut u16 = ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr) == 0 {
                return Err(format!("ConvertSidToStringSidW failed: {}", GetLastError()));
            }
            let sid = wide_ptr_to_string(sid_ptr);
            LocalFree(sid_ptr.cast());

            // Protected DACL granting full access only to our own user SID.
            let sddl = to_wide(&format!("D:P(A;;GA;;;{sid})"));
            let mut sd: *mut c_void = ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            ) == 0
            {
                return Err(format!(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
                    GetLastError()
                ));
            }
            Ok(Self { sd })
        }
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd,
            bInheritHandle: 0,
        }
    }
}

impl Drop for UserSecurity {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            unsafe { LocalFree(self.sd) };
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
    let mut len = 0;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

fn random_pipe_name() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    let status = unsafe {
        BCryptGenRandom(
            ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(format!("BCryptGenRandom failed: 0x{:08x}", status as u32));
    }
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(format!(r"\\.\pipe\srs-{}-{hex}", std::process::id()))
}

fn create_pipe_instance(name_w: &[u16], sec: &UserSecurity, first: bool) -> Result<PipeHandle, u32> {
    let mut sa = sec.attributes();
    let open_mode = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    let pipe_mode =
        PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    let handle = unsafe {
        CreateNamedPipeW(
            name_w.as_ptr(),
            open_mode,
            pipe_mode,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUF,
            PIPE_BUF,
            0,
            &mut sa,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(unsafe { GetLastError() });
    }
    Ok(PipeHandle(handle))
}

fn read_message(handle: HANDLE) -> Result<MsgBuf, u32> {
    let mut stack = [0u8; INLINE_BUF];
    let mut read = 0u32;
    let ok = unsafe {
        ReadFile(
            handle,
            stack.as_mut_ptr(),
            stack.len() as u32,
            &mut read,
            ptr::null_mut(),
        )
    };
    if ok != 0 {
        return Ok(MsgBuf::Inline(stack, read as usize));
    }
    let err = unsafe { GetLastError() };
    if err != ERROR_MORE_DATA {
        return Err(err);
    }
    let mut vec = Vec::with_capacity(INLINE_BUF * 2);
    vec.extend_from_slice(&stack[..read as usize]);
    read_remaining(handle, &mut vec)?;
    Ok(MsgBuf::Heap(vec))
}

fn read_remaining(handle: HANDLE, vec: &mut Vec<u8>) -> Result<(), u32> {
    let mut chunk = [0u8; INLINE_BUF];
    loop {
        if vec.len() >= MAX_MESSAGE {
            return Err(windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER);
        }
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                handle,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut read,
                ptr::null_mut(),
            )
        };
        vec.extend_from_slice(&chunk[..read as usize]);
        if ok != 0 {
            return Ok(());
        }
        let err = unsafe { GetLastError() };
        if err != ERROR_MORE_DATA {
            return Err(err);
        }
    }
}

fn write_message(handle: HANDLE, data: &[u8]) -> Result<(), u32> {
    let mut written = 0u32;
    let ok = unsafe {
        WriteFile(
            handle,
            data.as_ptr(),
            data.len() as u32,
            &mut written,
            ptr::null_mut(),
        )
    };
    if ok == 0 || written as usize != data.len() {
        return Err(unsafe { GetLastError() });
    }
    Ok(())
}

fn transact_message(handle: HANDLE, req: &[u8]) -> Result<MsgBuf, u32> {
    let mut stack = [0u8; INLINE_BUF];
    let mut read = 0u32;
    let ok = unsafe {
        TransactNamedPipe(
            handle,
            req.as_ptr().cast(),
            req.len() as u32,
            stack.as_mut_ptr().cast(),
            stack.len() as u32,
            &mut read,
            ptr::null_mut(),
        )
    };
    if ok != 0 {
        return Ok(MsgBuf::Inline(stack, read as usize));
    }
    let err = unsafe { GetLastError() };
    if err != ERROR_MORE_DATA {
        return Err(err);
    }
    let mut vec = Vec::with_capacity(INLINE_BUF * 2);
    vec.extend_from_slice(&stack[..read as usize]);
    read_remaining(handle, &mut vec)?;
    Ok(MsgBuf::Heap(vec))
}

fn connect_pipe(name_w: &[u16]) -> Result<PipeHandle, u32> {
    // Retry briefly if all server instances are momentarily busy accepting.
    for _ in 0..50 {
        let handle = unsafe {
            CreateFileW(
                name_w.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            let mut mode = PIPE_READMODE_MESSAGE;
            if unsafe { SetNamedPipeHandleState(handle, &mut mode, ptr::null(), ptr::null()) } == 0
            {
                let err = unsafe { GetLastError() };
                unsafe { CloseHandle(handle) };
                return Err(err);
            }
            return Ok(PipeHandle(handle));
        }
        let err = unsafe { GetLastError() };
        if err != ERROR_PIPE_BUSY {
            return Err(err);
        }
        if unsafe { WaitNamedPipeW(name_w.as_ptr(), 100) } == 0 {
            let wait_err = unsafe { GetLastError() };
            if wait_err != windows_sys::Win32::Foundation::ERROR_SEM_TIMEOUT {
                return Err(wait_err);
            }
        }
    }
    Err(ERROR_PIPE_BUSY)
}

fn le_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le_i32(b: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

// ============================================================================
// Server (runs in srs.exe)
// ============================================================================

/// Serves the bus to any number of connected game processes.
pub struct Server {
    pipe_name: String,
    stopped: Arc<AtomicBool>,
}

impl Server {
    pub fn start(bus: &'static Bus, on_used_keys: Option<UsedKeysFn>) -> Result<Self, String> {
        let pipe_name = random_pipe_name()?;
        let sec = UserSecurity::current_user()?;
        let name_w = to_wide(&pipe_name);
        // Create the first instance before spawning the thread so the pipe exists immediately.
        let first = create_pipe_instance(&name_w, &sec, true)
            .map_err(|e| format!("CreateNamedPipeW failed: {e}"))?;

        let stopped = Arc::new(AtomicBool::new(false));
        let stop_flag = stopped.clone();
        std::thread::spawn(move || {
            let mut next = Some(first);
            while !stop_flag.load(Ordering::Acquire) {
                let pipe = match next.take() {
                    Some(p) => p,
                    None => match create_pipe_instance(&name_w, &sec, false) {
                        Ok(p) => p,
                        Err(e) => {
                            dprintf!("IPC: CreateNamedPipeW failed: {e}\n");
                            break;
                        }
                    },
                };
                let ok = unsafe { ConnectNamedPipe(pipe.0, ptr::null_mut()) };
                if ok == 0 && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED {
                    continue;
                }
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let cb = on_used_keys.clone();
                std::thread::spawn(move || serve_connection(pipe, bus, cb));
            }
        });

        Ok(Self { pipe_name, stopped })
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // Wake the acceptor thread blocked in ConnectNamedPipe.
        let name_w = to_wide(&self.pipe_name);
        let _ = connect_pipe(&name_w);
    }
}

fn serve_connection(pipe: PipeHandle, bus: &'static Bus, on_used_keys: Option<UsedKeysFn>) {
    let Ok(first) = read_message(pipe.0) else {
        return;
    };
    let req = first.as_slice();
    let Some(&op) = req.first() else {
        return;
    };
    match op {
        OP_HELLO => {
            let reply = encode_hello(bus);
            if write_message(pipe.0, &reply).is_err() {
                return;
            }
            // Control pipe stays open so the hook can report used config keys after init.
            while let Ok(msg) = read_message(pipe.0) {
                let data = msg.as_slice();
                if data.first() == Some(&OP_USED_KEYS) {
                    if let (Some(keys), Some(cb)) = (decode_used_keys(&data[1..]), &on_used_keys) {
                        cb(keys);
                    }
                    let _ = write_message(pipe.0, &[0]);
                } else {
                    break;
                }
            }
        }
        OP_ATTACH => {
            let Some(id_len) = le_u16(req, 1).map(usize::from) else {
                return;
            };
            let Some(id) = req.get(3..3 + id_len).and_then(|b| std::str::from_utf8(b).ok()) else {
                return;
            };
            let Some(device) = bus.find_device(id) else {
                let _ = write_message(pipe.0, &[0, 0]);
                return;
            };
            let claimed = u8::from(device.raw().is_some());
            if write_message(pipe.0, &[1, claimed]).is_err() {
                return;
            }
            serve_device(pipe, &device);
        }
        _ => {}
    }
}

fn encode_hello(bus: &Bus) -> Vec<u8> {
    let devices = bus.device_summaries();
    let mut out = Vec::with_capacity(4 + devices.len() * 16);
    out.extend_from_slice(&(devices.len() as u32).to_le_bytes());
    for dev in devices {
        let mut flags = 0u8;
        if dev.claimed {
            flags |= DEV_FLAG_CLAIMED;
        }
        let bytes = dev.id.as_bytes();
        out.push(flags);
        out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(bytes);
        match &dev.transport {
            Transport::Virtual => out.push(0),
            Transport::Serial { port, baud_rate, throttle_async_read } => {
                out.push(1);
                out.extend_from_slice(&port.to_le_bytes());
                out.extend_from_slice(&baud_rate.to_le_bytes());
                out.push(u8::from(*throttle_async_read));
            }
            Transport::Hid { path } => {
                out.push(2);
                let pb = path.as_bytes();
                out.extend_from_slice(&(pb.len() as u16).to_le_bytes());
                out.extend_from_slice(pb);
            }
            Transport::Ioctl { path } => {
                out.push(3);
                let pb = path.as_bytes();
                out.extend_from_slice(&(pb.len() as u16).to_le_bytes());
                out.extend_from_slice(pb);
            }
            Transport::Net => out.push(4),
        }
    }
    out
}

fn decode_used_keys(mut data: &[u8]) -> Option<Vec<String>> {
    let count = le_u32(data, 0)? as usize;
    data = &data[4..];
    let mut keys = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let len = le_u16(data, 0)? as usize;
        let bytes = data.get(2..2 + len)?;
        keys.push(std::str::from_utf8(bytes).ok()?.to_string());
        data = &data[2 + len..];
    }
    Some(keys)
}

fn serve_device(pipe: PipeHandle, device: &Device) {
    let mut reply_buf = [0u8; INLINE_BUF];
    // Reused for every command, so a poll does not allocate.
    let mut out = Vec::new();
    loop {
        let Ok(msg) = read_message(pipe.0) else {
            return;
        };
        let req = msg.as_slice();
        let Some(&tag) = req.first() else {
            return;
        };
        let ok = match tag {
            MSG_DISPATCH => handle_dispatch(pipe.0, device, &req[1..], &mut reply_buf, &mut out),
            MSG_RAW_OPEN => {
                let hr = device.raw().map_or(S_OK, |r| r.on_open());
                write_message(pipe.0, &hr.to_le_bytes()).is_ok()
            }
            MSG_RAW_CLOSE => {
                if let Some(raw) = device.raw() {
                    raw.on_close();
                }
                write_message(pipe.0, &[0]).is_ok()
            }
            MSG_RAW_WRITE => {
                let hr = device.raw().map_or(S_OK, |r| r.on_write(&req[1..]));
                write_message(pipe.0, &hr.to_le_bytes()).is_ok()
            }
            MSG_RAW_READ => handle_raw_read(pipe.0, device, &req[1..], &mut reply_buf),
            MSG_RAW_IOCTL => handle_raw_ioctl(pipe.0, device, &req[1..], &mut reply_buf),
            _ => false,
        };
        if !ok {
            return;
        }
    }
}

fn handle_dispatch(
    pipe: HANDLE,
    device: &Device,
    req: &[u8],
    reply_buf: &mut [u8; INLINE_BUF],
    buffer: &mut Vec<u8>,
) -> bool {
    let (Some(opcode), Some(out_cap), Some(status), Some(&reply)) =
        (le_u32(req, 0), le_u32(req, 4), le_u32(req, 8), req.get(12))
    else {
        return false;
    };
    let data = &req[13..];
    let out_cap = (out_cap as usize).min(MAX_MESSAGE);
    let mut cmd = Command::with_buffer(data, out_cap, std::mem::take(buffer));
    cmd.status = status;
    cmd.reply = reply != 0;

    let handled = device.dispatch(opcode, &mut cmd);
    let mut flags = 0u8;
    if handled {
        flags |= FLAG_HANDLED;
    }
    if cmd.reply {
        flags |= FLAG_REPLY;
    }

    let total = 5 + cmd.out.len();
    let ok = if total <= reply_buf.len() {
        reply_buf[0] = flags;
        reply_buf[1..5].copy_from_slice(&cmd.status.to_le_bytes());
        reply_buf[5..total].copy_from_slice(&cmd.out);
        write_message(pipe, &reply_buf[..total]).is_ok()
    } else {
        let mut out = Vec::with_capacity(total);
        out.push(flags);
        out.extend_from_slice(&cmd.status.to_le_bytes());
        out.extend_from_slice(&cmd.out);
        write_message(pipe, &out).is_ok()
    };
    *buffer = cmd.into_out();
    ok
}

fn handle_raw_read(pipe: HANDLE, device: &Device, req: &[u8], reply_buf: &mut [u8; INLINE_BUF]) -> bool {
    let Some(max_len) = le_u32(req, 0).map(|n| (n as usize).min(MAX_MESSAGE)) else {
        return false;
    };
    let Some(raw) = device.raw() else {
        return write_message(pipe, &S_OK.to_le_bytes()).is_ok();
    };
    if 4 + max_len <= reply_buf.len() {
        match raw.on_read(&mut reply_buf[4..4 + max_len]) {
            Ok(n) => {
                let n = n.min(max_len);
                reply_buf[0..4].copy_from_slice(&S_OK.to_le_bytes());
                write_message(pipe, &reply_buf[..4 + n]).is_ok()
            }
            Err(hr) => write_message(pipe, &hr.to_le_bytes()).is_ok(),
        }
    } else {
        let mut buf = vec![0u8; 4 + max_len];
        match raw.on_read(&mut buf[4..]) {
            Ok(n) => {
                let n = n.min(max_len);
                buf[0..4].copy_from_slice(&S_OK.to_le_bytes());
                write_message(pipe, &buf[..4 + n]).is_ok()
            }
            Err(hr) => write_message(pipe, &hr.to_le_bytes()).is_ok(),
        }
    }
}

fn handle_raw_ioctl(pipe: HANDLE, device: &Device, req: &[u8], reply_buf: &mut [u8; INLINE_BUF]) -> bool {
    let (Some(code), Some(out_cap)) = (le_u32(req, 0), le_u32(req, 4)) else {
        return false;
    };
    let out_cap = (out_cap as usize).min(MAX_MESSAGE);
    let data = &req[8..];
    let Some(raw) = device.raw() else {
        return write_message(pipe, &S_FALSE.to_le_bytes()).is_ok();
    };
    if 4 + out_cap <= reply_buf.len() {
        match raw.on_ioctl(code, data, &mut reply_buf[4..4 + out_cap]) {
            Ok(n) => {
                let n = n.min(out_cap);
                reply_buf[0..4].copy_from_slice(&S_OK.to_le_bytes());
                write_message(pipe, &reply_buf[..4 + n]).is_ok()
            }
            Err(hr) => write_message(pipe, &hr.to_le_bytes()).is_ok(),
        }
    } else {
        let mut buf = vec![0u8; 4 + out_cap];
        match raw.on_ioctl(code, data, &mut buf[4..]) {
            Ok(n) => {
                let n = n.min(out_cap);
                buf[0..4].copy_from_slice(&S_OK.to_le_bytes());
                write_message(pipe, &buf[..4 + n]).is_ok()
            }
            Err(hr) => write_message(pipe, &hr.to_le_bytes()).is_ok(),
        }
    }
}

// ============================================================================
// Client (runs in the hook DLL inside each game process)
// ============================================================================

/// Connection to `srs.exe`, used during hook startup to query devices and open device channels.
pub struct Client {
    pipe_name_w: Vec<u16>,
    control: PipeHandle,
    devices: Vec<DeviceSummary>,
}

impl Client {
    pub fn connect(pipe_name: &str) -> Result<Self, String> {
        let pipe_name_w = to_wide(pipe_name);
        let control = connect_pipe(&pipe_name_w)
            .map_err(|e| format!("cannot open IPC pipe '{pipe_name}': Win32 error {e}"))?;
        let reply = transact_message(control.0, &[OP_HELLO])
            .map_err(|e| format!("IPC handshake failed: Win32 error {e}"))?;
        let devices = decode_hello(reply.as_slice())
            .ok_or_else(|| "malformed IPC handshake reply".to_string())?;
        Ok(Self { pipe_name_w, control, devices })
    }

    pub fn devices(&self) -> &[DeviceSummary] {
        &self.devices
    }

    /// Tells `srs.exe` which config keys the hook read, so unused-setting warnings cover both sides.
    pub fn report_used_keys(&self, keys: &[String]) -> Result<(), String> {
        let mut req = Vec::with_capacity(5 + keys.len() * 24);
        req.push(OP_USED_KEYS);
        req.extend_from_slice(&(keys.len() as u32).to_le_bytes());
        for key in keys {
            let bytes = key.as_bytes();
            req.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
            req.extend_from_slice(bytes);
        }
        transact_message(self.control.0, &req)
            .map_err(|e| format!("reporting used config keys failed: Win32 error {e}"))?;
        Ok(())
    }

    /// Opens a dedicated pipe channel for one device (`io4`, `nfc`, `led15070.0`, `com7`, ...).
    pub fn attach(&self, id: &str) -> Result<Arc<RemoteDevice>, String> {
        let pipe = connect_pipe(&self.pipe_name_w)
            .map_err(|e| format!("cannot open device channel '{id}': Win32 error {e}"))?;
        let id_bytes = id.as_bytes();
        let mut req = Vec::with_capacity(3 + id_bytes.len());
        req.push(OP_ATTACH);
        req.extend_from_slice(&(id_bytes.len() as u16).to_le_bytes());
        req.extend_from_slice(id_bytes);

        let reply = transact_message(pipe.0, &req)
            .map_err(|e| format!("attaching device '{id}' failed: Win32 error {e}"))?;
        let rep = reply.as_slice();
        if rep.len() < 2 || rep[0] == 0 {
            return Err(format!("device '{id}' is not registered in srs.exe"));
        }
        let claimed = rep[1] != 0;
        let pipe = Arc::new(Mutex::new(pipe));
        let raw = claimed.then(|| Arc::new(RemoteRaw { pipe: pipe.clone() }) as Arc<dyn RawDevice>);
        Ok(Arc::new(RemoteDevice { pipe, raw }))
    }
}

fn decode_hello(mut data: &[u8]) -> Option<Vec<DeviceSummary>> {
    let count = le_u32(data, 0)? as usize;
    data = &data[4..];
    let mut devices = Vec::with_capacity(count);
    for _ in 0..count {
        let flags = *data.first()?;
        let len = le_u16(data, 1)? as usize;
        let id = std::str::from_utf8(data.get(3..3 + len)?).ok()?.to_string();
        data = data.get(3 + len..)?;
        let kind = *data.first()?;
        data = &data[1..];
        let transport = match kind {
            0 => Transport::Virtual,
            1 => {
                let port = le_u32(data, 0)?;
                let baud_rate = le_u32(data, 4)?;
                let throttle_async_read = *data.get(8)? != 0;
                data = &data[9..];
                Transport::Serial { port, baud_rate, throttle_async_read }
            }
            2 | 3 => {
                let plen = le_u16(data, 0)? as usize;
                let path = std::str::from_utf8(data.get(2..2 + plen)?).ok()?.to_string();
                data = &data[2 + plen..];
                if kind == 2 { Transport::Hid { path } } else { Transport::Ioctl { path } }
            }
            4 => Transport::Net,
            _ => return None,
        };
        devices.push(DeviceSummary {
            id,
            claimed: flags & DEV_FLAG_CLAIMED != 0,
            transport,
        });
    }
    Some(devices)
}

/// Hook-side proxy for one device on `srs.exe`.
pub struct RemoteDevice {
    pipe: Arc<Mutex<PipeHandle>>,
    raw: Option<Arc<dyn RawDevice>>,
}

impl Endpoint for RemoteDevice {
    fn dispatch(&self, opcode: u32, cmd: &mut Command) -> bool {
        let mut stack = [0u8; INLINE_BUF];
        let total = 14 + cmd.data.len();
        let pipe = self.pipe.lock().unwrap();
        let reply = if total <= stack.len() {
            stack[0] = MSG_DISPATCH;
            stack[1..5].copy_from_slice(&opcode.to_le_bytes());
            stack[5..9].copy_from_slice(&(cmd.out_cap as u32).to_le_bytes());
            stack[9..13].copy_from_slice(&cmd.status.to_le_bytes());
            stack[13] = u8::from(cmd.reply);
            stack[14..total].copy_from_slice(cmd.data);
            transact_message(pipe.0, &stack[..total])
        } else {
            let mut req = Vec::with_capacity(total);
            req.push(MSG_DISPATCH);
            req.extend_from_slice(&opcode.to_le_bytes());
            req.extend_from_slice(&(cmd.out_cap as u32).to_le_bytes());
            req.extend_from_slice(&cmd.status.to_le_bytes());
            req.push(u8::from(cmd.reply));
            req.extend_from_slice(cmd.data);
            transact_message(pipe.0, &req)
        };
        drop(pipe);

        let Ok(msg) = reply else {
            cmd.status = windows_sys::Win32::Foundation::ERROR_GEN_FAILURE;
            cmd.reply = false;
            return false;
        };
        let rep = msg.as_slice();
        if rep.len() < 5 {
            cmd.status = windows_sys::Win32::Foundation::ERROR_GEN_FAILURE;
            cmd.reply = false;
            return false;
        }
        let flags = rep[0];
        let Some(status) = le_u32(rep, 1) else {
            return false;
        };
        cmd.status = status;
        cmd.reply = flags & FLAG_REPLY != 0;
        cmd.out.clear();
        let out_bytes = &rep[5..];
        cmd.out.extend_from_slice(&out_bytes[..out_bytes.len().min(cmd.out_cap)]);
        flags & FLAG_HANDLED != 0
    }

    fn raw(&self) -> Option<Arc<dyn RawDevice>> {
        self.raw.clone()
    }
}

struct RemoteRaw {
    pipe: Arc<Mutex<PipeHandle>>,
}

impl RawDevice for RemoteRaw {
    fn on_open(&self) -> HRESULT {
        let pipe = self.pipe.lock().unwrap();
        transact_message(pipe.0, &[MSG_RAW_OPEN])
            .ok()
            .and_then(|m| le_i32(m.as_slice(), 0))
            .unwrap_or(E_FAIL)
    }

    fn on_close(&self) {
        let pipe = self.pipe.lock().unwrap();
        let _ = transact_message(pipe.0, &[MSG_RAW_CLOSE]);
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        let mut stack = [0u8; INLINE_BUF];
        let total = 1 + data.len();
        let pipe = self.pipe.lock().unwrap();
        let reply = if total <= stack.len() {
            stack[0] = MSG_RAW_WRITE;
            stack[1..total].copy_from_slice(data);
            transact_message(pipe.0, &stack[..total])
        } else {
            let mut req = Vec::with_capacity(total);
            req.push(MSG_RAW_WRITE);
            req.extend_from_slice(data);
            transact_message(pipe.0, &req)
        };
        reply
            .ok()
            .and_then(|m| le_i32(m.as_slice(), 0))
            .unwrap_or(E_FAIL)
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut req = [0u8; 5];
        req[0] = MSG_RAW_READ;
        req[1..5].copy_from_slice(&(out.len() as u32).to_le_bytes());
        let pipe = self.pipe.lock().unwrap();
        let msg = transact_message(pipe.0, &req).map_err(|_| E_FAIL)?;
        drop(pipe);
        let rep = msg.as_slice();
        let hr = le_i32(rep, 0).ok_or(E_FAIL)?;
        if hr < 0 {
            return Err(hr);
        }
        let payload = &rep[4..];
        let n = payload.len().min(out.len());
        out[..n].copy_from_slice(&payload[..n]);
        Ok(n)
    }

    fn on_ioctl(&self, code: u32, data: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut stack = [0u8; INLINE_BUF];
        let total = 9 + data.len();
        let pipe = self.pipe.lock().unwrap();
        let reply = if total <= stack.len() {
            stack[0] = MSG_RAW_IOCTL;
            stack[1..5].copy_from_slice(&code.to_le_bytes());
            stack[5..9].copy_from_slice(&(out.len() as u32).to_le_bytes());
            stack[9..total].copy_from_slice(data);
            transact_message(pipe.0, &stack[..total])
        } else {
            let mut req = Vec::with_capacity(total);
            req.push(MSG_RAW_IOCTL);
            req.extend_from_slice(&code.to_le_bytes());
            req.extend_from_slice(&(out.len() as u32).to_le_bytes());
            req.extend_from_slice(data);
            transact_message(pipe.0, &req)
        };
        drop(pipe);

        let msg = reply.map_err(|_| E_FAIL)?;
        let rep = msg.as_slice();
        let hr = le_i32(rep, 0).ok_or(E_FAIL)?;
        if hr < 0 || hr == S_FALSE {
            return Err(hr);
        }
        let payload = &rep[4..];
        let n = payload.len().min(out.len());
        out[..n].copy_from_slice(&payload[..n]);
        Ok(n)
    }
}
