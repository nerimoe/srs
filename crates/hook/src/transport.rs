//! Pure generic raw OS transport proxies installed in the game process.
//!
//! `srs.exe` announces each registered device's `(id, Transport)` during the IPC handshake.
//! This module knows nothing about arcade hardware protocols (IO4, NFC, LED15070, VFD, etc.);
//! it only hooks the requested Win32 transport (COM port, HID phantom device, IOCTL driver path,
//! or DNS/netenv control plane) and forwards raw I/O to `srs.exe` over IPC.

use std::net::Ipv4Addr;
use std::sync::atomic::{fence, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, E_FAIL, HANDLE, S_FALSE,
    S_OK,
};
use windows_sys::Win32::System::Threading::{ResetEvent, SetEvent};
use windows_sys::Win32::System::IO::OVERLAPPED;

use bus::ipc::Client;
use bus::{RawDevice, Transport};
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

const OP_DNS_RESOLVE: u32 = 0x01;
const OP_GET_NETENV: u32 = 0x02;
const NET_STATUS_PASSTHROUGH: u32 = 1;
const NETENV_LEN: usize = 23;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetenvOverride {
    pub local_ip: Ipv4Addr,
    pub router_ip: Ipv4Addr,
    pub subnet: Ipv4Addr,
    pub broadcast: Option<Ipv4Addr>,
    pub mac: [u8; 6],
}

fn decode_netenv(data: &[u8]) -> Option<NetenvOverride> {
    if data.len() != NETENV_LEN {
        return None;
    }
    let ip = |o: usize| Ipv4Addr::new(data[o], data[o + 1], data[o + 2], data[o + 3]);
    let broadcast = (data[12] != 0).then(|| ip(13));
    let mut mac = [0u8; 6];
    mac.copy_from_slice(&data[17..23]);
    Some(NetenvOverride { local_ip: ip(0), router_ip: ip(4), subnet: ip(8), broadcast, mac })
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

struct SerialProxy {
    port_no: u32,
    throttle_async_read: bool,
    fd: usize,
    raw: Arc<dyn RawDevice>,
    uart: Mutex<VirtualUart>,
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
        Ok(Self { port_no, throttle_async_read, fd: uart.fd as usize, raw, uart: Mutex::new(uart) })
    }

    fn matches(&self, irp: &Irp) -> bool {
        match irp.op {
            IrpOp::Open => VirtualUart::matches_com_port(&irp.open_filename, self.port_no),
            _ => irp.fd as usize == self.fd,
        }
    }

    fn handle_irp(&self, irp: &mut Irp) -> HRESULT {
        if self.throttle_async_read
            && irp.op == IrpOp::Read
            && !irp.ovl.is_null()
            && self.uart.lock().unwrap().readable.is_empty()
        {
            std::thread::sleep(Duration::from_millis(1));
        }

        if irp.op == IrpOp::Write {
            let data = unsafe { irp.read_write_bytes() }.to_vec();
            irp.write_pos = irp.write_len;
            return self.raw.on_write(&data);
        }
        match irp.op {
            IrpOp::Open => {
                let hr = self.raw.on_open();
                if failed(hr) {
                    return hr;
                }
            }
            IrpOp::Close => self.raw.on_close(),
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
            let mut buf = [0; 512];
            match self.raw.on_read(&mut buf) {
                Ok(n) => self.uart.lock().unwrap().readable.extend(&buf[..n]),
                Err(hr) => return hr,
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
    /// When the game has asked for one last: reports are only fetched while it does.
    wanted: Option<Instant>,
    /// When the game has written to the device last: the next report should say what came of it.
    written: Option<Instant>,
}

/// A real HID device has an input report ready all the time, and games such as the amdaemon of
/// CHUNITHM give up on one that has none for a few dozen of their updates (error 6401). So reads
/// are not answered with a round trip to `srs.exe` each, which may be held up for a while: a
/// thread keeps fetching reports, and reads get the latest one, as long as it is not [`STALE`].
struct HidProxy {
    path: String,
    fd: usize,
    raw: Arc<dyn RawDevice>,
    reads: Mutex<mpsc::Sender<PendingRead>>,
    session: AtomicU32,
    latest: Mutex<Latest>,
    fresh: Condvar,
}

/// How old the latest report may be. Beyond that the device counts as gone, as the game should
/// learn.
const STALE: Duration = Duration::from_secs(3);
/// How long fetching goes on after the last read.
const IDLE: Duration = Duration::from_secs(1);
/// How long a read waits for a report that knows of the last write, before it takes the latest.
const AFTER_WRITE: Duration = Duration::from_millis(20);
/// What a HID report may hold, here and for the games of SEGA.
const REPORT_MAX: usize = 64;

impl HidProxy {
    fn new(path: String, raw: Arc<dyn RawDevice>) -> Result<Arc<Self>, HRESULT> {
        let fd = iohook_open_nul_fd()? as usize;
        let (tx, rx) = mpsc::channel();
        let proxy = Arc::new(Self {
            path: path.clone(),
            fd,
            raw,
            reads: Mutex::new(tx),
            session: AtomicU32::new(0),
            latest: Mutex::default(),
            fresh: Condvar::new(),
        });
        let worker = proxy.clone();
        std::thread::spawn(move || {
            for read in rx {
                worker.complete_read(read);
            }
        });
        let fetcher = proxy.clone();
        std::thread::spawn(move || fetcher.fetch());
        setupapi_add_phantom_dev(HID_GUID, &path);
        Ok(proxy)
    }

    fn matches(&self, irp: &Irp) -> bool {
        match irp.op {
            IrpOp::Open => irp.open_filename.eq_ignore_ascii_case(&self.path),
            _ => irp.fd as usize == self.fd,
        }
    }

    /// Fetches reports from `srs.exe` while the game reads, one each millisecond or so.
    fn fetch(&self) {
        let mut report = vec![0u8; REPORT_MAX];
        loop {
            {
                let mut latest = self.latest.lock().unwrap();
                while latest.wanted.is_none_or(|at| at.elapsed() > IDLE) {
                    latest = self.fresh.wait(latest).unwrap();
                }
            }
            report.resize(REPORT_MAX, 0);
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
            if let Ok(n @ 1..) = got {
                let mut latest = self.latest.lock().unwrap();
                latest.report.clear();
                latest.report.extend_from_slice(&report[..n]);
                latest.at = Some(Instant::now());
                self.fresh.notify_all();
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The latest report, once there is one that is not stale, unless `keep_waiting` says no.
    fn wait_report(
        &self,
        keep_waiting: impl Fn() -> bool,
        report: &mut Vec<u8>,
    ) -> Result<(), HRESULT> {
        let asked = Instant::now();
        let mut latest = self.latest.lock().unwrap();
        latest.wanted = Some(asked);
        self.fresh.notify_all();
        loop {
            let after_write = |at: Instant| latest.written.is_none_or(|w| at >= w);
            let usable = |at: Instant| after_write(at) || asked.elapsed() > AFTER_WRITE;
            if latest.at.is_some_and(|at| at.elapsed() <= STALE && usable(at)) {
                report.clear();
                report.extend_from_slice(&latest.report);
                return Ok(());
            }
            if !keep_waiting() {
                return Err(hr_from_win32(ERROR_OPERATION_ABORTED));
            }
            latest = self.fresh.wait_timeout(latest, Duration::from_millis(5)).unwrap().0;
            latest.wanted = Some(Instant::now());
        }
    }

    fn write(&self, data: &[u8]) -> HRESULT {
        let hr = self.raw.on_write(data);
        self.latest.lock().unwrap().written = Some(Instant::now());
        hr
    }

    fn complete_read(&self, read: PendingRead) {
        // As often as a real device has a report.
        std::thread::sleep(Duration::from_millis(1));
        let current = || self.session.load(Ordering::Acquire) == read.session;
        let mut report = Vec::new();
        let result = self.wait_report(current, &mut report);
        let ovl = read.ovl as *mut OVERLAPPED;
        unsafe {
            let status = match result {
                Ok(()) => {
                    let n = report.len().min(read.len);
                    std::ptr::copy_nonoverlapping(report.as_ptr(), read.buf as *mut u8, n);
                    (*ovl).InternalHigh = n;
                    STATUS_SUCCESS_USIZE
                }
                Err(hr) => hr_to_win32(hr) as usize,
            };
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
            let current = || self.session.load(Ordering::Acquire) == session;
            let mut report = Vec::new();
            return match self.wait_report(current, &mut report) {
                Ok(()) => unsafe {
                    irp.write_read_bytes(&report[..report.len().min(irp.read_len)])
                },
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
        let _ = self.reads.lock().unwrap().send(PendingRead {
            ovl: irp.ovl as usize,
            buf: irp.read_ptr as usize,
            len: irp.read_len,
            session,
        });
        hr_from_win32(ERROR_IO_PENDING)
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
                self.session.fetch_add(1, Ordering::AcqRel);
                *self.latest.lock().unwrap() = Latest::default();
                self.raw.on_close();
                S_OK
            }
            IrpOp::Cancel => {
                self.session.fetch_add(1, Ordering::AcqRel);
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
    let mut out = [0u8; 256];
    match raw.on_ioctl(OP_DNS_RESOLVE, host.as_bytes(), &mut out) {
        Ok(0) => DnsDecision::Block,
        Ok(n) => match std::str::from_utf8(&out[..n]) {
            Ok(target) => DnsDecision::Redirect(target.to_string()),
            Err(_) => DnsDecision::Fallback,
        },
        Err(hr) if hr == hr_from_win32(NET_STATUS_PASSTHROUGH) => DnsDecision::Passthrough,
        Err(_) => DnsDecision::Fallback,
    }
}

fn query_netenv(raw: &dyn RawDevice) -> Option<NetenvOverride> {
    let mut out = [0u8; NETENV_LEN];
    match raw.on_ioctl(OP_GET_NETENV, &[], &mut out) {
        Ok(n) => decode_netenv(&out[..n]),
        Err(_) => None,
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
            Transport::Hid { path } => {
                hids.push(HidProxy::new(path.clone(), endpoint)?);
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
