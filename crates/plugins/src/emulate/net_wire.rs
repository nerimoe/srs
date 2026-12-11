//! Network control-plane command definitions and test helpers.

#[cfg(test)]
use std::net::Ipv4Addr;

#[cfg(test)]
use srs_plugin::CommandChannel;
#[cfg(test)]
use winhook::dns::DnsDecision;

pub const OP_DNS_RESOLVE: u32 = 0x01;
pub const OP_GET_NETENV: u32 = 0x02;

#[cfg(test)]
pub const STATUS_OK: u32 = 0;
#[cfg(test)]
pub const STATUS_PASSTHROUGH: u32 = 1;
#[cfg(test)]
pub const STATUS_FALLBACK: u32 = 2;

#[cfg(test)]
pub const NETENV_LEN: usize = 23;

pub const COMMANDS: &[(u32, &str)] = &[
    (OP_DNS_RESOLVE, "dns_resolve"),
    (OP_GET_NETENV, "get_netenv"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(test)]
pub struct NetenvOverride {
    pub local_ip: Ipv4Addr,
    pub router_ip: Ipv4Addr,
    pub subnet: Ipv4Addr,
    pub broadcast: Option<Ipv4Addr>,
    pub mac: [u8; 6],
}

#[cfg(test)]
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

#[cfg(test)]
pub fn resolve(ch: CommandChannel, host: &str) -> DnsDecision {
    let mut out = [0u8; 256];
    let res = ch.dispatch_into(0, OP_DNS_RESOLVE, host.as_bytes(), &mut out, 0, true);
    if !res.handled {
        return DnsDecision::Fallback;
    }
    match res.status {
        STATUS_OK => {
            if res.out_len == 0 {
                DnsDecision::Block
            } else {
                match std::str::from_utf8(&out[..res.out_len]) {
                    Ok(target) => DnsDecision::Redirect(target.to_string()),
                    Err(_) => DnsDecision::Fallback,
                }
            }
        }
        STATUS_PASSTHROUGH => DnsDecision::Passthrough,
        _ => DnsDecision::Fallback,
    }
}

#[cfg(test)]
pub fn query_netenv(ch: CommandChannel) -> Option<NetenvOverride> {
    let mut out = [0u8; NETENV_LEN];
    let res = ch.dispatch_into(0, OP_GET_NETENV, &[], &mut out, 0, true);
    if !res.handled || res.status != STATUS_OK {
        return None;
    }
    NetenvOverride::decode(&out[..res.out_len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_device_decodes_dns_decisions_and_netenv_override() {
        let t = crate::host::test::TestBus::new("", "");
        let (_, host) = t.plugin_with("net", &["net"], &[]);
        let ch = host.open(srs_plugin::ProvideHandle(1)).unwrap().command_channel("commands").unwrap();
        ch.on_command(|cmd| match cmd.opcode {
            OP_DNS_RESOLVE => {
                match cmd.data {
                    b"naominet.jp" => cmd.reply(b"10.0.0.5"),
                    b"blocked.loc" => {}
                    b"direct.example" => cmd.set_status(STATUS_PASSTHROUGH),
                    _ => cmd.set_status(STATUS_FALLBACK),
                }
                srs_plugin::Flow::Stop
            }
            OP_GET_NETENV => {
                cmd.reply(&[
                    192, 168, 50, 11, 192, 168, 50, 254, 192, 168, 50, 0, 1,
                    192, 168, 50, 255, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
                ]);
                srs_plugin::Flow::Stop
            }
            _ => srs_plugin::Flow::Continue,
        })
        .unwrap();

        assert_eq!(resolve(ch, "naominet.jp"), DnsDecision::Redirect("10.0.0.5".into()));
        assert_eq!(resolve(ch, "blocked.loc"), DnsDecision::Block);
        assert_eq!(resolve(ch, "direct.example"), DnsDecision::Passthrough);
        assert_eq!(resolve(ch, "other.test"), DnsDecision::Fallback);

        let ov = query_netenv(ch).unwrap();
        assert_eq!(ov.local_ip, Ipv4Addr::new(192, 168, 50, 11));
        assert_eq!(ov.router_ip, Ipv4Addr::new(192, 168, 50, 254));
        assert_eq!(ov.subnet, Ipv4Addr::new(192, 168, 50, 0));
        assert_eq!(ov.broadcast, Some(Ipv4Addr::new(192, 168, 50, 255)));
        assert_eq!(ov.mac, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    }
}