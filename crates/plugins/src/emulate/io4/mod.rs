use srs_plugin::Flow;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;

use srs_plugin::builtin;
use srs_plugin::command::Handlers;
use srs_plugin::settings::{Config, Section, Setting, Value};
use srs_plugin::{config, Ctx, Event, Export, Hook, Request, Result, State};

use super::keys::Key;
use super::Emulator;

const IOCTL_HID_GET_MANUFACTURER_STRING: u32 = (0x0B << 16) | (110 << 2) | 2;
const IOCTL_HID_GET_PRODUCT_STRING: u32 = (0x0B << 16) | (111 << 2) | 2;
/// See [`builtin::Io4::POLL`].
const OP_POLL: u32 = builtin::Io4::POLL;

const MANUFACTURER: &str = "SEGA";
const PRODUCT: &str = concat!(
    "I/O CONTROL BD;",
    "15257;",
    "01;",
    "90;",
    "1831;",
    "6679A;",
    "00;",
    "GOUT=14_",
    "ADIN=8,E_",
    "ROTIN=4_",
    "COININ=2_",
    "SWIN=2,E_",
    "UQ1=41,6"
);

/// Everything a poll reports. Pure hardware IO4 channels; reading never waits for another plugin.
struct Panel {
    /// Individual switch bits: `[group][bit]`, `u8 != 0` = pressed, merged by OR.
    bits: [[State; 16]; 2],
    /// Bitmask switches (`[u16; 2]` LE), merged by bitwise OR.
    switches: State,
    /// Cabinet active-low switch masks (`[u16; 2]` LE), merged by bitwise OR and XOR'd last.
    active_low: State,
    /// Per-bit active-low overrides explicitly set to `true` in `[emulate.io4.switch]`.
    force_active_low: [u16; 2],
    /// Per-bit active-low overrides explicitly set to `false` in `[emulate.io4.switch]`.
    force_active_high: [u16; 2],
    /// Optional per-bit keyboard bindings from `[emulate.io4.switch]`.
    switch_keys: Vec<(usize, u8, Key)>,
    adcs: [(State, Latest); 8],
    spinners: [(State, Latest); 4],
    unique: (State, Latest),
    coins: Arc<[AtomicU16; 2]>,
    poll_hook: Hook,
    button_changed: Event,
    coin_inserted: Event,
    last_switches: [AtomicU16; 2],
    has_last_switches: AtomicBool,
    test_key: Key,
    service_key: Key,
    coin_key: Key,
    coin_key_down: AtomicBool,
}

/// For values that cannot be merged: whatever has changed last applies, so a controller that lies
/// around does not keep others from working.
#[derive(Default)]
struct Latest {
    /// For each plugin, its value and when that has changed
    seen: Mutex<Vec<(u32, Vec<u8>, u64)>>,
}

impl Latest {
    /// Calls `f` with the value, if there is one. Others are ignored if `valid` says so.
    fn with<T>(
        &self,
        state: &State,
        valid: impl Fn(&[u8]) -> bool,
        f: impl FnOnce(&[u8]) -> T,
    ) -> Option<T> {
        let mut seen = self.seen.lock().unwrap();
        let mut present = 0u64;
        state.for_each_source(|source, rev, data| {
            if !valid(data) {
                return;
            }
            let at = match seen.iter().position(|(s, ..)| *s == source) {
                Some(at) => at,
                None => {
                    seen.push((source, Vec::new(), 0));
                    seen.len() - 1
                }
            };
            let (_, value, changed) = &mut seen[at];
            if *changed == 0 || value != data {
                value.clear();
                value.extend_from_slice(data);
                *changed = rev;
            }
            present |= 1 << at.min(63);
        });
        let mut at = 0;
        seen.retain(|_| {
            at += 1;
            present & 1 << (at - 1).min(63) != 0
        });
        seen.iter().max_by_key(|(_, _, changed)| *changed).map(|(_, value, _)| f(value))
    }

    fn word(&self, state: &State) -> u16 {
        let word = |data: &[u8]| u16::from_le_bytes([data[0], data[1]]);
        self.with(state, |data| data.len() == 2, word).unwrap_or(0)
    }
}

fn or_words(state: &State) -> [u16; 2] {
    let mut groups = [0u16; 2];
    state.for_each(|data| {
        if let &[a, b, c, d] = data {
            groups[0] |= u16::from_le_bytes([a, b]);
            groups[1] |= u16::from_le_bytes([c, d]);
        }
    });
    groups
}

impl Panel {
    /// As bits, and whether any are pressed
    fn switches(&self) -> ([u16; 2], bool) {
        let mut groups = or_words(&self.switches);
        if self.test_key.down() {
            groups[0] |= 1 << 9;
        }
        if self.service_key.down() {
            groups[0] |= 1 << 6;
        }
        for &(group, bit, key) in &self.switch_keys {
            if key.down() {
                groups[group] |= 1 << bit;
            }
        }
        for (group, bits) in self.bits.iter().enumerate() {
            for (bit, state) in bits.iter().enumerate() {
                let mut pressed = false;
                state.for_each(|data| pressed |= data.first().is_some_and(|p| *p != 0));
                if pressed {
                    groups[group] |= 1 << bit;
                }
            }
        }
        let plugin_active_low = or_words(&self.active_low);
        let active_low = [
            (plugin_active_low[0] | self.force_active_low[0]) & !self.force_active_high[0],
            (plugin_active_low[1] | self.force_active_low[1]) & !self.force_active_high[1],
        ];
        ([groups[0] ^ active_low[0], groups[1] ^ active_low[1]], groups != [0, 0])
    }

    fn adcs(&self) -> [u16; 8] {
        self.adcs.each_ref().map(|(state, latest)| latest.word(state))
    }

    fn spinners(&self) -> [u16; 4] {
        self.spinners.each_ref().map(|(state, latest)| latest.word(state))
    }

    fn chutes(&self) -> [u16; 2] {
        let down = self.coin_key.down();
        if !self.coin_key_down.swap(down, Ordering::Relaxed) && down {
            let total = self.coins[0].fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            if self.coin_inserted.has_subscribers() {
                let [a, b] = 1u16.to_le_bytes();
                let [c, d] = total.to_le_bytes();
                self.coin_inserted.publish(&[0, a, b, c, d]);
            }
        }
        [0, 1].map(|i| self.coins[i].load(Ordering::Relaxed) << 8)
    }

    /// Request: the system status byte. Reply: the 64-byte IN report. Allocates nothing.
    fn poll(&self, cmd: &mut Request) {
        let mut buf = [0u8; 64];
        buf[0] = 0x01;
        let mut pos = 1;
        let (switches, pressed) = self.switches();
        let words = [&self.adcs()[..], &self.spinners()[..], &self.chutes()[..], &switches[..]];
        for word in words.into_iter().flatten() {
            buf[pos..pos + 2].copy_from_slice(&word.to_le_bytes());
            pos += 2;
        }
        buf[pos] = cmd.data.first().copied().unwrap_or(0);
        buf[pos + 1] = 0;
        pos += 2;
        let (unique, latest) = &self.unique;
        latest.with(
            unique,
            |_| true,
            |data| {
                let n = data.len().min(buf.len() - pos);
                buf[pos..pos + n].copy_from_slice(&data[..n]);
            },
        );
        let mut len = buf.len();
        if !self.poll_hook.is_empty() {
            self.poll_hook.run_in_place(&mut buf, &mut len);
        }
        let sw0 = u16::from_le_bytes([buf[29], buf[30]]);
        let sw1 = u16::from_le_bytes([buf[31], buf[32]]);
        let prev0 = self.last_switches[0].swap(sw0, Ordering::Relaxed);
        let prev1 = self.last_switches[1].swap(sw1, Ordering::Relaxed);
        let had = self.has_last_switches.swap(true, Ordering::Relaxed);
        if had && (prev0 != sw0 || prev1 != sw1) && self.button_changed.has_subscribers() {
            self.button_changed.publish(&buf[29..33]);
        }
        cmd.reply(&buf[..len]);
        // No button must get stuck.
        if !pressed {
            cmd.keep();
        }
    }
}

fn reply_utf16(cmd: &mut Request, text: &str) {
    let bytes: Vec<u8> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    if bytes.len() > cmd.capacity() {
        cmd.set_status(ERROR_INSUFFICIENT_BUFFER);
        return;
    }
    cmd.reply(&bytes);
}

config! {
    #[name(en = "Keyboard", zh = "键盘", ja = "キーボード")]
    #[doc(
        en = "Buttons of the cabinet on the keyboard. Keys such as F1, Enter or A, or codes such as 0x70.",
        zh = "用键盘按机台上的按钮。按键名如 F1、Enter、A，或按键代码如 0x70。",
        ja = "筐体のボタンをキーボードで押します。F1、Enter、A のようなキー名、または 0x70 のようなキーコード。",
    )]
    pub struct Keyboard {
        #[name(en = "On", zh = "启用", ja = "有効")]
        enable: bool = true,
        #[name(en = "Test", zh = "测试键", ja = "テスト")]
        #[doc(
            en = "Opens the test menu, like the TEST button of the cabinet.",
            zh = "打开测试菜单，相当于机台上的 TEST 按钮。",
            ja = "筐体の TEST ボタンのように、テストメニューを開きます。",
        )]
        test: Key = "F1",
        #[name(en = "Service", zh = "服务键", ja = "サービス")]
        #[doc(
            en = "The SERVICE button of the cabinet, e.g. to choose in the test menu.",
            zh = "机台上的 SERVICE 按钮，例如在测试菜单里用来选择。",
            ja = "筐体の SERVICE ボタン。テストメニューでの選択などに使います。",
        )]
        service: Key = "F2",
        #[name(en = "Coin", zh = "投币键", ja = "コイン")]
        #[doc(
            en = "Each press is a coin.",
            zh = "每按一次投一枚币。",
            ja = "押すたびにコインを 1 枚入れます。",
        )]
        coin: Key = "F3",
    }
}

pub struct Settings {
    keyboard: Keyboard,
    switches: Vec<SwitchSettings>,
}

/// `[emulate.io4.switch]`, e.g. `0.2.key = "W"`: for games without a plugin of their own.
struct SwitchSettings {
    group: usize,
    bit: u8,
    key: Option<Key>,
    active_low: Option<bool>,
}

fn all_switches() -> impl Iterator<Item = (usize, u8)> {
    (0..2).flat_map(|group| (0..16).map(move |bit| (group, bit)))
}

impl Config for Settings {
    fn describe() -> Vec<Setting> {
        let me = Setting::section("")
            .text("en", "I/O board", "Answers the game in place of the I/O board: the buttons of the keyboard and of plugins, such as for controllers, reach the game through it.")
            .text("zh", "I/O 板", "替游戏应答 I/O 板：键盘以及手柄等插件的按键都经由它送给游戏。")
            .text("ja", "I/O ボード", "I/O ボードの代わりにゲームに応答します。キーボードやコントローラーなどのプラグインのボタンは、ここを通ってゲームに届きます。");
        let mut all = vec![me];
        all.extend(Section::<Keyboard>::describe("keyboard", &Default::default(), None));
        for (group, bit) in all_switches() {
            all.push(Setting::new::<Key>(format!("switch.{group}.{bit}.key"), None));
            all.push(Setting::new::<bool>(format!("switch.{group}.{bit}.active_low"), None));
        }
        all
    }

    fn read(settings: &srs_plugin::settings::Settings) -> Self {
        let switches = all_switches().map(|(group, bit)| {
            let switch = settings.section(&format!("switch.{group}.{bit}"));
            SwitchSettings {
                group,
                bit,
                key: switch.get("key"),
                active_low: switch.get("active_low"),
            }
        });
        Self {
            keyboard: Keyboard::read(&settings.section("keyboard")),
            switches: switches.collect(),
        }
    }
}

pub struct Io4Board;

impl Emulator for Io4Board {
    const NAME: &'static str = "io4";
    const PLUGIN: &'static str = "emulate.io4";
    type Device = builtin::Io4;
    type Config = Settings;

    fn init(_ctx: Ctx, commands: Handlers, iface: Export, config: Settings) -> Result<()> {
        let keyboard = config.keyboard;
        let key = |key: Key| if keyboard.enable { key } else { Key(0) };
        let mut force_active_low = [0u16; 2];
        let mut force_active_high = [0u16; 2];
        let mut switch_keys = Vec::new();
        for switch in config.switches {
            let bit = 1 << switch.bit;
            match switch.active_low {
                Some(true) => force_active_low[switch.group] |= bit,
                Some(false) => force_active_high[switch.group] |= bit,
                None => {}
            }
            let key = switch.key.map_or(Key(0), key);
            if key.0 != 0 {
                switch_keys.push((switch.group, switch.bit, key));
            }
        }

        let mut bits_vec: Vec<[State; 16]> = Vec::with_capacity(2);
        for group in 0..2 {
            let mut group_bits = Vec::with_capacity(16);
            for bit in 0..16 {
                group_bits.push(iface.state(&format!("switch.{group}.{bit}"))?);
            }
            bits_vec.push(group_bits.try_into().ok().unwrap());
        }
        let bits: [[State; 16]; 2] = bits_vec.try_into().ok().unwrap();

        // Standard cabinet operator switches on every SEGA cabinet.
        iface.alias_state("test", bits[0][9])?;
        iface.alias_state("service", bits[0][6])?;

        let poll_hook = iface.hook("poll")?;
        let button_changed = iface.event("io4.button.changed")?;
        let coin_inserted = iface.event("io4.coin.inserted")?;
        let gpio_changed = iface.event("io4.gpio.changed")?;
        let pwm_changed = iface.event("io4.pwm.changed")?;
        let unique_changed = iface.event("io4.unique.changed")?;

        let coins: Arc<[AtomicU16; 2]> = Arc::default();
        let counter = coins.clone();
        let coin_ev = coin_inserted;
        iface.input("coin", move |data| {
            if let &[chute @ 0..=1, a, b] = data {
                let added = u16::from_le_bytes([a, b]);
                let total =
                    counter[chute as usize].fetch_add(added, Ordering::Relaxed).wrapping_add(added);
                if coin_ev.has_subscribers() {
                    let [c, d] = total.to_le_bytes();
                    coin_ev.publish(&[chute, a, b, c, d]);
                }
            }
        })?;

        let mut adcs = Vec::with_capacity(8);
        for i in 0..8 {
            adcs.push((iface.state(&format!("adc.{i}"))?, Latest::default()));
        }
        let mut spinners = Vec::with_capacity(4);
        for i in 0..4 {
            spinners.push((iface.state(&format!("spinner.{i}"))?, Latest::default()));
        }

        let panel = Panel {
            bits,
            switches: iface.state("switches")?,
            active_low: iface.state("active_low")?,
            force_active_low,
            force_active_high,
            switch_keys,
            adcs: adcs.try_into().ok().unwrap(),
            spinners: spinners.try_into().ok().unwrap(),
            unique: (iface.state("unique")?, Latest::default()),
            coins,
            poll_hook,
            button_changed,
            coin_inserted,
            last_switches: [AtomicU16::new(0), AtomicU16::new(0)],
            has_last_switches: AtomicBool::new(false),
            test_key: key(keyboard.test),
            service_key: key(keyboard.service),
            coin_key: key(keyboard.coin),
            coin_key_down: AtomicBool::new(false),
        };

        commands.on_command(move |cmd| {
            match cmd.opcode {
                OP_POLL => panel.poll(cmd),
                0x01 | 0x02 | 0x03 => {}
                0x04 => gpio_changed.publish(cmd.data),
                0x05 => pwm_changed.publish(cmd.data),
                0x41 => unique_changed.publish(cmd.data),
                IOCTL_HID_GET_MANUFACTURER_STRING => reply_utf16(cmd, MANUFACTURER),
                IOCTL_HID_GET_PRODUCT_STRING => reply_utf16(cmd, PRODUCT),
                _ => return Flow::Continue,
            }
            // A poll says for itself whether it may be repeated.
            if cmd.opcode != OP_POLL {
                cmd.keep();
            }
            Flow::Stop
        })
    }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::Foundation::E_FAIL;

    use srs_plugin::builtin::Io4;

    use super::*;
    use crate::emulate::test::Rig;

    fn rig(game_id: &str, config: &str) -> (Rig<crate::frame::Io4Board>, Io4) {
        let config = format!("[emulate.io4.keyboard]\nenable = false\n{config}");
        let rig = Rig::new("io4", &config, game_id, |ch| crate::frame::Io4Board::new(ch));
        let io4 = rig.service_as();
        (rig, io4)
    }

    fn words(report: &[u8], at: usize) -> [u16; 2] {
        [0, 2].map(|i| u16::from_le_bytes([report[at + i], report[at + i + 1]]))
    }

    /// Counts the allocations of the current thread.
    mod counting {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        thread_local! {
            static COUNT: Cell<usize> = const { Cell::new(0) };
        }

        struct Counting;

        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                COUNT.with(|c| c.set(c.get() + 1));
                unsafe { System.alloc(layout) }
            }
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                unsafe { System.dealloc(ptr, layout) }
            }
        }

        #[global_allocator]
        static ALLOC: Counting = Counting;

        pub fn count() -> usize {
            COUNT.with(Cell::get)
        }
    }

    #[test]
    fn polling_does_not_allocate() {
        let (rig, io4) = rig("SDEZ", "");
        io4.set_active_low([0xF80D, 0xF80D]).unwrap();
        io4.switch(0, 2).unwrap().set(true);
        io4.adc(0).unwrap().set(0x1234);
        let mut report = Vec::new();
        rig.device.poll_into(&mut report).unwrap();
        let before = counting::count();
        for _ in 0..100 {
            rig.device.poll_into(&mut report).unwrap();
        }
        assert_eq!(counting::count() - before, 0);
        assert_eq!(words(&report, 29)[0], 0xF809);
        // The counter works: a fresh buffer is one allocation.
        let before = counting::count();
        rig.device.poll().unwrap();
        assert!(counting::count() > before);
    }

    #[test]
    fn poll_hook_runs_zero_alloc_and_merges_with_simple_state() {
        let (rig, io4) = rig("SDEZ", "");
        // Simple State plugin sets switch(0, 2)
        io4.switch(0, 2).unwrap().set(true);
        // Hardware / macro plugin hooks `poll` and ORs switch(0, 4) into the aggregated frame
        io4.on_hook("poll", |h| {
            let mut frame = srs_plugin::builtin::Io4Frame::from_slice(h.data()).unwrap();
            let mut sw = frame.switches();
            sw[0] |= 1 << 4;
            frame.set_switches(sw);
            h.set(frame.as_bytes());
            Flow::Continue
        })
        .unwrap();

        let mut report = Vec::new();
        rig.device.poll_into(&mut report).unwrap();
        let before = counting::count();
        for _ in 0..100 {
            rig.device.poll_into(&mut report).unwrap();
        }
        assert_eq!(counting::count() - before, 0);
        assert_eq!(words(&report, 29)[0], (1 << 2) | (1 << 4));
    }

    #[test]
    fn switches_active_low_and_adc_release_work() {
        let (rig, io4) = rig("SDEZ", "");
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [0, 0]);
        io4.set_active_low([0xF80D, 0xF80D]).unwrap();
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [0xF80D, 0xF80D]);

        let sw = io4.switch(0, 2).unwrap();
        sw.set(true);
        io4.test().unwrap().set(true);
        io4.set_switches([0, 1 << 4]).unwrap();
        let report = rig.device.poll().unwrap();
        assert_eq!((report.len(), report[0]), (64, 1));
        assert_eq!(words(&report, 29), [0xF809 | 1 << 9, 0xF80D | 1 << 4]);
        sw.set(false);
        assert_eq!(words(&rig.device.poll().unwrap(), 29)[0], 0xF80D | 1 << 9);

        let adc0 = io4.adc(0).unwrap();
        adc0.set(0x1234);
        assert_eq!(words(&rig.device.poll().unwrap(), 1)[0], 0x1234);
        adc0.release();
        assert_eq!(words(&rig.device.poll().unwrap(), 1)[0], 0);
    }

    #[test]
    fn whoever_moves_the_lever_has_it() {
        let t = crate::host::test::TestBus::new("", "");
        let state = t.plugin_with("io4", &["x"], &[]).1.provide("x").unwrap().state("adc").unwrap();
        let source =
            |name| t.plugin_with(name, &[], &["x"]).1.service("x").unwrap().state("adc").unwrap();
        let (mouse, pad) = (source("mouse"), source("pad"));
        let latest = Latest::default();
        assert_eq!(latest.word(&state), 0);
        mouse.set(&[1, 0]);
        pad.set(&[9, 0]);
        assert_eq!(latest.word(&state), 9);
        mouse.set(&[2, 0]);
        for _ in 0..3 {
            // It reports its position all the time, without being touched.
            pad.set(&[9, 0]);
            assert_eq!(latest.word(&state), 2);
        }
        pad.set(&[8, 0]);
        assert_eq!(latest.word(&state), 8);
        pad.release();
        assert_eq!(latest.word(&state), 2);
        pad.set(&[8, 0]);
        assert_eq!(latest.word(&state), 8, "it is back");
        mouse.set(&[3]);
        assert_eq!(latest.word(&state), 8, "not a value");
    }

    #[test]
    fn coins_add_up_and_reports_reach_subscribers() {
        let (rig, io4) = rig("SDEZ", "");
        let log = rig.record("io4", &["io4.gpio.changed"]);
        io4.insert_coin(0, 1).unwrap();
        io4.insert_coin(0, 2).unwrap();
        rig.builtin.flush();
        assert_eq!(words(&rig.device.poll().unwrap(), 25), [3 << 8, 0]);

        let board = &rig.device;
        assert_eq!(board.poll().unwrap()[33], 0x02);
        assert_eq!(board.write_report(&[0x10, 0x04, 7, 8]), 0);
        assert_eq!(rig.recorded(&log), [("io4.gpio.changed".to_string(), vec![7, 8])]);
        assert_eq!(board.write_report(&[0x10, 0x01]), 0);
        assert_eq!(board.poll().unwrap()[33], 0x30);
        for bad in [[0x10, 0x85], [0x10, 0x77], [0x11, 0x04]] {
            assert_eq!(board.write_report(&bad), E_FAIL);
        }
    }

    #[test]
    fn a_plugin_can_replace_poll() {
        let (rig, _) = rig("SDEZ", "");
        rig.service_as::<srs_plugin::Mux<Io4>>()
            .on_command(|cmd| match cmd.opcode {
                OP_POLL => {
                    cmd.reply(&[1, 0xAB]);
                    Flow::Stop
                }
                _ => Flow::Continue,
            })
            .unwrap();
        assert_eq!(rig.device.poll().unwrap()[..3], [1, 0xAB, 0]);
    }

    #[test]
    fn switch_config_overrides_active_low_per_bit() {
        let (rig, io4) = rig(
            "SDEZ",
            "[emulate.io4.switch]\n\
             0.1.active_low = true\n\
             0.2.active_low = false\n\
             0.2.key = \"W\"\n\
             1.15.active_low = true\n",
        );
        // Without any plugin mask: configured true bits idle high (1).
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [1 << 1, 1 << 15]);

        // Plugin declares bits 0.2 and 0.3 active-low: config's explicit `0.2.active_low = false`
        // overrides ONLY bit 0.2, leaving 0.3 active-low and 0.1 / 1.15 forced active-low.
        io4.set_active_low([(1 << 2) | (1 << 3), 0]).unwrap();
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [(1 << 1) | (1 << 3), 1 << 15]);

        // Pressing 0.1 drops it to 0; pressing 0.2 raises it to 1.
        io4.switch(0, 1).unwrap().set(true);
        io4.switch(0, 2).unwrap().set(true);
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [(1 << 2) | (1 << 3), 1 << 15]);
    }
}
