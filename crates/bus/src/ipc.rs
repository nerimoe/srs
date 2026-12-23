//! Cross-process transport between devices in game processes and the bus in `srs.exe`.
//!
//! Each device in each game process gets its own message-mode named pipe and server thread, so
//! commands of one device stay in order and a stuck handler never delays other devices. All wire
//! fields are fixed-size little-endian integers so 32-bit and 64-bit processes speak the same
//! protocol.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{
    fence, AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_MORE_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    E_FAIL, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, S_FALSE, S_OK,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::Cryptography::{
    BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
    FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, SetNamedPipeHandleState, TransactNamedPipe, WaitNamedPipeW,
    PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use winhook::dprintf;

use crate::device::{Claimed, Device, MirrorSink, RawDevice, RecordedEvent, Transport};
use crate::mirror::{
    decode_request, format_reply_into, matches_key, MirrorKind, MirrorQuery, ShmMirrorSpec,
    WireFraming, MAX_MIRROR_SLOTS, MIRROR_MAX_LEN, MIRROR_PENDING_WAIT, MIRROR_RING_CAP,
    MIRROR_SPEC_WORDS, MIRROR_WORDS,
};
use crate::Bus;

#[link(name = "kernel32")]
extern "system" {
    fn QueryPerformanceCounter(lpPerformanceCount: *mut i64) -> i32;
    fn QueryPerformanceFrequency(lpFrequency: *mut i64) -> i32;
}

fn qpc_now() -> i64 {
    let mut c = 0i64;
    unsafe { QueryPerformanceCounter(&mut c) };
    c
}

fn qpc_freq() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1)
    })
}

const MIRROR_SHM_MAGIC: u64 = 0x5352_534D_4952_5233;
const MIRROR_EVENT_FLAG_WRITE_BEHIND: u8 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct MirrorEventShm {
    slot_idx: u8,
    kind: u8,
    flags: u8,
    _pad: u8,
    code: u32,
    req_len: u16,
    reply_len: u16,
    _pad2: u32,
    req: [u8; MIRROR_MAX_LEN],
    reply: [u8; MIRROR_MAX_LEN],
}

const _: () = assert!(std::mem::size_of::<MirrorEventShm>() == 528);

/// SPSC ring slots inside shared memory.
///
/// Safety invariant: slots in `[ring_head .. ring_tail)` belong to the server consumer; slots in
/// `[ring_tail .. ring_head + MIRROR_RING_CAP)` belong to the hook producer (serialized by
/// `RemoteRaw::ring_lock`). Releases on `ring_tail` / `ring_head` publish writes and frees.
#[repr(transparent)]
struct RingSlots([UnsafeCell<MirrorEventShm>; MIRROR_RING_CAP]);
unsafe impl Sync for RingSlots {}

#[repr(C)]
struct MirrorSlotShm {
    seq: AtomicU64,
    write_gen: AtomicU64,
    updated_qpc: AtomicI64,
    qpc_freq: AtomicI64,
    active: AtomicU32,
    len: AtomicU32,
    /// While not 0, the answer is being rebuilt, and reads may wait for it until this QPC time.
    /// Outside the sequence lock: it never makes the data inconsistent.
    pending_until: AtomicI64,
    spec: [AtomicU64; MIRROR_SPEC_WORDS],
    data: [AtomicU64; MIRROR_WORDS],
}

const _: () = assert!(std::mem::size_of::<MirrorSlotShm>() == 400);

#[repr(C)]
struct MirrorShm {
    magic: AtomicU64,
    qpc_freq: AtomicI64,
    slots: [MirrorSlotShm; MAX_MIRROR_SLOTS],
    ring_head: AtomicU64,
    ring_tail: AtomicU64,
    ring_dropped: AtomicU64,
    ring_events: RingSlots,
}

const _: () = assert!(
    std::mem::size_of::<MirrorShm>() == 16 + 400 * MAX_MIRROR_SLOTS + 24 + 528 * MIRROR_RING_CAP
);

impl MirrorSlotShm {
    fn publish(&self, spec: &ShmMirrorSpec, data: &[u8], write_gen: u64, now_qpc: i64, freq: i64) {
        let n = data.len().min(MIRROR_MAX_LEN);
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Release);
        fence(Ordering::SeqCst);
        self.write_gen.store(write_gen, Ordering::Relaxed);
        self.updated_qpc.store(now_qpc, Ordering::Relaxed);
        self.qpc_freq.store(freq, Ordering::Relaxed);
        self.len.store(n as u32, Ordering::Relaxed);
        self.active.store(1, Ordering::Relaxed);
        for (dst, word) in self.spec.iter().zip(spec.to_words()) {
            dst.store(word, Ordering::Relaxed);
        }
        let words = n.div_ceil(8);
        for (i, chunk) in data[..n].chunks(8).enumerate() {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.data[i].store(u64::from_le_bytes(word), Ordering::Relaxed);
        }
        for slot in &self.data[words..] {
            slot.store(0, Ordering::Relaxed);
        }
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    fn deactivate(&self) {
        self.pending_until.store(0, Ordering::Release);
        if self.seq.load(Ordering::Relaxed) == 0 && self.active.load(Ordering::Relaxed) == 0 {
            return;
        }
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Release);
        fence(Ordering::SeqCst);
        self.active.store(0, Ordering::Relaxed);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Waits while the answer is pending, at most [`MIRROR_PENDING_WAIT`] and never past the time
    /// `srs.exe` gave. Returns whether it waited, so the caller reads the slot again.
    fn wait_pending(&self, freq: i64) -> bool {
        let until = self.pending_until.load(Ordering::Acquire);
        if until == 0 {
            return false;
        }
        let now = qpc_now();
        let bound = (freq as i128 * MIRROR_PENDING_WAIT.as_nanos() as i128 / 1_000_000_000) as i64;
        let stop = until.min(now.saturating_add(bound));
        if now >= stop {
            return false;
        }
        while self.pending_until.load(Ordering::Acquire) != 0 && qpc_now() < stop {
            std::hint::spin_loop();
        }
        true
    }

    fn touch(&self, now_qpc: i64, freq: i64) {
        if self.active.load(Ordering::Relaxed) == 0 {
            return;
        }
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Release);
        fence(Ordering::SeqCst);
        self.updated_qpc.store(now_qpc, Ordering::Relaxed);
        self.qpc_freq.store(freq, Ordering::Relaxed);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    fn read_slot(
        &self,
        min_write_gen: u64,
        max_age: Duration,
        out_buf: &mut [u8; MIRROR_MAX_LEN],
    ) -> Option<(ShmMirrorSpec, usize)> {
        let mut tmp = [0u64; MIRROR_WORDS];
        let mut spec_words = [0u64; MIRROR_SPEC_WORDS];
        for _ in 0..64 {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 == 0 {
                return None;
            }
            if (s1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let active = self.active.load(Ordering::Relaxed);
            let write_gen = self.write_gen.load(Ordering::Relaxed);
            let updated_qpc = self.updated_qpc.load(Ordering::Relaxed);
            let freq = self.qpc_freq.load(Ordering::Relaxed);
            let len = self.len.load(Ordering::Relaxed) as usize;
            for (slot, dst) in self.spec.iter().zip(&mut spec_words) {
                *dst = slot.load(Ordering::Relaxed);
            }
            let clamped = len.min(MIRROR_MAX_LEN);
            let words = clamped.div_ceil(8);
            for (slot, dst) in self.data[..words].iter().zip(&mut tmp[..words]) {
                *dst = slot.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Relaxed);
            if s1 != s2 {
                std::hint::spin_loop();
                continue;
            }
            if active == 0 || len > MIRROR_MAX_LEN || write_gen < min_write_gen || freq <= 0 {
                return None;
            }
            let age_ticks = qpc_now().saturating_sub(updated_qpc).max(0) as u128;
            let max_ticks = (freq as u128).saturating_mul(max_age.as_nanos()) / 1_000_000_000;
            if age_ticks > max_ticks {
                return None;
            }
            let mut pos = 0;
            for &word in &tmp[..words] {
                let bytes = word.to_le_bytes();
                let take = (len - pos).min(8);
                out_buf[pos..pos + take].copy_from_slice(&bytes[..take]);
                pos += take;
            }
            return Some((ShmMirrorSpec::from_words(&spec_words), len));
        }
        None
    }
}

impl MirrorShm {
    fn serial_stream_period_us(&self, max_age: Duration) -> Option<u32> {
        if self.magic.load(Ordering::Acquire) != MIRROR_SHM_MAGIC {
            return None;
        }
        let mut raw_buf = [0u8; MIRROR_MAX_LEN];
        for slot in &self.slots {
            if slot.seq.load(Ordering::Acquire) == 0 || slot.active.load(Ordering::Relaxed) == 0 {
                continue;
            }
            if let Some((spec, len)) = slot.read_slot(0, max_age, &mut raw_buf) {
                if spec.kind() == MirrorKind::SerialStream && len > 0 {
                    return Some(spec.code);
                }
            }
        }
        None
    }

    fn read_query(
        &self,
        ring_lock: Option<&Mutex<()>>,
        query: MirrorQuery<'_>,
        out: &mut [u8],
        min_write_gen: u64,
        max_age: Duration,
    ) -> Option<usize> {
        if self.magic.load(Ordering::Acquire) != MIRROR_SHM_MAGIC {
            return None;
        }
        let mut raw_buf = [0u8; MIRROR_MAX_LEN];
        let mut req_buf = [0u8; MIRROR_MAX_LEN];
        let mut unframed_reply = [0u8; MIRROR_MAX_LEN];
        let mut cached_framing: Option<(WireFraming, Option<usize>)> = None;

        let freq = self.qpc_freq.load(Ordering::Relaxed);
        for (slot_idx, slot) in self.slots.iter().enumerate() {
            if slot.seq.load(Ordering::Acquire) == 0 || slot.active.load(Ordering::Relaxed) == 0 {
                continue;
            }
            let Some((spec, mut len)) = slot.read_slot(min_write_gen, max_age, &mut raw_buf) else {
                continue;
            };
            let matched_req: Option<&[u8]> = match (query, spec.kind()) {
                (MirrorQuery::HidRead, MirrorKind::HidRead) if len > 0 => Some(&[]),
                (MirrorQuery::Ioctl { code, input }, MirrorKind::Ioctl)
                    if spec.code == code && matches_key(&spec, input) =>
                {
                    Some(input)
                }
                (MirrorQuery::SerialReq { raw_write }, MirrorKind::SerialReqReply)
                | (MirrorQuery::WriteBehind { raw_write }, MirrorKind::WriteBehind) => {
                    let framing = spec.framing();
                    let unframed_len = match cached_framing {
                        Some((f, res)) if f == framing => res,
                        _ => {
                            let res = decode_request(framing, raw_write, &mut req_buf);
                            cached_framing = Some((framing, res));
                            res
                        }
                    };
                    let Some(ulen) = unframed_len else { continue };
                    let req = &req_buf[..ulen];
                    if matches_key(&spec, req) {
                        Some(req)
                    } else {
                        None
                    }
                }
                (MirrorQuery::SerialStream { since_last_us }, MirrorKind::SerialStream)
                    if len > 0 =>
                {
                    if since_last_us < spec.code {
                        return Some(0);
                    }
                    Some(&[])
                }
                _ => None,
            };
            if let Some(req) = matched_req {
                // An answer being rebuilt is worth a short wait, a write acknowledgement is not.
                let answer = spec.kind() != MirrorKind::WriteBehind;
                if answer && slot.wait_pending(freq) {
                    match slot.read_slot(min_write_gen, max_age, &mut raw_buf) {
                        Some((fresh, fresh_len)) if fresh == spec => len = fresh_len,
                        _ => continue,
                    }
                }
                let (enc_len, unframed_len) =
                    format_reply_into(&spec, req, &raw_buf[..len], out, &mut unframed_reply)?;
                if let Some(lock) = ring_lock {
                    let _guard = lock.lock().unwrap();
                    self.push_event(
                        slot_idx,
                        spec.kind(),
                        spec.code,
                        spec.kind() == MirrorKind::WriteBehind,
                        req,
                        &unframed_reply[..unframed_len],
                    );
                }
                return Some(enc_len);
            }
        }
        None
    }

    fn push_event(
        &self,
        slot_idx: usize,
        kind: MirrorKind,
        code: u32,
        write_behind: bool,
        req: &[u8],
        reply: &[u8],
    ) {
        let tail = self.ring_tail.load(Ordering::Relaxed);
        let head = self.ring_head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= MIRROR_RING_CAP as u64 {
            self.ring_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let idx = (tail as usize) % MIRROR_RING_CAP;
        let rlen = req.len().min(MIRROR_MAX_LEN);
        let plen = reply.len().min(MIRROR_MAX_LEN);
        unsafe {
            let dst = self.ring_events.0[idx].get();
            (*dst).slot_idx = slot_idx as u8;
            (*dst).kind = kind as u8;
            (*dst).flags = if write_behind { MIRROR_EVENT_FLAG_WRITE_BEHIND } else { 0 };
            (*dst)._pad = 0;
            (*dst).code = code;
            (*dst).req_len = rlen as u16;
            (*dst).reply_len = plen as u16;
            (*dst)._pad2 = 0;
            if rlen > 0 {
                ptr::copy_nonoverlapping(req.as_ptr(), (*dst).req.as_mut_ptr(), rlen);
            }
            if plen > 0 {
                ptr::copy_nonoverlapping(reply.as_ptr(), (*dst).reply.as_mut_ptr(), plen);
            }
        }
        self.ring_tail.store(tail.wrapping_add(1), Ordering::Release);
    }
}

struct MappedMirror {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

unsafe impl Send for MappedMirror {}
unsafe impl Sync for MappedMirror {}

impl Drop for MappedMirror {
    fn drop(&mut self) {
        if !self.view.Value.is_null() {
            unsafe { UnmapViewOfFile(self.view) };
        }
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

impl MappedMirror {
    fn create(sec: &UserSecurity) -> Result<(String, Self), String> {
        let hex = random_hex()?;
        let name = format!(r"Local\srs-snap-{}-{hex}", std::process::id());
        let name_w = to_wide(&name);
        let sa = sec.attributes();
        let size = std::mem::size_of::<MirrorShm>() as u32;
        let handle = unsafe {
            CreateFileMappingW(INVALID_HANDLE_VALUE, &sa, PAGE_READWRITE, 0, size, name_w.as_ptr())
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(format!("CreateFileMappingW failed: {}", unsafe { GetLastError() }));
        }
        let view =
            unsafe { MapViewOfFile(handle, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, size as usize) };
        if view.Value.is_null() {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(handle) };
            return Err(format!("MapViewOfFile failed: {err}"));
        }
        let mapped = Self { handle, view };
        mapped.shm().qpc_freq.store(qpc_freq(), Ordering::Relaxed);
        mapped.shm().magic.store(MIRROR_SHM_MAGIC, Ordering::Release);
        Ok((name, mapped))
    }

    fn open(name: &str) -> Result<Self, String> {
        let name_w = to_wide(name);
        let handle =
            unsafe { OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, 0, name_w.as_ptr()) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(format!("OpenFileMappingW failed: {}", unsafe { GetLastError() }));
        }
        let size = std::mem::size_of::<MirrorShm>();
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, size) };
        if view.Value.is_null() {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(handle) };
            return Err(format!("MapViewOfFile failed: {err}"));
        }
        let mapped = Self { handle, view };
        if mapped.shm().magic.load(Ordering::Acquire) != MIRROR_SHM_MAGIC {
            return Err("invalid mirror SHM magic".into());
        }
        Ok(mapped)
    }

    fn shm(&self) -> &MirrorShm {
        unsafe { &*(self.view.Value as *const MirrorShm) }
    }
}

/// Buffer size for the stack fast path. Larger messages fall back to the heap via `ERROR_MORE_DATA`.
const INLINE_BUF: usize = 4096;
const PIPE_BUF: u32 = 65536;
const MAX_MESSAGE: usize = 16 * 1024 * 1024;

// Control / handshake operations (first message on a new pipe connection).
const OP_HELLO: u8 = 1;
const OP_USED_KEYS: u8 = 2;
const OP_ATTACH: u8 = 3;
const OP_CONFIG: u8 = 4;
const OP_WRITTEN: u8 = 5;

// Device operations on an attached pipe.
const MSG_RAW_OPEN: u8 = 11;
const MSG_RAW_CLOSE: u8 = 12;
const MSG_RAW_WRITE: u8 = 13;
const MSG_RAW_READ: u8 = 14;
const MSG_RAW_IOCTL: u8 = 15;
const MSG_RAW_WRITE_BEHIND: u8 = 16;

// Flags in `MSG_DISPATCH` reply header.

// Flags in `OP_HELLO` device entries.
pub const DEV_FLAG_CLAIMED: u8 = 1 << 0;

/// Info about a device registered on `srs.exe`, learned during the initial handshake.
#[derive(Debug, Clone)]
pub struct DeviceSummary {
    pub id: String,
    pub claimed: bool,
    pub transport: Transport,
}

/// What `srs.exe` does when a hook connects.
#[derive(Clone)]
pub struct Handshake {
    /// Before the hook learns its devices, so that they are complete.
    pub hello: Arc<dyn Fn() + Send + Sync>,
    /// The settings as they are when a hook asks for them, see [`Client::config`].
    pub config: Arc<dyn Fn() -> Vec<u8> + Send + Sync>,
    /// When a hook reports the config keys it read, which it does once it is ready.
    pub used_keys: Arc<dyn Fn(Vec<String>) + Send + Sync>,
    /// When a hook tells that its process has written to a file, see [`Client::report_written`].
    pub written: Arc<dyn Fn(String) + Send + Sync>,
}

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

fn random_hex() -> Result<String, String> {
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
    Ok(hex)
}

fn random_pipe_name() -> Result<String, String> {
    Ok(format!(r"\\.\pipe\srs-{}-{}", std::process::id(), random_hex()?))
}

fn create_pipe_instance(
    name_w: &[u16],
    sec: &UserSecurity,
    first: bool,
) -> Result<PipeHandle, u32> {
    let sa = sec.attributes();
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
            &sa,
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
        ReadFile(handle, stack.as_mut_ptr(), stack.len() as u32, &mut read, ptr::null_mut())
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
            ReadFile(handle, chunk.as_mut_ptr(), chunk.len() as u32, &mut read, ptr::null_mut())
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
        WriteFile(handle, data.as_ptr(), data.len() as u32, &mut written, ptr::null_mut())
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
            let mode = PIPE_READMODE_MESSAGE;
            if unsafe { SetNamedPipeHandleState(handle, &mode, ptr::null(), ptr::null()) } == 0 {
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
    hub: Arc<MirrorHub>,
}

impl Server {
    pub fn start(bus: &'static Bus, handshake: Handshake) -> Result<Self, String> {
        let pipe_name = random_pipe_name()?;
        let sec = Arc::new(UserSecurity::current_user()?);
        let name_w = to_wide(&pipe_name);
        // Create the first instance before spawning the thread so the pipe exists immediately.
        let first = create_pipe_instance(&name_w, &sec, true)
            .map_err(|e| format!("CreateNamedPipeW failed: {e}"))?;

        let stopped = Arc::new(AtomicBool::new(false));
        let stop_flag = stopped.clone();
        let hub = Arc::new(MirrorHub::new());
        let hb_hub = hub.clone();
        std::thread::spawn(move || hb_hub.run());
        let accept_hub = hub.clone();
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
                let handshake = handshake.clone();
                let sec = sec.clone();
                let hub = accept_hub.clone();
                std::thread::spawn(move || serve_connection(pipe, bus, &handshake, &sec, &hub));
            }
        });

        Ok(Self { pipe_name, stopped, hub })
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.hub.stop();
        // Wake the acceptor thread blocked in ConnectNamedPipe.
        let name_w = to_wide(&self.pipe_name);
        let _ = connect_pipe(&name_w);
    }
}

fn serve_connection(
    pipe: PipeHandle,
    bus: &'static Bus,
    handshake: &Handshake,
    sec: &UserSecurity,
    hub: &Arc<MirrorHub>,
) {
    let Ok(first) = read_message(pipe.0) else {
        return;
    };
    let req = first.as_slice();
    let Some(&op) = req.first() else {
        return;
    };
    match op {
        OP_HELLO => {
            (handshake.hello)();
            let reply = encode_hello(bus);
            if write_message(pipe.0, &reply).is_err() {
                return;
            }
            // Control pipe stays open so the hook can report used config keys after init.
            while let Ok(msg) = read_message(pipe.0) {
                let data = msg.as_slice();
                match data.first() {
                    Some(&OP_CONFIG) => {
                        // Messages must not be empty, so there is a byte in front.
                        if write_message(pipe.0, &[&[0], &(handshake.config)()[..]].concat())
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(&OP_USED_KEYS) => {
                        if let Some(keys) = decode_used_keys(&data[1..]) {
                            (handshake.used_keys)(keys);
                        }
                        let _ = write_message(pipe.0, &[0]);
                    }
                    Some(&OP_WRITTEN) => {
                        if let Ok(path) = std::str::from_utf8(&data[1..]) {
                            (handshake.written)(path.to_string());
                        }
                        let _ = write_message(pipe.0, &[0]);
                    }
                    _ => break,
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
            let claimed = u8::from(device.is_active());
            let mut shm = None;
            let mut reply = Vec::with_capacity(64);
            reply.push(1);
            reply.push(claimed);
            if !matches!(device.transport(), Transport::Virtual) {
                match MappedMirror::create(sec) {
                    Ok((name, mapped)) => {
                        let nb = name.as_bytes();
                        reply.extend_from_slice(&(nb.len() as u16).to_le_bytes());
                        reply.extend_from_slice(nb);
                        shm = Some(mapped);
                    }
                    Err(e) => dprintf!("IPC: cannot create mirror for '{id}': {e}\n"),
                }
            }
            if write_message(pipe.0, &reply).is_err() {
                return;
            }
            let cs = shm.map(|shm| {
                let cs = Arc::new(ClientMirror::new(shm, Arc::downgrade(&device)));
                device.attach_mirror_sink(Arc::downgrade(&cs) as Weak<dyn MirrorSink>);
                hub.register(&cs);
                cs
            });
            serve_device(pipe, bus, &device, cs);
        }
        _ => {}
    }
}

fn encode_hello(bus: &Bus) -> Vec<u8> {
    let devices = bus.device_summaries();
    bus.announce(&devices);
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
            Transport::Hid { path, report_len, period_us } => {
                out.push(2);
                let pb = path.as_bytes();
                out.extend_from_slice(&(pb.len() as u16).to_le_bytes());
                out.extend_from_slice(pb);
                out.extend_from_slice(&report_len.to_le_bytes());
                out.extend_from_slice(&period_us.to_le_bytes());
            }
            Transport::Ioctl { path } => {
                out.push(3);
                let pb = path.as_bytes();
                out.extend_from_slice(&(pb.len() as u16).to_le_bytes());
                out.extend_from_slice(pb);
            }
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

/// How long the game may have to wait while a device changes hands. Games give up after 2 seconds.
/// The same as `srs_plugin::mux::TIMEOUT`, which is about plugins behind a device.
const HANDOVER_TIMEOUT: Duration = Duration::from_millis(1500);

/// Who answers for a device. The game keeps it open while the plugins behind it come and go.
struct Handler<'a> {
    bus: &'a Bus,
    id: &'a str,
    /// The last one, only to notice when it changes.
    last: Option<Weak<dyn RawDevice>>,
    /// Whether the game has opened the device.
    open: bool,
    /// Nobody took over in time, so don't make the game wait again.
    gone: bool,
}

impl Handler<'_> {
    /// Waits for a new one if there is none, as long as that looks worthwhile.
    fn get(&mut self, wait: bool) -> Option<Claimed> {
        let deadline = Instant::now() + HANDOVER_TIMEOUT;
        loop {
            if let Some(raw) = self.bus.find_device(self.id).and_then(|device| device.raw()) {
                self.gone = false;
                let last = self.last.as_ref().and_then(Weak::upgrade);
                if !last.is_some_and(|last| raw.same_as(&last)) {
                    // It has not seen the game open the device.
                    if self.last.is_some() && self.open {
                        raw.on_open();
                    }
                    self.last = Some(Arc::downgrade(&raw.handler()));
                }
                return Some(raw);
            }
            if !wait || self.gone {
                return None;
            }
            if Instant::now() > deadline {
                dprintf!("IPC: nobody answers for '{}' any more\n", self.id);
                self.gone = true;
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

struct MirrorClientState {
    open: bool,
    active: bool,
    in_write: bool,
    write_gen: u64,
}

/// Server-side owner of one connected game process's shared-memory mirror page.
///
/// Lock order: never lock `ClientMirror::state` before `Device::mirrors` or `Device::claims`.
struct ClientMirror {
    shm: MappedMirror,
    device: Weak<Device>,
    state: Mutex<MirrorClientState>,
    drain_lock: Mutex<()>,
    last_dropped: AtomicU64,
}

impl ClientMirror {
    fn new(shm: MappedMirror, device: Weak<Device>) -> Self {
        Self {
            shm,
            device,
            state: Mutex::new(MirrorClientState {
                open: false,
                active: false,
                in_write: false,
                write_gen: 0,
            }),
            drain_lock: Mutex::new(()),
            last_dropped: AtomicU64::new(0),
        }
    }

    /// Drains locally-answered read/write-behind events and overflow drops from SHM, and hands them
    /// to the claiming plugin's own thread. Returns `true` if a full batch was processed and more
    /// events may still be pending.
    fn drain(&self) -> bool {
        let shm = self.shm.shm();
        if shm.magic.load(Ordering::Acquire) != MIRROR_SHM_MAGIC {
            return false;
        }
        let _guard = self.drain_lock.lock().unwrap();
        let Some(device) = self.device.upgrade() else {
            // Device is gone; still advance head so hook stays unblocked.
            let tail = shm.ring_tail.load(Ordering::Acquire);
            shm.ring_head.store(tail, Ordering::Release);
            return false;
        };

        let mut head = shm.ring_head.load(Ordering::Relaxed);
        let tail = shm.ring_tail.load(Ordering::Acquire);
        let take = (tail.wrapping_sub(head) as usize).min(MIRROR_RING_CAP);
        let mut events = Vec::with_capacity(take);
        for _ in 0..take {
            let idx = (head as usize) % MIRROR_RING_CAP;
            let ev = unsafe { &*shm.ring_events.0[idx].get() };
            let rlen = (ev.req_len as usize).min(MIRROR_MAX_LEN);
            let plen = (ev.reply_len as usize).min(MIRROR_MAX_LEN);
            events.push(RecordedEvent {
                slot_idx: ev.slot_idx as usize,
                kind: MirrorKind::from_u8(ev.kind).unwrap_or(MirrorKind::None),
                code: ev.code,
                write_behind: (ev.flags & MIRROR_EVENT_FLAG_WRITE_BEHIND) != 0,
                req: ev.req[..rlen].to_vec(),
                reply: ev.reply[..plen].to_vec(),
            });
            head = head.wrapping_add(1);
        }
        if take > 0 {
            shm.ring_head.store(head, Ordering::Release);
        }

        let dropped = shm.ring_dropped.load(Ordering::Acquire);
        let prev = self.last_dropped.swap(dropped, Ordering::AcqRel);
        device.post_mirror_events(events, dropped.saturating_sub(prev));
        take >= MIRROR_RING_CAP && head != shm.ring_tail.load(Ordering::Acquire)
    }

    fn apply_slot_locked(
        &self,
        st: &MirrorClientState,
        slot: usize,
        spec: Option<&ShmMirrorSpec>,
        data: Option<&[u8]>,
    ) {
        if slot >= MAX_MIRROR_SLOTS {
            return;
        }
        if st.open && st.active && !st.in_write {
            if let (Some(spec), Some(bytes)) = (spec, data) {
                self.shm.shm().slots[slot].publish(
                    spec,
                    bytes,
                    st.write_gen,
                    qpc_now(),
                    qpc_freq(),
                );
                return;
            }
        }
        self.shm.shm().slots[slot].deactivate();
    }

    fn deactivate_all_slots(&self) {
        for slot in &self.shm.shm().slots {
            slot.deactivate();
        }
    }

    /// The game opened the device: the mirrors may be used. Republished by the caller, see
    /// [`Device::sync_sink`].
    fn open(&self) {
        self.state.lock().unwrap().open = true;
    }

    /// A game write is on its way to srs: nothing may be read from the mirrors until it is done.
    fn begin_write(&self) {
        let mut st = self.state.lock().unwrap();
        st.in_write = true;
        self.deactivate_all_slots();
    }

    /// The game write is done: reads may use what is published from now on. Republished by the
    /// caller, see [`Device::sync_sink`].
    fn end_write(&self) {
        let mut st = self.state.lock().unwrap();
        st.in_write = false;
        st.write_gen = st.write_gen.saturating_add(1);
    }

    fn deactivate(&self) {
        let mut st = self.state.lock().unwrap();
        st.open = false;
        st.in_write = false;
        self.deactivate_all_slots();
    }

    fn touch(&self, now_qpc: i64, freq: i64) {
        let st = self.state.lock().unwrap();
        if st.open && st.active && !st.in_write {
            for slot in &self.shm.shm().slots {
                slot.touch(now_qpc, freq);
            }
        }
    }
}

impl MirrorSink for ClientMirror {
    fn set_active(&self, active: bool) {
        let mut st = self.state.lock().unwrap();
        st.active = active;
        if !active {
            self.deactivate_all_slots();
        }
    }

    fn set_slot(&self, slot: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>) {
        let st = self.state.lock().unwrap();
        self.apply_slot_locked(&st, slot, spec, data);
    }

    fn set_pending(&self, slot: usize, pending: bool) {
        let Some(slot) = self.shm.shm().slots.get(slot) else {
            return;
        };
        let st = self.state.lock().unwrap();
        let until = match pending && st.open && st.active && !st.in_write {
            true => {
                let freq = qpc_freq();
                let wait = freq as i128 * MIRROR_PENDING_WAIT.as_nanos() as i128 / 1_000_000_000;
                qpc_now().saturating_add(wait as i64).max(1)
            }
            false => 0,
        };
        slot.pending_until.store(until, Ordering::Release);
    }
}

/// Server-wide low-frequency heartbeat keeping unchanged mirrors from timing out while `srs`
/// is healthy. It also drains the event rings, and hands what it finds to the claiming plugins'
/// own threads: it never runs plugin code, so a plugin that blocks stops no heartbeat.
struct MirrorHub {
    sinks: Mutex<Vec<Weak<ClientMirror>>>,
    wake: Condvar,
    stopped: AtomicBool,
}

impl MirrorHub {
    fn new() -> Self {
        Self { sinks: Mutex::default(), wake: Condvar::new(), stopped: AtomicBool::new(false) }
    }

    fn register(&self, cs: &Arc<ClientMirror>) {
        let mut sinks = self.sinks.lock().unwrap();
        sinks.retain(|s| s.strong_count() > 0);
        sinks.push(Arc::downgrade(cs));
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let _guard = self.sinks.lock().unwrap();
        self.wake.notify_all();
    }

    fn run(&self) {
        let mut last_touch = Instant::now();
        while !self.stopped.load(Ordering::Acquire) {
            let mut more = false;
            let do_touch = last_touch.elapsed() >= Duration::from_millis(500);
            if do_touch {
                last_touch = Instant::now();
            }
            let now = qpc_now();
            let freq = qpc_freq();
            let mut active_mirrors = Vec::new();
            {
                let mut sinks = self.sinks.lock().unwrap();
                sinks.retain(|weak| {
                    let Some(cs) = weak.upgrade() else {
                        return false;
                    };
                    active_mirrors.push(cs);
                    true
                });
            }
            for cs in &active_mirrors {
                if do_touch {
                    cs.touch(now, freq);
                }
                more |= cs.drain();
            }
            if more {
                continue;
            }
            let timeout = if active_mirrors.is_empty() {
                Duration::from_millis(500)
            } else {
                Duration::from_millis(2)
            };
            let sinks = self.sinks.lock().unwrap();
            if !self.stopped.load(Ordering::Acquire) {
                let _ = self.wake.wait_timeout(sinks, timeout);
            }
        }
    }
}

struct DeactivateGuard(Option<Arc<ClientMirror>>);

impl Drop for DeactivateGuard {
    fn drop(&mut self) {
        if let Some(cs) = self.0.take() {
            cs.drain();
            cs.deactivate();
        }
    }
}

fn serve_device(
    pipe: PipeHandle,
    bus: &'static Bus,
    device: &Arc<Device>,
    cs: Option<Arc<ClientMirror>>,
) {
    // The game waits for this thread, or hands its writes to plugins through it.
    crate::plugin::raise_for_game();
    let _deactivate = DeactivateGuard(cs.clone());
    let mut handler = Handler { bus, id: &device.id, last: None, open: false, gone: false };
    let mut reply_buf = [0u8; INLINE_BUF];
    loop {
        let Ok(msg) = read_message(pipe.0) else {
            return;
        };
        let req = msg.as_slice();
        let Some(&tag) = req.first() else {
            return;
        };
        // Reading again later is what the game does anyway, but anything else must not get lost.
        let raw = handler.get(tag != MSG_RAW_READ && tag != MSG_RAW_CLOSE);
        let ok = match tag {
            MSG_RAW_OPEN => {
                handler.open = true;
                let hr = raw.as_ref().map_or(S_OK, |r| r.on_open());
                if hr >= 0 {
                    if let Some(cs) = &cs {
                        device.sync_sink(&**cs, || cs.open());
                    }
                }
                write_message(pipe.0, &hr.to_le_bytes()).is_ok()
            }
            MSG_RAW_CLOSE => {
                handler.open = false;
                if let Some(cs) = &cs {
                    cs.drain();
                    cs.deactivate();
                }
                if let Some(raw) = raw {
                    raw.on_close();
                }
                write_message(pipe.0, &[0]).is_ok()
            }
            MSG_RAW_WRITE => {
                if let Some(cs) = &cs {
                    cs.drain();
                    cs.begin_write();
                }
                let hr = raw.as_ref().map_or(S_OK, |r| r.on_write(&req[1..]));
                if let Some(cs) = &cs {
                    device.sync_sink(&**cs, || cs.end_write());
                }
                write_message(pipe.0, &hr.to_le_bytes()).is_ok()
            }
            MSG_RAW_WRITE_BEHIND => {
                let hr = raw.as_ref().map_or(S_OK, |r| r.on_write_behind(&req[1..]));
                write_message(pipe.0, &hr.to_le_bytes()).is_ok()
            }
            MSG_RAW_READ => handle_raw_read(pipe.0, raw, &req[1..], &mut reply_buf),
            MSG_RAW_IOCTL => handle_raw_ioctl(pipe.0, raw, &req[1..], &mut reply_buf),
            _ => false,
        };
        if !ok {
            return;
        }
    }
}

fn handle_raw_read(
    pipe: HANDLE,
    raw: Option<Claimed>,
    req: &[u8],
    reply_buf: &mut [u8; INLINE_BUF],
) -> bool {
    let Some(max_len) = le_u32(req, 0).map(|n| (n as usize).min(MAX_MESSAGE)) else {
        return false;
    };
    let Some(raw) = raw else {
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

fn handle_raw_ioctl(
    pipe: HANDLE,
    raw: Option<Claimed>,
    req: &[u8],
    reply_buf: &mut [u8; INLINE_BUF],
) -> bool {
    let (Some(code), Some(out_cap)) = (le_u32(req, 0), le_u32(req, 4)) else {
        return false;
    };
    let out_cap = (out_cap as usize).min(MAX_MESSAGE);
    let data = &req[8..];
    let Some(raw) = raw else {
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

    /// The settings as `srs.exe` sees them, so a replaced `config` service counts here, too.
    pub fn config(&self) -> Result<Vec<u8>, String> {
        let reply = transact_message(self.control.0, &[OP_CONFIG])
            .map_err(|e| format!("cannot get the settings: Win32 error {e}"))?;
        Ok(reply.as_slice().get(1..).unwrap_or_default().to_vec())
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

    /// Tells `srs.exe` that this process has written to the file at `path`, one of those that it
    /// was told to watch.
    pub fn report_written(&self, path: &str) -> Result<(), String> {
        let req = [&[OP_WRITTEN], path.as_bytes()].concat();
        transact_message(self.control.0, &req)
            .map_err(|e| format!("telling of a written file failed: Win32 error {e}"))?;
        Ok(())
    }

    /// Opens a dedicated pipe channel for one device (`io4`, `nfc`, `led15070.0`, `com7`, ...).
    pub fn attach(&self, id: &str) -> Result<Arc<dyn RawDevice>, String> {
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
        let shm = if rep.len() >= 4 {
            le_u16(rep, 2)
                .map(usize::from)
                .and_then(|n| rep.get(4..4 + n))
                .and_then(|b| std::str::from_utf8(b).ok())
                .and_then(|name| match MappedMirror::open(name) {
                    Ok(m) => Some(m),
                    Err(e) => {
                        dprintf!("IPC: cannot open mirror '{name}': {e}\n");
                        None
                    }
                })
        } else {
            None
        };
        let pipe = Arc::new(Mutex::new(pipe));
        let write_behind = shm.as_ref().and_then(|_| WriteBehind::start(&pipe));
        Ok(Arc::new(RemoteRaw { pipe, shm, ring_lock: Mutex::new(()), write_behind }))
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
            2 => {
                let plen = le_u16(data, 0)? as usize;
                let path = std::str::from_utf8(data.get(2..2 + plen)?).ok()?.to_string();
                let rest = data.get(2 + plen..)?;
                let report_len = le_u32(rest, 0)?;
                let period_us = le_u32(rest, 4)?;
                data = &rest[8..];
                Transport::Hid { path, report_len, period_us }
            }
            3 => {
                let plen = le_u16(data, 0)? as usize;
                let path = std::str::from_utf8(data.get(2..2 + plen)?).ok()?.to_string();
                data = &data[2 + plen..];
                Transport::Ioctl { path }
            }
            _ => return None,
        };
        devices.push(DeviceSummary { id, claimed: flags & DEV_FLAG_CLAIMED != 0, transport });
    }
    Some(devices)
}

enum WriteBehindJob {
    Write(Vec<u8>),
    Flush(mpsc::Sender<()>),
}

struct RemoteRaw {
    pipe: Arc<Mutex<PipeHandle>>,
    shm: Option<MappedMirror>,
    ring_lock: Mutex<()>,
    /// With a mirror, as only a mirror acknowledges writes behind.
    write_behind: Option<WriteBehind>,
}

/// The thread that hands the game's writes on to srs after the game got their acknowledgement.
/// It starts with the device's connection: a thread started under load takes tens of ms to run its
/// first instruction, and the first writes of the game would wait for that.
struct WriteBehind {
    tx: mpsc::Sender<WriteBehindJob>,
    /// Writes not yet handed on.
    pending: Arc<AtomicUsize>,
}

impl WriteBehind {
    fn start(pipe: &Arc<Mutex<PipeHandle>>) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let pipe = Arc::clone(pipe);
        let pending = Arc::new(AtomicUsize::new(0));
        let done = pending.clone();
        let spawned = std::thread::Builder::new().name("srs-wb".into()).spawn(move || {
            // It carries the game's writes to srs.
            crate::plugin::raise_for_game();
            for job in rx {
                match job {
                    WriteBehindJob::Write(data) => {
                        let pipe = pipe.lock().unwrap();
                        let mut stack = [0u8; INLINE_BUF];
                        let total = 1 + data.len();
                        let _ = if total <= stack.len() {
                            stack[0] = MSG_RAW_WRITE_BEHIND;
                            stack[1..total].copy_from_slice(&data);
                            transact_message(pipe.0, &stack[..total])
                        } else {
                            let mut req = Vec::with_capacity(total);
                            req.push(MSG_RAW_WRITE_BEHIND);
                            req.extend_from_slice(&data);
                            transact_message(pipe.0, &req)
                        };
                        done.fetch_sub(1, Ordering::Release);
                    }
                    WriteBehindJob::Flush(flushed) => {
                        let _ = flushed.send(());
                    }
                }
            }
        });
        if let Err(e) = spawned {
            dprintf!("IPC: cannot start the write-behind thread: {e}\n");
            return None;
        }
        Some(Self { tx, pending })
    }

    fn send(&self, data: &[u8]) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        if self.tx.send(WriteBehindJob::Write(data.to_vec())).is_err() {
            self.pending.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Waits until the writes so far have been handed on.
    fn flush(&self) {
        if self.pending.load(Ordering::Acquire) == 0 {
            return;
        }
        let (done_tx, done_rx) = mpsc::channel();
        if self.tx.send(WriteBehindJob::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }
}

impl RemoteRaw {
    fn flush_write_behind(&self) {
        if let Some(write_behind) = &self.write_behind {
            write_behind.flush();
        }
    }
}

impl RawDevice for RemoteRaw {
    fn on_open(&self) -> HRESULT {
        self.flush_write_behind();
        let pipe = self.pipe.lock().unwrap();
        transact_message(pipe.0, &[MSG_RAW_OPEN])
            .ok()
            .and_then(|m| le_i32(m.as_slice(), 0))
            .unwrap_or(E_FAIL)
    }

    fn on_close(&self) {
        self.flush_write_behind();
        let pipe = self.pipe.lock().unwrap();
        let _ = transact_message(pipe.0, &[MSG_RAW_CLOSE]);
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        self.flush_write_behind();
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
        reply.ok().and_then(|m| le_i32(m.as_slice(), 0)).unwrap_or(E_FAIL)
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        self.flush_write_behind();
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
        self.flush_write_behind();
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

    fn read_mirror(
        &self,
        query: MirrorQuery<'_>,
        out: &mut [u8],
        min_write_gen: u64,
        max_age: Duration,
    ) -> Option<usize> {
        self.shm.as_ref()?.shm().read_query(
            Some(&self.ring_lock),
            query,
            out,
            min_write_gen,
            max_age,
        )
    }

    fn serial_stream_period_us(&self, max_age: Duration) -> Option<u32> {
        self.shm.as_ref()?.shm().serial_stream_period_us(max_age)
    }

    fn write_behind(&self, data: &[u8], out: &mut [u8], max_age: Duration) -> Option<usize> {
        let write_behind = self.write_behind.as_ref()?;
        let shm = self.shm.as_ref()?.shm();
        let ack_len = shm.read_query(
            Some(&self.ring_lock),
            MirrorQuery::WriteBehind { raw_write: data },
            out,
            0,
            max_age,
        )?;
        write_behind.send(data);
        Some(ack_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mirror::MirrorSpec;

    fn alloc_test_shm() -> Box<MirrorShm> {
        let layout = std::alloc::Layout::new::<MirrorShm>();
        // Safety: all fields of MirrorShm are atomics / repr(C) scalars where all-zeros is valid.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) as *mut MirrorShm };
        assert!(!ptr.is_null());
        let shm = unsafe { Box::from_raw(ptr) };
        shm.magic.store(MIRROR_SHM_MAGIC, Ordering::Release);
        shm.qpc_freq.store(qpc_freq(), Ordering::Release);
        shm
    }

    /// Counts the allocations of the current thread.
    mod counting {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        thread_local! {
            static COUNT: Cell<usize> = const { Cell::new(0) };
        }

        struct Counting;

        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                COUNT.with(|c| c.set(c.get() + 1));
                unsafe { System.alloc(layout) }
            }
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                unsafe { System.dealloc(ptr, layout) }
            }
        }

        #[global_allocator]
        static ALLOC: Counting = Counting;

        pub fn count() -> usize {
            COUNT.with(Cell::get)
        }
    }

    #[test]
    fn reads_of_a_pending_answer_wait_a_bounded_time_and_do_not_allocate() {
        let shm = alloc_test_shm();
        let spec = ShmMirrorSpec::compile(&MirrorSpec::hid_read()).unwrap();
        shm.slots[0].publish(&spec, &[1, 2, 3], 0, qpc_now(), qpc_freq());
        let mut out = [0u8; 64];
        let max_age = Duration::from_secs(3);
        let read = |out: &mut [u8; 64]| {
            let started = Instant::now();
            let n = shm.read_query(None, MirrorQuery::HidRead, out, 0, max_age);
            (n, started.elapsed())
        };

        // Nothing pending: no wait, and nothing allocated.
        read(&mut out);
        let before = counting::count();
        for _ in 0..100 {
            assert_eq!(read(&mut out).0, Some(3));
        }
        assert_eq!(counting::count(), before);

        // Pending until long after: waits for [`MIRROR_PENDING_WAIT`], no longer, then takes what
        // is there, so a dead srs.exe costs a read no more than that.
        let ticks = |d: Duration| (qpc_freq() as u128 * d.as_nanos() / 1_000_000_000) as i64;
        shm.slots[0]
            .pending_until
            .store(qpc_now() + ticks(Duration::from_secs(60)), Ordering::Release);
        let before = counting::count();
        let (n, took) = read(&mut out);
        assert_eq!(counting::count(), before);
        assert_eq!((n, &out[..3]), (Some(3), &[1, 2, 3][..]));
        assert!(took >= MIRROR_PENDING_WAIT && took < Duration::from_millis(50), "{took:?}");

        // A time given by srs.exe that has passed means no wait.
        shm.slots[0].pending_until.store(qpc_now() - 1, Ordering::Release);
        assert!(read(&mut out).1 < MIRROR_PENDING_WAIT);

        // A new answer published while a read waits is what that read gets.
        shm.slots[0]
            .pending_until
            .store(qpc_now() + ticks(Duration::from_secs(60)), Ordering::Release);
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let mut out = [0u8; 64];
                loop {
                    let (n, _) = read(&mut out);
                    if out[..3] == [4, 5, 6] {
                        return n;
                    }
                }
            });
            shm.slots[0].publish(&spec, &[4, 5, 6], 0, qpc_now(), qpc_freq());
            shm.slots[0].pending_until.store(0, Ordering::Release);
            assert_eq!(reader.join().unwrap(), Some(3));
        });

        // Deactivating a slot ends it.
        shm.slots[0]
            .pending_until
            .store(qpc_now() + ticks(Duration::from_secs(60)), Ordering::Release);
        shm.slots[0].deactivate();
        assert_eq!(shm.slots[0].pending_until.load(Ordering::Acquire), 0);
    }

    #[test]
    fn mirror_roundtrip_write_gen_active_stale_and_keyed_patch() {
        let shm = alloc_test_shm();
        let mut out = [0u8; 64];
        assert_eq!(
            shm.read_query(None, MirrorQuery::HidRead, &mut out, 0, Duration::from_secs(3)),
            None
        );

        let freq = qpc_freq();
        let now = qpc_now();
        let mut report = [0u8; 64];
        report[0] = 0x01;
        report[29] = 0xAB;
        report[30] = 0xCD;
        report[63] = 0xEF;

        let hid_spec = ShmMirrorSpec::compile(&MirrorSpec::hid_read()).unwrap();
        shm.slots[0].publish(&hid_spec, &report, 3, now, freq);
        assert_eq!(
            shm.read_query(None, MirrorQuery::HidRead, &mut out, 3, Duration::from_secs(3)),
            Some(64)
        );
        assert_eq!(out, report);

        assert_eq!(
            shm.read_query(None, MirrorQuery::HidRead, &mut out, 4, Duration::from_secs(3)),
            None
        );
        assert_eq!(
            shm.read_query(None, MirrorQuery::HidRead, &mut out, 2, Duration::from_secs(3)),
            Some(64)
        );

        // Expired mirror older than `max_age` must fall back.
        shm.slots[0].publish(&hid_spec, &report, 4, now - 4 * freq, freq);
        assert_eq!(
            shm.read_query(None, MirrorQuery::HidRead, &mut out, 4, Duration::from_secs(3)),
            None
        );

        // Fresh publish followed by heartbeat touch refreshes age without rewriting data.
        shm.slots[0].publish(&hid_spec, &report, 5, now - 4 * freq, freq);
        assert_eq!(
            shm.read_query(None, MirrorQuery::HidRead, &mut out, 5, Duration::from_secs(3)),
            None
        );
        shm.slots[0].touch(qpc_now(), freq);
        assert_eq!(
            shm.read_query(None, MirrorQuery::HidRead, &mut out, 5, Duration::from_secs(3)),
            Some(64)
        );

        // Second keyed slot (IOCTL) coexists in the same SHM page.
        let ioctl_spec = ShmMirrorSpec::compile(&MirrorSpec::ioctl(0x8000_6000)).unwrap();
        shm.slots[1].publish(&ioctl_spec, &52u32.to_le_bytes(), 5, qpc_now(), freq);
        let mut ioctl_out = [0u8; 8];
        assert_eq!(
            shm.read_query(
                None,
                MirrorQuery::Ioctl { code: 0x8000_6000, input: &[] },
                &mut ioctl_out,
                0,
                Duration::from_secs(3),
            ),
            Some(4)
        );
        assert_eq!(&ioctl_out[..4], &52u32.to_le_bytes());

        // Deactivation must reject reads and prevent touch from reviving it.
        shm.slots[0].deactivate();
        shm.slots[0].touch(qpc_now(), freq);
        assert_eq!(
            shm.read_query(None, MirrorQuery::HidRead, &mut out, 5, Duration::from_secs(3)),
            None
        );
    }

    #[test]
    fn read_event_ring_records_hits_and_counts_overflows() {
        let sec = UserSecurity::current_user().unwrap();
        let (name, server_map) = MappedMirror::create(&sec).unwrap();
        let client_map = MappedMirror::open(&name).unwrap();

        let freq = qpc_freq();
        let now = qpc_now();
        let hid_spec = ShmMirrorSpec::compile(&MirrorSpec::hid_read()).unwrap();
        let mut report = [0u8; 64];
        report[0] = 0x01;
        report[1] = 0x55;
        server_map.shm().slots[0].publish(&hid_spec, &report, 0, now, freq);

        let ring_lock = Mutex::new(());
        let mut out = [0u8; 64];
        // Fill ring completely, then push 7 extra events to force overflow.
        for i in 0..(MIRROR_RING_CAP + 7) {
            report[2] = i as u8;
            if i < MIRROR_RING_CAP {
                server_map.shm().slots[0].publish(&hid_spec, &report, 0, now, freq);
            }
            assert_eq!(
                client_map.shm().read_query(
                    Some(&ring_lock),
                    MirrorQuery::HidRead,
                    &mut out,
                    0,
                    Duration::from_secs(3),
                ),
                Some(64)
            );
        }

        let shm = server_map.shm();
        assert_eq!(shm.ring_dropped.load(Ordering::Acquire), 7);
        assert_eq!(shm.ring_tail.load(Ordering::Acquire), MIRROR_RING_CAP as u64);
        assert_eq!(shm.ring_head.load(Ordering::Acquire), 0);

        // Drain all buffered events and verify ring space opens up again.
        let mut head = shm.ring_head.load(Ordering::Relaxed);
        let tail = shm.ring_tail.load(Ordering::Acquire);
        assert_eq!(tail - head, MIRROR_RING_CAP as u64);
        for i in 0..MIRROR_RING_CAP {
            let ev = unsafe { *shm.ring_events.0[(head as usize) % MIRROR_RING_CAP].get() };
            assert_eq!(ev.slot_idx, 0);
            assert_eq!(ev.kind, MirrorKind::HidRead as u8);
            assert_eq!(ev.reply_len as usize, 64);
            assert_eq!(ev.reply[2], i as u8);
            head += 1;
        }
        shm.ring_head.store(head, Ordering::Release);

        // Next read records cleanly into freed ring slot without incrementing dropped.
        assert_eq!(
            client_map.shm().read_query(
                Some(&ring_lock),
                MirrorQuery::HidRead,
                &mut out,
                0,
                Duration::from_secs(3),
            ),
            Some(64)
        );
        assert_eq!(shm.ring_tail.load(Ordering::Acquire), MIRROR_RING_CAP as u64 + 1);
        assert_eq!(shm.ring_dropped.load(Ordering::Acquire), 7);
    }

    #[test]
    fn serial_stream_rate_limits_and_write_behind_records_events() {
        let sec = UserSecurity::current_user().unwrap();
        let (name, server_map) = MappedMirror::create(&sec).unwrap();
        let client_map = MappedMirror::open(&name).unwrap();
        let freq = qpc_freq();
        let now = qpc_now();

        use crate::mirror::{ChecksumKind, FramingMode};
        let slider_framing = WireFraming {
            mode: FramingMode::Delimited,
            sync: 0xFF,
            escape: crate::mirror::EscapeMode::Sub,
            esc: 0xFD,
            esc_arg: 1,
            include_sync: true,
            len_offset: 2,
            len_bias: 3,
            min_body_len: 3,
            checksum: crate::mirror::ChecksumKind::NegSum,
            checksum_start: 0,
        };
        let stream_spec =
            ShmMirrorSpec::compile(&MirrorSpec::serial_stream(slider_framing, 1000)).unwrap();
        let mut scan_body = [0u8; 35];
        scan_body[0] = 0xFF;
        scan_body[1] = 0x01;
        scan_body[2] = 32;
        scan_body[3] = 0xAA;
        server_map.shm().slots[0].publish(&stream_spec, &scan_body, 0, now, freq);

        let ring_lock = Mutex::new(());
        let mut out = [0u8; 128];
        // Within <1000us, stream reports 0 without falling back or emitting ring events.
        assert_eq!(
            client_map.shm().read_query(
                Some(&ring_lock),
                MirrorQuery::SerialStream { since_last_us: 200 },
                &mut out,
                0,
                Duration::from_secs(3),
            ),
            Some(0)
        );
        assert_eq!(server_map.shm().ring_tail.load(Ordering::Acquire), 0);

        // At >=1000us, framed report is emitted and recorded once.
        let n = client_map
            .shm()
            .read_query(
                Some(&ring_lock),
                MirrorQuery::SerialStream { since_last_us: 1000 },
                &mut out,
                0,
                Duration::from_secs(3),
            )
            .unwrap();
        assert_eq!(out[0], 0xFF);
        assert_eq!(out[1], 0x01);
        assert!(n > 35);
        assert_eq!(server_map.shm().ring_tail.load(Ordering::Acquire), 1);

        // Write-behind with patched framed acknowledgement.
        let led_framing = WireFraming {
            mode: FramingMode::Delimited,
            sync: 0xE0,
            escape: crate::mirror::EscapeMode::Sub,
            esc: 0xD0,
            esc_arg: 1,
            include_sync: true,
            len_offset: 3,
            len_bias: 4,
            min_body_len: 4,
            checksum: ChecksumKind::Sum,
            checksum_start: 1,
        };
        let wb_spec = ShmMirrorSpec::compile(
            &MirrorSpec::write_behind(
                led_framing,
                &[0xE0, 0x00, 0x00, 0x00, 0x30],
                &[0xFF, 0x00, 0x00, 0x00, 0xF0],
            )
            .with_patch(4, 5, 1),
        )
        .unwrap();
        let ack_template = [0xE0, 0x01, 0x11, 0x03, 0x01, 0x00, 0x01];
        server_map.shm().slots[1].publish(&wb_spec, &ack_template, 0, now, freq);
        // Raw wire LED15070 0x31 command: E0 11 01 05 31 00 01 02 03 checksum(0x4E)
        let req = [0xE0, 0x11, 0x01, 0x05, 0x31, 0x00, 0x01, 0x02, 0x03, 0x4E];
        let ack_len = client_map
            .shm()
            .read_query(
                Some(&ring_lock),
                MirrorQuery::WriteBehind { raw_write: &req },
                &mut out,
                0,
                Duration::from_secs(3),
            )
            .unwrap();
        assert_eq!(&out[..ack_len], &[0xE0, 0x01, 0x11, 0x03, 0x01, 0x31, 0x01, 0x48]);
        assert_eq!(server_map.shm().ring_tail.load(Ordering::Acquire), 2);
        let ev = unsafe { *server_map.shm().ring_events.0[1].get() };
        assert_ne!(ev.flags & MIRROR_EVENT_FLAG_WRITE_BEHIND, 0);
        assert_eq!(ev.req[4], 0x31);
        assert_eq!(ev.reply[5], 0x31);
    }

    /// A bus whose plugin `frame` claims device `dev` with `raw` and mirrors its state `answer`,
    /// set to `[1, 2, 3]`, and a game process attached to the device: srs's end of its mirror
    /// page, registered with the device as a sink, and the game's end.
    struct Attached {
        bus: Bus,
        device: Arc<Device>,
        plugin: Arc<crate::Plugin>,
        answer: Arc<crate::State>,
        cs: Arc<ClientMirror>,
        game: MappedMirror,
    }

    fn attached(id: &str, raw: Arc<dyn RawDevice>) -> Attached {
        use crate::{Member, MergeMode, State};
        let bus = Bus::default();
        let device = bus.add_device(id);
        let plugin = bus.add_plugin(id, id).unwrap();
        let svc = bus.provide_service(&plugin, id).unwrap();
        svc.add("answer", Member::State(Arc::new(State::new(MergeMode::Highest))));
        let (answer, conn) = bus.connect_state(&plugin, &svc, "answer", "").unwrap();
        answer.set_with(&conn, &[1, 2, 3]);
        let claimed = bus.device(&plugin, id).unwrap();
        assert!(claimed.claim(&plugin, raw));
        claimed.set_mirror(&plugin, "a", &MirrorSpec::hid_read(), Some(&answer)).unwrap();

        let sec = UserSecurity::current_user().unwrap();
        let (name, server_map) = MappedMirror::create(&sec).unwrap();
        let game = MappedMirror::open(&name).unwrap();
        let cs = Arc::new(ClientMirror::new(server_map, Arc::downgrade(&device)));
        device.attach_mirror_sink(Arc::downgrade(&cs) as Weak<dyn MirrorSink>);
        device.sync_sink(&*cs, || cs.open());
        Attached { bus, device, plugin, answer, cs, game }
    }

    impl Attached {
        fn read(&self) -> Option<Vec<u8>> {
            let mut out = [0u8; 16];
            let max_age = Duration::from_secs(3);
            let n = self.game.shm().read_query(None, MirrorQuery::HidRead, &mut out, 0, max_age)?;
            Some(out[..n].to_vec())
        }

        fn pending(&self) -> bool {
            self.game.shm().slots[0].pending_until.load(Ordering::Acquire) != 0
        }

        /// What `serve_device` does around a game write that srs answers itself.
        fn write(&self, during: impl FnOnce()) {
            self.cs.drain();
            self.cs.begin_write();
            during();
            self.device.sync_sink(&*self.cs, || self.cs.end_write());
        }
    }

    struct Quiet;
    impl RawDevice for Quiet {}

    #[test]
    fn finish_write_preserves_valid_slots_when_write_does_not_bump_mirror_rev() {
        let dev = attached("dev", Arc::new(Quiet));
        assert_eq!(dev.read().as_deref(), Some(&[1, 2, 3][..]));
        dev.cs.begin_write();
        assert_eq!(dev.read(), None, "srs answers reads while the write is on its way");
        dev.device.sync_sink(&*dev.cs, || dev.cs.end_write());
        assert_eq!(dev.read().as_deref(), Some(&[1, 2, 3][..]));
    }

    #[test]
    fn a_game_write_keeps_the_answers_pending() {
        let dev = attached("dev", Arc::new(Quiet));
        let rebuild = crate::interface::PendingMark::new(dev.answer.root());
        assert!(dev.pending());

        // Pending before the write, and marked while it was on its way: both still pending.
        dev.write(|| {});
        assert!(dev.pending(), "pending before the write");
        drop(rebuild);
        assert!(!dev.pending());
        let mut rebuild = None;
        dev.write(|| rebuild = Some(crate::interface::PendingMark::new(dev.answer.root())));
        assert!(dev.pending(), "marked during the write");
        assert_eq!(dev.read().as_deref(), Some(&[1, 2, 3][..]));

        drop(rebuild);
        assert!(!dev.pending());
        dev.write(|| {});
        assert!(!dev.pending(), "and not, once rebuilt");
        dev.bus.remove_plugin(&dev.plugin);
    }

    /// Blocks in its mirror events until let go, or records them.
    struct Events {
        gate: Option<Mutex<mpsc::Receiver<()>>>,
        seen: Mutex<mpsc::Sender<String>>,
    }

    impl RawDevice for Events {
        fn on_mirror_event(&self, event: &crate::MirrorEvent<'_>) {
            if let Some(gate) = &self.gate {
                let _ = gate.lock().unwrap().recv();
            }
            let _ = self.seen.lock().unwrap().send(event.slot_name.to_string());
        }
    }

    #[test]
    fn a_plugin_blocked_in_its_mirror_events_holds_up_no_other_device() {
        let (let_go, gate) = mpsc::channel();
        let (blocked_seen, blocked_saw) = mpsc::channel();
        let (seen, saw) = mpsc::channel();
        let gate = Some(Mutex::new(gate));
        let blocked =
            attached("blocked", Arc::new(Events { gate, seen: Mutex::new(blocked_seen) }));
        let other = attached("other", Arc::new(Events { gate: None, seen: Mutex::new(seen) }));
        let hub = Arc::new(MirrorHub::new());
        hub.register(&blocked.cs);
        hub.register(&other.cs);
        let running = Arc::clone(&hub);
        let heartbeat = std::thread::spawn(move || running.run());

        let ring = Mutex::new(());
        let read = |dev: &Attached| {
            let (mut out, max_age) = ([0u8; 16], Duration::from_secs(3));
            dev.game.shm().read_query(Some(&ring), MirrorQuery::HidRead, &mut out, 0, max_age)
        };
        // The first plugin blocks in its callback for this read.
        assert_eq!(read(&blocked), Some(3));
        std::thread::sleep(Duration::from_millis(50));
        let touched = || other.game.shm().slots[0].updated_qpc.load(Ordering::Acquire);
        let before = touched();

        // The other device's reads still reach its plugin, and its answers are kept alive.
        for _ in 0..3 {
            assert_eq!(read(&other), Some(3));
            assert_eq!(saw.recv_timeout(Duration::from_secs(2)).as_deref(), Ok("a"));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while touched() == before {
            assert!(Instant::now() < deadline, "the heartbeat stopped");
            std::thread::sleep(Duration::from_millis(10));
        }

        let_go.send(()).unwrap();
        assert_eq!(blocked_saw.recv_timeout(Duration::from_secs(2)).as_deref(), Ok("a"));
        hub.stop();
        heartbeat.join().unwrap();
        blocked.bus.remove_plugin(&blocked.plugin);
        other.bus.remove_plugin(&other.plugin);
    }
}
