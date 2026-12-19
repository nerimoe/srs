//! Built-in `netenv` plugin: the network of a shop, which the game believes to be in. It tells
//! the addresses through `srs` (`Srs::set_network`), as any plugin could; the game learns them
//! once, as it starts. Without them, the game sees the network of this PC.

use std::net::Ipv4Addr;

use std::sync::{Arc, Mutex};

use srs_plugin::srs::Network;
use srs_plugin::{config, Ctx, Plugin, Result, Srs, Update};

use crate::keychip::SUBNET;

const MAC: [u8; 6] = [1, 2, 3, 4, 5, 6];

config! {
    #[name(en = "Network of the shop", zh = "店内网络", ja = "店内ネットワーク")]
    #[doc(
        en = "Makes the game believe that it is in the network of a shop. Without it, most games report a network error. With enable = false, the game sees the actual network of this PC.
              Takes effect when the game starts again.",
        zh = "让游戏以为自己接在店铺的局域网里。没有它，多数游戏会报网络错误。enable = false 时游戏看到的是这台电脑真实的网络。
              重新启动游戏后生效。",
        ja = "ゲームに店舗のネットワークにいると思わせます。これがないと多くのゲームはネットワークエラーになります。enable = false にすると、ゲームはこの PC の実際のネットワークを見ます。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Network", zh = "网段", ja = "ネットワーク")]
        #[doc(
            en = "Empty for that of [keychip], which is where to set it. Only for a real keychip, which srs cannot ask: the network that it has.",
            zh = "留空则使用 [keychip] 的 subnet，平时在那里设置即可。只有用真实 keychip 时才需要填，因为 srs 读不到它里面的网段。",
            ja = "空欄なら [keychip] の subnet（通常はそちらで設定します）。本物のキーチップを使うときだけ、srs には読めないそのネットワークをここに書きます。",
        )]
        #[advanced]
        subnet: String = "",
        #[name(en = "Number of this cabinet", zh = "本机编号", ja = "この筐体の番号")]
        #[doc(
            en = "The last part of its address, e.g. 11 for 192.168.100.11. Different for each cabinet that plays together.",
            zh = "本机地址的最后一段，例如 11 即 192.168.100.11。一起联机的每台机器都要不同。",
            ja = "アドレスの最後の部分。例えば 11 なら 192.168.100.11。一緒に遊ぶ筐体ごとに変えます。",
        )]
        addr_suffix: u8 = 11,
        #[name(en = "Number of the router", zh = "路由器编号", ja = "ルーターの番号")]
        #[doc(
            en = "The last part of the address of the router of the shop.",
            zh = "店内路由器地址的最后一段。",
            ja = "店舗のルーターのアドレスの最後の部分。",
        )]
        #[advanced]
        router_suffix: u8 = 254,
        #[name(en = "MAC address", zh = "MAC 地址", ja = "MAC アドレス")]
        #[doc(
            en = "Such as 01:02:03:04:05:06, which it is when empty.",
            zh = "形如 01:02:03:04:05:06，留空时就是这个。",
            ja = "01:02:03:04:05:06 のような形式。空欄ならこの値です。",
        )]
        #[advanced]
        mac_addr: String = "",
        #[name(en = "Pass on broadcasts", zh = "转发广播", ja = "ブロードキャストを転送")]
        #[doc(
            en = "Sends what the game says to every cabinet of the shop to the broadcast address below, so that cabinets on your network find each other.",
            zh = "把游戏发给店内所有机台的消息转发到下面的广播地址，让你网络里的机台能互相找到。",
            ja = "ゲームが店内の全筐体に送るものを下のブロードキャストアドレスへ送り、ネットワーク内の筐体が互いを見つけられるようにします。",
        )]
        #[advanced]
        redirect_broadcast: bool = true,
        #[name(en = "Broadcast address", zh = "广播地址", ja = "ブロードキャストアドレス")]
        #[doc(
            en = "Empty for 255.255.255.255, which reaches every PC of your network.",
            zh = "留空则为 255.255.255.255，即你网络里的所有电脑。",
            ja = "空欄なら 255.255.255.255（ネットワーク内のすべての PC）。",
        )]
        #[advanced]
        broadcast: String = "",
    }
}

fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let bytes: Option<Vec<u8>> =
        text.split(':').map(|part| u8::from_str_radix(part, 16).ok()).collect();
    bytes?.try_into().ok()
}

impl Settings {
    /// The network of the shop. `keychip` is the network that the keychip has.
    fn network(&self, keychip: Option<Ipv4Addr>) -> Network {
        let subnet: Ipv4Addr = self.subnet.trim().parse().ok().or(keychip).unwrap_or(SUBNET);
        let [a, b, c, _] = subnet.octets();
        let broadcast: Ipv4Addr = self.broadcast.trim().parse().unwrap_or(Ipv4Addr::BROADCAST);
        Network {
            local: Ipv4Addr::new(a, b, c, self.addr_suffix),
            router: Ipv4Addr::new(a, b, c, self.router_suffix),
            subnet,
            broadcast: self.redirect_broadcast.then_some(broadcast),
            mac: parse_mac(self.mac_addr.trim()).unwrap_or(MAC),
        }
    }
}

/// What the plugin goes by: its settings, and the network of the keychip while there is one.
#[derive(Default)]
struct Known {
    settings: Option<Settings>,
    keychip: Option<Ipv4Addr>,
}

#[derive(Clone)]
struct Shared {
    known: Arc<Mutex<Known>>,
    srs: Srs,
    ctx: Ctx,
}

impl Shared {
    fn change(&self, change: impl FnOnce(&mut Known)) {
        let mut known = self.known.lock().unwrap();
        change(&mut known);
        if let Some(settings) = &known.settings {
            if let Err(why) = self.srs.set_network(Some(&settings.network(known.keychip))) {
                self.ctx.log(format!("ERROR: {}", why.0));
            }
        }
    }
}

/// Forgets the network of the keychip when the keychip is gone.
struct Keychip(Shared);

impl Drop for Keychip {
    fn drop(&mut self) {
        self.0.change(|known| known.keychip = None);
    }
}

pub struct Netenv(Shared);

impl Plugin for Netenv {
    const NAME: &'static str = "netenv";
    const FORMERLY: &'static [&'static str] = &["srs.netenv"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let shared = Shared { known: Arc::default(), srs, ctx };
        shared.change(|known| known.settings = Some(settings));
        let with = shared.clone();
        ctx.when_service("keychip", move |_, keychip| {
            let shared = with.clone();
            keychip.state("subnet")?.subscribe(true, move |u| {
                let subnet = u.data.and_then(|d| <[u8; 4]>::try_from(d).ok()).map(Ipv4Addr::from);
                shared.change(|known| known.keychip = subnet);
            })?;
            Ok(Keychip(with.clone()))
        })?;
        Ok(Self(shared))
    }

    /// The game has learned them as it started; the next one learns these.
    fn update(&mut self, _ctx: Ctx, settings: Settings) -> Result<Update> {
        self.0.change(|known| known.settings = Some(settings));
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            subnet: String::new(),
            addr_suffix: 11,
            router_suffix: 254,
            mac_addr: String::new(),
            redirect_broadcast: true,
            broadcast: String::new(),
        }
    }

    #[test]
    fn the_addresses_are_those_of_the_shop_network() {
        let env = settings().network(None);
        assert_eq!(env.local, Ipv4Addr::new(192, 168, 100, 11));
        assert_eq!(env.router, Ipv4Addr::new(192, 168, 100, 254));
        assert_eq!(env.subnet, Ipv4Addr::new(192, 168, 100, 0));
        assert_eq!(env.broadcast, Some(Ipv4Addr::BROADCAST));
        assert_eq!(env.mac, MAC);
        // The network of the keychip, unless there is one of its own.
        let keychip = Some(Ipv4Addr::new(10, 9, 9, 0));
        assert_eq!(settings().network(keychip).local, Ipv4Addr::new(10, 9, 9, 11));

        let own = Settings {
            subnet: "10.1.2.0".into(),
            addr_suffix: 12,
            mac_addr: "aa:bb:cc:dd:ee:ff".into(),
            redirect_broadcast: false,
            broadcast: "10.0.0.255".into(),
            ..settings()
        };
        let env = own.network(keychip);
        assert_eq!(env.local, Ipv4Addr::new(10, 1, 2, 12));
        assert_eq!(env.subnet, Ipv4Addr::new(10, 1, 2, 0));
        assert_eq!(env.broadcast, None);
        assert_eq!(env.mac, [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        assert_eq!(
            env.lines(),
            "local 10.1.2.12\nrouter 10.1.2.254\nsubnet 10.1.2.0\nmac aa:bb:cc:dd:ee:ff"
        );
    }
}
