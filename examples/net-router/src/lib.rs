//! Example plugin for `Service("emulate.handler.net")`:
//! - Injects declarative DNS rules via `State("dns_rules")` (newline-separated `from=to` rules).
//! - Attaches to `Hook("dns_resolve")` for dynamic suffix blocking/redirection without replacing
//!   built-in `net`.
//! - Subscribes to `Event("net.dns.resolved")` to log DNS decisions.
//!
//! Settings in `srs.toml`:
//! ```toml
//! [plugin.net_router]
//! enable = true
//! rules = "naominet.jp=127.0.0.1;*.telemetry.example="
//! block_suffix = ".invalid"
//! log = false
//! ```

use srs_plugin::{Config, Flow, Registrar};

const STATUS_OK: u8 = 0;

srs_plugin::export!(register);

fn format_rules(raw: &str) -> String {
    let mut out = String::new();
    for item in raw.split([';', '\n']) {
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out
}

fn register(reg: &mut Registrar) {
    reg.name("net_router");
    let cfg = reg.uses_as::<Config>();
    let net = reg.uses("emulate.handler.net");

    reg.on_init(move |host| {
        let cfg = cfg.get(&host)?.plugin(host.name());
        let rules = cfg.string("rules", "");
        let block_suffix = cfg.string("block_suffix", "").to_ascii_lowercase();
        let log_events = cfg.bool("log", false);

        let net = net.get(&host)?;

    // 1. Declarative DNS rules via State("dns_rules")
    let formatted = format_rules(&rules);
    if !formatted.is_empty() {
        net.state("dns_rules")?.set(formatted.as_bytes());
    }

    // 2. Dynamic DNS hook ahead of built-in `net`'s default rule matcher
    if !block_suffix.is_empty() {
        net.hook("dns_resolve")?.attach(move |h| {
            let Ok(name) = std::str::from_utf8(h.data()) else {
                return Flow::Continue;
            };
            if name.to_ascii_lowercase().ends_with(&block_suffix) {
                // STATUS_OK + empty target = block resolution
                h.set(&[STATUS_OK]);
                Flow::Stop
            } else {
                Flow::Continue
            }
        })?;
    }

    // 3. Read-only DNS resolution broadcast
    if log_events {
        net.event("net.dns.resolved")?.subscribe(|payload| {
            if payload.len() >= 2 {
                let status = payload[0];
                let rest = &payload[1..];
                if let Some(sep) = rest.iter().position(|&b| b == 0) {
                    let host = String::from_utf8_lossy(&rest[..sep]);
                    let target = String::from_utf8_lossy(&rest[sep + 1..]);
                    eprintln!("net_router: dns status={status} {host} -> {target}");
                }
            }
        })?;
    }

        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_semicolon_separated_rules_as_lines() {
        let lines = format_rules(" a.example=127.0.0.1 ; ; *.ads.example= ");
        assert_eq!(lines, "a.example=127.0.0.1\n*.ads.example=\n");
    }
}
