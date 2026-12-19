//! Example plugin that sends names the game looks up to other servers: `Srs::set_names`.
//! The game learns them when it starts.

use srs_plugin::{config, export, Ctx, Plugin, Result, Srs, Update};

config! {
    #[name(en = "Server routing", zh = "服务器转向", ja = "サーバーの振り分け")]
    #[doc(
        en = "Sends the game to other servers by name. Takes effect when the game starts again.",
        zh = "按域名把游戏引向其他服务器。重新启动游戏后生效。",
        ja = "名前ごとにゲームを別のサーバーへ向けます。ゲームの再起動後に反映されます。",
    )]
    struct Settings {
        #[name(en = "Rules", zh = "规则", ja = "ルール")]
        #[doc(
            en = "from=to, separated by semicolons, e.g. naominet.jp=192.168.1.2. Nothing after the = for a name that must not exist; *.example for every name that ends so.",
            zh = "原域名=目标，以分号分隔，例如 naominet.jp=192.168.1.2。= 后面留空表示该域名不存在；*.example 表示所有以此结尾的域名。",
            ja = "元=先 をセミコロンで区切ります。例：naominet.jp=192.168.1.2。= の後を空にするとその名前は存在しなくなります。*.example はそれで終わるすべての名前です。",
        )]
        rules: String = "",
    }
}

struct NetRouter {
    srs: Srs,
}
export!(NetRouter);

/// `(name, server)` of each rule.
fn names(raw: &str) -> Vec<(&str, &str)> {
    let rules = raw.split([';', '\n']).map(str::trim).filter(|rule| !rule.is_empty());
    rules
        .filter_map(|rule| rule.split_once('='))
        .map(|(name, to)| (name.trim(), to.trim()))
        .collect()
}

impl Plugin for NetRouter {
    const NAME: &'static str = "net_router";
    type Config = Settings;
    type Uses = Srs;

    fn start(_ctx: Ctx, config: Settings, srs: Srs) -> Result<Self> {
        srs.set_names(&names(&config.rules))?;
        Ok(Self { srs })
    }

    fn update(&mut self, _ctx: Ctx, config: Settings) -> Result<Update> {
        self.srs.set_names(&names(&config.rules))?;
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_separated_by_semicolons_are_names_and_their_servers() {
        let names = names(" a.example=127.0.0.1 ; ; *.ads.example= ");
        assert_eq!(names, [("a.example", "127.0.0.1"), ("*.ads.example", "")]);
    }
}
