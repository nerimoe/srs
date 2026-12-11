//! Connects a device of the cabinet to a real one, such as an original card reader on a COM port,
//! or one elsewhere on the network behind e.g. ser2net. Shows how to replace a device altogether.
//!
//! ```toml
//! [plugin.serial_bridge]
//! device = "nfc"
//! port = "COM5"                 # or "192.168.1.20:3000"
//!
//! [plugin.left_leds]            # another one
//! use = "serial_bridge"
//! device = "led15070.0"
//! port = "COM6"
//! ```

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::os::windows::io::AsRawHandle;
use std::sync::Mutex;

use srs_plugin::abi::{HResult, E_FAIL, S_OK};
use srs_plugin::{config, export, Ctx, Devices, Error, Plugin, RawDevice, Result};
use windows_sys::Win32::Devices::Communication::{
    GetCommState, SetCommState, SetCommTimeouts, COMMTIMEOUTS, DCB, NOPARITY, ONESTOPBIT,
};

config! {
    struct Settings {
        /// nfc, vfd, led15070.0 or anything else in [plugin.devices.*] that is serial
        device: String = "nfc",
        /// Where the real one is: "COM5", or host:port
        port: String = "",
        baud: u32 = 115200,
    }
}

trait Port: Read + Write + Send {}
impl<T: Read + Write + Send> Port for T {}

/// Reading never waits.
fn open(port: &str, baud: u32) -> Result<Box<dyn Port>> {
    if port.contains(':') {
        let stream = TcpStream::connect(port)?;
        stream.set_nodelay(true)?;
        stream.set_nonblocking(true)?;
        return Ok(Box::new(stream));
    }
    let file = OpenOptions::new().read(true).write(true).open(format!(r"\\.\{port}"))?;
    set_up(&file, baud)?;
    Ok(Box::new(file))
}

fn set_up(port: &File, baud: u32) -> std::io::Result<()> {
    let check = |ok: i32| if ok != 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) };
    let handle = port.as_raw_handle();
    unsafe {
        let mut dcb = DCB { DCBlength: size_of::<DCB>() as u32, ..std::mem::zeroed() };
        check(GetCommState(handle, &mut dcb))?;
        dcb.BaudRate = baud;
        dcb.ByteSize = 8;
        dcb.Parity = NOPARITY;
        dcb.StopBits = ONESTOPBIT;
        check(SetCommState(handle, &dcb))?;
        // This combination returns what has arrived so far.
        let timeouts = COMMTIMEOUTS {
            ReadIntervalTimeout: u32::MAX,
            WriteTotalTimeoutConstant: 500,
            ..std::mem::zeroed()
        };
        check(SetCommTimeouts(handle, &timeouts))
    }
}

struct Bridge {
    ctx: Ctx,
    port: Mutex<Box<dyn Port>>,
}

impl Bridge {
    fn failed(&self, e: std::io::Error) -> HResult {
        self.ctx.log(format!("connection lost: {e}"));
        E_FAIL
    }
}

impl RawDevice for Bridge {
    fn on_write(&self, data: &[u8]) -> HResult {
        match self.port.lock().unwrap().write_all(data) {
            Ok(()) => S_OK,
            Err(e) => self.failed(e),
        }
    }

    fn on_read(&self, out: &mut [u8]) -> std::result::Result<usize, HResult> {
        match self.port.lock().unwrap().read(out) {
            Ok(n) => Ok(n),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(0),
            Err(e) => Err(self.failed(e)),
        }
    }
}

struct SerialBridge;
export!(SerialBridge);

impl Plugin for SerialBridge {
    const NAME: &'static str = "serial_bridge";
    type Config = Settings;
    type Uses = Devices;

    fn start(ctx: Ctx, config: Settings, devices: Devices) -> Result<Self> {
        let Settings { device, port, baud } = config;
        if port.is_empty() {
            return Err(Error("no port in srs.toml".into()));
        }
        let connection = open(&port, baud).map_err(|e| Error(format!("{port}: {e}")))?;
        // From now on the built-in emulation of this device gets nothing to do.
        devices.get(&device)?.claim(Bridge { ctx, port: Mutex::new(connection) })?;
        ctx.log(format!("{device} is now {port}"));
        Ok(Self)
    }
}
