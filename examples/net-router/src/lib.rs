//! Example plugin for `Service("net")`:
//! - Injects declarative DNS rules via `State("dns_rules")` (newline-separated `from=to` rules).
//! - Attaches to `Hook("dns_resolve")` for dynamic suffix blocking/redirection without replacing
//!   built-in `net`.
//! - Subscribes to `Event("net.dns.resolved")` to log DNS decisions.

use srs_plugin::builtin::Net;
use srs_plugin::{config, export, Flow, Host, Plugin, Result};

const STATUS_OK: u8 = 0;

config! {
    struct Settings {
        /// `from=to`, separated by semicolons
        rules: String = "",
        /// Names that end with this do not exist, unless empty
        block_suffix: String = "",
        log: bool = false,
    }
}

struct NetRouter;
export!(NetRouter);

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

impl Plugin for NetRouter {
    const NAME: &'static str = "net_router";
    type Config = Settings;
    type Uses = Net;

    fn start(host: &Host, config: Settings, net: Net) -> Result<Self> {
        let host = *host;
        let block_suffix = config.block_suffix.to_ascii_lowercase();

        // 1. Declarative DNS rules via State("dns_rules")
        let formatted = format_rules(&config.rules);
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
        if config.log {
            net.event("net.dns.resolved")?.subscribe(move |payload| {
                if payload.len() >= 2 {
                    let status = payload[0];
                    let rest = &payload[1..];
                    if let Some(sep) = rest.iter().position(|&b| b == 0) {
                        let name = String::from_utf8_lossy(&rest[..sep]);
                        let target = String::from_utf8_lossy(&rest[sep + 1..]);
                        host.log(format!("dns status={status} {name} -> {target}"));
                    }
                }
            })?;
        }

        Ok(Self)
    }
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
