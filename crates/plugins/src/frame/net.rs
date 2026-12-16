//! Network control-plane frame adapter: translates generic `Transport::Net` request/response
//! queries from the hook into `mux.net` commands (`0x01` DNS resolve, `0x02` get_netenv) whose
//! opcode/payload semantics belong to the `net` plugin layer.

use std::net::Ipv4Addr;

use srs_plugin::abi::{HResult, S_OK};
use srs_plugin::command::Dispatcher;
use srs_plugin::device::RawDevice;

pub const COMMANDS: &[(u32, &str)] = &[(0x01, "dns_resolve"), (0x02, "get_netenv")];

const OP_DNS_RESOLVE: u32 = 0x01;
const OP_GET_NETENV: u32 = 0x02;

const STATUS_OK: u32 = 0;
const STATUS_PASSTHROUGH: u32 = 1;
const NETENV_LEN: usize = 23;

pub struct NetFrame {
    commands: Dispatcher,
}

impl NetFrame {
    pub fn new(commands: Dispatcher) -> Self {
        Self { commands }
    }

    fn handle_dns(&self, host: &[u8], out: &mut [u8]) -> usize {
        let mut reply = [0u8; 256];
        let ans = self.commands.dispatch(0, OP_DNS_RESOLVE, host, &mut reply, 0, true);
        let msg: &[u8] = if !ans.answered {
            b"fallback"
        } else {
            match ans.status {
                STATUS_OK if ans.len == 0 => b"block",
                STATUS_OK => {
                    let prefix = b"redirect\0";
                    let copy_len = ans.len.min(out.len().saturating_sub(prefix.len()));
                    if out.len() < prefix.len() {
                        return 0;
                    }
                    out[..prefix.len()].copy_from_slice(prefix);
                    out[prefix.len()..prefix.len() + copy_len].copy_from_slice(&reply[..copy_len]);
                    return prefix.len() + copy_len;
                }
                STATUS_PASSTHROUGH => b"passthrough",
                _ => b"fallback",
            }
        };
        let n = msg.len().min(out.len());
        out[..n].copy_from_slice(&msg[..n]);
        n
    }

    fn handle_netenv(&self, out: &mut [u8]) -> Option<usize> {
        let mut reply = [0u8; NETENV_LEN];
        let ans = self.commands.dispatch(0, OP_GET_NETENV, &[], &mut reply, 0, true);
        if !ans.answered || ans.status != STATUS_OK || ans.len != NETENV_LEN {
            return None;
        }
        let ip = |o: usize| Ipv4Addr::new(reply[o], reply[o + 1], reply[o + 2], reply[o + 3]);
        let mut text = format!("local={}\nrouter={}\nsubnet={}\n", ip(0), ip(4), ip(8),);
        if reply[12] != 0 {
            text.push_str(&format!("broadcast={}\n", ip(13)));
        }
        text.push_str(&format!(
            "mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n",
            reply[17], reply[18], reply[19], reply[20], reply[21], reply[22]
        ));
        let bytes = text.as_bytes();
        if bytes.len() > out.len() {
            return None;
        }
        out[..bytes.len()].copy_from_slice(bytes);
        Some(bytes.len())
    }
}

impl RawDevice for NetFrame {
    fn on_open(&self) -> HResult {
        self.commands.opened(0, true);
        S_OK
    }

    fn on_close(&self) {
        self.commands.opened(0, false);
    }

    fn on_write(&self, _data: &[u8]) -> HResult {
        S_OK
    }

    fn on_read(&self, _out: &mut [u8]) -> Result<usize, HResult> {
        Ok(0)
    }

    fn on_ioctl(&self, code: u32, data: &[u8], out: &mut [u8]) -> Option<Result<usize, HResult>> {
        if code != 0 {
            return None;
        }
        if let Some(host) = data.strip_prefix(b"dns\0") {
            return Some(Ok(self.handle_dns(host, out)));
        }
        if data == b"netenv" {
            return Some(Ok(self.handle_netenv(out).unwrap_or(0)));
        }
        None
    }
}
