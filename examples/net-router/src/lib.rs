//! Example plugin for `Service("net")`:
//! - Injects declarative DNS rules via `State("dns_rules")` (newline-separated `from=to` rules).
//! - Attaches to `Hook("dns_resolve")` for dynamic suffix blocking/redirection without replacing
//!   built-in `net`.
//! - Subscribes to `State("net.dns.resolved")` to log DNS decisions.

use srs_plugin::builtin::Net;
use srs_plugin::{config, export, Ctx, Flow, Plugin, Result};

const STATUS_OK: u8 = 0;

config! {
    #[name(en = "Server routing", zh = "服务器转向", ja = "サーバーの振り分け")]
    #[doc(
        en = "Sends the game to other servers by name.",
        zh = "按域名把游戏引向其他服务器。",
        ja = "名前ごとにゲームを別のサーバーへ向けます。",
    )]
    struct Settings {
        #[name(en = "Rules", zh = "规则", ja = "ルール")]
        #[doc(
            en = "from=to, separated by semicolons, e.g. naominet.jp=192.168.1.2",
            zh = "原域名=目标，以分号分隔，例如 naominet.jp=192.168.1.2",
            ja = "元=先 をセミコロンで区切ります。例：naominet.jp=192.168.1.2",
        )]
        rules: String = "",
        #[name(en = "Blocked ending", zh = "屏蔽的后缀", ja = "ブロックする末尾")]
        #[doc(
            en = "Names that end with this do not exist for the game. Empty for none.",
            zh = "以此结尾的域名对游戏来说不存在。留空则不屏蔽。",
            ja = "これで終わる名前はゲームから見えなくなります。空欄ならなし。",
        )]
        block_suffix: String = "",
        #[name(en = "Log", zh = "记录日志", ja = "ログ")]
        #[doc(en = "Logs every name the game looks up.", zh = "记录游戏查询的每个域名。", ja = "ゲームが問い合わせた名前をすべて記録します。")]
        log: bool = false,
    }
}

struct NetRouter {
    #[allow(dead_code)]
    rules: Option<srs_plugin::State>,
}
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

    fn start(ctx: Ctx, config: Settings, net: Net) -> Result<Self> {
        let block_suffix = config.block_suffix.to_ascii_lowercase();

        // 1. Declarative DNS rules via State("dns_rules")
        let formatted = format_rules(&config.rules);
        let rules = if !formatted.is_empty() {
            let st = net.state_as("dns_rules", "net_router")?;
            st.set(formatted.as_bytes());
            Some(st)
        } else {
            None
        };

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
            net.state("net.dns.resolved")?.subscribe(false, move |u| {
                let Some(payload) = u.data else { return };
                if payload.len() >= 2 {
                    let status = payload[0];
                    let rest = &payload[1..];
                    if let Some(sep) = rest.iter().position(|&b| b == 0) {
                        let name = String::from_utf8_lossy(&rest[..sep]);
                        let target = String::from_utf8_lossy(&rest[sep + 1..]);
                        ctx.log(format!("dns status={status} {name} -> {target}"));
                    }
                }
            })?;
        }

        Ok(Self { rules })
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
