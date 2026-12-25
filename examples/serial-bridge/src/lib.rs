//! Connects a device of the cabinet to a real one, such as an original card reader on a COM port,
//! or one elsewhere on the network behind e.g. ser2net. Shows how to replace a device altogether,
//! and how to deal with hardware that may be plugged in later, or unplugged.
//!
//! While the real device is not there, the built-in emulation goes on. Devices without one have to be
//! connected when the game starts, or it does not get to know about them.
//!
//! ```toml
//! [serial_bridge]
//! device = "nfc"
//! port = "COM5"                 # or "192.168.1.20:3000"
//!
//! [left_leds]            # another one
//! use = "serial_bridge"
//! device = "led_1p"
//! port = "COM6"
//! ```

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::windows::io::AsRawHandle;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use srs_plugin::abi::{HResult, S_OK};
use srs_plugin::device::{Device, Devices, RawDevice};
use srs_plugin::{config, export, Ctx, Error, Plugin, Result};
use windows_sys::Win32::Devices::Communication::{
    GetCommState, SetCommState, SetCommTimeouts, COMMTIMEOUTS, DCB, NOPARITY, ONESTOPBIT,
};

config! {
    #[name(en = "Real device", zh = "真实设备", ja = "本物のデバイス")]
    #[doc(
        en = "Lets a real device on another port, or on another PC, answer the game. Whenever it is unplugged, srs answers again.",
        zh = "让接在其他端口或其他电脑上的真实设备应答游戏。设备拔掉时由 srs 接着应答。",
        ja = "別のポートや別の PC につないだ本物のデバイスにゲームへ応答させます。抜かれている間は srs が応答します。",
    )]
    struct Settings {
        #[name(en = "Device", zh = "设备", ja = "デバイス")]
        #[doc(
            en = "nfc, vfd, led_1p, or any other serial device in [devices].",
            zh = "nfc、vfd、led_1p，或 [devices] 里其他串口设备。",
            ja = "nfc、vfd、led_1p、または [devices] にある他のシリアルデバイス。",
        )]
        device: String = "nfc",
        #[name(en = "Where it is", zh = "所在位置", ja = "場所")]
        #[doc(
            en = "A COM port such as COM5, or host:port over the network.",
            zh = "COM 口如 COM5，或网络上的 主机:端口。",
            ja = "COM5 のような COM ポート、またはネットワーク上の ホスト:ポート。",
        )]
        port: String = "",
        #[name(en = "Speed", zh = "速率", ja = "速度")]
        baud: u32 = 115200,
    }
}

enum Port {
    Serial(File),
    Network(TcpStream),
}

impl Port {
    fn open(port: &str, baud: u32) -> std::io::Result<Self> {
        if port.contains(':') {
            let address = port.to_socket_addrs()?.next().ok_or(ErrorKind::NotFound)?;
            let stream = TcpStream::connect_timeout(&address, Duration::from_millis(500))?;
            stream.set_nodelay(true)?;
            stream.set_nonblocking(true)?;
            return Ok(Self::Network(stream));
        }
        let file = OpenOptions::new().read(true).write(true).open(format!(r"\\.\{port}"))?;
        set_up(&file, baud)?;
        Ok(Self::Serial(file))
    }

    /// What has arrived so far, without waiting for more
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Serial(file) => file.read(out),
            Self::Network(stream) => match stream.read(out) {
                Ok(0) if !out.is_empty() => Err(ErrorKind::ConnectionAborted.into()),
                Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(0),
                result => result,
            },
        }
    }

    fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Serial(file) => file.write_all(data),
            Self::Network(stream) => stream.write_all(data),
        }
    }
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

/// `None` while the real device is not there. The built-in emulation has it then, so that the game does not
/// notice.
#[derive(Clone)]
struct Bridge {
    ctx: Ctx,
    device: Device,
    port: Arc<Mutex<Option<Port>>>,
}

impl Bridge {
    fn with<T: Default>(&self, f: impl FnOnce(&mut Port) -> std::io::Result<T>) -> T {
        let mut port = self.port.lock().unwrap();
        match port.as_mut().map(f) {
            Some(Ok(value)) => value,
            Some(Err(e)) => {
                self.ctx.log(format!("disconnected: {e}"));
                *port = None;
                self.device.release();
                T::default()
            }
            None => T::default(),
        }
    }
}

impl RawDevice for Bridge {
    fn on_write(&self, data: &[u8]) -> HResult {
        self.with(|port| port.write(data));
        S_OK
    }

    fn on_read(&self, out: &mut [u8]) -> std::result::Result<usize, HResult> {
        Ok(self.with(|port| port.read(out)))
    }
}

struct SerialBridge(#[allow(dead_code)] srs_plugin::Subscription);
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
        // Whenever srs handles the device: it is of the service `raw.<kind>` of its kind.
        let name = device.clone();
        let taken = devices.when_device(ctx, &name, move |ctx, taken| {
            let bridge = Bridge { ctx, device: taken, port: Arc::default() };
            let (device, port) = (device.clone(), port.clone());
            // Not having the device is nothing unusual, so wait for it, again and again.
            ctx.spawn("connect", move |stop| {
                let mut pause = Duration::ZERO;
                let mut waiting = false;
                while stop.sleep(pause) {
                    pause = Duration::from_secs(1);
                    if bridge.port.lock().unwrap().is_some() {
                        continue;
                    }
                    match Port::open(&port, baud) {
                        Ok(open) => {
                            *bridge.port.lock().unwrap() = Some(open);
                            waiting = false;
                            // From now on the built-in emulation of this device stands by.
                            if bridge.device.claim(bridge.clone()).is_err() {
                                return;
                            }
                            ctx.log(format!("{device} is connected to {port}"));
                        }
                        Err(e) if !waiting => {
                            waiting = true;
                            ctx.log(format!("waiting for {port}: {e}"));
                        }
                        Err(_) => {}
                    }
                }
            })
        })?;
        Ok(Self(taken))
    }
}
