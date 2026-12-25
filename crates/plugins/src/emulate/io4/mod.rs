use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::Arc;

use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;

use srs_plugin::command::{Handlers, Request};
use srs_plugin::control::Control;
use srs_plugin::{config, Ctx, Export, Flow, Hook, MergeMode, RefTransform, Result, State};
use srs_sega as builtin;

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
    /// Which switches of the cabinet are low while pressed (`[u16; 2]` LE), `Highest` priority.
    active_low: State,
    adcs: [State; 8],
    spinners: [State; 4],
    unique: State,
    coins: Arc<[AtomicU16; 2]>,
    frame_hook: Hook,
    button_changed: State,
    last_switches: [AtomicU16; 2],
    has_last_switches: AtomicBool,
}

fn read_u16_state(state: &State) -> u16 {
    state.value(|data| match data {
        Some(&[a, b]) => u16::from_le_bytes([a, b]),
        _ => 0,
    })
}

fn read_words_pair(state: &State) -> [u16; 2] {
    state.value(|data| match data {
        Some(&[a, b, c, d]) => [u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d])],
        _ => [0, 0],
    })
}

impl Panel {
    /// As bits, and whether any are pressed
    fn switches(&self) -> ([u16; 2], bool) {
        let mut groups = [0u16; 2];
        for (group, bits) in self.bits.iter().enumerate() {
            for (bit, state) in bits.iter().enumerate() {
                if state.value(|data| data.is_some_and(|d| d.first().is_some_and(|&p| p != 0))) {
                    groups[group] |= 1 << bit;
                }
            }
        }
        let active_low = read_words_pair(&self.active_low);
        ([groups[0] ^ active_low[0], groups[1] ^ active_low[1]], groups != [0, 0])
    }

    fn adcs(&self) -> [u16; 8] {
        self.adcs.each_ref().map(read_u16_state)
    }

    fn spinners(&self) -> [u16; 4] {
        self.spinners.each_ref().map(read_u16_state)
    }

    fn chutes(&self) -> [u16; 2] {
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
        self.unique.value(|data| {
            if let Some(data) = data {
                let n = data.len().min(buf.len() - pos);
                buf[pos..pos + n].copy_from_slice(&data[..n]);
            }
        });
        let mut len = buf.len();
        if !self.frame_hook.is_empty() {
            self.frame_hook.run_in_place(&mut buf, &mut len);
        }
        let sw0 = u16::from_le_bytes([buf[29], buf[30]]);
        let sw1 = u16::from_le_bytes([buf[31], buf[32]]);
        let prev0 = self.last_switches[0].swap(sw0, Ordering::Relaxed);
        let prev1 = self.last_switches[1].swap(sw1, Ordering::Relaxed);
        let had = self.has_last_switches.swap(true, Ordering::Relaxed);
        if had && (prev0 != sw0 || prev1 != sw1) && self.button_changed.has_subscribers() {
            self.button_changed.set(&buf[29..33]);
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
    #[name(en = "IO4 (emulated)", zh = "IO4（模拟）", ja = "IO4（エミュレート）")]
    #[doc(
        en = "The IO4 that the game talks to, emulated by srs. Inputs from the keyboard, controllers, a real board and other plugins reach the game through it.",
        zh = "游戏所连接的 IO4，由 srs 模拟。键盘、手柄、实体板等各插件的输入都经由它送给游戏。",
        ja = "ゲームが接続する IO4。srs がエミュレートします。キーボード、コントローラー、実機ボードなど各プラグインの入力は、これを経由してゲームに届きます。",
    )]
    pub struct Settings {}
}

pub struct Io4Board;

impl Emulator for Io4Board {
    const NAME: &'static str = "io4";
    const CATEGORY: srs_plugin::Category = srs_sega::category::INPUT;
    const PLUGIN: &'static str = "emulate.io4";
    type Device = builtin::Io4;
    type Config = Settings;

    fn init(ctx: Ctx, commands: Handlers, iface: Export, _: Settings) -> Result<()> {
        let mut bits_vec: Vec<[State; 16]> = Vec::with_capacity(2);
        for group in 0..2 {
            let mut group_bits = Vec::with_capacity(16);
            for bit in 0..16 {
                let name = format!("switch.{group}.{bit}");
                let state = iface.state(&name, MergeMode::Or)?;
                commands.refresh_on(&state)?;
                iface.describe(
                    &name,
                    &Control::button()
                        .advanced()
                        .group("switches")
                        .group_texts(&[("en", "Switches"), ("zh", "开关引脚"), ("ja", "スイッチ")])
                        .order((group * 16 + bit) as u16)
                        .text("en", &format!("Switch {group}.{bit}"), ""),
                )?;
                group_bits.push(state);
            }
            bits_vec.push(group_bits.try_into().ok().unwrap());
        }
        let bits: [[State; 16]; 2] = bits_vec.try_into().ok().unwrap();

        // Standard cabinet operator switches on every SEGA cabinet.
        let cabinet_group = &[("en", "Cabinet"), ("zh", "机台"), ("ja", "筐体")];
        iface.control(
            "test",
            iface.target("switch.0.9"),
            RefTransform::Identity,
            Control::button()
                .advanced()
                .group("cabinet")
                .group_texts(cabinet_group)
                .order(0)
                .text("en", "Test", "")
                .text("zh", "测试", "")
                .text("ja", "テスト", ""),
        )?;
        iface.control(
            "service",
            iface.target("switch.0.6"),
            RefTransform::Identity,
            Control::button()
                .advanced()
                .group("cabinet")
                .group_texts(cabinet_group)
                .order(1)
                .text("en", "Service", "")
                .text("zh", "服务", "")
                .text("ja", "サービス", ""),
        )?;

        let frame_hook = iface.hook("frame")?;
        let button_changed = iface.state("io4.button.changed", MergeMode::Latest)?;
        let coin_inserted = iface.state("io4.coin.inserted", MergeMode::Latest)?;
        let gpio_changed = iface.state("io4.gpio.changed", MergeMode::Latest)?;
        let pwm_changed = iface.state("io4.pwm.changed", MergeMode::Latest)?;
        let unique_changed = iface.state("io4.unique.changed", MergeMode::Latest)?;

        let coins: Arc<[AtomicU16; 2]> = Arc::default();
        let (counter, coin_ev, coin_refresh) = (coins.clone(), coin_inserted, commands.clone());
        let count = Arc::new(move |chute: u8, added: u16| {
            let [a, b] = added.to_le_bytes();
            let total =
                counter[chute as usize].fetch_add(added, Ordering::Relaxed).wrapping_add(added);
            if coin_ev.has_subscribers() {
                let [c, d] = total.to_le_bytes();
                coin_ev.set(&[chute, a, b, c, d]);
            }
            let _ = coin_refresh.refresh();
        });
        // The coin switch of the first chute, as the board has one: whoever holds a coin key
        // closes it, and a coin is counted when it closes. Several that read the same key, such
        // as the keyboard and an IO DLL that reads it too, close one switch, and that is one coin.
        let (closed, coin) = (AtomicBool::new(false), count.clone());
        let coin_switch = iface.state("coin", MergeMode::Or)?.subscribe(false, move |u| {
            let now = u.value.is_some_and(|value| value.iter().any(|&byte| byte != 0));
            if now && !closed.swap(now, Ordering::Relaxed) {
                coin(0, 1);
            } else {
                closed.store(now, Ordering::Relaxed);
            }
        })?;
        commands.refresh_after(&coin_switch)?;
        // Coins that somebody else has counted already, such as a real board: the chute (0 or
        // 1), and how many (`u16` LE).
        let coins_added =
            iface.state("coin.add", MergeMode::Latest)?.subscribe(false, move |u| {
                if let Some(&[chute @ 0..=1, a, b]) = u.data {
                    count(chute, u16::from_le_bytes([a, b]));
                }
            })?;
        commands.refresh_after(&coins_added)?;
        iface.describe(
            "coin",
            &Control::button()
                .advanced()
                .group("cabinet")
                .group_texts(cabinet_group)
                .order(2)
                .text("en", "Insert coin", "")
                .text("zh", "投币", "")
                .text("ja", "コイン投入", ""),
        )?;

        let mut adcs = Vec::with_capacity(8);
        for i in 0..8 {
            let name = format!("adc.{i}");
            let state = iface.state(&name, MergeMode::Latest)?;
            iface.describe(
                &name,
                &Control::analog()
                    .advanced()
                    .group("adc")
                    .group_texts(&[
                        ("en", "Analog (ADC)"),
                        ("zh", "模拟量 (ADC)"),
                        ("ja", "アナログ (ADC)"),
                    ])
                    .order(i as u16)
                    .text("en", &format!("ADC {i}"), ""),
            )?;
            commands.refresh_on(&state)?;
            adcs.push(state);
        }
        let mut spinners = Vec::with_capacity(4);
        for i in 0..4 {
            let name = format!("spinner.{i}");
            let state = iface.state(&name, MergeMode::Latest)?;
            iface.describe(
                &name,
                &Control::analog()
                    .advanced()
                    .group("spinner")
                    .group_texts(&[("en", "Spinners"), ("zh", "旋转编码器"), ("ja", "スピナー")])
                    .order(i as u16)
                    .text("en", &format!("Spinner {i}"), ""),
            )?;
            commands.refresh_on(&state)?;
            spinners.push(state);
        }

        let active_low = iface.state("active_low", MergeMode::Highest)?;
        let unique = iface.state("unique", MergeMode::Latest)?;
        for s in [&active_low, &unique] {
            commands.refresh_on(s)?;
        }
        let watch_hook = frame_hook;
        let watch_cmds = commands.clone();
        // Whoever handles frames may come and go at any time: the answers are made again then.
        let seen_hook = AtomicU64::new(watch_hook.rev());
        ctx.on_topology(move |_| {
            let now = watch_hook.rev();
            if seen_hook.swap(now, Ordering::AcqRel) != now {
                let _ = watch_cmds.refresh();
            }
        })?;

        let panel = Panel {
            bits,
            active_low,
            adcs: adcs.try_into().ok().unwrap(),
            spinners: spinners.try_into().ok().unwrap(),
            unique,
            coins,
            frame_hook,
            button_changed,
            last_switches: [AtomicU16::new(0), AtomicU16::new(0)],
            has_last_switches: AtomicBool::new(false),
        };

        let snapshots = commands.snapshot_publisher();
        commands.on_command(move |cmd| {
            match cmd.opcode {
                OP_POLL => panel.poll(cmd),
                0x01..=0x03 => {}
                0x04 => {
                    if gpio_changed.has_subscribers() {
                        gpio_changed.set(cmd.data);
                    }
                }
                0x05 => {
                    if pwm_changed.has_subscribers() {
                        pwm_changed.set(cmd.data);
                    }
                }
                0x41 => {
                    if unique_changed.has_subscribers() {
                        unique_changed.set(cmd.data);
                    }
                }
                IOCTL_HID_GET_MANUFACTURER_STRING => reply_utf16(cmd, MANUFACTURER),
                IOCTL_HID_GET_PRODUCT_STRING => reply_utf16(cmd, PRODUCT),
                _ => return Flow::Continue,
            }
            // A poll says for itself whether it may be repeated.
            if cmd.opcode != OP_POLL {
                cmd.keep();
            }
            Flow::Stop
        })?;
        snapshots.publish();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::host::test::TestDevices as _;
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::E_FAIL;

    use srs_sega::Io4;

    use super::*;
    use crate::emulate::test::Rig;

    fn rig(game_id: &str, config: &str) -> (Rig<crate::frame::Io4Board>, Io4) {
        let rig = Rig::new("io4", config, game_id, crate::frame::Io4Board::new);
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
        let _al = io4.set_active_low([0xF80D, 0xF80D]).unwrap();
        let _sw = io4.switch(0, 2).unwrap();
        _sw.set(true);
        let _adc = io4.adc(0).unwrap();
        _adc.set(0x1234);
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
    fn set_without_subscribers_does_not_allocate_and_insert_coin_errors() {
        let t = crate::host::test::TestBus::new("SDEZ", "");
        let (_, owner_ctx) = t.plugin_with("owner", &["svc"], &[]);
        let st = owner_ctx.provide("svc").unwrap().state("st", MergeMode::Latest).unwrap();

        let (_, mid_ctx) = t.plugin_with("mid", &["mid"], &["svc"]);
        let svc_iface = mid_ctx.service("svc").unwrap();
        mid_ctx
            .provide("mid")
            .unwrap()
            .reference("st_ref", svc_iface.target("st"), RefTransform::Identity)
            .unwrap();

        let (_, user_ctx) = t.plugin_with("user", &[], &["mid"]);
        let st_ref = user_ctx.service("mid").unwrap().state("st_ref").unwrap();

        // Warm up the one-time lazy connections on first set.
        assert!(st.set(&[1, 2, 3]) > 0);
        assert!(st_ref.set(&[1, 2, 3]) > 0);

        let before = counting::count();
        for _ in 0..100 {
            assert!(st.set(&[1, 2, 3]) > 0);
            assert!(st_ref.set(&[1, 2, 3]) > 0);
        }
        assert_eq!(counting::count() - before, 0);

        // `Io4::insert_coin` errors when nobody is subscribed to `io4.coin.add`.
        let (_, mock_io4_ctx) = t.plugin_with("mock_io4", &["io4"], &[]);
        let mock = mock_io4_ctx.provide("io4").unwrap();
        let _coin = mock.state("coin.add", MergeMode::Latest).unwrap();
        let (_, caller_ctx) = t.plugin_with("caller", &[], &["io4"]);
        let io4 = caller_ctx.service_as::<Io4>().unwrap();
        assert!(io4.insert_coin(0, 1).is_err());
    }

    #[test]
    fn frame_hook_runs_zero_alloc_and_merges_with_simple_state() {
        let (rig, io4) = rig("SDEZ", "");
        // Simple State plugin sets switch(0, 2)
        let _sw = io4.switch(0, 2).unwrap();
        _sw.set(true);
        // Extension plugin hooks `frame` and ORs switch(0, 4) into the assembled report
        io4.on_hook("frame", |h| {
            let mut frame = srs_sega::Io4Frame::from_slice(h.data()).unwrap();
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
        let _al = io4.set_active_low([0xF80D, 0xF80D]).unwrap();
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [0xF80D, 0xF80D]);

        let sw = io4.switch(0, 2).unwrap();
        sw.set(true);
        let _test = io4.test().unwrap();
        _test.set(true);
        let _other = io4.switch(1, 4).unwrap();
        _other.set(true);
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
        let state = t
            .plugin_with("io4", &["x"], &[])
            .1
            .provide("x")
            .unwrap()
            .state("adc", MergeMode::Latest)
            .unwrap();
        let source =
            |name| t.plugin_with(name, &[], &["x"]).1.service("x").unwrap().state("adc").unwrap();
        let (mouse, pad) = (source("mouse"), source("pad"));
        assert_eq!(read_u16_state(&state), 0);
        mouse.set(&[1, 0]);
        pad.set(&[9, 0]);
        assert_eq!(read_u16_state(&state), 9);
        mouse.set(&[2, 0]);
        for _ in 0..3 {
            // It reports its position all the time, without being touched.
            pad.set(&[9, 0]);
            assert_eq!(read_u16_state(&state), 2);
        }
        pad.set(&[8, 0]);
        assert_eq!(read_u16_state(&state), 8);
        pad.release();
        assert_eq!(read_u16_state(&state), 2);
        pad.set(&[8, 0]);
        assert_eq!(read_u16_state(&state), 8, "it is back");
    }

    #[test]
    fn coins_add_up_and_reports_reach_subscribers() {
        let (rig, io4) = rig("SDEZ", "");
        let log = rig.record("io4", &["io4.gpio.changed"]);
        io4.insert_coin(0, 1).unwrap();
        io4.insert_coin(0, 2).unwrap();
        // The coin switch counts when it closes, and once however many hold it closed: a key
        // that the keyboard and an IO DLL both read is one coin for each press.
        let (key, dll) = (io4.state_as("coin", "F3").unwrap(), io4.state_as("coin", "io").unwrap());
        for _ in 0..2 {
            key.set(&[1]);
            dll.set(&[1]);
            key.set(&[1]);
            dll.set(&[0]);
            key.set(&[0]);
        }
        rig.builtin.flush();
        assert_eq!(words(&rig.device.poll().unwrap(), 25), [5 << 8, 0]);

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
        rig.service_as::<srs_plugin::command::Mux<Io4>>()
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
    fn active_low_is_what_the_plugin_loaded_last_says() {
        let (rig, io4) = rig("SDEZ", "");
        let _al1 = io4.set_active_low([(1 << 2) | (1 << 3), 0]).unwrap();
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [(1 << 2) | (1 << 3), 0]);
        // Pressing 0.2 drops it to 0.
        let _sw = io4.switch(0, 2).unwrap();
        _sw.set(true);
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [1 << 3, 0]);
        // An override, such as one in the plugins folder, has the whole say.
        let (_, ctx) = rig.plugin_using("override", &["io4"]);
        let other: Io4 = srs_plugin::Import::new(ctx.service("io4").unwrap()).unwrap();
        let _al2 = other.set_active_low([1 << 1, 1 << 15]).unwrap();
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [(1 << 1) | (1 << 2), 1 << 15]);
    }

    #[test]
    fn four_layer_snapshot_parity_and_observability_fallbacks() {
        use std::time::{Duration, Instant};

        use bus::{MirrorSink, ShmMirrorSpec, Transport, MAX_MIRROR_SLOTS};
        use srs_plugin::command::{serve_mux, Commands, Dispatcher, Mux};
        use srs_plugin::Import;

        #[derive(Default)]
        struct TestSink(Mutex<(bool, [Option<Vec<u8>>; MAX_MIRROR_SLOTS])>);
        impl MirrorSink for TestSink {
            fn set_active(&self, active: bool) {
                self.0.lock().unwrap().0 = active;
            }
            fn set_slot(&self, slot: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>) {
                self.0.lock().unwrap().1[slot] = spec.and(data).map(<[u8]>::to_vec);
            }
        }

        #[track_caller]
        fn wait_snapshot(sink: &TestSink, pred: impl Fn(Option<&[u8]>) -> bool) -> Option<Vec<u8>> {
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                let cur = sink.0.lock().unwrap().1.iter().find_map(|s| s.clone());
                if pred(cur.as_deref()) {
                    return cur;
                }
                assert!(Instant::now() < deadline, "timed out waiting for snapshot, last={cur:?}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        let t = crate::host::test::TestBus::new("SDEZ", "");
        let (frame_plugin, frame_ctx) = t.plugin_with("frame.io4", &["frame.io4"], &[]);
        let sdk_dev = frame_ctx
            .register_transport(
                "io4",
                &srs_plugin::device::Transport::Hid {
                    path: r"\\?\hid#io4".into(),
                    report_len: 64,
                    period_us: 1000,
                },
            )
            .unwrap();
        let bus_dev = t.bus.find_device("io4").unwrap();
        assert!(matches!(bus_dev.transport(), Transport::Hid { .. }));
        let sink = Arc::new(TestSink::default());
        bus_dev.attach_mirror_sink(Arc::downgrade(&sink) as std::sync::Weak<dyn MirrorSink>);

        let disp = Dispatcher::provide(frame_ctx, "frame.io4", &[]).unwrap();
        let raw_board = crate::frame::Io4Board::attach(disp, sdk_dev).unwrap();
        sdk_dev.claim(raw_board).unwrap();

        let (mux_plugin, mux_ctx) = t.plugin_with("mux.io4", &["mux.io4"], &["frame.io4"]);
        serve_mux(
            mux_ctx,
            "mux.io4",
            Commands::new(mux_ctx.service("frame.io4").unwrap()).unwrap(),
        )
        .unwrap();

        let (emu_plugin, emu_ctx) = t.plugin_with("emulate.io4", &["io4"], &["mux.io4"]);
        let cmds = emu_ctx.service_as::<Mux<Io4>>().unwrap();
        Io4Board::init(emu_ctx, (*cmds).clone(), emu_ctx.provide("io4").unwrap(), Settings {})
            .unwrap();

        let (_, test_ctx) = t.plugin_with("tester", &[], &["io4"]);
        let io4 = Io4::new(test_ctx.service("io4").unwrap()).unwrap();

        // 1. Snapshot populates across all 4 layers and reflects state + OUT writes.
        let snap = wait_snapshot(&sink, |s| s.is_some()).unwrap();
        assert_eq!((snap.len(), snap[0]), (64, 1));
        assert_eq!(words(&snap, 29), [0, 0]);
        assert_eq!(snap[33], 0x02);

        let _sw = io4.switch(0, 2).unwrap();
        _sw.set(true);
        let snap = wait_snapshot(&sink, |s| s.is_some_and(|b| words(b, 29)[0] == 1 << 2)).unwrap();
        assert_eq!(words(&snap, 29)[0], 1 << 2);

        let raw = bus_dev.raw().unwrap();
        assert_eq!(raw.on_open(), 0);
        assert_eq!(raw.on_write(&[0x10, 0x03]), 0);
        let snap = wait_snapshot(&sink, |s| s.is_some_and(|b| b[33] == 0)).unwrap();
        assert_eq!(snap[33], 0);

        // 2. External `io4.frame` hook keeps snapshots enabled, applies in snapshots and per-read
        //    reads alike, and `mux.io4.refresh` re-runs it when external state changes.
        let extra_bits = Arc::new(AtomicU16::new(1 << 4));
        let extra_cb = Arc::clone(&extra_bits);
        let (p_frame, ctx_frame) = t.external_plugin_with("ext.frame", &[], &["io4"]);
        ctx_frame
            .service("io4")
            .unwrap()
            .on_hook("frame", move |h| {
                let mut frame = srs_sega::Io4Frame::from_slice(h.data()).unwrap();
                let mut sw = frame.switches();
                sw[0] |= extra_cb.load(Ordering::Acquire);
                frame.set_switches(sw);
                h.set(frame.as_bytes());
                Flow::Continue
            })
            .unwrap();
        let snap =
            wait_snapshot(&sink, |s| s.is_some_and(|b| words(b, 29)[0] == ((1 << 2) | (1 << 4))))
                .unwrap();
        assert_eq!(words(&snap, 29)[0], (1 << 2) | (1 << 4));

        extra_bits.store(1 << 5, Ordering::Release);
        cmds.refresh().unwrap();
        let snap =
            wait_snapshot(&sink, |s| s.is_some_and(|b| words(b, 29)[0] == ((1 << 2) | (1 << 5))))
                .unwrap();
        assert_eq!(words(&snap, 29)[0], (1 << 2) | (1 << 5));

        // External `mux.io4.on_done` subscriber keeps snapshots enabled while still observing live commands.
        let (p_done, ctx_done) = t.external_plugin_with("ext.done", &[], &["mux.io4"]);
        let done_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let done_hits_cb = Arc::clone(&done_hits);
        Mux::<Io4>::new(ctx_done.service("mux.io4").unwrap())
            .unwrap()
            .on_done(move |_| {
                done_hits_cb.fetch_add(1, Ordering::Relaxed);
            })
            .unwrap();
        let snap = wait_snapshot(&sink, |s| s.is_some()).unwrap();
        assert_eq!(words(&snap, 29)[0], (1 << 2) | (1 << 5));
        let mut report = [0u8; 64];
        assert_eq!(raw.on_read(&mut report), Ok(64));
        assert_eq!(words(&report, 29)[0], (1 << 2) | (1 << 5));
        let deadline = Instant::now() + Duration::from_millis(500);
        while done_hits.load(Ordering::Relaxed) < 1 {
            assert!(Instant::now() < deadline, "on_done did not receive live command");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(t.bus.remove_plugin(&p_done));
        let snap =
            wait_snapshot(&sink, |s| s.is_some_and(|b| words(b, 29)[0] == ((1 << 2) | (1 << 5))))
                .unwrap();
        assert_eq!(words(&snap, 29)[0], (1 << 2) | (1 << 5));

        assert!(t.bus.remove_plugin(&p_frame));
        let snap =
            wait_snapshot(&sink, |s| s.is_some_and(|b| words(b, 29)[0] == (1 << 2))).unwrap();
        assert_eq!(words(&snap, 29)[0], 1 << 2);

        // 4. External `mux.io4.on_reply` hook patches replies live and keeps snapshots enabled.
        let (p_rep, ctx_rep) = t.external_plugin_with("ext.reply", &[], &["mux.io4"]);
        Mux::<Io4>::new(ctx_rep.service("mux.io4").unwrap())
            .unwrap()
            .on_reply(|cmd| {
                if cmd.opcode == OP_POLL && cmd.out().len() >= 36 {
                    cmd.out_mut()[35] = 0x77;
                }
                Flow::Continue
            })
            .unwrap();
        let snap = wait_snapshot(&sink, |s| s.is_some_and(|b| b[35] == 0x77)).unwrap();
        assert_eq!(words(&snap, 29)[0], 1 << 2);
        assert!(t.bus.remove_plugin(&p_rep));
        let snap = wait_snapshot(&sink, |s| s.is_some_and(|b| b[35] == 0)).unwrap();
        assert_eq!(words(&snap, 29)[0], 1 << 2);

        // 5. Second `mux.io4.on_command` handler keeps snapshots enabled and rebuilds answers.
        let (p_cmd, ctx_cmd) = t.external_plugin_with("ext.cmd", &[], &["mux.io4"]);
        Mux::<Io4>::new(ctx_cmd.service("mux.io4").unwrap())
            .unwrap()
            .on_command(|cmd| {
                if cmd.opcode == OP_POLL {
                    let mut buf = [0u8; 64];
                    buf[0] = 1;
                    buf[35] = 0x42;
                    cmd.reply(&buf);
                    return Flow::Stop;
                }
                Flow::Continue
            })
            .unwrap();
        wait_snapshot(&sink, |s| s.is_some_and(|b| b[35] == 0x42));
        assert!(t.bus.remove_plugin(&p_cmd));
        let snap =
            wait_snapshot(&sink, |s| s.is_some_and(|b| b[35] == 0 && words(b, 29)[0] == (1 << 2)))
                .unwrap();
        assert_eq!(words(&snap, 29)[0], 1 << 2);

        // 6. External `emulate` replacement + higher-priority override + `hold()` routing stays mirrored.
        assert!(t.bus.remove_plugin(&emu_plugin));
        wait_snapshot(&sink, |s| s.is_none());

        let (ext_emu, ext_ctx) = t.external_plugin_with("ext.emu", &["io4"], &["mux.io4"]);
        let _ext_export = ext_ctx.provide("io4").unwrap();
        let ext_mux = Mux::<Io4>::new(ext_ctx.service("mux.io4").unwrap()).unwrap();
        let publisher = ext_mux.snapshot_publisher();
        ext_mux
            .on_command(|cmd| match cmd.opcode {
                OP_POLL => {
                    cmd.reply(&[1, 0xCA, 0xFE]);
                    Flow::Stop
                }
                0x77 => {
                    cmd.hold();
                    Flow::Stop
                }
                _ => Flow::Continue,
            })
            .unwrap();
        publisher.publish();
        let snap = wait_snapshot(&sink, |s| s.is_some_and(|b| b[..3] == [1, 0xCA, 0xFE])).unwrap();
        assert_eq!(&snap[..4], &[1, 0xCA, 0xFE, 0]);

        let (ext_hi, hi_ctx) = t.external_plugin_with("ext.hi", &[], &["mux.io4"]);
        Mux::<Io4>::new(hi_ctx.service("mux.io4").unwrap())
            .unwrap()
            .on_command(|cmd| match cmd.opcode {
                OP_POLL => {
                    cmd.reply(&[1, 0x11, 0x22]);
                    Flow::Stop
                }
                _ => Flow::Continue,
            })
            .unwrap();
        wait_snapshot(&sink, |s| s.is_some_and(|b| b[..3] == [1, 0x11, 0x22]));

        // Holding routes OP_POLL to `ext_emu` first while keeping snapshots active; OP_OPEN releases.
        assert_eq!(raw.on_write(&[0x10, 0x77]), 0);
        wait_snapshot(&sink, |s| s.is_some_and(|b| b[..3] == [1, 0xCA, 0xFE]));
        assert_eq!(raw.on_open(), 0);
        wait_snapshot(&sink, |s| s.is_some_and(|b| b[..3] == [1, 0x11, 0x22]));
        assert!(t.bus.remove_plugin(&ext_hi));
        wait_snapshot(&sink, |s| s.is_some_and(|b| b[..3] == [1, 0xCA, 0xFE]));

        // 7. Explicit per-read opt-out disables the mirror and exposes `<plugin> <reason>` on the bus.
        let (p_pr, ctx_pr) = t.external_plugin_with("ext.per_read", &[], &["mux.io4"]);
        let mux_iface = ctx_pr.service("mux.io4").unwrap();
        let opt_out = Mux::<Io4>::new(mux_iface)
            .unwrap()
            .require_per_read("dynamic answer per poll")
            .unwrap();
        wait_snapshot(&sink, |s| s.is_none());
        let per_read_state = mux_iface.state("mirror.per_read").unwrap();
        let val = per_read_state.value(|v| v.map(<[u8]>::to_vec)).expect("mirror.per_read value");
        assert_eq!(String::from_utf8_lossy(&val), "ext.per_read dynamic answer per poll");
        drop(opt_out);
        wait_snapshot(&sink, |s| s.is_some_and(|b| b[..3] == [1, 0xCA, 0xFE]));
        assert!(per_read_state.value(|v| v.is_none_or(|b| b.is_empty())));
        assert!(t.bus.remove_plugin(&p_pr));

        drop(raw);
        assert!(t.bus.remove_plugin(&ext_emu));
        assert!(t.bus.remove_plugin(&mux_plugin));
        assert!(t.bus.remove_plugin(&frame_plugin));
    }

    /// How long a switch takes from `set` to the mirror slot, through `emulate.io4`, `mux.io4`
    /// and `frame.io4`. A measurement, not a check: `cargo test --release -p plugins
    /// propagation_latency -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn propagation_latency() {
        use std::sync::atomic::AtomicU64;
        use std::time::{Duration, Instant};

        use bus::{MirrorSink, ShmMirrorSpec};
        use srs_plugin::command::{serve_mux, Commands, Dispatcher, Mux};
        use srs_plugin::Import;

        /// The switch word of the last published report, and when it came.
        struct Sink {
            epoch: Instant,
            switches: AtomicU64,
        }
        impl MirrorSink for Sink {
            fn set_active(&self, _: bool) {}
            fn set_slot(&self, _: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>) {
                if let (Some(_), Some(b)) = (spec, data) {
                    let at = self.epoch.elapsed().as_nanos() as u64;
                    let word = u64::from(words(b, 29)[0]);
                    self.switches.store((at << 16) | word, Ordering::Release);
                }
            }
        }

        let t = crate::host::test::TestBus::new("SDEZ", "");
        let (_frame_plugin, frame_ctx) = t.plugin_with("frame.io4", &["frame.io4"], &[]);
        let transport = srs_plugin::device::Transport::Hid {
            path: r"\\?\hid#io4".into(),
            report_len: 64,
            period_us: 1000,
        };
        let sdk_dev = frame_ctx.register_transport("io4", &transport).unwrap();
        let bus_dev = t.bus.find_device("io4").unwrap();
        let sink = Arc::new(Sink { epoch: Instant::now(), switches: AtomicU64::new(0) });
        bus_dev.attach_mirror_sink(Arc::downgrade(&sink) as std::sync::Weak<dyn MirrorSink>);
        let disp = Dispatcher::provide(frame_ctx, "frame.io4", &[]).unwrap();
        sdk_dev.claim(crate::frame::Io4Board::attach(disp, sdk_dev).unwrap()).unwrap();
        let (_mux_plugin, mux_ctx) = t.plugin_with("mux.io4", &["mux.io4"], &["frame.io4"]);
        let frame = Commands::new(mux_ctx.service("frame.io4").unwrap()).unwrap();
        serve_mux(mux_ctx, "mux.io4", frame).unwrap();
        let (_emu_plugin, emu_ctx) = t.plugin_with("emulate.io4", &["io4"], &["mux.io4"]);
        let cmds = emu_ctx.service_as::<Mux<Io4>>().unwrap();
        Io4Board::init(emu_ctx, (*cmds).clone(), emu_ctx.provide("io4").unwrap(), Settings {})
            .unwrap();
        let (_, test_ctx) = t.plugin_with("tester", &[], &["io4"]);
        let io4 = Io4::new(test_ctx.service("io4").unwrap()).unwrap();
        let sw = io4.switch(0, 2).unwrap();
        let mut samples = Vec::new();
        let mut rng = 0x1234_5678_u64;
        for i in 0..2000u32 {
            let on = i % 2 == 0;
            let want = if on { 1 << 2 } else { 0 };
            // Like a player: the threads on the way are asleep when the input comes.
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            std::thread::sleep(Duration::from_micros(500 + (rng >> 33) % 1500));
            let start = sink.epoch.elapsed().as_nanos() as u64;
            sw.set(on);
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let cur = sink.switches.load(Ordering::Acquire);
                if cur & 0xFFFF == want && cur >> 16 >= start {
                    samples.push(((cur >> 16) - start) as f64 / 1000.0);
                    break;
                }
                assert!(Instant::now() < deadline, "no publish");
                std::hint::spin_loop();
            }
        }
        samples.sort_by(f64::total_cmp);
        let at = |p: f64| samples[((samples.len() - 1) as f64 * p) as usize];
        let mean = samples.iter().sum::<f64>() / samples.len() as f64;
        println!(
            "set -> mirror (us): p50 {:.1} p90 {:.1} p99 {:.1} max {:.1} mean {mean:.1}",
            at(0.5),
            at(0.9),
            at(0.99),
            at(1.0)
        );
    }
}
