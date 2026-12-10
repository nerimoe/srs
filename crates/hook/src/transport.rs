//! Pure generic raw OS transport proxies installed in the game process.
//!
//! `srs.exe` announces each registered device's `(id, Transport)` during the IPC handshake.
//! This module knows nothing about arcade hardware protocols (IO4, NFC, LED15070, VFD, etc.);
//! it only hooks the requested Win32 transport (COM port, HID phantom device, IOCTL driver path,
//! or DNS/netenv control plane) and forwards raw I/O to `srs.exe` over IPC.

use std::net::Ipv4Addr;
use std::sync::atomic::{fence, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, E_FAIL, HANDLE, S_FALSE,
    S_OK,
};
use windows_sys::Win32::System::Threading::{ResetEvent, SetEvent};
use windows_sys::Win32::System::IO::OVERLAPPED;

use bus::ipc::Client;
use bus::{Command, Endpoint, RawDevice, Transport};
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
const NET_STATUS_OK: u32 = 0;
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

fn dispatch_ioctl(device: &dyn Endpoint, irp: &mut Irp) -> HRESULT {
    let data = unsafe { irp.read_write_bytes() }.to_vec();
    let mut cmd = Command::new(&data, irp.read_len);
    if !device.dispatch(irp.ioctl, &mut cmd) {
        return hr_from_win32(ERROR_INVALID_FUNCTION);
    }
    if cmd.status != 0 {
        return hr_from_win32(cmd.status);
    }
    unsafe { irp.write_read_bytes(&cmd.out) }
}

struct SerialProxy {
    port_no: u32,
    throttle_async_read: bool,
    fd: usize,
    device: Arc<dyn Endpoint>,
    uart: Mutex<VirtualUart>,
}

impl SerialProxy {
    fn new(port_no: u32, baud_rate: u32, throttle_async_read: bool, device: Arc<dyn Endpoint>) -> Result<Self, HRESULT> {
        let mut uart = VirtualUart::new(port_no)?;
        uart.baud_rate = baud_rate;
        Ok(Self { port_no, throttle_async_read, fd: uart.fd as usize, device, uart: Mutex::new(uart) })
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
        let raw = self.device.raw();
        if irp.op == IrpOp::Write {
            let data = unsafe { irp.read_write_bytes() }.to_vec();
            irp.write_pos = irp.write_len;
            return raw.map_or(S_OK, |raw| raw.on_write(&data));
        }
        if let Some(raw) = raw {
            match irp.op {
                IrpOp::Open => {
                    let hr = raw.on_open();
                    if failed(hr) {
                        return hr;
                    }
                }
                IrpOp::Close => raw.on_close(),
                IrpOp::Ioctl => {
                    if let Some(hr) = raw_ioctl(&*raw, irp) {
                        return hr;
                    }
                }
                _ => {}
            }
            let wants_data = irp.op == IrpOp::Read
                || irp.op == IrpOp::Ioctl && irp.ioctl == IOCTL_SERIAL_GET_COMMSTATUS;
            if wants_data && self.uart.lock().unwrap().readable.is_empty() {
                let mut buf = [0; 512];
                match raw.on_read(&mut buf) {
                    Ok(n) => self.uart.lock().unwrap().readable.extend(&buf[..n]),
                    Err(hr) => return hr,
                }
            }
        }
        self.uart.lock().unwrap().handle_irp(irp)
    }
}

struct IoctlProxy {
    path: String,
    fd: usize,
    device: Arc<dyn Endpoint>,
}

impl IoctlProxy {
    fn new(path: String, device: Arc<dyn Endpoint>) -> Result<Self, HRESULT> {
        Ok(Self { path, fd: iohook_open_nul_fd()? as usize, device })
    }

    fn matches(&self, irp: &Irp) -> bool {
        match irp.op {
            IrpOp::Open => irp.open_filename.eq_ignore_ascii_case(&self.path),
            _ => irp.fd as usize == self.fd,
        }
    }

    fn handle_irp(&self, irp: &mut Irp) -> HRESULT {
        let raw = self.device.raw();
        match irp.op {
            IrpOp::Open => {
                let hr = raw.map_or(S_OK, |raw| raw.on_open());
                if !failed(hr) {
                    irp.fd = self.fd as HANDLE;
                }
                hr
            }
            IrpOp::Close => {
                if let Some(raw) = raw {
                    raw.on_close();
                }
                S_OK
            }
            IrpOp::Ioctl => raw
                .and_then(|raw| raw_ioctl(&*raw, irp))
                .unwrap_or_else(|| dispatch_ioctl(&*self.device, irp)),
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

struct HidProxy {
    path: String,
    fd: usize,
    device: Arc<dyn Endpoint>,
    reads: Mutex<mpsc::Sender<PendingRead>>,
    session: AtomicU32,
}

impl HidProxy {
    fn new(path: String, device: Arc<dyn Endpoint>) -> Result<Arc<Self>, HRESULT> {
        let fd = iohook_open_nul_fd()? as usize;
        let (tx, rx) = mpsc::channel();
        let proxy = Arc::new(Self {
            path: path.clone(),
            fd,
            device,
            reads: Mutex::new(tx),
            session: AtomicU32::new(0),
        });
        let worker = proxy.clone();
        std::thread::spawn(move || {
            let mut report = Vec::new();
            for read in rx {
                worker.complete_read(read, &mut report);
            }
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

    fn wait_raw_read(&self, len: usize, keep_waiting: impl Fn() -> bool, report: &mut Vec<u8>) -> Result<(), HRESULT> {
        loop {
            let Some(raw) = self.device.raw() else {
                return Err(E_FAIL);
            };
            report.clear();
            report.resize(len, 0);
            let n = raw.on_read(report)?;
            report.truncate(n);
            if !report.is_empty() {
                return Ok(());
            }
            if !keep_waiting() {
                return Err(hr_from_win32(ERROR_OPERATION_ABORTED));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn complete_read(&self, read: PendingRead, report: &mut Vec<u8>) {
        std::thread::sleep(Duration::from_millis(1));
        let current = || self.session.load(Ordering::Acquire) == read.session;
        let result = self.wait_raw_read(read.len, current, report);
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
            return match self.wait_raw_read(irp.read_len, current, &mut report) {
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
        let _ = self.reads.lock().unwrap().send(PendingRead {
            ovl: irp.ovl as usize,
            buf: irp.read_ptr as usize,
            len: irp.read_len,
            session,
        });
        hr_from_win32(ERROR_IO_PENDING)
    }

    fn handle_irp(&self, irp: &mut Irp) -> HRESULT {
        let raw = self.device.raw();
        match irp.op {
            IrpOp::Open => {
                let hr = raw.map_or(S_OK, |raw| raw.on_open());
                if !failed(hr) {
                    irp.fd = self.fd as HANDLE;
                }
                hr
            }
            IrpOp::Close => {
                self.session.fetch_add(1, Ordering::AcqRel);
                if let Some(raw) = raw {
                    raw.on_close();
                }
                S_OK
            }
            IrpOp::Cancel => {
                self.session.fetch_add(1, Ordering::AcqRel);
                S_OK
            }
            IrpOp::Read => self.handle_read(irp),
            IrpOp::Write => {
                let data = unsafe { irp.read_write_bytes() };
                raw.map_or(E_FAIL, |raw| raw.on_write(data))
            }
            IrpOp::Ioctl => {
                if let Some(hr) = raw.as_deref().and_then(|raw| raw_ioctl(raw, irp)) {
                    return hr;
                }
                match irp.ioctl {
                    IOCTL_HID_GET_INPUT_REPORT => self.handle_read(irp),
                    IOCTL_HID_SET_OUTPUT_REPORT => {
                        let data = unsafe { irp.read_write_bytes() };
                        raw.map_or(E_FAIL, |raw| raw.on_write(data))
                    }
                    _ => dispatch_ioctl(&*self.device, irp),
                }
            }
            _ => hr_from_win32(ERROR_INVALID_FUNCTION),
        }
    }
}

fn resolve_dns(endpoint: &dyn Endpoint, host: &str) -> DnsDecision {
    let mut cmd = Command::new(host.as_bytes(), 256);
    if !endpoint.dispatch(OP_DNS_RESOLVE, &mut cmd) {
        return DnsDecision::Fallback;
    }
    match cmd.status {
        NET_STATUS_OK => {
            if cmd.out.is_empty() {
                DnsDecision::Block
            } else {
                match std::str::from_utf8(&cmd.out) {
                    Ok(target) => DnsDecision::Redirect(target.to_string()),
                    Err(_) => DnsDecision::Fallback,
                }
            }
        }
        NET_STATUS_PASSTHROUGH => DnsDecision::Passthrough,
        _ => DnsDecision::Fallback,
    }
}

fn query_netenv(endpoint: &dyn Endpoint) -> Option<NetenvOverride> {
    let mut cmd = Command::new(&[], NETENV_LEN);
    if !endpoint.dispatch(OP_GET_NETENV, &mut cmd) || cmd.status != NET_STATUS_OK {
        return None;
    }
    decode_netenv(&cmd.out)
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
        let endpoint: Arc<dyn Endpoint> = match client.attach(&dev.id) {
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
