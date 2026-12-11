//! What the hook DLL makes of the answers, for tests.

use std::net::Ipv4Addr;

use srs_plugin::command::Dispatcher;
use winhook::dns::DnsDecision;

pub const OP_DNS_RESOLVE: u32 = 0x01;
pub const OP_GET_NETENV: u32 = 0x02;

pub const STATUS_OK: u32 = 0;
pub const STATUS_PASSTHROUGH: u32 = 1;

pub const NETENV_LEN: usize = 23;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetenvOverride {
    pub local_ip: Ipv4Addr,
    pub router_ip: Ipv4Addr,
    pub subnet: Ipv4Addr,
    pub broadcast: Option<Ipv4Addr>,
    pub mac: [u8; 6],
}

impl NetenvOverride {
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != NETENV_LEN {
            return None;
        }
        let ip = |o: usize| Ipv4Addr::new(data[o], data[o + 1], data[o + 2], data[o + 3]);
        let broadcast = (data[12] != 0).then(|| ip(13));
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&data[17..23]);
        Some(Self { local_ip: ip(0), router_ip: ip(4), subnet: ip(8), broadcast, mac })
    }
}

pub fn resolve(commands: &Dispatcher, host: &str) -> DnsDecision {
    let mut out = [0u8; 256];
    let res = commands.dispatch(0, OP_DNS_RESOLVE, host.as_bytes(), &mut out, 0, true);
    if !res.answered {
        return DnsDecision::Fallback;
    }
    match res.status {
        STATUS_OK => {
            if res.len == 0 {
                DnsDecision::Block
            } else {
                match std::str::from_utf8(&out[..res.len]) {
                    Ok(target) => DnsDecision::Redirect(target.to_string()),
                    Err(_) => DnsDecision::Fallback,
                }
            }
        }
        STATUS_PASSTHROUGH => DnsDecision::Passthrough,
        _ => DnsDecision::Fallback,
    }
}

pub fn query_netenv(commands: &Dispatcher) -> Option<NetenvOverride> {
    let mut out = [0u8; NETENV_LEN];
    let res = commands.dispatch(0, OP_GET_NETENV, &[], &mut out, 0, true);
    if !res.answered || res.status != STATUS_OK {
        return None;
    }
    NetenvOverride::decode(&out[..res.len])
}
