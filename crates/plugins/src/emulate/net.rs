//! Built-in `net` service: lets plugins inject/override DNS rules, hook dynamic DNS resolution,
//! customize virtual LAN parameters, or replace the entire `net` service via `provides: ["net"]`.

use srs_plugin::command::Handlers;
use srs_plugin::{Ctx, Export, Flow, Hook, MergeMode, Result, State};
use srs_sega as builtin;

use super::Emulator;

const OP_DNS_RESOLVE: u32 = 0x01;
const OP_GET_NETENV: u32 = 0x02;

const STATUS_OK: u32 = 0;
const STATUS_PASSTHROUGH: u32 = 1;
/// There is no shop network to pretend.
const STATUS_NONE: u32 = 2;

const NETENV_LEN: usize = 23;

/// Matches `host` (ASCII-lowercased) against newline-delimited `from=to` rules.
/// - `from=target` => `Some((STATUS_OK, target))` (redirect)
/// - `from=`       => `Some((STATUS_OK, ""))` (block)
/// - `from=*`      => `Some((STATUS_PASSTHROUGH, ""))` (explicit passthrough)
fn match_rules_text<'a>(host_lower: &str, text: &'a str) -> Option<(u8, &'a str)> {
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((from, to)) = line.split_once('=') else {
            continue;
        };
        let from = from.trim();
        let to = to.trim();
        let matched = if let Some(suffix) = from.strip_prefix('*') {
            host_lower.ends_with(&suffix.to_ascii_lowercase())
        } else {
            host_lower.eq_ignore_ascii_case(from)
        };
        if matched {
            if to == "*" {
                return Some((STATUS_PASSTHROUGH as u8, ""));
            }
            return Some((STATUS_OK as u8, to));
        }
    }
    None
}

fn emit_dns_event(st: &State, status: u8, host: &[u8], target: &[u8]) {
    if !st.has_subscribers() {
        return;
    }
    let mut payload = Vec::with_capacity(2 + host.len() + target.len());
    payload.push(status);
    payload.extend_from_slice(host);
    payload.push(0);
    payload.extend_from_slice(target);
    st.set(&payload);
}

pub struct Net;

impl Emulator for Net {
    const NAME: &'static str = "net";
    const PLUGIN: &'static str = "emulate.net";
    type Device = builtin::Net;
    type Config = ();

    fn init(_ctx: Ctx, commands: Handlers, svc: Export, (): ()) -> Result<()> {
        let dns_rules: State = svc.state("dns_rules", MergeMode::Highest)?;
        let netenv_state: State = svc.state("netenv", MergeMode::Highest)?;
        let dns_resolve_hook: Hook = svc.hook("dns_resolve")?;
        let get_netenv_hook: Hook = svc.hook("get_netenv")?;
        let dns_resolved_ev: State = svc.state("net.dns.resolved", MergeMode::Latest)?;
        let netenv_queried_ev: State = svc.state("net.netenv.queried", MergeMode::Latest)?;

        // Default DNS resolver (tail of `dns_resolve` hook): checks multi-source `State("dns_rules")`
        // in priority order (last-loaded plugin first).
        dns_resolve_hook.attach(move |h| {
            let Ok(host_str) = std::str::from_utf8(h.data()) else {
                return Flow::Continue;
            };
            let host_lower = host_str.to_ascii_lowercase();
            let mut hit: Option<(u8, String)> = None;
            dns_rules.sources(|s| {
                if hit.is_some() {
                    return;
                }
                if let Ok(text) = std::str::from_utf8(s.data) {
                    if let Some((status, target)) = match_rules_text(&host_lower, text) {
                        hit = Some((status, target.to_string()));
                    }
                }
            });
            if let Some((status, target)) = hit {
                let mut out = Vec::with_capacity(1 + target.len());
                out.push(status);
                out.extend_from_slice(target.as_bytes());
                h.set(&out);
                Flow::Stop
            } else {
                Flow::Continue
            }
        })?;

        // Default netenv provider (tail of `get_netenv` hook): returns the highest-priority valid
        // 23-byte entry from `State("netenv")`.
        get_netenv_hook.attach(move |h| {
            let mut found: Option<[u8; NETENV_LEN]> = None;
            netenv_state.sources(|s| {
                if found.is_none() {
                    if let Ok(arr) = <[u8; NETENV_LEN]>::try_from(s.data) {
                        found = Some(arr);
                    }
                }
            });
            if let Some(arr) = found {
                h.set(&arr);
                Flow::Stop
            } else {
                Flow::Continue
            }
        })?;

        commands.on_command(move |cmd| match cmd.opcode {
            OP_DNS_RESOLVE => {
                let (outcome, data) = dns_resolve_hook.run(cmd.data);
                if outcome.stopped_by.is_some() && !data.is_empty() {
                    let status = data[0] as u32;
                    let target = &data[1..];
                    cmd.set_status(status);
                    if status == STATUS_OK && !target.is_empty() {
                        cmd.reply(target);
                    }
                    emit_dns_event(&dns_resolved_ev, data[0], cmd.data, target);
                } else {
                    cmd.set_status(STATUS_PASSTHROUGH);
                    emit_dns_event(&dns_resolved_ev, STATUS_PASSTHROUGH as u8, cmd.data, &[]);
                }
                Flow::Stop
            }
            OP_GET_NETENV => {
                let (outcome, data) = get_netenv_hook.run(&[]);
                if outcome.stopped_by.is_some() && data.len() == NETENV_LEN {
                    cmd.set_status(STATUS_OK);
                    cmd.reply(&data);
                    if netenv_queried_ev.has_subscribers() {
                        netenv_queried_ev.set(&data);
                    }
                } else {
                    cmd.set_status(STATUS_NONE);
                }
                Flow::Stop
            }
            _ => Flow::Continue,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::super::net_wire::{query_netenv, resolve};
    use srs_plugin::Flow;
    use winhook::dns::DnsDecision;

    use crate::emulate::test::Rig;

    #[test]
    fn dns_rules_state_hook_and_broadcasts_compose_cleanly() {
        let rig = Rig::new("net", "", "SDEZ", |ch| ch);
        let net = rig.service("net");
        let events = rig.record("net", &["net.dns.resolved", "net.netenv.queried"]);

        // Without any rules, names are left alone.
        assert_eq!(resolve(&rig.device, "naominet.jp"), DnsDecision::Passthrough);

        // Simple State("dns_rules"): redirect, wildcard block, explicit passthrough.
        let rules = net.state("dns_rules").unwrap();
        rules.set(b"naominet.jp=10.0.0.5\n*.blocked.loc=\ndirect.test=*\n");

        assert_eq!(resolve(&rig.device, "naominet.jp"), DnsDecision::Redirect("10.0.0.5".into()));
        assert_eq!(resolve(&rig.device, "foo.blocked.loc"), DnsDecision::Block);
        assert_eq!(resolve(&rig.device, "direct.test"), DnsDecision::Passthrough);

        // Dynamic Hook("dns_resolve") overrides State("dns_rules") for a specific host while
        // letting other hosts fall through to State("dns_rules").
        net.on_hook("dns_resolve", |h| {
            if h.data() == b"naominet.jp" {
                let mut out = vec![0u8];
                out.extend_from_slice(b"192.168.1.99");
                h.set(&out);
                Flow::Stop
            } else {
                Flow::Continue
            }
        })
        .unwrap();

        assert_eq!(
            resolve(&rig.device, "naominet.jp"),
            DnsDecision::Redirect("192.168.1.99".into())
        );
        assert_eq!(resolve(&rig.device, "foo.blocked.loc"), DnsDecision::Block);

        // Simple State("netenv") overrides virtual LAN parameters.
        let netenv = net.state("netenv").unwrap();
        let mut raw_env = [0u8; 23];
        raw_env[0..4].copy_from_slice(&[10, 0, 1, 11]);
        raw_env[4..8].copy_from_slice(&[10, 0, 1, 254]);
        raw_env[8..12].copy_from_slice(&[10, 0, 1, 0]);
        raw_env[12] = 1;
        raw_env[13..17].copy_from_slice(&[10, 0, 1, 255]);
        raw_env[17..23].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        netenv.set(&raw_env);

        let ov = query_netenv(&rig.device).unwrap();
        assert_eq!(ov.local_ip, Ipv4Addr::new(10, 0, 1, 11));
        assert_eq!(ov.router_ip, Ipv4Addr::new(10, 0, 1, 254));
        assert_eq!(ov.broadcast, Some(Ipv4Addr::new(10, 0, 1, 255)));

        let log = rig.recorded(&events);
        assert!(log.iter().any(|(name, _)| name == "net.dns.resolved"));
        assert!(log.iter().any(|(name, data)| name == "net.netenv.queried" && data == &raw_env));
    }
}
