use std::collections::BTreeMap;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
};

pub const SHM_ENV: &str = "SRS_BENCH_SHM";
pub const SHM_MAGIC: u64 = 0x5352_5342_454E_4348;
pub const LED_SLOTS: usize = 256;
pub const LED_MAGIC_BYTE: u8 = 0xA5;

pub const FIXED_AIME_ID: [u8; 10] = [0x01, 0x23, 0x45, 0x67, 0x89, 0x01, 0x23, 0x45, 0x67, 0x89];
pub const FIXED_MIFARE_UID: [u8; 4] = [0x01, 0x02, 0x03, 0x04];

#[link(name = "kernel32")]
extern "system" {
    fn QueryPerformanceCounter(lpPerformanceCount: *mut i64) -> i32;
    fn QueryPerformanceFrequency(lpFrequency: *mut i64) -> i32;
}

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

pub fn qpc_freq() -> i64 {
    let mut freq = 0i64;
    unsafe { QueryPerformanceFrequency(&mut freq) };
    freq.max(1)
}

pub fn qpc_now() -> i64 {
    let mut now = 0i64;
    unsafe { QueryPerformanceCounter(&mut now) };
    now
}

pub fn qpc_delta_us(start: i64, end: i64, freq: i64) -> f64 {
    ((end - start) as f64) * 1_000_000.0 / (freq.max(1) as f64)
}

/// RAII wrapper for `timeBeginPeriod(1)`. Only used where a real game process sets 1 ms timer resolution.
pub struct TimerGuard(bool);

impl TimerGuard {
    pub fn new() -> Self {
        let rc = unsafe { timeBeginPeriod(1) };
        Self(rc == 0)
    }
}

impl Default for TimerGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TimerGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { timeEndPeriod(1) };
        }
    }
}

/// Sleeps for roughly `us` microseconds using 1 ms sleeps for coarse remainder and QPC spin at the tail.
pub fn precise_sleep_us(us: u64, freq: i64) {
    let start = qpc_now();
    let target_ticks = ((us as i128 * freq as i128) / 1_000_000) as i64;
    let deadline = start.saturating_add(target_ticks);
    while qpc_now() < deadline {
        let rem_ticks = deadline - qpc_now();
        let rem_us = (rem_ticks as i128 * 1_000_000) / freq as i128;
        if rem_us > 2_000 {
            std::thread::sleep(Duration::from_millis(1));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Measures actual `std::thread::sleep(1ms)` wake interval in microseconds inside the current process.
pub fn measure_sleep_1ms_us() -> i64 {
    let freq = qpc_freq();
    // 1 warmup + 6 measured
    std::thread::sleep(Duration::from_millis(1));
    let mut samples = [0i64; 6];
    for slot in &mut samples {
        let t0 = qpc_now();
        std::thread::sleep(Duration::from_millis(1));
        let t1 = qpc_now();
        *slot = qpc_delta_us(t0, t1, freq).round() as i64;
    }
    samples.sort_unstable();
    (samples[2] + samples[3]) / 2
}

/// Shared-memory state shared across `x86` and `x86_64` processes.
///
/// All 64-bit atomics come first so offsets and size (`4208` bytes) are identical on `i686` and `x86_64`.
#[repr(C)]
pub struct BenchShm {
    pub magic: AtomicU64,
    pub qpc_freq: AtomicI64,
    pub backend_sleep_1ms_us: AtomicI64,
    pub io4_emit_qpc: AtomicI64,
    pub slider_emit_qpc: AtomicI64,
    pub nfc_emit_qpc: AtomicI64,
    pub led_send_qpc: [AtomicI64; LED_SLOTS],
    pub led_recv_qpc: [AtomicI64; LED_SLOTS],

    pub io4_target_bit: AtomicU32,
    pub io4_cmd_mask: AtomicU32,
    pub io4_pulse_us: AtomicU32,
    pub io4_pulse_done: AtomicU32,
    pub io4_seq: AtomicU32,
    pub io4_ack_seq: AtomicU32,
    pub io4_poll_calls: AtomicU32,
    pub io4_active: AtomicU32,
    pub led_recv_count: AtomicU32,
    pub nfc_card_target: AtomicU32,
    pub nfc_card_present: AtomicU32,
    pub nfc_poll_calls: AtomicU32,
    pub nfc_active: AtomicU32,
    pub slider_seq: AtomicU32,
    pub slider_ack_seq: AtomicU32,
    pub slider_active: AtomicU32,
    pub slider_callbacks: AtomicU32,
    pub led_active: AtomicU32,
    pub shutdown: AtomicU32,
    pub _pad0: AtomicU32,
}

const _: () = assert!(std::mem::size_of::<BenchShm>() == 4224);

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct ShmHandle {
    mapping: HANDLE,
    view: NonNull<BenchShm>,
}

unsafe impl Send for ShmHandle {}
unsafe impl Sync for ShmHandle {}

impl ShmHandle {
    pub fn create(name: &str) -> Result<Self, String> {
        let wide = to_wide(name);
        let size = std::mem::size_of::<BenchShm>() as u32;
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                0,
                size,
                wide.as_ptr(),
            )
        };
        if mapping.is_null() {
            return Err(format!("CreateFileMappingW('{name}') failed: {}", unsafe { GetLastError() }));
        }
        let view_addr = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size as usize) };
        if view_addr.Value.is_null() {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(mapping) };
            return Err(format!("MapViewOfFile('{name}') failed: {err}"));
        }
        unsafe { ptr::write_bytes(view_addr.Value.cast::<u8>(), 0, size as usize) };
        let view = NonNull::new(view_addr.Value.cast::<BenchShm>()).unwrap();
        let shm = unsafe { view.as_ref() };
        shm.magic.store(SHM_MAGIC, Ordering::Release);
        shm.qpc_freq.store(qpc_freq(), Ordering::Release);
        Ok(Self { mapping, view })
    }

    pub fn open_from_env() -> Result<(String, Self), String> {
        let name = std::env::var(SHM_ENV).map_err(|_| format!("{SHM_ENV} not set"))?;
        let handle = Self::open(&name)?;
        Ok((name, handle))
    }

    pub fn open(name: &str) -> Result<Self, String> {
        let wide = to_wide(name);
        let size = std::mem::size_of::<BenchShm>();
        let mapping = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr()) };
        if mapping.is_null() {
            return Err(format!("OpenFileMappingW('{name}') failed: {}", unsafe { GetLastError() }));
        }
        let view_addr = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size) };
        if view_addr.Value.is_null() {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(mapping) };
            return Err(format!("MapViewOfFile('{name}') failed: {err}"));
        }
        let view = NonNull::new(view_addr.Value.cast::<BenchShm>()).unwrap();
        let shm = unsafe { view.as_ref() };
        if shm.magic.load(Ordering::Acquire) != SHM_MAGIC {
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view.as_ptr().cast() });
                CloseHandle(mapping);
            }
            return Err(format!("invalid SHM magic in '{name}'"));
        }
        Ok(Self { mapping, view })
    }

    pub fn get(&self) -> &BenchShm {
        unsafe { self.view.as_ref() }
    }
}

impl Drop for ShmHandle {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view.as_ptr().cast() });
            CloseHandle(self.mapping);
        }
    }
}

pub struct NamedEvent(HANDLE);

unsafe impl Send for NamedEvent {}
unsafe impl Sync for NamedEvent {}

impl NamedEvent {
    pub fn create(base: &str, suffix: &str) -> Result<Self, String> {
        let full = format!("{base}_{suffix}");
        let wide = to_wide(&full);
        let h = unsafe { CreateEventW(ptr::null(), 0, 0, wide.as_ptr()) };
        if h.is_null() {
            return Err(format!("CreateEventW('{full}') failed: {}", unsafe { GetLastError() }));
        }
        Ok(Self(h))
    }

    pub fn open(base: &str, suffix: &str) -> Result<Self, String> {
        let full = format!("{base}_{suffix}");
        let wide = to_wide(&full);
        let h = unsafe { OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZE, 0, wide.as_ptr()) };
        if h.is_null() {
            return Err(format!("OpenEventW('{full}') failed: {}", unsafe { GetLastError() }));
        }
        Ok(Self(h))
    }

    pub fn signal(&self) {
        unsafe { SetEvent(self.0) };
    }

    pub fn wait(&self, timeout_ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, timeout_ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for NamedEvent {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

// ---- Wire Codecs (matching frame/led15070.rs, frame/sg.rs, frame/slider.rs) ----

const SG_SYNC: u8 = 0xE0;
const SG_ESC: u8 = 0xD0;

fn push_esc_sg(dest: &mut Vec<u8>, byte: u8) {
    if byte == SG_SYNC || byte == SG_ESC {
        dest.push(SG_ESC);
        dest.push(byte.wrapping_sub(1));
    } else {
        dest.push(byte);
    }
}

pub fn led15070_encode(dst: u8, src: u8, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let body_len = 1u8.wrapping_add(payload.len() as u8);
    let mut wire = Vec::with_capacity(6 + payload.len());
    wire.push(SG_SYNC);
    let mut sum = 0u8;
    for &b in [dst, src, body_len, opcode].iter().chain(payload) {
        sum = sum.wrapping_add(b);
        push_esc_sg(&mut wire, b);
    }
    push_esc_sg(&mut wire, sum);
    wire
}

pub fn led15070_decode(src: &mut Vec<u8>) -> Result<Option<Vec<u8>>, ()> {
    if let Some(pos) = src.iter().position(|&b| b == SG_SYNC) {
        if pos > 0 {
            src.drain(..pos);
        }
    } else {
        src.clear();
        return Ok(None);
    }

    let mut out = Vec::with_capacity(64);
    let mut escape = false;
    for (idx, &byte) in src.iter().enumerate() {
        let consumed = idx + 1;
        if idx == 0 {
            out.push(byte);
        } else if byte == SG_SYNC {
            src.drain(..idx);
            return Err(());
        } else if byte == SG_ESC {
            escape = true;
            continue;
        } else if escape {
            out.push(byte.wrapping_add(1));
            escape = false;
        } else {
            out.push(byte);
        }

        if out.len() >= 4 {
            let expected_total = out[3] as usize + 5;
            if out.len() == expected_total {
                let sum: u8 = out[1..out.len() - 1].iter().fold(0u8, |a, &b| a.wrapping_add(b));
                src.drain(..consumed);
                if sum != *out.last().unwrap() {
                    return Err(());
                }
                return Ok(Some(out));
            }
        }
    }
    Ok(None)
}

pub fn sg_encode(addr: u8, seq: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
    let frame_len = (5 + payload.len()) as u8;
    let mut wire = Vec::with_capacity(frame_len as usize + 4);
    wire.push(SG_SYNC);
    let mut sum = 0u8;
    for &b in [frame_len, addr, seq, cmd, payload.len() as u8].iter().chain(payload) {
        sum = sum.wrapping_add(b);
        push_esc_sg(&mut wire, b);
    }
    push_esc_sg(&mut wire, sum);
    wire
}

pub struct SgResp {
    pub addr: u8,
    pub seq: u8,
    pub cmd: u8,
    pub status: u8,
    pub data: Vec<u8>,
}

/// Decodes a reader -> game SG response `[len, addr, seq, cmd, status, n, slice...]`.
pub fn sg_decode_resp(src: &mut Vec<u8>) -> Result<Option<SgResp>, ()> {
    if let Some(pos) = src.iter().position(|&b| b == SG_SYNC) {
        if pos > 0 {
            src.drain(..pos);
        }
    } else {
        src.clear();
        return Ok(None);
    }

    let mut out = Vec::with_capacity(64);
    let mut escape = false;
    for (idx, &byte) in src.iter().enumerate().skip(1) {
        let consumed = idx + 1;
        if byte == SG_SYNC {
            src.drain(..idx);
            return Err(());
        } else if byte == SG_ESC {
            escape = true;
            continue;
        } else if escape {
            out.push(byte.wrapping_add(1));
            escape = false;
        } else {
            out.push(byte);
        }

        let frame_len = out[0] as usize;
        if frame_len < 6 {
            src.drain(..consumed);
            return Err(());
        }
        if out.len() == frame_len + 1 {
            let sum: u8 = out[..frame_len].iter().fold(0u8, |a, &b| a.wrapping_add(b));
            let expected = out.pop().unwrap();
            src.drain(..consumed);
            if sum != expected || out[5] as usize != frame_len - 6 {
                return Err(());
            }
            return Ok(Some(SgResp {
                addr: out[1],
                seq: out[2],
                cmd: out[3],
                status: out[4],
                data: out[6..].to_vec(),
            }));
        }
    }
    Ok(None)
}

const SLIDER_SYNC: u8 = 0xFF;
const SLIDER_ESC: u8 = 0xFD;

fn push_esc_slider(dest: &mut Vec<u8>, byte: u8) {
    if byte == SLIDER_SYNC || byte == SLIDER_ESC {
        dest.push(SLIDER_ESC);
        dest.push(byte.wrapping_sub(1));
    } else {
        dest.push(byte);
    }
}

pub fn slider_encode(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut wire = Vec::with_capacity(4 + payload.len());
    wire.push(SLIDER_SYNC);
    let mut sum = SLIDER_SYNC;
    for &b in [cmd, payload.len() as u8].iter().chain(payload) {
        sum = sum.wrapping_add(b);
        push_esc_slider(&mut wire, b);
    }
    push_esc_slider(&mut wire, sum.wrapping_neg());
    wire
}

pub fn slider_decode(src: &mut Vec<u8>) -> Result<Option<(u8, Vec<u8>)>, ()> {
    loop {
        let Some(start) = src.iter().position(|&b| b == SLIDER_SYNC) else {
            src.clear();
            return Ok(None);
        };
        if start > 0 {
            src.drain(..start);
        }
        let mut out = vec![SLIDER_SYNC];
        let mut escape = false;
        let mut end = None;
        for (idx, &byte) in src.iter().enumerate().skip(1) {
            if byte == SLIDER_SYNC {
                end = Some((idx, false));
                break;
            } else if byte == SLIDER_ESC {
                escape = true;
                continue;
            }
            out.push(if escape { byte.wrapping_add(1) } else { byte });
            escape = false;
            if out.len() >= 3 && out.len() == out[2] as usize + 4 {
                end = Some((idx + 1, true));
                break;
            }
        }
        let Some((consumed, complete)) = end else {
            return Ok(None);
        };
        src.drain(..consumed);
        if complete && out.iter().fold(0u8, |a, &b| a.wrapping_add(b)) == 0 {
            out.pop();
            return Ok(Some((out[1], out[3..].to_vec())));
        }
        return Err(());
    }
}

// ---- Statistics ----

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub count: usize,
    pub min: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
    pub mean: f64,
}

impl Stats {
    pub fn from_samples(samples: &[f64]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let sum: f64 = sorted.iter().sum();
        let pct = |p: f64| -> f64 {
            let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
            sorted[idx.min(sorted.len() - 1)]
        };
        Self {
            count: sorted.len(),
            min: sorted[0],
            p50: pct(0.50),
            p95: pct(0.95),
            p99: pct(0.99),
            max: *sorted.last().unwrap(),
            mean: sum / sorted.len() as f64,
        }
    }

    pub fn serialize(&self) -> String {
        format!(
            "count={},min={:.2},p50={:.2},p95={:.2},p99={:.2},max={:.2},mean={:.2}",
            self.count, self.min, self.p50, self.p95, self.p99, self.max, self.mean
        )
    }

    pub fn parse(s: &str) -> Option<Self> {
        let mut map = BTreeMap::new();
        for part in s.split(',') {
            let (k, v) = part.split_once('=')?;
            map.insert(k, v);
        }
        Some(Self {
            count: map.get("count")?.parse().ok()?,
            min: map.get("min")?.parse().ok()?,
            p50: map.get("p50")?.parse().ok()?,
            p95: map.get("p95")?.parse().ok()?,
            p99: map.get("p99")?.parse().ok()?,
            max: map.get("max")?.parse().ok()?,
            mean: map.get("mean")?.parse().ok()?,
        })
    }
}
