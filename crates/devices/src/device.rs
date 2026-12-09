//! I/O plumbing shared by the devices.
//!
//! IRPs are matched before any lock is taken and plugin callbacks run without the port lock, so
//! a slow plugin only delays the device it took over.

use std::sync::{Arc, Mutex};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{ERROR_INVALID_FUNCTION, HANDLE, S_FALSE, S_OK};

use bus::{Command, Endpoint, RawDevice};
use winhook::hr_from_win32;
use winhook::iobuf::failed;
use winhook::iohook::{iohook_open_nul_fd, Irp, IrpOp};
use winhook::serial::{VirtualUart, IOCTL_SERIAL_GET_COMMSTATUS};

/// Offers an IOCTL to the raw device. `None` means it declined.
pub fn raw_ioctl(raw: &dyn RawDevice, irp: &mut Irp) -> Option<HRESULT> {
    // Copied because callers may pass the same buffer for input and output.
    let data = unsafe { irp.read_write_bytes() }.to_vec();
    let mut out = vec![0; irp.read_len];
    match raw.on_ioctl(irp.ioctl, &data, &mut out) {
        Ok(n) => Some(unsafe { irp.write_read_bytes(&out[..n]) }),
        Err(S_FALSE) => None,
        Err(hr) => Some(hr),
    }
}

/// Runs an IOCTL as the command whose opcode is the IOCTL code.
pub fn dispatch_ioctl(device: &dyn Endpoint, irp: &mut Irp) -> HRESULT {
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

/// A device that only speaks IOCTLs.
pub struct IoctlDevice {
    path: &'static str,
    fd: usize,
    device: Arc<dyn Endpoint>,
}

impl IoctlDevice {
    pub fn new(path: &'static str, device: Arc<dyn Endpoint>) -> Result<Self, HRESULT> {
        Ok(Self {
            path,
            fd: iohook_open_nul_fd()? as usize,
            device,
        })
    }

    pub fn matches(&self, irp: &Irp) -> bool {
        match irp.op {
            IrpOp::Open => irp.open_filename.eq_ignore_ascii_case(self.path),
            _ => irp.fd as usize == self.fd,
        }
    }

    pub fn handle_irp(&self, irp: &mut Irp) -> HRESULT {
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

/// A device on an emulated COM port.
pub struct SerialDevice {
    port_no: u32,
    fd: usize,
    device: Arc<dyn Endpoint>,
    uart: Mutex<VirtualUart>,
    /// Received bytes that do not form a complete frame yet. Held while commands run, which
    /// keeps them in order.
    received: Mutex<Vec<u8>>,
}

impl SerialDevice {
    pub fn new(port_no: u32, baud_rate: u32, device: Arc<dyn Endpoint>) -> Result<Self, HRESULT> {
        let mut uart = VirtualUart::new(port_no)?;
        uart.baud_rate = baud_rate;
        Ok(Self {
            port_no,
            fd: uart.fd as usize,
            device,
            uart: Mutex::new(uart),
            received: Mutex::default(),
        })
    }

    pub fn matches(&self, irp: &Irp) -> bool {
        match irp.op {
            IrpOp::Open => VirtualUart::matches_com_port(&irp.open_filename, self.port_no),
            _ => irp.fd as usize == self.fd,
        }
    }

    pub fn nothing_to_read(&self) -> bool {
        self.uart.lock().unwrap().readable.is_empty()
    }

    /// `process` consumes complete frames from the received bytes and returns the bytes to
    /// send back. It is not called while a plugin owns the raw device.
    pub fn handle_irp(
        &self,
        irp: &mut Irp,
        process: impl FnOnce(&mut Vec<u8>) -> Vec<u8>,
    ) -> HRESULT {
        let raw = self.device.raw();
        if irp.op == IrpOp::Write {
            let data = unsafe { irp.read_write_bytes() }.to_vec();
            irp.write_pos = irp.write_len;
            if let Some(raw) = raw {
                return raw.on_write(&data);
            }
            let mut received = self.received.lock().unwrap();
            received.extend(data);
            let reply = process(&mut received);
            self.uart.lock().unwrap().readable.extend(reply);
            return S_OK;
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
            if wants_data && self.nothing_to_read() {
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
