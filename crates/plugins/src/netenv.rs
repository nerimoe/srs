//! Built-in `netenv` plugin: the network of a shop, which the game believes to be in. It writes
//! the addresses to the state `netenv` of `net`, like any other plugin could; the game reads them
//! once, as it starts. Without them, the game sees the network of this PC.

use std::net::Ipv4Addr;

use std::sync::{Arc, Mutex};

use srs_plugin::{config, Ctx, Plugin, Result, State, Update};
use srs_sega::Net;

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
    /// As the state `netenv` of `net` has it: local, router and subnet IP, whether there is a
    /// broadcast IP, the broadcast IP, the MAC. `keychip` is the network that the keychip has.
    fn netenv(&self, keychip: Option<Ipv4Addr>) -> [u8; 23] {
        let subnet: Ipv4Addr = self.subnet.trim().parse().ok().or(keychip).unwrap_or(SUBNET);
        let [a, b, c, _] = subnet.octets();
        let broadcast: Ipv4Addr = self.broadcast.trim().parse().unwrap_or(Ipv4Addr::BROADCAST);
        let mut out = [0u8; 23];
        out[0..4].copy_from_slice(&[a, b, c, self.addr_suffix]);
        out[4..8].copy_from_slice(&[a, b, c, self.router_suffix]);
        out[8..12].copy_from_slice(&subnet.octets());
        out[12] = self.redirect_broadcast.into();
        out[13..17].copy_from_slice(&broadcast.octets());
        out[17..23].copy_from_slice(&parse_mac(self.mac_addr.trim()).unwrap_or(MAC));
        out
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
    netenv: State,
}

impl Shared {
    fn change(&self, change: impl FnOnce(&mut Known)) {
        let mut known = self.known.lock().unwrap();
        change(&mut known);
        if let Some(settings) = &known.settings {
            self.netenv.set(&settings.netenv(known.keychip));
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
    type Uses = Net;

    fn start(ctx: Ctx, settings: Settings, net: Net) -> Result<Self> {
        let shared = Shared { known: Arc::default(), netenv: net.state("netenv")? };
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

    /// The game has read them as it started; the next one reads these.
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
        let env = settings().netenv(None);
        assert_eq!(env[0..4], [192, 168, 100, 11]);
        assert_eq!(env[4..8], [192, 168, 100, 254]);
        assert_eq!(env[8..12], [192, 168, 100, 0]);
        assert_eq!(env[12], 1);
        assert_eq!(env[13..17], [255, 255, 255, 255]);
        assert_eq!(env[17..23], MAC);
        // The network of the keychip, unless there is one of its own.
        assert_eq!(settings().netenv(Some(Ipv4Addr::new(10, 9, 9, 0)))[0..4], [10, 9, 9, 11]);

        let own = Settings {
            subnet: "10.1.2.0".into(),
            addr_suffix: 12,
            mac_addr: "aa:bb:cc:dd:ee:ff".into(),
            redirect_broadcast: false,
            broadcast: "10.0.0.255".into(),
            ..settings()
        };
        let env = own.netenv(Some(Ipv4Addr::new(10, 9, 9, 0)));
        assert_eq!(env[0..4], [10, 1, 2, 12]);
        assert_eq!(env[8..12], [10, 1, 2, 0]);
        assert_eq!(env[12], 0);
        assert_eq!(env[13..17], [10, 0, 0, 255]);
        assert_eq!(env[17..23], [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
    }
}
