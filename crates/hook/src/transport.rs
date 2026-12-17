//! Pure generic raw OS transport proxies installed in the game process.
//!
//! `srs.exe` announces each registered device's `(id, Transport)` during the IPC handshake.
//! This module knows nothing about arcade hardware protocols (IO4, NFC, LED15070, VFD, etc.);
//! it only hooks the requested Win32 transport (COM port, HID phantom device, IOCTL driver path,
//! or DNS/netenv control plane) and forwards raw I/O to `srs.exe` over IPC.

use std::net::Ipv4Addr;
use std::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod wait_timer {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x0000_0002;
    const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const WAIT_OBJECT_0: u32 = 0;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateWaitableTimerExW(
            attrs: *const c_void,
            name: *const u16,
            flags: u32,
            desired_access: u32,
        ) -> *mut c_void;
        fn SetWaitableTimer(
            timer: *mut c_void,
            due_time: *const i64,
            period: i32,
            completion: *const c_void,
            arg: *const c_void,
            resume: i32,
        ) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetCurrentThread() -> *mut c_void;
        fn GetThreadPriority(thread: *mut c_void) -> i32;
        fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
    }

    const THREAD_PRIORITY_HIGHEST: i32 = 2;
    const THREAD_PRIORITY_ERROR_RETURN: i32 = 0x7FFF_FFFF;

    struct TimerHandle(*mut c_void);

    impl Drop for TimerHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    thread_local! {
        static TIMER: TimerHandle = TimerHandle(unsafe {
            let h = CreateWaitableTimerExW(
                ptr::null(),
                ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            );
            if !h.is_null() {
                h
            } else {
                CreateWaitableTimerExW(ptr::null(), ptr::null(), 0, TIMER_ALL_ACCESS)
            }
        });
    }

    pub fn high_res_sleep(duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let ticks = duration.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64;
        let due_time = -ticks;
        let ok = TIMER
            .try_with(|t| unsafe {
                !t.0.is_null()
                    && SetWaitableTimer(t.0, &due_time, 0, ptr::null(), ptr::null(), 0) != 0
                    && WaitForSingleObject(t.0, INFINITE) == WAIT_OBJECT_0
            })
            .unwrap_or(false);
        if !ok {
            std::thread::sleep(duration);
        }
    }

    /// Sleeps until `deadline` using the OS high-resolution waitable timer for the coarse part
    /// and a spin tail for the rest, as long as the timer may wake late: see [`SpinTail`].
    ///
    /// The calling thread runs at a raised priority meanwhile: once the timer fires, a thread at
    /// normal priority may wait for a CPU for milliseconds, and the report it makes then is late
    /// by as much (1 % of 1 kHz slider reports were 1-5 ms late). Its own priority is back when
    /// this returns.
    pub fn sleep_until(deadline: Instant) {
        if Instant::now() >= deadline {
            return;
        }
        let _raised = Raised::new();
        sleep_until_at_priority(deadline);
    }

    /// Raises the priority of the calling thread for good: for threads of the hook's own that
    /// complete reads the game waits for. At normal priority, the game's busy threads keep them
    /// from finishing a read that is due.
    pub fn raise_own_thread() {
        std::mem::forget(Raised::new());
    }

    /// Raises the priority of the calling thread until dropped, unless it is higher already.
    struct Raised(Option<i32>);

    impl Raised {
        fn new() -> Self {
            let thread = unsafe { GetCurrentThread() };
            let own = unsafe { GetThreadPriority(thread) };
            let raise = own != THREAD_PRIORITY_ERROR_RETURN && own < THREAD_PRIORITY_HIGHEST;
            Self(
                (raise && unsafe { SetThreadPriority(thread, THREAD_PRIORITY_HIGHEST) } != 0)
                    .then_some(own),
            )
        }
    }

    impl Drop for Raised {
        fn drop(&mut self) {
            if let Some(own) = self.0 {
                unsafe { SetThreadPriority(GetCurrentThread(), own) };
            }
        }
    }

    fn sleep_until_at_priority(deadline: Instant) {
        let tail = TAIL.get();
        let now = Instant::now();
        let Some(rem) = deadline.checked_duration_since(now) else {
            return;
        };
        if rem > tail {
            let wake = deadline - tail;
            high_res_sleep(wake - now);
            TAIL.woke(Instant::now().saturating_duration_since(wake));
        }
        while Instant::now() < deadline {
            std::hint::spin_loop();
        }
    }

    /// How long before a deadline the timer wait ends and the spin begins: a running estimate
    /// of how late the timer wakes (its 99.5th percentile), so that the wait ends before the
    /// deadline 199 times in 200. How late depends on the machine and on how busy it is: a busy
    /// CPU wakes on time, one in a deep idle state late, and some high-resolution timers are
    /// coarse. At most 750 us: on an idle machine whose timer wakes up to 2 ms late, a tail that
    /// follows it spins a whole core of the game for every paced read (measured: 99 % of the
    /// reading thread, for a p99 of the report interval of 1012 instead of 1300 us).
    pub(super) struct SpinTail(AtomicU32);

    static TAIL: SpinTail = SpinTail::new();

    impl SpinTail {
        const QUANTILE_STEPS: (u32, u32) = (199, 1); // us up when later, down when not: p99.5
        const MIN_US: u32 = 50;
        const MAX_US: u32 = 750;

        pub(super) const fn new() -> Self {
            Self(AtomicU32::new(750))
        }

        pub(super) fn get(&self) -> Duration {
            Duration::from_micros(u64::from(self.0.load(Ordering::Relaxed)))
        }

        /// The timer woke `late` after it was asked to.
        pub(super) fn woke(&self, late: Duration) {
            let late = late.as_micros().min(u128::from(u32::MAX)) as u32;
            let (up, down) = Self::QUANTILE_STEPS;
            let mut tail = self.0.load(Ordering::Relaxed);
            loop {
                let next = if late > tail { tail + up } else { tail.saturating_sub(down) };
                let next = next.clamp(Self::MIN_US, Self::MAX_US);
                match self.0.compare_exchange_weak(tail, next, Ordering::Relaxed, Ordering::Relaxed)
                {
                    Ok(_) => break,
                    Err(now) => tail = now,
                }
            }
        }
    }
}

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, E_FAIL, HANDLE, S_FALSE,
    S_OK,
};
use windows_sys::Win32::System::Threading::{ResetEvent, SetEvent};
use windows_sys::Win32::System::IO::OVERLAPPED;

use bus::ipc::Client;
use bus::{MirrorQuery, RawDevice, Transport};
use winhook::dns::{dns_hook_set_resolver, DnsDecision};
use winhook::iobuf::failed;
use winhook::iohook::{
    iohook_invoke_next, iohook_open_nul_fd, iohook_push_handler, Irp, IrpOp, STATUS_PENDING_USIZE,
    STATUS_SUCCESS_USIZE,
};
use winhook::serial::{VirtualUart, IOCTL_SERIAL_GET_COMMSTATUS};
use winhook::setupapi::setupapi_add_phantom_dev;
use winhook::{dprintf, hr_from_win32, hr_to_win32};

const HID_GUID: GUID = GUID {
    data1: 0x4D1E_55B2,
    data2: 0xF16F,
    data3: 0x11CF,
    data4: [0x88, 0xCB, 0x00, 0x11, 0x11, 0x00, 0x00, 0x30],
};
const IOCTL_HID_SET_OUTPUT_REPORT: u32 = (0x0B << 16) | (101 << 2) | 1;
const IOCTL_HID_GET_INPUT_REPORT: u32 = (0x0B << 16) | (104 << 2) | 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetenvOverride {
    pub local_ip: Ipv4Addr,
    pub router_ip: Ipv4Addr,
    pub subnet: Ipv4Addr,
    pub broadcast: Option<Ipv4Addr>,
    pub mac: [u8; 6],
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = s.split(':');
    for slot in &mut mac {
        *slot = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

fn decode_netenv(text: &str) -> Option<NetenvOverride> {
    let mut local_ip = None;
    let mut router_ip = None;
    let mut subnet = None;
    let mut broadcast = None;
    let mut mac = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "local" => local_ip = v.parse().ok(),
            "router" => router_ip = v.parse().ok(),
            "subnet" => subnet = v.parse().ok(),
            "broadcast" => broadcast = v.parse().ok(),
            "mac" => mac = parse_mac(v),
            _ => {}
        }
    }
    Some(NetenvOverride {
        local_ip: local_ip?,
        router_ip: router_ip?,
        subnet: subnet?,
        broadcast,
        mac: mac?,
    })
}

fn raw_ioctl(raw: &dyn RawDevice, irp: &mut Irp) -> Option<HRESULT> {
    let data = unsafe { irp.read_write_bytes() }.to_vec();
    let mut out = vec![0; irp.read_len];
    match raw.on_ioctl(irp.ioctl, &data, &mut out) {
        Ok(n) => Some(unsafe { irp.write_read_bytes(&out[..n]) }),
        Err(S_FALSE) => None,
        Err(hr) => Some(hr),
    }
}

const SERIAL_THROTTLE_PERIOD: Duration = Duration::from_millis(1);

struct SerialProxy {
    port_no: u32,
    throttle_async_read: bool,
    fd: usize,
    raw: Arc<dyn RawDevice>,
    uart: Mutex<VirtualUart>,
    next_read: Mutex<Option<Instant>>,
    stream_due: Mutex<Option<Instant>>,
}

impl SerialProxy {
    fn new(
        port_no: u32,
        baud_rate: u32,
        throttle_async_read: bool,
        raw: Arc<dyn RawDevice>,
    ) -> Result<Self, HRESULT> {
        let mut uart = VirtualUart::new(port_no)?;
        uart.baud_rate = baud_rate;
        Ok(Self {
            port_no,
            throttle_async_read,
            fd: uart.fd as usize,
            raw,
            uart: Mutex::new(uart),
            next_read: Mutex::new(None),
            stream_due: Mutex::new(None),
        })
    }

    fn matches(&self, irp: &Irp) -> bool {
        match irp.op {
            IrpOp::Open => VirtualUart::matches_com_port(&irp.open_filename, self.port_no),
            _ => irp.fd as usize == self.fd,
        }
    }

    fn fill_readable(&self, irp_op: IrpOp, is_overlapped: bool) -> HRESULT {
        if let Some(period_us) = self.raw.serial_stream_period_us(STALE) {
            let period = Duration::from_micros(period_us.max(1) as u64);
            let mut buf = [0; 512];
            loop {
                let wait_until = {
                    let guard = self.stream_due.lock().unwrap();
                    guard.filter(|&due| Instant::now() < due)
                };
                if let Some(due) = wait_until {
                    if irp_op != IrpOp::Read {
                        return S_OK;
                    }
                    wait_timer::sleep_until(due);
                }
                let mut guard = self.stream_due.lock().unwrap();
                let now = Instant::now();
                if guard.is_some_and(|due| now < due) {
                    if irp_op != IrpOp::Read {
                        return S_OK;
                    }
                    continue;
                }
                match self.raw.read_mirror(
                    MirrorQuery::SerialStream { since_last_us: u32::MAX },
                    &mut buf,
                    0,
                    STALE,
                ) {
                    Some(n @ 1..) => {
                        let done = Instant::now();
                        let max_lag = period.saturating_mul(4);
                        *guard = Some(match *guard {
                            Some(due) if done.saturating_duration_since(due) <= max_lag => {
                                due + period
                            }
                            _ => done + period,
                        });
                        drop(guard);
                        self.uart.lock().unwrap().readable.extend(&buf[..n]);
                        return S_OK;
                    }
                    Some(0) => return S_OK,
                    None => {
                        *guard = None;
                        break;
                    }
                }
            }
        } else {
            *self.stream_due.lock().unwrap() = None;
        }

        if self.throttle_async_read && irp_op == IrpOp::Read && is_overlapped {
            let wait_until = *self.next_read.lock().unwrap();
            if let Some(due) = wait_until {
                wait_timer::sleep_until(due);
            }
            let after = Instant::now();
            let mut next = self.next_read.lock().unwrap();
            *next = Some(match *next {
                Some(due) if due + SERIAL_THROTTLE_PERIOD > after => due + SERIAL_THROTTLE_PERIOD,
                _ => after + SERIAL_THROTTLE_PERIOD,
            });
        }

        let mut buf = [0; 512];
        match self.raw.on_read(&mut buf) {
            Ok(n) => {
                self.uart.lock().unwrap().readable.extend(&buf[..n]);
                S_OK
            }
            Err(hr) => hr,
        }
    }

    fn handle_irp(&self, irp: &mut Irp) -> HRESULT {
        if irp.op == IrpOp::Write {
            let data = unsafe { irp.read_write_bytes() };
            let mut reply_buf = [0u8; bus::MIRROR_MAX_LEN];
            if data.len() <= bus::MIRROR_MAX_LEN {
                if let Some(ack_len) = self.raw.write_behind(data, &mut reply_buf, STALE) {
                    irp.write_pos = irp.write_len;
                    if ack_len > 0 {
                        self.uart.lock().unwrap().readable.extend(&reply_buf[..ack_len]);
                    }
                    return S_OK;
                }
                if let Some(rep_len) = self.raw.read_mirror(
                    MirrorQuery::SerialReq { raw_write: data },
                    &mut reply_buf,
                    0,
                    STALE,
                ) {
                    irp.write_pos = irp.write_len;
                    if rep_len > 0 {
                        self.uart.lock().unwrap().readable.extend(&reply_buf[..rep_len]);
                    }
                    return S_OK;
                }
            }
            let data = data.to_vec();
            irp.write_pos = irp.write_len;
            *self.next_read.lock().unwrap() = None;
            *self.stream_due.lock().unwrap() = None;
            return self.raw.on_write(&data);
        }
        match irp.op {
            IrpOp::Open => {
                *self.next_read.lock().unwrap() = None;
                *self.stream_due.lock().unwrap() = None;
                let hr = self.raw.on_open();
                if failed(hr) {
                    return hr;
                }
            }
            IrpOp::Close => {
                *self.next_read.lock().unwrap() = None;
                *self.stream_due.lock().unwrap() = None;
                self.raw.on_close();
            }
            IrpOp::Ioctl => {
                if let Some(hr) = raw_ioctl(&*self.raw, irp) {
                    return hr;
                }
            }
            _ => {}
        }
        let wants_data = irp.op == IrpOp::Read
            || irp.op == IrpOp::Ioctl && irp.ioctl == IOCTL_SERIAL_GET_COMMSTATUS;
        if wants_data && self.uart.lock().unwrap().readable.is_empty() {
            let hr = self.fill_readable(irp.op, !irp.ovl.is_null());
            if failed(hr) {
                return hr;
            }
        }
        self.uart.lock().unwrap().handle_irp(irp)
    }
}

struct IoctlProxy {
    path: String,
    fd: usize,
    raw: Arc<dyn RawDevice>,
}

impl IoctlProxy {
    fn new(path: String, raw: Arc<dyn RawDevice>) -> Result<Self, HRESULT> {
        Ok(Self { path, fd: iohook_open_nul_fd()? as usize, raw })
    }

    fn matches(&self, irp: &Irp) -> bool {
        match irp.op {
            IrpOp::Open => irp.open_filename.eq_ignore_ascii_case(&self.path),
            _ => irp.fd as usize == self.fd,
        }
    }

    fn handle_irp(&self, irp: &mut Irp) -> HRESULT {
        match irp.op {
            IrpOp::Open => {
                let hr = self.raw.on_open();
                if !failed(hr) {
                    irp.fd = self.fd as HANDLE;
                }
                hr
            }
            IrpOp::Close => {
                self.raw.on_close();
                S_OK
            }
            IrpOp::Ioctl => {
                let input = unsafe { irp.read_write_bytes() };
                if irp.read_len <= bus::MIRROR_MAX_LEN {
                    let mut out = [0u8; bus::MIRROR_MAX_LEN];
                    if let Some(n) = self.raw.read_mirror(
                        MirrorQuery::Ioctl { code: irp.ioctl, input },
                        &mut out[..irp.read_len],
                        0,
                        STALE,
                    ) {
                        return unsafe { irp.write_read_bytes(&out[..n]) };
                    }
                }
                raw_ioctl(&*self.raw, irp).unwrap_or_else(|| hr_from_win32(ERROR_INVALID_FUNCTION))
            }
            _ => hr_from_win32(ERROR_INVALID_FUNCTION),
        }
    }
}

struct PendingRead {
    ovl: usize,
    buf: usize,
    len: usize,
    session: u32,
}

/// The report of a HID device as `srs.exe` has given it last.
#[derive(Default)]
struct Latest {
    report: Vec<u8>,
    at: Option<Instant>,
    /// Incremented whenever a reader asks for a fresh report.
    want_seq: u64,
    /// Highest `want_seq` that `fetch` has finished attempting.
    done_seq: u64,
    /// When an in-flight `raw.on_read` started (to detect stalls without stalling every read).
    in_flight_since: Option<Instant>,
    /// Incremented after `raw.on_write` returns.
    write_gen: u64,
    /// `write_gen` observed before the `raw.on_read` that produced `report`.
    report_write_gen: u64,
}

impl Latest {
    fn record(&mut self, data: &[u8], report_write_gen: u64) {
        self.report.clear();
        self.report.extend_from_slice(data);
        self.at = Some(Instant::now());
        self.report_write_gen = report_write_gen;
    }
}

/// A real HID device has an input report ready all the time, and games such as the amdaemon of
/// CHUNITHM give up on one that has none for a few dozen of their updates (error 6401). So reads
/// fetch on demand from `srs.exe` on a 1 ms cadence, and fall back to the latest report while it
/// is not [`STALE`] if `srs.exe` is held up.
struct HidProxy {
    path: String,
    report_len: usize,
    period: Duration,
    early_slack: Duration,
    fd: usize,
    raw: Arc<dyn RawDevice>,
    reads: Mutex<mpsc::Sender<PendingRead>>,
    pending: AtomicUsize,
    session: AtomicU32,
    shm_write_gen: AtomicU64,
    next_due: Mutex<Option<Instant>>,
    latest: Mutex<Latest>,
    fresh: Condvar,
}

/// How old the latest report may be. Beyond that the device counts as gone, as the game should
/// learn.
const STALE: Duration = Duration::from_secs(3);
/// How long a normal read waits for an in-flight fresh fetch before falling back to cache.
const FRESH_WAIT: Duration = Duration::from_millis(4);
/// How long a read waits for a report that knows of the last write, before it takes the latest.
const AFTER_WRITE: Duration = Duration::from_millis(20);

impl HidProxy {
    fn new(
        path: String,
        report_len: u32,
        period_us: u32,
        raw: Arc<dyn RawDevice>,
    ) -> Result<Arc<Self>, HRESULT> {
        let fd = iohook_open_nul_fd()? as usize;
        let report_len = (report_len as usize).max(1);
        let period = Duration::from_micros(u64::from(period_us));
        let early_slack = period * 4 / 5;
        let (tx, rx) = mpsc::channel();
        let proxy = Arc::new(Self {
            path: path.clone(),
            report_len,
            period,
            early_slack,
            fd,
            raw,
            reads: Mutex::new(tx),
            pending: AtomicUsize::new(0),
            session: AtomicU32::new(0),
            shm_write_gen: AtomicU64::new(0),
            next_due: Mutex::new(None),
            latest: Mutex::default(),
            fresh: Condvar::new(),
        });
        let worker = proxy.clone();
        std::thread::spawn(move || {
            wait_timer::raise_own_thread();
            for read in rx {
                worker.complete_read(read);
            }
        });
        let fetcher = proxy.clone();
        std::thread::spawn(move || {
            wait_timer::raise_own_thread();
            fetcher.fetch()
        });
        setupapi_add_phantom_dev(HID_GUID, &path);
        Ok(proxy)
    }

    fn matches(&self, irp: &Irp) -> bool {
        match irp.op {
            IrpOp::Open => irp.open_filename.eq_ignore_ascii_case(&self.path),
            _ => irp.fd as usize == self.fd,
        }
    }

    fn with_report_buf<R>(&self, f: impl FnOnce(&mut [u8]) -> R) -> R {
        if self.report_len <= 256 {
            let mut buf = [0u8; 256];
            f(&mut buf[..self.report_len])
        } else {
            let mut buf = vec![0u8; self.report_len];
            f(&mut buf)
        }
    }

    /// Fetches fresh reports from `srs.exe` on demand as reads arrive.
    fn fetch(&self) {
        let mut report = vec![0u8; self.report_len];
        loop {
            let (target_seq, gen, fetch_session) = {
                let mut latest = self.latest.lock().unwrap();
                while latest.want_seq <= latest.done_seq {
                    latest = self.fresh.wait(latest).unwrap();
                }
                latest.in_flight_since = Some(Instant::now());
                (latest.want_seq, latest.write_gen, self.session.load(Ordering::Acquire))
            };
            report.resize(self.report_len, 0);
            let asked = Instant::now();
            let got = self.raw.on_read(&mut report);
            let took = asked.elapsed();
            if took > Duration::from_millis(100) {
                dprintf!(
                    "Transport: '{}' took {} ms to give a report\n",
                    self.path,
                    took.as_millis()
                );
            }
            {
                let mut latest = self.latest.lock().unwrap();
                latest.in_flight_since = None;
                if let Ok(n @ 1..) = got {
                    if self.session.load(Ordering::Acquire) == fetch_session {
                        latest.record(&report[..n], gen);
                    }
                }
                latest.done_seq = latest.done_seq.max(target_seq);
                self.fresh.notify_all();
            }
            if !matches!(got, Ok(1..)) {
                wait_timer::high_res_sleep(Duration::from_millis(1));
            }
        }
    }

    /// Waits for a fresh report from `srs.exe`, or returns the cached report if fresh wait stalls.
    fn wait_report(
        &self,
        keep_waiting: impl Fn() -> bool,
        report: &mut Vec<u8>,
    ) -> Result<(), HRESULT> {
        let asked = Instant::now();
        let mut latest = self.latest.lock().unwrap();
        latest.want_seq += 1;
        let mut req_seq = latest.want_seq;
        self.fresh.notify_all();
        loop {
            let after_write = latest.report_write_gen >= latest.write_gen;
            let elapsed = asked.elapsed();
            let fetch_stalled = latest.in_flight_since.is_some_and(|t| t.elapsed() >= FRESH_WAIT);
            let wait_limit = if after_write { FRESH_WAIT } else { AFTER_WRITE };
            let fresh_or_fallback = latest.done_seq >= req_seq
                || elapsed >= wait_limit
                || (after_write && fetch_stalled);
            if fresh_or_fallback
                && latest.at.is_some_and(|at| at.elapsed() <= STALE)
                && (after_write || elapsed >= AFTER_WRITE)
            {
                report.clear();
                report.extend_from_slice(&latest.report);
                return Ok(());
            }
            if !keep_waiting() {
                return Err(hr_from_win32(ERROR_OPERATION_ABORTED));
            }
            if latest.done_seq >= req_seq {
                latest.want_seq += 1;
                req_seq = latest.want_seq;
                self.fresh.notify_all();
            }
            let timeout = if elapsed >= wait_limit {
                Duration::from_millis(5)
            } else {
                wait_limit
                    .saturating_sub(elapsed)
                    .clamp(Duration::from_millis(1), Duration::from_millis(5))
            };
            latest = self.fresh.wait_timeout(latest, timeout).unwrap().0;
        }
    }

    fn try_read_snapshot(&self, out: &mut [u8]) -> Option<usize> {
        let session = self.session.load(Ordering::Acquire);
        let min_gen = self.shm_write_gen.load(Ordering::Acquire);
        let n = self.raw.read_mirror(MirrorQuery::HidRead, out, min_gen, STALE)?;
        // Seed `latest` on SHM hits so a transient device/plugin reload still has the 4 ms fallback
        // cache instead of blocking until the reload completes.
        if let Ok(mut latest) = self.latest.try_lock() {
            if self.session.load(Ordering::Acquire) == session {
                let rwg = if self.shm_write_gen.load(Ordering::Acquire) == min_gen {
                    latest.write_gen
                } else {
                    latest.report_write_gen
                };
                latest.record(&out[..n], rwg);
            }
        }
        Some(n)
    }

    fn try_sync_shm_read(&self, out: &mut [u8]) -> Option<usize> {
        if self.pending.load(Ordering::Acquire) != 0 {
            return None;
        }
        let mut due_guard = self.next_due.lock().unwrap();
        let now = Instant::now();
        if !self.period.is_zero() {
            if let Some(due) = *due_guard {
                if now + self.early_slack < due {
                    return None;
                }
            }
        }
        let n = self.try_read_snapshot(out)?;
        if !self.period.is_zero() {
            *due_guard = Some(match *due_guard {
                Some(due) if due + self.period > now => due + self.period,
                _ => now + self.period,
            });
        }
        Some(n)
    }

    fn write(&self, data: &[u8]) -> HRESULT {
        let session = self.session.load(Ordering::Acquire);
        let gen = self.shm_write_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let hr = self.raw.on_write(data);
        let shm_caught_up = self.with_report_buf(|probe| {
            self.raw
                .read_mirror(MirrorQuery::HidRead, probe, gen, STALE)
                .map(|n| probe[..n].to_vec())
        });
        let mut latest = self.latest.lock().unwrap();
        latest.write_gen += 1;
        match shm_caught_up {
            Some(bytes) if self.session.load(Ordering::Acquire) == session => {
                let rwg = latest.write_gen;
                latest.record(&bytes, rwg);
            }
            _ => latest.want_seq += 1,
        }
        self.fresh.notify_all();
        hr
    }

    fn complete_read(&self, read: PendingRead) {
        // As often as a real device has a report, phase-locked via high-resolution deadline wait.
        if !self.period.is_zero() {
            let due = *self.next_due.lock().unwrap();
            if let Some(due) = due {
                wait_timer::sleep_until(due);
            }
            let mut due_guard = self.next_due.lock().unwrap();
            let after_sleep = Instant::now();
            *due_guard = Some(match *due_guard {
                Some(due) if due + self.period > after_sleep => due + self.period,
                _ => after_sleep + self.period,
            });
        }

        let current = || self.session.load(Ordering::Acquire) == read.session;
        let mut heap_report = Vec::new();
        let result = if current() {
            self.with_report_buf(|stack_buf| {
                if let Some(n) = self.try_read_snapshot(stack_buf) {
                    Ok(stack_buf[..n].to_vec())
                } else {
                    self.wait_report(current, &mut heap_report).map(|()| heap_report)
                }
            })
        } else {
            Err(hr_from_win32(ERROR_OPERATION_ABORTED))
        };
        let ovl = read.ovl as *mut OVERLAPPED;
        unsafe {
            let status = match result {
                Ok(bytes) => {
                    let n = bytes.len().min(read.len);
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), read.buf as *mut u8, n);
                    (*ovl).InternalHigh = n;
                    STATUS_SUCCESS_USIZE
                }
                Err(hr) => hr_to_win32(hr) as usize,
            };
            self.pending.fetch_sub(1, Ordering::AcqRel);
            let event = (*ovl).hEvent;
            fence(Ordering::Release);
            std::ptr::write_volatile(&mut (*ovl).Internal, status);
            if !event.is_null() {
                SetEvent(event);
            }
        }
    }

    fn handle_read(&self, irp: &mut Irp) -> HRESULT {
        let session = self.session.load(Ordering::Acquire);
        if irp.ovl.is_null() {
            if let Some(hr) = self.with_report_buf(|stack_buf| {
                self.try_read_snapshot(stack_buf)
                    .map(|n| unsafe { irp.write_read_bytes(&stack_buf[..n.min(irp.read_len)]) })
            }) {
                return hr;
            }
            let current = || self.session.load(Ordering::Acquire) == session;
            let mut report = Vec::new();
            return match self.wait_report(current, &mut report) {
                Ok(()) => unsafe {
                    irp.write_read_bytes(&report[..report.len().min(irp.read_len)])
                },
                Err(hr) => hr,
            };
        }
        if let Some(hr) = self.with_report_buf(|stack_buf| {
            self.try_sync_shm_read(stack_buf)
                .map(|n| unsafe { irp.write_read_bytes(&stack_buf[..n.min(irp.read_len)]) })
        }) {
            return hr;
        }
        unsafe {
            (*irp.ovl).Internal = STATUS_PENDING_USIZE;
            (*irp.ovl).InternalHigh = 0;
            if !(*irp.ovl).hEvent.is_null() {
                ResetEvent((*irp.ovl).hEvent);
            }
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        let send_res = self.reads.lock().unwrap().send(PendingRead {
            ovl: irp.ovl as usize,
            buf: irp.read_ptr as usize,
            len: irp.read_len,
            session,
        });
        if send_res.is_err() {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            return E_FAIL;
        }
        hr_from_win32(ERROR_IO_PENDING)
    }

    fn handle_irp(&self, irp: &mut Irp) -> HRESULT {
        match irp.op {
            IrpOp::Open => {
                let hr = self.raw.on_open();
                if !failed(hr) {
                    *self.next_due.lock().unwrap() = None;
                    irp.fd = self.fd as HANDLE;
                }
                hr
            }
            IrpOp::Close => {
                self.session.fetch_add(1, Ordering::AcqRel);
                *self.next_due.lock().unwrap() = None;
                {
                    let mut latest = self.latest.lock().unwrap();
                    latest.report.clear();
                    latest.at = None;
                    latest.write_gen += 1;
                }
                self.fresh.notify_all();
                self.raw.on_close();
                S_OK
            }
            IrpOp::Cancel => {
                self.session.fetch_add(1, Ordering::AcqRel);
                self.fresh.notify_all();
                S_OK
            }
            IrpOp::Read => self.handle_read(irp),
            IrpOp::Write => {
                let data = unsafe { irp.read_write_bytes() };
                self.write(data)
            }
            IrpOp::Ioctl => {
                if let Some(hr) = raw_ioctl(&*self.raw, irp) {
                    return hr;
                }
                match irp.ioctl {
                    IOCTL_HID_GET_INPUT_REPORT => self.handle_read(irp),
                    IOCTL_HID_SET_OUTPUT_REPORT => {
                        let data = unsafe { irp.read_write_bytes() };
                        self.write(data)
                    }
                    _ => hr_from_win32(ERROR_INVALID_FUNCTION),
                }
            }
            _ => hr_from_win32(ERROR_INVALID_FUNCTION),
        }
    }
}

fn resolve_dns(raw: &dyn RawDevice, host: &str) -> DnsDecision {
    let mut req = Vec::with_capacity(4 + host.len());
    req.extend_from_slice(b"dns\0");
    req.extend_from_slice(host.as_bytes());
    let mut out = [0u8; 272];
    match raw.on_ioctl(0, &req, &mut out) {
        Ok(n) => {
            let resp = &out[..n];
            if let Some(target) = resp.strip_prefix(b"redirect\0") {
                match std::str::from_utf8(target) {
                    Ok(t) => DnsDecision::Redirect(t.to_string()),
                    Err(_) => DnsDecision::Fallback,
                }
            } else if resp == b"block" {
                DnsDecision::Block
            } else if resp == b"passthrough" {
                DnsDecision::Passthrough
            } else {
                DnsDecision::Fallback
            }
        }
        Err(_) => DnsDecision::Fallback,
    }
}

fn query_netenv(raw: &dyn RawDevice) -> Option<NetenvOverride> {
    let mut out = [0u8; 256];
    match raw.on_ioctl(0, b"netenv", &mut out) {
        Ok(n @ 1..) => std::str::from_utf8(&out[..n]).ok().and_then(decode_netenv),
        _ => None,
    }
}

struct Registry {
    serials: Vec<SerialProxy>,
    hids: Vec<Arc<HidProxy>>,
    ioctls: Vec<IoctlProxy>,
}

static REGISTRY: OnceLock<Registry> = OnceLock::new();

/// Installs raw Win32 transport proxies for every device announced by `srs.exe`.
pub fn init(client: &Client) -> Result<Option<NetenvOverride>, HRESULT> {
    let mut serials = Vec::new();
    let mut hids = Vec::new();
    let mut ioctls = Vec::new();
    let mut netenv = None;

    for dev in client.devices() {
        if dev.transport == Transport::Virtual {
            continue;
        }
        let endpoint: Arc<dyn RawDevice> = match client.attach(&dev.id) {
            Ok(ep) => ep,
            Err(e) => {
                dprintf!("Transport: cannot attach '{}': {e}\n", dev.id);
                return Err(E_FAIL);
            }
        };
        match &dev.transport {
            Transport::Virtual => {}
            Transport::Serial { port, baud_rate, throttle_async_read } => {
                serials.push(SerialProxy::new(*port, *baud_rate, *throttle_async_read, endpoint)?);
                dprintf!("Transport: hooked COM{port} for '{}'\n", dev.id);
            }
            Transport::Hid { path, report_len, period_us } => {
                hids.push(HidProxy::new(path.clone(), *report_len, *period_us, endpoint)?);
                dprintf!("Transport: hooked HID '{path}' for '{}'\n", dev.id);
            }
            Transport::Ioctl { path } => {
                ioctls.push(IoctlProxy::new(path.clone(), endpoint)?);
                dprintf!("Transport: hooked IOCTL '{path}' for '{}'\n", dev.id);
            }
            Transport::Net => {
                netenv = query_netenv(endpoint.as_ref());
                dns_hook_set_resolver(move |host| resolve_dns(endpoint.as_ref(), host));
                dprintf!("Transport: hooked network control plane for '{}'\n", dev.id);
            }
        }
    }

    let has_io = !serials.is_empty() || !hids.is_empty() || !ioctls.is_empty();
    let _ = REGISTRY.set(Registry { serials, hids, ioctls });
    if has_io {
        let hr = iohook_push_handler(handle_irp);
        if failed(hr) {
            return Err(hr);
        }
    }
    Ok(netenv)
}

fn handle_irp(irp: &mut Irp) -> HRESULT {
    let Some(reg) = REGISTRY.get() else {
        return iohook_invoke_next(irp);
    };
    if let Some(s) = reg.serials.iter().find(|s| s.matches(irp)) {
        return s.handle_irp(irp);
    }
    if let Some(h) = reg.hids.iter().find(|h| h.matches(irp)) {
        return h.handle_irp(irp);
    }
    if let Some(d) = reg.ioctls.iter().find(|d| d.matches(irp)) {
        return d.handle_irp(irp);
    }
    iohook_invoke_next(irp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_res_sleep_paces_around_1ms() {
        let start = Instant::now();
        for _ in 0..10 {
            wait_timer::high_res_sleep(Duration::from_millis(1));
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(8) && elapsed < Duration::from_millis(60),
            "10 x 1ms sleeps took {elapsed:?}"
        );
    }

    const TEST_HID_REPORT_LEN: usize = 64;
    const TEST_HID_PERIOD: Duration = Duration::from_millis(1);

    fn mock_hid_proxy(raw: Arc<dyn RawDevice>, report_len: usize, period_us: u32) -> HidProxy {
        let (tx, _rx) = mpsc::channel();
        let period = Duration::from_micros(u64::from(period_us));
        HidProxy {
            path: String::new(),
            report_len,
            period,
            early_slack: period * 4 / 5,
            fd: 0,
            raw,
            reads: Mutex::new(tx),
            pending: AtomicUsize::new(0),
            session: AtomicU32::new(0),
            shm_write_gen: AtomicU64::new(0),
            next_due: Mutex::new(None),
            latest: Mutex::default(),
            fresh: Condvar::new(),
        }
    }

    #[test]
    fn hid_wait_report_returns_fresh_without_stalling() {
        struct MockRaw;
        impl RawDevice for MockRaw {
            fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
                out[0] = 0x01;
                Ok(out.len())
            }
        }

        let proxy = Arc::new(mock_hid_proxy(Arc::new(MockRaw), TEST_HID_REPORT_LEN, 1000));
        let fetcher = proxy.clone();
        std::thread::spawn(move || fetcher.fetch());

        let mut report = Vec::new();
        let mut next_due = None;
        let start = Instant::now();
        for _ in 0..10 {
            if let Some(wait) =
                next_due.and_then(|due: Instant| due.checked_duration_since(Instant::now()))
            {
                wait_timer::high_res_sleep(wait);
            }
            let after = Instant::now();
            next_due = Some(match next_due {
                Some(due) if due + TEST_HID_PERIOD > after => due + TEST_HID_PERIOD,
                _ => after + TEST_HID_PERIOD,
            });
            proxy.wait_report(|| true, &mut report).unwrap();
            assert_eq!(report.len(), TEST_HID_REPORT_LEN);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(25),
            "10 HID reads took {elapsed:?} (must not hit FRESH_WAIT)"
        );
    }

    #[test]
    fn hid_sync_shm_respects_1khz_cadence_and_early_slack() {
        struct ShmMockRaw {
            cur_gen: AtomicU64,
        }
        impl RawDevice for ShmMockRaw {
            fn read_mirror(
                &self,
                query: MirrorQuery<'_>,
                out: &mut [u8],
                min_write_gen: u64,
                _max_age: Duration,
            ) -> Option<usize> {
                if !matches!(query, MirrorQuery::HidRead)
                    || self.cur_gen.load(Ordering::Acquire) < min_write_gen
                    || out.len() < TEST_HID_REPORT_LEN
                {
                    return None;
                }
                out[0] = 0x01;
                Some(TEST_HID_REPORT_LEN)
            }
        }

        let raw = Arc::new(ShmMockRaw { cur_gen: AtomicU64::new(1) });
        let proxy = mock_hid_proxy(raw.clone(), TEST_HID_REPORT_LEN, 1000);
        proxy.shm_write_gen.store(1, Ordering::Release);

        let mut buf = [0u8; TEST_HID_REPORT_LEN];
        assert_eq!(proxy.try_sync_shm_read(&mut buf), Some(TEST_HID_REPORT_LEN));
        assert_eq!(buf[0], 0x01);
        // Immediate back-to-back poll stays hardware-capped below 1 kHz.
        assert_eq!(proxy.try_sync_shm_read(&mut buf), None);

        // Once within early_slack of due (or past due), sync SHM read succeeds.
        wait_timer::high_res_sleep(Duration::from_millis(1));
        assert_eq!(proxy.try_sync_shm_read(&mut buf), Some(TEST_HID_REPORT_LEN));

        // Never overtake in-flight async reads.
        wait_timer::high_res_sleep(Duration::from_millis(1));
        proxy.pending.store(1, Ordering::Release);
        assert_eq!(proxy.try_sync_shm_read(&mut buf), None);
        proxy.pending.store(0, Ordering::Release);

        // Stale write_gen rejects snapshot until writer advances.
        proxy.shm_write_gen.store(2, Ordering::Release);
        assert_eq!(proxy.try_sync_shm_read(&mut buf), None);
        raw.cur_gen.store(2, Ordering::Release);
        assert_eq!(proxy.try_sync_shm_read(&mut buf), Some(TEST_HID_REPORT_LEN));
    }

    #[test]
    fn spin_tail_follows_how_late_the_timer_wakes() {
        use wait_timer::SpinTail;
        let tail = SpinTail::new();
        let late = |us: u64, n: usize| {
            for i in 0..n {
                // 1 in 300 later than the rest.
                let us = if i % 300 == 0 { us * 2 } else { us };
                tail.woke(Duration::from_micros(us));
            }
            tail.get().as_micros()
        };
        // An exact timer: down to the floor, instead of spinning 750 us of every period.
        assert_eq!(late(10, 2000), 50);
        // A coarse one: up to how late it wakes, but not for the rare outlier.
        let coarse = late(400, 5000);
        assert!((400..750).contains(&coarse), "{coarse}");
        // Never more than 750 us.
        assert_eq!(late(5000, 2000), 750);
    }

    #[test]
    fn sleep_until_hits_1ms_deadline_tightly() {
        let start = Instant::now();
        let mut due = start;
        for _ in 0..10 {
            due += TEST_HID_PERIOD;
            wait_timer::sleep_until(due);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(9) && elapsed < Duration::from_millis(25),
            "10 x 1ms sleep_until took {elapsed:?}"
        );
    }

    #[test]
    fn hid_shm_seeds_fallback_cache_when_shm_deactivates() {
        struct ReloadingRaw {
            shm_active: std::sync::atomic::AtomicBool,
        }
        impl RawDevice for ReloadingRaw {
            fn read_mirror(
                &self,
                query: MirrorQuery<'_>,
                out: &mut [u8],
                _min_write_gen: u64,
                _max_age: Duration,
            ) -> Option<usize> {
                if !matches!(query, MirrorQuery::HidRead)
                    || !self.shm_active.load(Ordering::Acquire)
                    || out.len() < TEST_HID_REPORT_LEN
                {
                    return None;
                }
                out[0] = 0x01;
                out[29] = 0x5A;
                Some(TEST_HID_REPORT_LEN)
            }
        }

        let raw = Arc::new(ReloadingRaw { shm_active: std::sync::atomic::AtomicBool::new(true) });
        let proxy = Arc::new(mock_hid_proxy(raw.clone(), TEST_HID_REPORT_LEN, 1000));
        let fetcher = proxy.clone();
        std::thread::spawn(move || fetcher.fetch());

        let mut buf = [0u8; TEST_HID_REPORT_LEN];
        assert_eq!(proxy.try_read_snapshot(&mut buf), Some(TEST_HID_REPORT_LEN));
        assert_eq!(buf[29], 0x5A);

        // Simulate `devices` / `frame.io4` temporarily unclaiming while restarting (`on_read` -> 0).
        raw.shm_active.store(false, Ordering::Release);
        assert_eq!(proxy.try_read_snapshot(&mut buf), None);

        let mut report = Vec::new();
        let start = Instant::now();
        proxy.wait_report(|| true, &mut report).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(report.len(), TEST_HID_REPORT_LEN);
        assert_eq!(report[29], 0x5A);
        assert!(elapsed < Duration::from_millis(50), "fallback stalled for {elapsed:?}");
    }

    #[test]
    fn hid_proxy_uses_declared_report_len_and_period() {
        struct CustomRaw;
        impl RawDevice for CustomRaw {
            fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
                out.fill(0x3C);
                Ok(out.len())
            }
            fn read_mirror(
                &self,
                query: MirrorQuery<'_>,
                out: &mut [u8],
                _min_write_gen: u64,
                _max_age: Duration,
            ) -> Option<usize> {
                if !matches!(query, MirrorQuery::HidRead) {
                    return None;
                }
                out.fill(0x7E);
                Some(out.len())
            }
        }

        // Custom report length (16) and unpaced SHM reads (period_us = 0).
        let unpaced = mock_hid_proxy(Arc::new(CustomRaw), 16, 0);
        let mut buf = [0u8; 16];
        assert_eq!(unpaced.try_sync_shm_read(&mut buf), Some(16));
        assert!(buf.iter().all(|&b| b == 0x7E));
        // With period_us == 0, immediate back-to-back sync reads are not rate-limited.
        assert_eq!(unpaced.try_sync_shm_read(&mut buf), Some(16));

        // Non-64 report size on async fetch path.
        let sized = Arc::new(mock_hid_proxy(Arc::new(CustomRaw), 16, 2000));
        assert_eq!(sized.early_slack, Duration::from_micros(1600));
        let fetcher = sized.clone();
        std::thread::spawn(move || fetcher.fetch());
        let mut report = Vec::new();
        sized.wait_report(|| true, &mut report).unwrap();
        assert_eq!(report.len(), 16);
        assert!(report.iter().all(|&b| b == 0x3C));
    }

    #[test]
    fn net_transport_decodes_generic_dns_and_netenv_responses() {
        struct MockNetRaw;
        impl RawDevice for MockNetRaw {
            fn on_ioctl(&self, code: u32, data: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
                assert_eq!(code, 0);
                let resp: &[u8] = if let Some(host) = data.strip_prefix(b"dns\0") {
                    match host {
                        b"a.example" => b"redirect\x00127.0.0.10",
                        b"b.example" => b"block",
                        b"c.example" => b"passthrough",
                        _ => b"fallback",
                    }
                } else if data == b"netenv" {
                    b"local=192.168.1.50\nrouter=192.168.1.1\nsubnet=255.255.255.0\nbroadcast=192.168.1.255\nmac=00:11:22:33:44:55\n"
                } else {
                    return Err(E_FAIL);
                };
                out[..resp.len()].copy_from_slice(resp);
                Ok(resp.len())
            }
        }

        let raw = MockNetRaw;
        assert_eq!(resolve_dns(&raw, "a.example"), DnsDecision::Redirect("127.0.0.10".into()));
        assert_eq!(resolve_dns(&raw, "b.example"), DnsDecision::Block);
        assert_eq!(resolve_dns(&raw, "c.example"), DnsDecision::Passthrough);
        assert_eq!(resolve_dns(&raw, "d.example"), DnsDecision::Fallback);
        assert_eq!(
            query_netenv(&raw),
            Some(NetenvOverride {
                local_ip: Ipv4Addr::new(192, 168, 1, 50),
                router_ip: Ipv4Addr::new(192, 168, 1, 1),
                subnet: Ipv4Addr::new(255, 255, 255, 0),
                broadcast: Some(Ipv4Addr::new(192, 168, 1, 255)),
                mac: [0x00, 0x11, 0x22, 0x33, 0x44, 0x55],
            })
        );
    }

    #[test]
    fn serial_stream_paces_at_1khz_without_drift_and_returns_immediately_when_due() {
        struct StreamMockRaw;
        impl RawDevice for StreamMockRaw {
            fn serial_stream_period_us(&self, _max_age: Duration) -> Option<u32> {
                Some(1000)
            }
            fn read_mirror(
                &self,
                query: MirrorQuery<'_>,
                out: &mut [u8],
                _min_write_gen: u64,
                _max_age: Duration,
            ) -> Option<usize> {
                if !matches!(query, MirrorQuery::SerialStream { since_last_us: u32::MAX }) {
                    return None;
                }
                out[..36].fill(0xAA);
                Some(36)
            }
        }

        let proxy = SerialProxy::new(1, 115200, true, Arc::new(StreamMockRaw)).unwrap();
        let mut ovl: OVERLAPPED = unsafe { std::mem::zeroed() };
        let mut read_buf = [0u8; 64];

        let mut read_once = || {
            let mut irp = Irp::new(IrpOp::Read);
            irp.fd = proxy.fd as HANDLE;
            irp.ovl = &mut ovl;
            irp.read_ptr = read_buf.as_mut_ptr();
            irp.read_len = read_buf.len();
            assert_eq!(proxy.handle_irp(&mut irp), S_OK);
            irp.read_pos
        };

        // First read returns immediately.
        let t0 = Instant::now();
        assert_eq!(read_once(), 36);
        assert!(t0.elapsed() < Duration::from_millis(2));

        // 20 consecutive reads pace tightly around 20 ms (~1 kHz).
        let t1 = Instant::now();
        for _ in 0..20 {
            assert_eq!(read_once(), 36);
        }
        let batch_elapsed = t1.elapsed();
        assert!(
            batch_elapsed >= Duration::from_millis(18) && batch_elapsed < Duration::from_millis(30),
            "20 x 1ms stream reads took {batch_elapsed:?}"
        );

        // Once the deadline has already passed, the next read returns immediately without waiting.
        std::thread::sleep(Duration::from_millis(3));
        let t2 = Instant::now();
        assert_eq!(read_once(), 36);
        assert!(
            t2.elapsed() < Duration::from_millis(2),
            "overdue stream read waited {:?}",
            t2.elapsed()
        );
    }
}
