//! Built-in `dns` plugin: which server the names that SEGA's games look up lead to. It only knows
//! the names; it tells them through `srs` (`Srs::set_names`), as any plugin could.

use srs_plugin::{config, Ctx, Plugin, Result, Srs, Update};

/// The names of each kind of server.
const ROUTER: &[&str] = &["tenporouter.loc", "bbrouter.loc"];
const STARTUP: &[&str] = &[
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
];
const BILLING: &[&str] = &["ib.naominet.jp", "vo.anbzvarg.wc", "bl.sys-all.cn", "bl.sys-allnet.cn"];
const AIMEDB: &[&str] =
    &["aime.naominet.jp", "nvzr.anbzvarg.wc", "ai.sys-all.cn", "ai.sys-allnet.cn"];
/// These must not resolve, or the game considers the network broken.
const NOWHERE: &[&str] = &["mobirouter.loc", "dslrouter.loc"];

config! {
    #[name(en = "Servers", zh = "服务器", ja = "サーバー")]
    #[doc(
        en = "Where the game goes online. With enable = false, the game goes to the real servers.
              Takes effect when the game starts again.",
        zh = "游戏联网时连接的地方。enable = false 时游戏会连到真实的服务器。
              重新启动游戏后生效。",
        ja = "ゲームがオンラインで接続する先。enable = false にすると、ゲームは本物のサーバーにつなぎます。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Server", zh = "服务器", ja = "サーバー")]
        #[doc(
            en = "The address of the server for everything the game does online. Your server tells you what to put here.",
            zh = "游戏所有联网功能都连到这个地址。填你所用服务器提供的地址。",
            ja = "ゲームのオンライン機能すべての接続先。使うサーバーから案内されたアドレスを書きます。",
        )]
        default: String = "127.0.0.1",
        #[name(en = "Router", zh = "路由器", ja = "ルーター")]
        #[doc(
            en = "Only for tenporouter.loc. Empty for the server above.",
            zh = "仅用于 tenporouter.loc。留空则使用上面的服务器。",
            ja = "tenporouter.loc 専用。空欄なら上のサーバー。",
        )]
        #[advanced]
        router: String = "",
        #[name(en = "Startup", zh = "启动认证", ja = "起動時の認証")]
        #[doc(
            en = "Only for naominet.jp. Empty for the server above.",
            zh = "仅用于 naominet.jp。留空则使用上面的服务器。",
            ja = "naominet.jp 専用。空欄なら上のサーバー。",
        )]
        #[advanced]
        startup: String = "",
        #[name(en = "Billing", zh = "计费", ja = "課金")]
        #[doc(
            en = "Only for ib.naominet.jp. Empty for the server above.",
            zh = "仅用于 ib.naominet.jp。留空则使用上面的服务器。",
            ja = "ib.naominet.jp 専用。空欄なら上のサーバー。",
        )]
        #[advanced]
        billing: String = "",
        #[name(en = "Aime", zh = "Aime", ja = "Aime")]
        #[doc(
            en = "Only for aime.naominet.jp, where cards are looked up. Empty for the server above.",
            zh = "仅用于 aime.naominet.jp，也就是查询卡片的地方。留空则使用上面的服务器。",
            ja = "aime.naominet.jp（カードの照会先）専用。空欄なら上のサーバー。",
        )]
        #[advanced]
        aimedb: String = "",
    }
}

impl Settings {
    /// Where each name leads: `(name, server)`, with an empty server for nowhere.
    fn names(&self) -> Vec<(&'static str, String)> {
        // Like an unset one, an empty one means the server for everything.
        let server = |own: &str| match own.trim() {
            "" => self.default.trim().to_string(),
            own => own.to_string(),
        };
        let kinds = [
            (server(&self.router), ROUTER),
            (server(&self.startup), STARTUP),
            (server(&self.billing), BILLING),
            (server(&self.aimedb), AIMEDB),
            (String::new(), NOWHERE),
        ];
        let names = kinds
            .iter()
            .flat_map(|(server, names)| names.iter().map(|name| (*name, server.clone())));
        names.collect()
    }
}

pub struct Dns {
    srs: Srs,
}

impl Dns {
    fn tell(&self, settings: &Settings) -> Result<()> {
        let names = settings.names();
        let told: Vec<(&str, &str)> = names.iter().map(|(name, to)| (*name, to.as_str())).collect();
        self.srs.set_names(&told)
    }
}

impl Plugin for Dns {
    const NAME: &'static str = "dns";
    const FORMERLY: &'static [&'static str] = &["srs.dns"];
    type Config = Settings;
    type Uses = Srs;

    fn start(_ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let dns = Self { srs };
        dns.tell(&settings)?;
        Ok(dns)
    }

    /// The game has learned them as it started; the next one learns these.
    fn update(&mut self, _ctx: Ctx, settings: Settings) -> Result<Update> {
        self.tell(&settings)?;
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_leads_to_its_server_and_the_default_fills_in() {
        let settings = Settings {
            default: "my.server".into(),
            router: String::new(),
            startup: " ".into(),
            billing: "bill.server".into(),
            aimedb: String::new(),
        };
        let names = settings.names();
        let line = |name: &str| names.iter().find(|(n, _)| *n == name).map(|(_, to)| to.clone());
        assert_eq!(line("tenporouter.loc").as_deref(), Some("my.server"));
        assert_eq!(line("naominet.jp").as_deref(), Some("my.server"));
        assert_eq!(line("ib.naominet.jp").as_deref(), Some("bill.server"));
        assert_eq!(line("aime.naominet.jp").as_deref(), Some("my.server"));
        assert_eq!(line("*.amlog.sys-all.net").as_deref(), Some("my.server"));
        // Empty: the name does not resolve.
        assert_eq!(line("mobirouter.loc").as_deref(), Some(""));
        assert_eq!(names.len(), 2 + 13 + 4 + 4 + 2);
    }
}
