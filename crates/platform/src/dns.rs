use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use winhook::dns::dns_hook_push;
use winhook::dprintf;

use crate::config::DnsConfig;

pub fn init(cfg: &DnsConfig) -> HRESULT {
    let hosts: [(&str, &[&str]); 5] = [
        (&cfg.router, &["tenporouter.loc", "bbrouter.loc"]),
        (
            &cfg.startup,
            &[
                "naominet.jp",
                "anbzvarg.wc",
                "op.auth.sys-all.net",
                "at.auth.sys-all.net",
                "at.sys-all.net",
                "sega-initiald.net",
                // AimePay
                "api-aime.am-all.net",
                // E-money
                "tasms-api-basis.thincacloud.com",
                "shop.tfps.thincacloud.com",
                // WAHLAP
                "at.sys-all.cn",
                "at.sys-allnet.cn",
                // Receives the logs stored in appdata
                "*.amlog.sys-all.net",
                "*.d-amlog.sys-all.net",
            ],
        ),
        (
            &cfg.billing,
            &["ib.naominet.jp", "vo.anbzvarg.wc", "bl.sys-all.cn", "bl.sys-allnet.cn"],
        ),
        (
            &cfg.aimedb,
            &["aime.naominet.jp", "nvzr.anbzvarg.wc", "ai.sys-all.cn", "ai.sys-allnet.cn"],
        ),
        // These must not resolve, or the game considers the network broken.
        ("", &["mobirouter.loc", "dslrouter.loc"]),
    ];
    for (target, names) in hosts {
        for name in names {
            dns_hook_push(name, Some(target));
        }
    }
    dprintf!("DNS: startup {}, aimedb {}\n", cfg.startup, cfg.aimedb);
    S_OK
}
