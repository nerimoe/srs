//! Shows the lights of the buttons on an LED strip that runs WLED (<https://kno.wled.ge>).
//! Settings apply at once, without the strip going dark in between.
//!
//! Only works if the process that drives the LED boards is hooked. With `game_hook = false`, which
//! is what maimai DX needs for now, that is not the case.
//!
//! ```toml
//! [wled_lights]
//! address = "192.168.1.30"
//!
//! [wled_p2]              # a second strip for the second player
//! use = "wled_lights"
//! address = "192.168.1.31"
//! board = 1
//! ```

use std::net::UdpSocket;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use srs_plugin::builtin::Led15070;
use srs_plugin::{config, export, Ctx, Error, Plugin, Result, Update};

/// WLED goes back to its own effects if it does not hear from us for this many seconds.
const TIMEOUT: u8 = 2;
const PORT: u16 = 21324;
/// What fits into a packet
const MAX_LEDS: usize = 490;

config! {
    #[name(en = "WLED strip", zh = "WLED 灯带", ja = "WLED テープ")]
    #[doc(
        en = "Shows the button lights on an LED strip with WLED.",
        zh = "在使用 WLED 的灯带上显示按键灯。",
        ja = "WLED の LED テープにボタンのライトを表示します。",
    )]
    struct Settings {
        #[name(en = "Address", zh = "地址", ja = "アドレス")]
        #[doc(en = "Of the WLED controller.", zh = "WLED 控制器的地址。", ja = "WLED コントローラーのアドレス。")]
        address: String = "",
        #[name(en = "LEDs", zh = "灯珠数", ja = "LED の数")]
        #[doc(en = "On the strip.", zh = "灯带上的灯珠数量。", ja = "テープ上の LED の数。")]
        leds: usize = 60,
        #[name(en = "Light board", zh = "灯光板", ja = "ライトボード")]
        #[doc(
            en = "0 for the first player, 1 for the second.",
            zh = "0 为 1P，1 为 2P。",
            ja = "0 が 1P、1 が 2P。",
        )]
        board: u8 = 0,
        #[name(en = "Lights", zh = "灯光", ja = "ライト")]
        #[doc(
            en = "Lights of that board, spread evenly over the strip.",
            zh = "该灯光板上的哪些灯，平均分布在灯带上。",
            ja = "そのボードのどのライトか。テープに均等に並べます。",
        )]
        lights: Vec<usize> = [0, 1, 2, 3, 4, 5, 6, 7],
        #[name(en = "Brightness", zh = "亮度", ja = "明るさ")]
        #[doc(en = "In percent.", zh = "百分比。", ja = "パーセント。")]
        brightness: u32 = 100,
        #[name(en = "Reverse", zh = "反向", ja = "逆向き")]
        #[doc(en = "From the other end of the strip.", zh = "从灯带的另一端开始。", ja = "テープの反対側から。")]
        reverse: bool = false,
    }
}

type Rgb = [u8; 3];

#[derive(Clone, Copy)]
struct Light {
    from: Rgb,
    to: Rgb,
    since: Instant,
    fade: Duration,
}

impl Light {
    fn at(&self, now: Instant) -> Rgb {
        let passed = now.saturating_duration_since(self.since).as_secs_f32();
        let part = match self.fade.as_secs_f32() {
            0.0 => 1.0,
            fade => (passed / fade).min(1.0),
        };
        std::array::from_fn(|i| {
            let (from, to) = (self.from[i] as f32, self.to[i] as f32);
            (from + (to - from) * part).round() as u8
        })
    }

    fn change(&mut self, to: Rgb, speed: u8, now: Instant) {
        // The board counts up to 4095 in steps of `speed`, every 8 ms.
        let fade = match speed {
            0 => Duration::ZERO,
            speed => Duration::from_millis(4095 / speed as u64 * 8),
        };
        *self = Light { from: self.at(now), to, since: now, fade };
    }
}

struct Strip {
    config: Settings,
    lights: [Light; 32],
}

impl Strip {
    fn new(config: Settings) -> Self {
        let dark = Light { from: [0; 3], to: [0; 3], since: Instant::now(), fade: Duration::ZERO };
        Self { config, lights: [dark; 32] }
    }

    /// Color of every LED on the strip
    fn colors(&self, now: Instant) -> Vec<Rgb> {
        let Settings { leds, lights, brightness, reverse, .. } = &self.config;
        let leds = (*leds).min(MAX_LEDS);
        let color = |i: usize| {
            let light = lights.get(i * lights.len() / leds).and_then(|&n| self.lights.get(n));
            let color = light.map_or([0; 3], |light| light.at(now));
            color.map(|c| (c as u32 * brightness.min(&100) / 100) as u8)
        };
        let mut colors: Vec<_> = (0..leds).map(color).collect();
        if *reverse {
            colors.reverse();
        }
        colors
    }
}

/// Protocol DRGB: 2, seconds until WLED takes over again, colors
fn packet(timeout: u8, colors: &[Rgb]) -> Vec<u8> {
    [&[2, timeout], colors.as_flattened()].concat()
}

struct WledLights(Arc<Mutex<Strip>>);
export!(WledLights);

impl Plugin for WledLights {
    const NAME: &'static str = "wled_lights";
    type Config = Settings;
    type Uses = Led15070;

    fn start(ctx: Ctx, config: Settings, board: Led15070) -> Result<Self> {
        if config.address.is_empty() {
            return Err(Error("no address in srs.toml".into()));
        }
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.connect((config.address.as_str(), PORT))?;

        let strip = Arc::new(Mutex::new(Strip::new(config)));
        let lights = strip.clone();
        board.on_gs_updated(move |board, leds| {
            let mut strip = lights.lock().unwrap();
            if board == strip.config.board {
                let now = Instant::now();
                for (light, &[r, g, b, speed]) in strip.lights.iter_mut().zip(leds) {
                    light.change([r, g, b], speed, now);
                }
            }
        })?;

        let lights = strip.clone();
        ctx.spawn("send", move |stop| {
            let (mut last, mut sent) = (Vec::new(), Instant::now());
            while stop.sleep(Duration::from_millis(20)) {
                let colors = lights.lock().unwrap().colors(Instant::now());
                if colors != last || sent.elapsed() > Duration::from_millis(500) {
                    // Nothing to be done if it is unreachable, except to try again.
                    let _ = socket.send(&packet(TIMEOUT, &colors));
                    (last, sent) = (colors, Instant::now());
                }
            }
            // Zero gives the strip back at once.
            let _ = socket.send(&packet(0, &[]));
        })?;
        Ok(Self(strip))
    }

    fn update(&mut self, _: Ctx, config: Settings) -> Result<Update> {
        let mut strip = self.0.lock().unwrap();
        if config.address != strip.config.address {
            return Ok(Update::Restart);
        }
        strip.config = config;
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(leds: usize, lights: Vec<usize>, brightness: u32, reverse: bool) -> Strip {
        Strip::new(Settings { address: String::new(), leds, board: 0, lights, brightness, reverse })
    }

    #[test]
    fn lights_are_spread_over_the_strip() {
        let mut s = strip(4, vec![1, 0], 50, false);
        let now = Instant::now();
        s.lights[0].change([200, 0, 0], 0, now);
        s.lights[1].change([0, 100, 0], 0, now);
        assert_eq!(s.colors(now), [[0, 50, 0], [0, 50, 0], [100, 0, 0], [100, 0, 0]]);
        s.config.reverse = true;
        assert_eq!(s.colors(now)[0], [100, 0, 0]);
        assert!(strip(0, vec![], 100, false).colors(now).is_empty());
        assert_eq!(strip(1, vec![99], 100, false).colors(now), [[0; 3]]);
    }

    #[test]
    fn fades_start_from_what_is_visible() {
        let now = Instant::now();
        let mut light = strip(1, vec![0], 100, false).lights[0];
        light.change([100, 0, 0], 1, now);
        let half = now + Duration::from_millis(4095 * 4);
        assert_eq!(light.at(half), [50, 0, 0]);
        light.change([50, 100, 0], 0, half);
        assert_eq!(light.at(half), [50, 100, 0]);
    }
}
