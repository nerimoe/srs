use std::fs::File;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use shared::{
    bench_io_thread, current_processor, efficiency_classes, led15070_decode, led15070_encode,
    measure_sleep_1ms_us, precise_sleep_us, qpc_delta_us, qpc_now, sg_decode_resp, sg_encode,
    slider_decode, slider_encode, BenchShm, Load, NamedEvent, SgResp, ShmHandle, Stats,
    TimerGuard, FIXED_AIME_ID, LED_MAGIC_BYTE,
};
use shared::{set_bench_io_priority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    Mai2,
    Chusan,
}

struct Args {
    profile: Profile,
    out: PathBuf,
    skip_nfc: bool,
    /// Busy threads in this process, see [`Load`].
    load: usize,
    /// Multiplies the trials of the latency measurements, for their tails.
    scale: u32,
}

fn parse_args() -> Result<Args, String> {
    let mut profile = None;
    let mut out = None;
    let mut skip_nfc = false;
    let mut load = 0usize;
    let mut scale = 1u32;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--profile" => {
                let val = it.next().ok_or("--profile requires value")?;
                profile = Some(match val.as_str() {
                    "mai2" => Profile::Mai2,
                    "chusan" => Profile::Chusan,
                    other => return Err(format!("unknown profile '{other}'")),
                });
            }
            "--out" => out = Some(PathBuf::from(it.next().ok_or("--out requires path")?)),
            "--skip-nfc" => skip_nfc = true,
            "--io-priority" => match it.next().as_deref() {
                Some("normal") => set_bench_io_priority(THREAD_PRIORITY_NORMAL),
                Some("highest") => set_bench_io_priority(THREAD_PRIORITY_HIGHEST),
                _ => return Err("--io-priority takes normal or highest".into()),
            },
            "--load" => {
                load = it.next().ok_or("--load requires value")?.parse().map_err(|_| "bad --load")?
            }
            "--scale" => {
                scale = it.next().ok_or("--scale requires value")?.parse().map_err(|_| "bad --scale")?;
                scale = scale.max(1);
            }
            other => return Err(format!("unknown arg '{other}'")),
        }
    }
    Ok(Args {
        profile: profile.ok_or("--profile is required")?,
        out: out.ok_or("--out is required")?,
        skip_nfc,
        load,
        scale,
    })
}

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain([0]).collect()
}

struct WinHandle(HANDLE);
unsafe impl Send for WinHandle {}

impl WinHandle {
    fn open(path: &str, overlapped: bool, timeout_ms: u64) -> Result<Self, String> {
        let wide = to_wide(path);
        let flags = if overlapped { FILE_FLAG_OVERLAPPED } else { FILE_ATTRIBUTE_NORMAL };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let h = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    ptr::null(),
                    OPEN_EXISTING,
                    flags,
                    ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                return Ok(Self(h));
            }
            let err = unsafe { GetLastError() };
            if Instant::now() >= deadline {
                return Err(format!("CreateFileW('{path}') failed (err={err})"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for WinHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

struct OvlEvent(HANDLE);
impl OvlEvent {
    fn new() -> Result<Self, String> {
        let h = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if h.is_null() {
            return Err(format!("CreateEventW failed: {}", unsafe { GetLastError() }));
        }
        Ok(Self(h))
    }
}
impl Drop for OvlEvent {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn write_all_sync(h: HANDLE, data: &[u8]) -> Result<(), String> {
    let mut off = 0usize;
    while off < data.len() {
        let mut written = 0u32;
        let ok = unsafe {
            WriteFile(
                h,
                data[off..].as_ptr().cast(),
                (data.len() - off) as u32,
                &mut written,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!("WriteFile failed: err={}", unsafe { GetLastError() }));
        }
        if written == 0 {
            return Err("WriteFile wrote 0 bytes".into());
        }
        off += written as usize;
    }
    Ok(())
}

fn write_all_ovl(h: HANDLE, ev: HANDLE, data: &[u8]) -> Result<(), String> {
    unsafe { ResetEvent(ev) };
    let mut ovl: OVERLAPPED = unsafe { std::mem::zeroed() };
    ovl.hEvent = ev;
    let mut written = 0u32;
    let ok =
        unsafe { WriteFile(h, data.as_ptr().cast(), data.len() as u32, &mut written, &mut ovl) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return Err(format!("WriteFile(ovl) failed: err={err}"));
        }
        let ok_res = unsafe { GetOverlappedResult(h, &mut ovl, &mut written, 1) };
        if ok_res == 0 {
            return Err(format!("GetOverlappedResult(write) failed: {}", unsafe { GetLastError() }));
        }
    }
    Ok(())
}

fn read_frame_sync<T>(
    h: HANDLE,
    rx_buf: &mut Vec<u8>,
    mut decode: impl FnMut(&mut Vec<u8>) -> Result<Option<T>, ()>,
    timeout_ms: u64,
) -> Result<T, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut tmp = [0u8; 512];
    loop {
        match decode(rx_buf) {
            Ok(Some(frame)) => return Ok(frame),
            Ok(None) => {}
            Err(()) => return Err("frame decode error".into()),
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out reading serial frame ({} bytes buffered)", rx_buf.len()));
        }
        let mut n = 0u32;
        let ok = unsafe { ReadFile(h, tmp.as_mut_ptr().cast(), tmp.len() as u32, &mut n, ptr::null_mut()) };
        if ok == 0 {
            return Err(format!("ReadFile failed: err={}", unsafe { GetLastError() }));
        }
        if n > 0 {
            rx_buf.extend_from_slice(&tmp[..n as usize]);
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn read_frame_ovl<T>(
    h: HANDLE,
    ev: HANDLE,
    rx_buf: &mut Vec<u8>,
    mut decode: impl FnMut(&mut Vec<u8>) -> Result<Option<T>, ()>,
    timeout_ms: u64,
) -> Result<T, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut tmp = [0u8; 512];
    loop {
        match decode(rx_buf) {
            Ok(Some(frame)) => return Ok(frame),
            Ok(None) => {}
            Err(()) => return Err("overlapped frame decode error".into()),
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out reading overlapped frame ({} bytes)", rx_buf.len()));
        }
        unsafe { ResetEvent(ev) };
        let mut ovl: OVERLAPPED = unsafe { std::mem::zeroed() };
        ovl.hEvent = ev;
        let mut n = 0u32;
        let ok =
            unsafe { ReadFile(h, tmp.as_mut_ptr().cast(), tmp.len() as u32, &mut n, &mut ovl) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(format!("ReadFile(ovl) failed: err={err}"));
            }
            if unsafe { GetOverlappedResult(h, &mut ovl, &mut n, 1) } == 0 {
                return Err(format!("GetOverlappedResult failed: err={}", unsafe { GetLastError() }));
            }
        } else if n == 0 {
            let _ = unsafe { GetOverlappedResult(h, &mut ovl, &mut n, 1) };
        }
        if n > 0 {
            rx_buf.extend_from_slice(&tmp[..n as usize]);
        }
    }
}

fn read_hid_report(h: HANDLE, ev: HANDLE, buf: &mut [u8; 64]) -> Result<(), String> {
    unsafe { ResetEvent(ev) };
    let mut ovl: OVERLAPPED = unsafe { std::mem::zeroed() };
    ovl.hEvent = ev;
    let mut n = 0u32;
    let ok = unsafe { ReadFile(h, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n, &mut ovl) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return Err(format!("HID ReadFile failed: err={err}"));
        }
        if unsafe { GetOverlappedResult(h, &mut ovl, &mut n, 1) } == 0 {
            return Err(format!("HID GetOverlappedResult failed: err={}", unsafe { GetLastError() }));
        }
    } else if n == 0 {
        if unsafe { GetOverlappedResult(h, &mut ovl, &mut n, 1) } == 0 {
            return Err(format!(
                "HID sync GetOverlappedResult failed: err={}, internal={}, high={}",
                unsafe { GetLastError() },
                ovl.Internal,
                ovl.InternalHigh
            ));
        }
    }
    if n < 33 {
        return Err(format!(
            "short HID report: {n} bytes (internal={}, high={})",
            ovl.Internal, ovl.InternalHigh
        ));
    }
    Ok(())
}

/// Reads `n` reports at the 1 ms cadence of the measurement loops. Back-to-back reads would put
/// the device's 1 kHz report pacing a period ahead of a reader that then reads every 1 ms, so
/// that its reads wait for the next report instead of measuring the read itself.
fn paced_reads(h: HANDLE, ev: HANDLE, buf: &mut [u8; 64], n: usize, freq: i64) -> Result<(), String> {
    for _ in 0..n {
        let t0 = qpc_now();
        read_hid_report(h, ev, buf)?;
        let loop_us = qpc_delta_us(t0, qpc_now(), freq);
        if loop_us < 1000.0 {
            precise_sleep_us((1000.0 - loop_us) as u64, freq);
        }
    }
    Ok(())
}

fn wait_flag(deadline_ms: u64, cond: impl Fn() -> bool, what: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(deadline_ms);
    while !cond() {
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for {what}"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// Simple deterministic PRNG for jittered edge phase across 4..19 ms.
fn next_u32(rng: &mut u64) -> u32 {
    *rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (*rng >> 32) as u32
}

struct Io4Result {
    e2e: Stats,
    rtt: Stats,
    report_hz: f64,
    backend_poll_hz: f64,
}

fn bench_io4(
    shm: &Arc<ShmHandle>,
    ev_io4: &Arc<NamedEvent>,
    mask: u16,
    scale: u32,
) -> Result<Io4Result, String> {
    let h = WinHandle::open(r"$io4\vid_0ca3", true, 8000)?;
    let ovl_ev = OvlEvent::new()?;
    let shm_ref = shm.get();
    wait_flag(5000, || shm_ref.io4_active.load(Ordering::Acquire) != 0, "io4_active")?;
    let freq = shm_ref.qpc_freq.load(Ordering::Acquire);

    let mut report = [0u8; 64];
    paced_reads(h.0, ovl_ev.0, &mut report, 30, freq)?;
    let baseline = u16::from_le_bytes([report[29], report[30]]);

    let trials: u32 = 150 * scale;
    shm_ref.io4_ack_seq.store(shm_ref.io4_seq.load(Ordering::Acquire), Ordering::Release);
    let stop_pacing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_clone = stop_pacing.clone();
    let shm_p = shm.clone();
    let ev_p = ev_io4.clone();
    let pacer = std::thread::spawn(move || {
        bench_io_thread();
        let mut rng = 0x1234_5678_9ABC_DEF0u64;
        let s = shm_p.get();
        let start_seq = s.io4_seq.load(Ordering::Acquire);
        for step in 0..trials {
            let expected_ack = start_seq + step;
            while s.io4_ack_seq.load(Ordering::Acquire) < expected_ack {
                if stop_clone.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let delay_us = 4_000 + (next_u32(&mut rng) % 15_000) as u64;
            precise_sleep_us(delay_us, freq);
            if stop_clone.load(Ordering::Acquire) {
                return;
            }
            ev_p.signal();
        }
    });

    let start_poll_calls = shm_ref.io4_poll_calls.load(Ordering::Relaxed);
    let start_seq = shm_ref.io4_seq.load(Ordering::Acquire);
    let t_start = Instant::now();
    let mut report_count = 0u64;
    let mut e2e_samples = Vec::with_capacity(trials as usize);
    let mut rtt_samples = Vec::with_capacity(trials as usize * 8);

    let mut observed = 0u32;
    let mut expected_flipped = true;
    let deadline = Instant::now() + Duration::from_secs(20 * scale as u64);
    while observed < trials {
        if Instant::now() >= deadline {
            stop_pacing.store(true, Ordering::Release);
            let _ = pacer.join();
            return Err(format!(
                "IO4 benchmark stalled at {observed}/{trials} transitions (baseline=0x{baseline:04x}, mask=0x{mask:04x})"
            ));
        }
        let t0 = qpc_now();
        read_hid_report(h.0, ovl_ev.0, &mut report)?;
        let t1 = qpc_now();
        report_count += 1;
        rtt_samples.push(qpc_delta_us(t0, t1, freq));

        let sw0 = u16::from_le_bytes([report[29], report[30]]);
        let flipped = (sw0 & mask) != (baseline & mask);
        if flipped == expected_flipped {
            let seq_now = shm_ref.io4_seq.load(Ordering::Acquire);
            if seq_now >= start_seq + observed + 1 {
                let emit = shm_ref.io4_emit_qpc.load(Ordering::Acquire);
                e2e_samples.push(qpc_delta_us(emit, t1, freq));
                observed += 1;
                expected_flipped = !expected_flipped;
                shm_ref.io4_ack_seq.store(seq_now, Ordering::Release);
            }
        }
        let loop_us = qpc_delta_us(t0, qpc_now(), freq);
        if loop_us < 1000.0 {
            precise_sleep_us((1000.0 - loop_us) as u64, freq);
        }
    }

    let elapsed = t_start.elapsed().as_secs_f64().max(1e-6);
    let end_poll_calls = shm_ref.io4_poll_calls.load(Ordering::Relaxed);
    stop_pacing.store(true, Ordering::Release);
    let _ = pacer.join();

    Ok(Io4Result {
        e2e: Stats::from_samples(&e2e_samples),
        rtt: Stats::from_samples(&rtt_samples),
        report_hz: report_count as f64 / elapsed,
        backend_poll_hz: (end_poll_calls.saturating_sub(start_poll_calls)) as f64 / elapsed,
    })
}

/// Samples split by the efficiency class of the core they started on.
struct CoreSplit {
    classes: Vec<u8>,
    fast: Vec<f64>,
    slow: Vec<f64>,
}

impl CoreSplit {
    fn new() -> Self {
        Self { classes: efficiency_classes(), fast: Vec::new(), slow: Vec::new() }
    }

    fn add(&mut self, cpu: usize, sample: f64) {
        let top = self.classes.iter().copied().max().unwrap_or(0);
        match self.classes.get(cpu) {
            Some(&c) if c < top => self.slow.push(sample),
            _ => self.fast.push(sample),
        }
    }

    fn stats(&self) -> (Stats, Stats) {
        (Stats::from_samples(&self.fast), Stats::from_samples(&self.slow))
    }
}

struct LedResult {
    cmd_rtt: Stats,
    write_us: Stats,
    /// `write_us` by the efficiency class of the core the write started on: (P-core, E-core).
    write_by_core: (Stats, Stats),
    ack_rtt: Stats,
    e2e: Stats,
    delivered: usize,
    sent: usize,
}

fn bench_led15070(shm: &BenchShm) -> Result<LedResult, String> {
    let h = WinHandle::open(r"\\.\COM21", false, 8000)?;
    let mut rx = Vec::new();
    // Reset (0x10) enables ACK replies
    write_all_sync(h.0, &led15070_encode(0x11, 0x01, 0x10, &[]))?;
    let rep = read_frame_sync(h.0, &mut rx, led15070_decode, 3000)?;
    if rep.get(5).copied() != Some(0x10) {
        return Err(format!("LED15070 unexpected reset reply: {rep:02x?}"));
    }
    wait_flag(5000, || shm.led_active.load(Ordering::Acquire) != 0, "led_active")?;

    let freq = shm.qpc_freq.load(Ordering::Acquire);
    let mut cmd_rtt_samples = Vec::with_capacity(500);
    let req_status = led15070_encode(0x11, 0x01, 0xF1, &[]);
    for _ in 0..500 {
        let t0 = qpc_now();
        write_all_sync(h.0, &req_status)?;
        let f = read_frame_sync(h.0, &mut rx, led15070_decode, 3000)?;
        let t1 = qpc_now();
        if f.get(5).copied() != Some(0xF1) {
            return Err(format!("LED15070 bad 0xF1 reply: {f:02x?}"));
        }
        cmd_rtt_samples.push(qpc_delta_us(t0, t1, freq));
    }

    const SENT: usize = 200;
    for i in 0..SENT {
        shm.led_recv_qpc[i].store(0, Ordering::Release);
        shm.led_send_qpc[i].store(0, Ordering::Release);
    }
    let mut write_samples = Vec::with_capacity(SENT);
    let mut ack_samples = Vec::with_capacity(SENT);
    let mut cores = CoreSplit::new();

    for i in 0..SENT {
        let payload = [i as u8, 0x00, LED_MAGIC_BYTE];
        let wire = led15070_encode(0x11, 0x01, 0x39, &payload);
        let cpu = current_processor();
        let t0 = qpc_now();
        shm.led_send_qpc[i].store(t0, Ordering::Release);
        write_all_sync(h.0, &wire)?;
        let t_w = qpc_now();
        cores.add(cpu, qpc_delta_us(t0, t_w, freq));
        let f = read_frame_sync(h.0, &mut rx, led15070_decode, 3000)?;
        let t_ack = qpc_now();
        if f.get(5).copied() != Some(0x39) {
            return Err(format!("LED15070 bad 0x39 reply: {f:02x?}"));
        }
        write_samples.push(qpc_delta_us(t0, t_w, freq));
        ack_samples.push(qpc_delta_us(t0, t_ack, freq));
        precise_sleep_us(4_000, freq);
    }

    let drain_deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < drain_deadline {
        let done = (0..SENT).filter(|&i| shm.led_recv_qpc[i].load(Ordering::Acquire) > 0).count();
        if done == SENT {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    let mut e2e_samples = Vec::with_capacity(SENT);
    for i in 0..SENT {
        let s = shm.led_send_qpc[i].load(Ordering::Acquire);
        let r = shm.led_recv_qpc[i].load(Ordering::Acquire);
        if s > 0 && r > 0 {
            e2e_samples.push(qpc_delta_us(s, r, freq));
        }
    }

    Ok(LedResult {
        cmd_rtt: Stats::from_samples(&cmd_rtt_samples),
        write_us: Stats::from_samples(&write_samples),
        write_by_core: cores.stats(),
        ack_rtt: Stats::from_samples(&ack_samples),
        e2e: Stats::from_samples(&e2e_samples),
        delivered: e2e_samples.len(),
        sent: SENT,
    })
}

struct NfcResult {
    cmd_rtt: Stats,
    tx_rtt: Stats,
    tap_ms: Stats,
}

fn sg_call(
    h: HANDLE,
    rx: &mut Vec<u8>,
    seq: &mut u8,
    cmd: u8,
    payload: &[u8],
    timeout_ms: u64,
) -> Result<SgResp, String> {
    let s = *seq;
    *seq = seq.wrapping_add(1);
    write_all_sync(h, &sg_encode(0x00, s, cmd, payload))?;
    let resp = read_frame_sync(h, rx, sg_decode_resp, timeout_ms)?;
    if resp.cmd != cmd {
        return Err(format!("NFC unexpected cmd reply 0x{:02x} for 0x{:02x}", resp.cmd, cmd));
    }
    Ok(resp)
}

fn bench_nfc(shm: &Arc<ShmHandle>, ev_nfc: &Arc<NamedEvent>) -> Result<NfcResult, String> {
    let h = WinHandle::open(r"\\.\COM1", false, 8000)?;
    let mut rx = Vec::new();
    let mut seq = 1u8;
    let shm_ref = shm.get();
    let r = sg_call(h.0, &mut rx, &mut seq, 0x30, &[], 3000)?;
    if r.status != 0 {
        return Err(format!("NFC GET_FW_VERSION status {}", r.status));
    }
    wait_flag(5000, || shm_ref.nfc_active.load(Ordering::Acquire) != 0, "nfc_active")?;

    let freq = shm_ref.qpc_freq.load(Ordering::Acquire);
    let mut cmd_samples = Vec::with_capacity(500);
    for _ in 0..500 {
        let t0 = qpc_now();
        let resp = sg_call(h.0, &mut rx, &mut seq, 0x30, &[], 3000)?;
        let t1 = qpc_now();
        if resp.status != 0 {
            return Err(format!("NFC 0x30 failed status {}", resp.status));
        }
        cmd_samples.push(qpc_delta_us(t0, t1, freq));
    }

    // 3b: Full MIFARE transaction latency with card already present
    let key = *b"WCCFv2";
    let resp = sg_call(h.0, &mut rx, &mut seq, 0x54, &key, 3000)?;
    if resp.status != 0 {
        return Err(format!("NFC MIFARE_KEY_SET_B failed status {}", resp.status));
    }
    shm_ref.nfc_card_target.store(1, Ordering::Release);
    ev_nfc.signal();
    wait_flag(3000, || shm_ref.nfc_card_present.load(Ordering::Acquire) != 0, "nfc_card_present=1")?;

    if sg_call(h.0, &mut rx, &mut seq, 0x40, &[], 3000)?.status != 0 {
        return Err("0x40 START_POLLING failed".into());
    }
    let ready_deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let det = sg_call(h.0, &mut rx, &mut seq, 0x42, &[], 3000)?;
        if det.status == 0 && det.data.first().copied() == Some(1) {
            break;
        }
        if Instant::now() >= ready_deadline {
            return Err(format!("NFC 3b card never detected within 500ms: {:?}", det.data));
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut tx_samples = Vec::with_capacity(50);
    for trial in 0..50 {
        let t0 = qpc_now();
        let det = sg_call(h.0, &mut rx, &mut seq, 0x42, &[], 3000)?;
        if det.status != 0 || det.data.first().copied() != Some(1) {
            return Err(format!("trial {trial}: CARD_DETECT returned {:?}", det.data));
        }
        let uid_len = *det.data.get(2).ok_or("missing uid_len")? as usize;
        let uid = det.data.get(3..3 + uid_len).ok_or("short uid")?;
        if sg_call(h.0, &mut rx, &mut seq, 0x43, uid, 3000)?.status != 0 {
            return Err("0x43 CARD_SELECT failed".into());
        }
        let mut auth_req = uid.to_vec();
        auth_req.push(2);
        if sg_call(h.0, &mut rx, &mut seq, 0x55, &auth_req, 3000)?.status != 0 {
            return Err("0x55 MIFARE_AUTH_B failed".into());
        }
        let read = sg_call(h.0, &mut rx, &mut seq, 0x52, &auth_req, 3000)?;
        if read.status != 0 || read.data.len() != 16 || read.data[6..16] != FIXED_AIME_ID {
            return Err(format!("0x52 MIFARE_READ mismatch: {:?}", read.data));
        }
        let t1 = qpc_now();
        tx_samples.push(qpc_delta_us(t0, t1, freq));
    }
    if sg_call(h.0, &mut rx, &mut seq, 0x41, &[], 3000)?.status != 0 {
        return Err("0x41 STOP_POLLING failed".into());
    }

    // 3c: Realistic 300ms game-polling card tap detection latency (12 trials)
    const TAP_TRIALS: usize = 12;
    let mut tap_ms_samples = Vec::with_capacity(TAP_TRIALS);
    let mut rng = 0xCAFE_BABE_1234_5678u64;

    for trial in 0..TAP_TRIALS {
        shm_ref.nfc_card_target.store(0, Ordering::Release);
        ev_nfc.signal();
        wait_flag(3000, || shm_ref.nfc_card_present.load(Ordering::Acquire) == 0, "nfc empty")?;
        let _ = sg_call(h.0, &mut rx, &mut seq, 0x41, &[], 3000)?;
        std::thread::sleep(Duration::from_millis(40));
        let _ = sg_call(h.0, &mut rx, &mut seq, 0x40, &[], 3000)?;
        std::thread::sleep(Duration::from_millis(20));

        let shm_t = shm.clone();
        let ev_t = ev_nfc.clone();
        let tap_delay_us = 60_000 + (next_u32(&mut rng) % 180_000) as u64;
        let trigger = std::thread::spawn(move || {
            precise_sleep_us(tap_delay_us, freq);
            shm_t.get().nfc_card_target.store(1, Ordering::Release);
            ev_t.signal();
        });

        let trial_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if Instant::now() >= trial_deadline {
                let _ = trigger.join();
                return Err(format!("NFC tap trial {trial} timed out"));
            }
            let det = sg_call(h.0, &mut rx, &mut seq, 0x42, &[], 3000)?;
            if det.status == 0 && det.data.first().copied() == Some(1) {
                let t_done = qpc_now();
                let emit = shm_ref.nfc_emit_qpc.load(Ordering::Acquire);
                if emit > 0 && t_done >= emit {
                    tap_ms_samples.push(qpc_delta_us(emit, t_done, freq) / 1000.0);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        let _ = trigger.join();
    }
    let _ = sg_call(h.0, &mut rx, &mut seq, 0x41, &[], 3000);

    Ok(NfcResult {
        cmd_rtt: Stats::from_samples(&cmd_samples),
        tx_rtt: Stats::from_samples(&tx_samples),
        tap_ms: Stats::from_samples(&tap_ms_samples),
    })
}

struct SliderResult {
    e2e: Stats,
    read_rtt: Stats,
    /// Time between two scan reports the game got.
    interval: Stats,
    /// CPU time of the reading thread while it reads the scan reports, in % of the time: what
    /// waiting for the next report costs in the game process.
    reader_cpu_pct: f64,
    report_hz: f64,
    led_write: Stats,
    led_write_by_core: (Stats, Stats),
    led_e2e: Stats,
    led_delivered: usize,
    led_sent: usize,
}

fn bench_slider(
    shm: &Arc<ShmHandle>,
    ev_slider: &Arc<NamedEvent>,
    scale: u32,
) -> Result<SliderResult, String> {
    let h = WinHandle::open(r"\\.\COM1", true, 8000)?;
    let ovl_ev = OvlEvent::new()?;
    let shm_ref = shm.get();
    wait_flag(5000, || shm_ref.slider_active.load(Ordering::Acquire) != 0, "slider_active")?;

    // Start scan (0x03)
    write_all_ovl(h.0, ovl_ev.0, &slider_encode(0x03, &[]))?;

    let mut rx = Vec::new();
    let freq = shm_ref.qpc_freq.load(Ordering::Acquire);

    // Wait for first scan report warmup
    for _ in 0..20 {
        let (cmd, _) = read_frame_ovl(h.0, ovl_ev.0, &mut rx, slider_decode, 3000)?;
        if cmd == 0x01 {
            break;
        }
    }

    let trials: u32 = 150 * scale;
    let start_seq = shm_ref.slider_seq.load(Ordering::Acquire);
    shm_ref.slider_ack_seq.store(start_seq, Ordering::Release);
    let stop_pacing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_c = stop_pacing.clone();
    let shm_p = shm.clone();
    let ev_p = ev_slider.clone();
    let pacer = std::thread::spawn(move || {
        bench_io_thread();
        let mut rng = 0x8877_6655_4433_2211u64;
        let s = shm_p.get();
        for step in 0..trials {
            let expected_ack = start_seq + step;
            while s.slider_ack_seq.load(Ordering::Acquire) < expected_ack {
                if stop_c.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let delay_us = 4_000 + (next_u32(&mut rng) % 15_000) as u64;
            precise_sleep_us(delay_us, freq);
            if stop_c.load(Ordering::Acquire) {
                return;
            }
            ev_p.signal();
        }
    });

    let mut e2e_samples = Vec::with_capacity(trials as usize);
    let mut rtt_samples = Vec::with_capacity(trials as usize * 8);
    let mut interval_samples = Vec::with_capacity(trials as usize * 8);
    let mut last_report: Option<i64> = None;
    let cpu_start = shared::thread_cpu_ms();
    let t_start = Instant::now();
    let mut report_count = 0u64;
    let mut observed = 0u32;
    let deadline = Instant::now() + Duration::from_secs(20 * scale as u64);
    while observed < trials {
        if Instant::now() >= deadline {
            stop_pacing.store(true, Ordering::Release);
            let _ = pacer.join();
            return Err(format!("Slider stalled at {observed}/{trials}"));
        }
        let t0 = qpc_now();
        let (cmd, payload) = read_frame_ovl(h.0, ovl_ev.0, &mut rx, slider_decode, 3000)?;
        let t1 = qpc_now();
        if cmd != 0x01 {
            continue;
        }
        report_count += 1;
        rtt_samples.push(qpc_delta_us(t0, t1, freq));
        if let Some(prev) = last_report.replace(t1) {
            interval_samples.push(qpc_delta_us(prev, t1, freq));
        }
        let expected_seq = start_seq + observed + 1;
        let expected_val = ((expected_seq % 250) + 1) as u8;
        if payload.first().copied() == Some(expected_val)
            && shm_ref.slider_seq.load(Ordering::Acquire) >= expected_seq
        {
            let emit = shm_ref.slider_emit_qpc.load(Ordering::Acquire);
            e2e_samples.push(qpc_delta_us(emit, t1, freq));
            observed += 1;
            shm_ref.slider_ack_seq.store(expected_seq, Ordering::Release);
        }
    }
    let elapsed = t_start.elapsed().as_secs_f64().max(1e-6);
    let reader_cpu_pct = (shared::thread_cpu_ms() - cpu_start) / 10.0 / elapsed;
    stop_pacing.store(true, Ordering::Release);
    let _ = pacer.join();

    // Stop scan before LED test
    write_all_ovl(h.0, ovl_ev.0, &slider_encode(0x04, &[]))?;
    wait_flag(5000, || shm_ref.led_active.load(Ordering::Acquire) != 0, "slider led_active")?;

    const LED_SENT: usize = 200;
    for i in 0..LED_SENT {
        shm_ref.led_recv_qpc[i].store(0, Ordering::Release);
        shm_ref.led_send_qpc[i].store(0, Ordering::Release);
    }
    let mut led_write_samples = Vec::with_capacity(LED_SENT);
    let mut cores = CoreSplit::new();
    let mut led_payload = [0u8; 97];
    led_payload[0] = 0x28;
    for i in 0..LED_SENT {
        led_payload[1] = i as u8;
        led_payload[2] = 0x00;
        led_payload[3] = LED_MAGIC_BYTE;
        let wire = slider_encode(0x02, &led_payload);
        let cpu = current_processor();
        let t0 = qpc_now();
        shm_ref.led_send_qpc[i].store(t0, Ordering::Release);
        write_all_ovl(h.0, ovl_ev.0, &wire)?;
        let t1 = qpc_now();
        led_write_samples.push(qpc_delta_us(t0, t1, freq));
        cores.add(cpu, qpc_delta_us(t0, t1, freq));
        precise_sleep_us(4_000, freq);
    }

    let drain_deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < drain_deadline {
        let done =
            (0..LED_SENT).filter(|&i| shm_ref.led_recv_qpc[i].load(Ordering::Acquire) > 0).count();
        if done == LED_SENT {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    let mut led_e2e_samples = Vec::with_capacity(LED_SENT);
    for i in 0..LED_SENT {
        let s = shm_ref.led_send_qpc[i].load(Ordering::Acquire);
        let r = shm_ref.led_recv_qpc[i].load(Ordering::Acquire);
        if s > 0 && r > 0 {
            led_e2e_samples.push(qpc_delta_us(s, r, freq));
        }
    }

    Ok(SliderResult {
        e2e: Stats::from_samples(&e2e_samples),
        read_rtt: Stats::from_samples(&rtt_samples),
        interval: Stats::from_samples(&interval_samples),
        reader_cpu_pct,
        report_hz: report_count as f64 / elapsed,
        led_write: Stats::from_samples(&led_write_samples),
        led_write_by_core: cores.stats(),
        led_e2e: Stats::from_samples(&led_e2e_samples),
        led_delivered: led_e2e_samples.len(),
        led_sent: LED_SENT,
    })
}

struct PulseChordResult {
    pulse_detected: u32,
    pulse_sent: u32,
    pulse_e2e: Stats,
    chord_torn: u32,
    chord_trials: u32,
    chord_skew: Stats,
}

fn bench_io4_pulse_and_chord(
    shm: &Arc<ShmHandle>,
    ev_io4: &Arc<NamedEvent>,
    bit_a: u16,
    bit_b: u16,
    cmd_chord_mask: u32,
) -> Result<PulseChordResult, String> {
    let h = WinHandle::open(r"$io4\vid_0ca3", true, 8000)?;
    let ovl_ev = OvlEvent::new()?;
    let shm_ref = shm.get();
    wait_flag(5000, || shm_ref.io4_active.load(Ordering::Acquire) != 0, "io4_active")?;

    shm_ref.io4_pulse_us.store(0, Ordering::Release);
    shm_ref.io4_cmd_mask.store(1, Ordering::Release);
    let freq = shm_ref.qpc_freq.load(Ordering::Acquire);

    let mut report = [0u8; 64];
    paced_reads(h.0, ovl_ev.0, &mut report, 20, freq)?;
    let baseline = u16::from_le_bytes([report[29], report[30]]);

    // 1. Short pulse capture test (40 pulses, 4 ms width)
    const PULSE_TRIALS: u32 = 40;
    const PULSE_US: u32 = 4_000;
    shm_ref.io4_cmd_mask.store(1, Ordering::Release);
    shm_ref.io4_pulse_us.store(PULSE_US, Ordering::Release);

    let mut pulse_detected = 0u32;
    let mut pulse_e2e_samples = Vec::with_capacity(PULSE_TRIALS as usize);
    for trial in 0..PULSE_TRIALS {
        let done_before = shm_ref.io4_pulse_done.load(Ordering::Acquire);
        let seq_before = shm_ref.io4_seq.load(Ordering::Acquire);
        ev_io4.signal();

        let mut saw_press = false;
        let mut first_press_qpc = 0i64;
        let mut release_deadline: Option<Instant> = None;
        let trial_deadline = Instant::now() + Duration::from_millis(250);
        loop {
            if Instant::now() >= trial_deadline {
                shm_ref.io4_pulse_us.store(0, Ordering::Release);
                return Err(format!("IO4 pulse trial {trial} timed out"));
            }
            let t0 = qpc_now();
            read_hid_report(h.0, ovl_ev.0, &mut report)?;
            let t1 = qpc_now();
            let sw0 = u16::from_le_bytes([report[29], report[30]]);
            if !saw_press
                && (sw0 & bit_a) != (baseline & bit_a)
                && shm_ref.io4_seq.load(Ordering::Acquire) > seq_before
            {
                saw_press = true;
                first_press_qpc = t1;
            }
            if shm_ref.io4_pulse_done.load(Ordering::Acquire) > done_before {
                let rel = *release_deadline
                    .get_or_insert_with(|| Instant::now() + Duration::from_millis(4));
                if Instant::now() >= rel
                    && ((sw0 & bit_a) == (baseline & bit_a)
                        || Instant::now() >= rel + Duration::from_millis(20))
                {
                    break;
                }
            }
            let loop_us = qpc_delta_us(t0, qpc_now(), freq);
            if loop_us < 1000.0 {
                precise_sleep_us((1000.0 - loop_us) as u64, freq);
            }
        }
        if saw_press {
            pulse_detected += 1;
            let emit = shm_ref.io4_emit_qpc.load(Ordering::Acquire);
            if first_press_qpc >= emit {
                pulse_e2e_samples.push(qpc_delta_us(emit, first_press_qpc, freq));
            }
        }
        precise_sleep_us(6_000, freq);
    }

    // 2. Simultaneous 2-button chord tearing / skew test (50 transitions)
    shm_ref.io4_pulse_us.store(0, Ordering::Release);
    shm_ref.io4_cmd_mask.store(cmd_chord_mask, Ordering::Release);
    for _ in 0..10 {
        read_hid_report(h.0, ovl_ev.0, &mut report)?;
        precise_sleep_us(1_000, freq);
    }

    const CHORD_TRIALS: u32 = 50;
    let start_seq = shm_ref.io4_seq.load(Ordering::Acquire);
    shm_ref.io4_ack_seq.store(start_seq, Ordering::Release);
    let stop_pacing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_clone = stop_pacing.clone();
    let shm_p = shm.clone();
    let ev_p = ev_io4.clone();
    let pacer = std::thread::spawn(move || {
        bench_io_thread();
        let mut rng = 0xDEAD_BEEF_CAFE_1234u64;
        let s = shm_p.get();
        for step in 0..CHORD_TRIALS {
            let expected_ack = start_seq + step;
            while s.io4_ack_seq.load(Ordering::Acquire) < expected_ack {
                if stop_clone.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let delay_us = 4_000 + (next_u32(&mut rng) % 8_000) as u64;
            precise_sleep_us(delay_us, freq);
            if stop_clone.load(Ordering::Acquire) {
                return;
            }
            ev_p.signal();
        }
    });

    let mut torn_count = 0u32;
    let mut skew_samples = Vec::with_capacity(CHORD_TRIALS as usize);
    let mut observed = 0u32;
    let mut expected_flipped = true;
    let mut first_qpc: Option<i64> = None;
    let mut torn_this = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while observed < CHORD_TRIALS {
        if Instant::now() >= deadline {
            stop_pacing.store(true, Ordering::Release);
            let _ = pacer.join();
            shm_ref.io4_cmd_mask.store(1, Ordering::Release);
            return Err(format!("IO4 chord benchmark stalled at {observed}/{CHORD_TRIALS}"));
        }
        let t0 = qpc_now();
        read_hid_report(h.0, ovl_ev.0, &mut report)?;
        let t1 = qpc_now();
        let sw0 = u16::from_le_bytes([report[29], report[30]]);
        let a_ok = ((sw0 & bit_a) != (baseline & bit_a)) == expected_flipped;
        let b_ok = ((sw0 & bit_b) != (baseline & bit_b)) == expected_flipped;
        let seq_now = shm_ref.io4_seq.load(Ordering::Acquire);
        if seq_now >= start_seq + observed + 1 && (a_ok || b_ok) {
            if first_qpc.is_none() {
                first_qpc = Some(t1);
                if !(a_ok && b_ok) {
                    torn_this = true;
                }
            }
            if a_ok && b_ok {
                skew_samples.push(qpc_delta_us(first_qpc.unwrap_or(t1), t1, freq));
                if torn_this {
                    torn_count += 1;
                }
                first_qpc = None;
                torn_this = false;
                observed += 1;
                expected_flipped = !expected_flipped;
                shm_ref.io4_ack_seq.store(seq_now, Ordering::Release);
            }
        }
        let loop_us = qpc_delta_us(t0, qpc_now(), freq);
        if loop_us < 1000.0 {
            precise_sleep_us((1000.0 - loop_us) as u64, freq);
        }
    }
    stop_pacing.store(true, Ordering::Release);
    let _ = pacer.join();
    shm_ref.io4_pulse_us.store(0, Ordering::Release);
    shm_ref.io4_cmd_mask.store(1, Ordering::Release);

    Ok(PulseChordResult {
        pulse_detected,
        pulse_sent: PULSE_TRIALS,
        pulse_e2e: Stats::from_samples(&pulse_e2e_samples),
        chord_torn: torn_count,
        chord_trials: CHORD_TRIALS,
        chord_skew: Stats::from_samples(&skew_samples),
    })
}

struct AmdaemonResult {
    ready: u32,
    total: u32,
    unthrottled_rtt: Stats,
    unthrottled_hz: f64,
}

fn bench_io4_amdaemon(shm: &BenchShm) -> Result<AmdaemonResult, String> {
    let h = WinHandle::open(r"$io4\vid_0ca3", true, 8000)?;
    let ovl_ev = OvlEvent::new()?;
    let freq = shm.qpc_freq.load(Ordering::Acquire);
    let mut buf = [0u8; 64];
    for _ in 0..10 {
        read_hid_report(h.0, ovl_ev.0, &mut buf)?;
    }

    // 1. amdaemon non-blocking readiness check (issue ReadFile, wait 1.05ms, probe GetOverlappedResult bWait=0)
    const FRAMES: u32 = 150;
    let mut ready = 0u32;
    for _ in 0..FRAMES {
        unsafe { ResetEvent(ovl_ev.0) };
        let mut ovl: OVERLAPPED = unsafe { std::mem::zeroed() };
        ovl.hEvent = ovl_ev.0;
        let mut n = 0u32;
        let ok = unsafe { ReadFile(h.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n, &mut ovl) };
        if ok != 0 {
            if n == 0 && unsafe { GetOverlappedResult(h.0, &mut ovl, &mut n, 1) } == 0 {
                return Err(format!("amdaemon sync GetOverlappedResult failed: {}", unsafe {
                    GetLastError()
                }));
            }
            ready += 1;
            precise_sleep_us(1_050, freq);
        } else {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(format!("amdaemon ReadFile failed: err={err}"));
            }
            precise_sleep_us(1_050, freq);
            if unsafe { GetOverlappedResult(h.0, &mut ovl, &mut n, 0) } != 0 {
                ready += 1;
            } else if unsafe { GetOverlappedResult(h.0, &mut ovl, &mut n, 1) } == 0 {
                return Err(format!("amdaemon drain GetOverlappedResult failed: {}", unsafe {
                    GetLastError()
                }));
            }
        }
        if n < 33 {
            return Err(format!("amdaemon short HID report: {n} bytes"));
        }
    }

    // 2. Unthrottled back-to-back read burst (50 reads, zero consumer sleep)
    const BURST: usize = 50;
    // Warm up one read to establish cadence
    read_hid_report(h.0, ovl_ev.0, &mut buf)?;
    let mut burst_samples = Vec::with_capacity(BURST);
    let burst_t0 = Instant::now();
    for _ in 0..BURST {
        let t0 = qpc_now();
        read_hid_report(h.0, ovl_ev.0, &mut buf)?;
        let t1 = qpc_now();
        burst_samples.push(qpc_delta_us(t0, t1, freq));
    }
    let burst_secs = burst_t0.elapsed().as_secs_f64().max(1e-6);

    Ok(AmdaemonResult {
        ready,
        total: FRAMES,
        unthrottled_rtt: Stats::from_samples(&burst_samples),
        unthrottled_hz: BURST as f64 / burst_secs,
    })
}

struct ConcurrentResult {
    io4_e2e: Stats,
    io4_rtt: Stats,
    led_frames: u32,
    nfc_cmds: u32,
}

fn bench_mai2_concurrent(
    shm: &Arc<ShmHandle>,
    ev_io4: &Arc<NamedEvent>,
    scale: u32,
) -> Result<ConcurrentResult, String> {
    let h_io4 = WinHandle::open(r"$io4\vid_0ca3", true, 8000)?;
    let ovl_ev = OvlEvent::new()?;
    let h_led = WinHandle::open(r"\\.\COM21", false, 8000)?;
    let h_nfc = WinHandle::open(r"\\.\COM1", false, 8000)?;

    let mut led_rx = Vec::new();
    write_all_sync(h_led.0, &led15070_encode(0x11, 0x01, 0x10, &[]))?;
    let rep = read_frame_sync(h_led.0, &mut led_rx, led15070_decode, 3000)?;
    if rep.get(5).copied() != Some(0x10) {
        return Err(format!("concurrent LED reset reply: {rep:02x?}"));
    }

    let mut nfc_rx = Vec::new();
    let mut seq = 1u8;
    if sg_call(h_nfc.0, &mut nfc_rx, &mut seq, 0x40, &[], 3000)?.status != 0 {
        return Err("concurrent NFC 0x40 START_POLLING failed".into());
    }

    let freq = shm.get().qpc_freq.load(Ordering::Acquire);
    let stop_bg = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let led_frames = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let nfc_cmds = Arc::new(std::sync::atomic::AtomicU32::new(0));

    let stop_led = stop_bg.clone();
    let led_count = led_frames.clone();
    let led_thread = std::thread::spawn(move || -> Result<(), String> {
        bench_io_thread();
        let mut idx = 0u8;
        while !stop_led.load(Ordering::Acquire) {
            let wire = led15070_encode(0x11, 0x01, 0x39, &[idx, 0x00, 0x55]);
            idx = idx.wrapping_add(1);
            write_all_sync(h_led.0, &wire)?;
            let f = read_frame_sync(h_led.0, &mut led_rx, led15070_decode, 3000)?;
            if f.get(5).copied() != Some(0x39) {
                return Err(format!("concurrent LED bad 0x39 reply: {f:02x?}"));
            }
            led_count.fetch_add(1, Ordering::Relaxed);
            precise_sleep_us(8_000, freq);
        }
        drop(h_led);
        Ok(())
    });

    let stop_nfc = stop_bg.clone();
    let nfc_count = nfc_cmds.clone();
    let nfc_thread = std::thread::spawn(move || -> Result<(), String> {
        bench_io_thread();
        let mut iter = 0u32;
        while !stop_nfc.load(Ordering::Acquire) {
            let cmd = if iter.is_multiple_of(2) { 0x30 } else { 0x42 };
            iter += 1;
            let resp = sg_call(h_nfc.0, &mut nfc_rx, &mut seq, cmd, &[], 3000)?;
            if resp.status != 0 {
                return Err(format!("concurrent NFC 0x{cmd:02x} failed status {}", resp.status));
            }
            nfc_count.fetch_add(1, Ordering::Relaxed);
            precise_sleep_us(4_000, freq);
        }
        let _ = sg_call(h_nfc.0, &mut nfc_rx, &mut seq, 0x41, &[], 3000);
        drop(h_nfc);
        Ok(())
    });

    let mut report = [0u8; 64];
    let shm_ref = shm.get();
    shm_ref.io4_pulse_us.store(0, Ordering::Release);
    shm_ref.io4_cmd_mask.store(1, Ordering::Release);
    paced_reads(h_io4.0, ovl_ev.0, &mut report, 20, freq)?;
    let baseline = u16::from_le_bytes([report[29], report[30]]);

    let trials: u32 = 80 * scale;
    const MASK: u16 = 0x0004;
    let start_seq = shm_ref.io4_seq.load(Ordering::Acquire);
    shm_ref.io4_ack_seq.store(start_seq, Ordering::Release);
    let stop_pacing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_clone = stop_pacing.clone();
    let shm_p = shm.clone();
    let ev_p = ev_io4.clone();
    let pacer = std::thread::spawn(move || {
        bench_io_thread();
        let mut rng = 0x1122_3344_5566_7788u64;
        let s = shm_p.get();
        for step in 0..trials {
            let expected_ack = start_seq + step;
            while s.io4_ack_seq.load(Ordering::Acquire) < expected_ack {
                if stop_clone.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let delay_us = 4_000 + (next_u32(&mut rng) % 12_000) as u64;
            precise_sleep_us(delay_us, freq);
            if stop_clone.load(Ordering::Acquire) {
                return;
            }
            ev_p.signal();
        }
    });

    let mut e2e_samples = Vec::with_capacity(trials as usize);
    let mut rtt_samples = Vec::with_capacity(trials as usize * 8);
    let mut observed = 0u32;
    let mut expected_flipped = true;
    let deadline = Instant::now() + Duration::from_secs(20 * scale as u64);
    while observed < trials {
        if Instant::now() >= deadline {
            stop_pacing.store(true, Ordering::Release);
            stop_bg.store(true, Ordering::Release);
            let _ = pacer.join();
            let _ = led_thread.join();
            let _ = nfc_thread.join();
            return Err(format!("concurrent IO4 stalled at {observed}/{trials}"));
        }
        let t0 = qpc_now();
        read_hid_report(h_io4.0, ovl_ev.0, &mut report)?;
        let t1 = qpc_now();
        rtt_samples.push(qpc_delta_us(t0, t1, freq));
        let sw0 = u16::from_le_bytes([report[29], report[30]]);
        if ((sw0 & MASK) != (baseline & MASK)) == expected_flipped {
            let seq_now = shm_ref.io4_seq.load(Ordering::Acquire);
            if seq_now >= start_seq + observed + 1 {
                let emit = shm_ref.io4_emit_qpc.load(Ordering::Acquire);
                e2e_samples.push(qpc_delta_us(emit, t1, freq));
                observed += 1;
                expected_flipped = !expected_flipped;
                shm_ref.io4_ack_seq.store(seq_now, Ordering::Release);
            }
        }
        let loop_us = qpc_delta_us(t0, qpc_now(), freq);
        if loop_us < 1000.0 {
            precise_sleep_us((1000.0 - loop_us) as u64, freq);
        }
    }

    stop_pacing.store(true, Ordering::Release);
    stop_bg.store(true, Ordering::Release);
    let _ = pacer.join();
    led_thread.join().map_err(|_| "led_thread panicked".to_string())??;
    nfc_thread.join().map_err(|_| "nfc_thread panicked".to_string())??;

    Ok(ConcurrentResult {
        io4_e2e: Stats::from_samples(&e2e_samples),
        io4_rtt: Stats::from_samples(&rtt_samples),
        led_frames: led_frames.load(Ordering::Relaxed),
        nfc_cmds: nfc_cmds.load(Ordering::Relaxed),
    })
}

fn run() -> Result<(), String> {
    let _timer = TimerGuard::new();
    let args = parse_args()?;
    if std::env::var_os("IOBENCH_THROTTLED").is_none() {
        shared::run_as_foreground_game();
    }
    bench_io_thread();
    let game_sleep_us = measure_sleep_1ms_us();
    let load = (args.load > 0).then(|| Load::start(args.load));

    let (shm_name, shm_handle) = ShmHandle::open_from_env()?;
    let shm = Arc::new(shm_handle);
    let ev_io4 = Arc::new(NamedEvent::open(&shm_name, "io4")?);
    let ev_nfc = Arc::new(NamedEvent::open(&shm_name, "nfc")?);
    let ev_slider = Arc::new(NamedEvent::open(&shm_name, "slider")?);

    let mut lines = Vec::new();
    lines.push(format!("game_sleep_1ms_us={game_sleep_us}"));
    lines.push(format!("cpu_classes={:?}", efficiency_classes()));

    match args.profile {
        Profile::Mai2 => {
            let io4 = bench_io4(&shm, &ev_io4, 0x0004, args.scale)?;
            lines.push(format!("io4_e2e_us={}", io4.e2e.serialize()));
            lines.push(format!("io4_read_rtt_us={}", io4.rtt.serialize()));
            lines.push(format!("io4_report_hz={:.2}", io4.report_hz));
            lines.push(format!("io4_backend_poll_hz={:.2}", io4.backend_poll_hz));

            let pc = bench_io4_pulse_and_chord(&shm, &ev_io4, 0x0004, 0x0800, 0x0081)?;
            lines.push(format!("io4_pulse_detected={}", pc.pulse_detected));
            lines.push(format!("io4_pulse_sent={}", pc.pulse_sent));
            lines.push(format!("io4_pulse_e2e_us={}", pc.pulse_e2e.serialize()));
            lines.push(format!("io4_chord_torn={}", pc.chord_torn));
            lines.push(format!("io4_chord_trials={}", pc.chord_trials));
            lines.push(format!("io4_chord_skew_us={}", pc.chord_skew.serialize()));

            let amd = bench_io4_amdaemon(shm.get())?;
            lines.push(format!("amdaemon_ready={}", amd.ready));
            lines.push(format!("amdaemon_total={}", amd.total));
            lines.push(format!("unthrottled_hid_rtt_us={}", amd.unthrottled_rtt.serialize()));
            lines.push(format!("unthrottled_hid_hz={:.2}", amd.unthrottled_hz));

            let led = bench_led15070(shm.get())?;
            lines.push(format!("led_cmd_rtt_us={}", led.cmd_rtt.serialize()));
            lines.push(format!("led_write_us={}", led.write_us.serialize()));
            lines.push(format!("led_write_pcore_us={}", led.write_by_core.0.serialize()));
            lines.push(format!("led_write_ecore_us={}", led.write_by_core.1.serialize()));
            lines.push(format!("led_ack_rtt_us={}", led.ack_rtt.serialize()));
            lines.push(format!("led_e2e_us={}", led.e2e.serialize()));
            lines.push(format!("led_delivered={}", led.delivered));
            lines.push(format!("led_sent={}", led.sent));

            if !args.skip_nfc {
                let nfc = bench_nfc(&shm, &ev_nfc)?;
                lines.push(format!("nfc_cmd_rtt_us={}", nfc.cmd_rtt.serialize()));
                lines.push(format!("nfc_tx_us={}", nfc.tx_rtt.serialize()));
                lines.push(format!("nfc_tap_ms={}", nfc.tap_ms.serialize()));

                let conc = bench_mai2_concurrent(&shm, &ev_io4, args.scale)?;
                lines.push(format!("conc_io4_e2e_us={}", conc.io4_e2e.serialize()));
                lines.push(format!("conc_io4_read_rtt_us={}", conc.io4_rtt.serialize()));
                lines.push(format!("conc_led_frames={}", conc.led_frames));
                lines.push(format!("conc_nfc_cmds={}", conc.nfc_cmds));
            }
        }
        Profile::Chusan => {
            let io4 = bench_io4(&shm, &ev_io4, 0x2000, args.scale)?;
            lines.push(format!("io4_e2e_us={}", io4.e2e.serialize()));
            lines.push(format!("io4_read_rtt_us={}", io4.rtt.serialize()));
            lines.push(format!("io4_report_hz={:.2}", io4.report_hz));
            lines.push(format!("io4_backend_poll_hz={:.2}", io4.backend_poll_hz));

            let pc = bench_io4_pulse_and_chord(&shm, &ev_io4, 0x2000, 0x0800, 0x0011)?;
            lines.push(format!("io4_pulse_detected={}", pc.pulse_detected));
            lines.push(format!("io4_pulse_sent={}", pc.pulse_sent));
            lines.push(format!("io4_pulse_e2e_us={}", pc.pulse_e2e.serialize()));
            lines.push(format!("io4_chord_torn={}", pc.chord_torn));
            lines.push(format!("io4_chord_trials={}", pc.chord_trials));
            lines.push(format!("io4_chord_skew_us={}", pc.chord_skew.serialize()));

            let amd = bench_io4_amdaemon(shm.get())?;
            lines.push(format!("amdaemon_ready={}", amd.ready));
            lines.push(format!("amdaemon_total={}", amd.total));
            lines.push(format!("unthrottled_hid_rtt_us={}", amd.unthrottled_rtt.serialize()));
            lines.push(format!("unthrottled_hid_hz={:.2}", amd.unthrottled_hz));

            let slider = bench_slider(&shm, &ev_slider, args.scale)?;
            lines.push(format!("slider_e2e_us={}", slider.e2e.serialize()));
            lines.push(format!("slider_read_rtt_us={}", slider.read_rtt.serialize()));
            lines.push(format!("slider_interval_us={}", slider.interval.serialize()));
            lines.push(format!("slider_report_hz={:.2}", slider.report_hz));
            lines.push(format!("slider_reader_cpu_pct={:.1}", slider.reader_cpu_pct));
            lines.push(format!("led_write_us={}", slider.led_write.serialize()));
            lines.push(format!("led_write_pcore_us={}", slider.led_write_by_core.0.serialize()));
            lines.push(format!("led_write_ecore_us={}", slider.led_write_by_core.1.serialize()));
            lines.push(format!("led_e2e_us={}", slider.led_e2e.serialize()));
            lines.push(format!("led_delivered={}", slider.led_delivered));
            lines.push(format!("led_sent={}", slider.led_sent));
        }
    }

    lines.insert(1, format!("backend_sleep_1ms_us={}", shm.get().backend_sleep_1ms_us.load(Ordering::Acquire)));
    let load_cpu_ms = load.map_or(0.0, |load| load.stop());
    if args.load > 0 {
        lines.push(format!("load_threads={}", args.load));
        lines.push(format!("load_cpu_ms={load_cpu_ms:.1}"));
    }
    // Of the game process, without the busy threads: the bench, and the hook or segatools in it.
    lines.push(format!("game_cpu_ms={:.1}", shared::process_cpu_ms() - load_cpu_ms));

    shm.get().shutdown.store(1, Ordering::Release);
    ev_io4.signal();
    ev_nfc.signal();
    ev_slider.signal();

    let mut file = File::create(&args.out).map_err(|e| format!("create {:?}: {e}", args.out))?;
    for line in &lines {
        writeln!(file, "{line}").map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("bench_game error: {e}");
        std::process::exit(1);
    }
}
