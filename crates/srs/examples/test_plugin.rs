//! Minimal plugin DLL built for the `srs` integration tests.
//!
//! Claims `com7` as a raw echo/IOCTL device, optionally puts an Aime card on the reader, and
//! optionally stalls `nfc.get_fw_version` to verify that a stuck device does not delay others.

use std::sync::Mutex;
use std::time::Duration;

use srs_plugin::abi::{HResult, S_OK};
use srs_plugin::builtin::{Card, Nfc};
use srs_plugin::{plugin, Config, Host, RawDevice, Result};

const TEST_IOCTL: u32 = 0x8000_2000;

plugin! {
    name: "test_plugin",
    uses: ["config", "devices", "nfc"],
    init: init,
}

struct EchoPort {
    buf: Mutex<Vec<u8>>,
}

impl RawDevice for EchoPort {
    fn on_write(&self, data: &[u8]) -> HResult {
        let mut buf = self.buf.lock().unwrap();
        buf.extend_from_slice(b"RAW:");
        buf.extend_from_slice(data);
        S_OK
    }

    fn on_read(&self, out: &mut [u8]) -> std::result::Result<usize, HResult> {
        let mut buf = self.buf.lock().unwrap();
        let n = buf.len().min(out.len());
        out[..n].copy_from_slice(&buf[..n]);
        buf.drain(..n);
        Ok(n)
    }

    fn on_ioctl(
        &self,
        code: u32,
        data: &[u8],
        out: &mut [u8],
    ) -> Option<std::result::Result<usize, HResult>> {
        if code != TEST_IOCTL {
            return None;
        }
        let reply = [b"IOCTL:".as_slice(), data].concat();
        let n = reply.len().min(out.len());
        out[..n].copy_from_slice(&reply[..n]);
        Some(Ok(n))
    }
}

fn init(host: Host) -> Result<()> {
    let cfg = host.service_as::<Config>()?.plugin(host.name());
    let stall_ms = cfg.int("stall_nfc_ms", 0).max(0) as u64;
    let present_card = cfg.bool("present_card", false);

    // Claim an otherwise unused COM port.
    let com7 = host.device("com7")?;
    com7.claim(EchoPort { buf: Mutex::default() })?;

    if present_card {
        let nfc: Nfc = host.service_as()?;
        nfc.set_card(Some(Card::aime([0x01, 0x23, 0x45, 0x67, 0x89, 0x01, 0x23, 0x45, 0x67, 0x89])));
    }

    if stall_ms > 0 {
        let nfc_dev = host.device("nfc")?;
        nfc_dev.on_command(move |cmd| match cmd.opcode {
            0x030 => {
                std::thread::sleep(Duration::from_millis(stall_ms));
                cmd.reply(b"STALLED");
                srs_plugin::Flow::Stop
            }
            _ => srs_plugin::Flow::Continue,
        })?;
    }

    Ok(())
}
