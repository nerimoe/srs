//! Network control-plane device: routes DNS resolution and virtual LAN configuration to plugins
//! in `srs.exe` over the standard bus/IPC channel.

use std::net::Ipv4Addr;
use std::sync::Arc;

use windows_sys::core::HRESULT;

use bus::{Command, CommandNames, Endpoint};
use winhook::dns::{dns_hook_set_resolver, DnsDecision};

pub const OP_DNS_RESOLVE: u32 = 0x01;
pub const OP_GET_NETENV: u32 = 0x02;

/// Reply status codes for `OP_DNS_RESOLVE`.
pub const STATUS_OK: u32 = 0;
pub const STATUS_PASSTHROUGH: u32 = 1;
pub const STATUS_FALLBACK: u32 = 2;

/// Wire size of `OP_GET_NETENV` reply:
/// `local_ip(4) + router_ip(4) + subnet(4) + has_broadcast(1) + broadcast(4) + mac(6)`.
pub const NETENV_LEN: usize = 23;

pub const COMMANDS: CommandNames = &[
    (OP_DNS_RESOLVE, "dns_resolve"),
    (OP_GET_NETENV, "get_netenv"),
];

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
        Some(Self {
            local_ip: ip(0),
            router_ip: ip(4),
            subnet: ip(8),
            broadcast,
            mac,
        })
    }
}

/// Dispatches a single DNS resolution query through `endpoint`.
pub fn resolve(endpoint: &dyn Endpoint, host: &str) -> DnsDecision {
    let mut cmd = Command::new(host.as_bytes(), 256);
    if !endpoint.dispatch(OP_DNS_RESOLVE, &mut cmd) {
        return DnsDecision::Fallback;
    }
    match cmd.status {
        STATUS_OK => {
            if cmd.out.is_empty() {
                DnsDecision::Block
            } else {
                match std::str::from_utf8(&cmd.out) {
                    Ok(target) => DnsDecision::Redirect(target.to_string()),
                    Err(_) => DnsDecision::Fallback,
                }
            }
        }
        STATUS_PASSTHROUGH => DnsDecision::Passthrough,
        _ => DnsDecision::Fallback,
    }
}

/// Queries optional virtual LAN overrides from `endpoint`.
pub fn query_netenv(endpoint: &dyn Endpoint) -> Option<NetenvOverride> {
    let mut cmd = Command::new(&[], NETENV_LEN);
    if !endpoint.dispatch(OP_GET_NETENV, &mut cmd) || cmd.status != STATUS_OK {
        return None;
    }
    NetenvOverride::decode(&cmd.out)
}

/// Installs the dynamic DNS resolver backed by `endpoint` and returns any virtual LAN override.
pub fn init(endpoint: Arc<dyn Endpoint>) -> Result<Option<NetenvOverride>, HRESULT> {
    let netenv = query_netenv(endpoint.as_ref());
    dns_hook_set_resolver(move |host| resolve(endpoint.as_ref(), host));
    Ok(netenv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_device_decodes_dns_decisions_and_netenv_override() {
        let bus = bus::Bus::default();
        let dev = bus.add_device("net", None, COMMANDS);
        let p = bus.add_plugin("test", "test").unwrap();
        let dref = bus.device(&p, "net").unwrap();
        dref.on_command_default(
            &p,
            Arc::new(|cmd| match cmd.opcode {
                OP_DNS_RESOLVE => {
                    match cmd.data {
                        b"naominet.jp" => cmd.out.extend_from_slice(b"10.0.0.5"),
                        b"blocked.loc" => {}
                        b"direct.example" => cmd.status = STATUS_PASSTHROUGH,
                        _ => cmd.status = STATUS_FALLBACK,
                    }
                    bus::HookFlow::Stop
                }
                OP_GET_NETENV => {
                    cmd.out.extend_from_slice(&[
                        192, 168, 50, 11,
                        192, 168, 50, 254,
                        192, 168, 50, 0,
                        1,
                        192, 168, 50, 255,
                        0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
                    ]);
                    bus::HookFlow::Stop
                }
                _ => bus::HookFlow::Continue,
            }),
        );

        assert_eq!(resolve(dev.as_ref(), "naominet.jp"), DnsDecision::Redirect("10.0.0.5".into()));
        assert_eq!(resolve(dev.as_ref(), "blocked.loc"), DnsDecision::Block);
        assert_eq!(resolve(dev.as_ref(), "direct.example"), DnsDecision::Passthrough);
        assert_eq!(resolve(dev.as_ref(), "other.test"), DnsDecision::Fallback);

        let ov = query_netenv(dev.as_ref()).unwrap();
        assert_eq!(ov.local_ip, Ipv4Addr::new(192, 168, 50, 11));
        assert_eq!(ov.router_ip, Ipv4Addr::new(192, 168, 50, 254));
        assert_eq!(ov.subnet, Ipv4Addr::new(192, 168, 50, 0));
        assert_eq!(ov.broadcast, Some(Ipv4Addr::new(192, 168, 50, 255)));
        assert_eq!(ov.mac, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    }
}
