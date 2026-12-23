//! The ground slider of CHUNITHM: its touch cells and its lights.

use srs_plugin::command::Handlers;
use srs_plugin::control::Control;
use srs_plugin::{config, Ctx, Export, Flow, MergeMode, Result, State};
use srs_sega::{self as builtin, SLIDER_CELLS, SLIDER_COLUMNS};

use super::Emulator;

/// What the slider says about itself, as segatools has it.
const BOARD_INFO: &[u8; 16] = b"15330   \xA006712\xFF\x90";

pub struct Slider;

config! {
    #[name(en = "Slider (emulated)", zh = "滑条（模拟）", ja = "スライダー（エミュレート）")]
    #[doc(
        en = "The touch slider of CHUNITHM that the game talks to, emulated by srs. Inputs from the keyboard and other plugins reach the game through it.",
        zh = "游戏所连接的中二节奏触摸滑条，由 srs 模拟。键盘等插件的输入经由它送给游戏。",
        ja = "ゲームが接続する CHUNITHM のタッチスライダー。srs がエミュレートします。キーボードなどのプラグインの入力は、これを経由してゲームに届きます。",
    )]
    pub struct Settings {}
}

impl Emulator for Slider {
    const NAME: &'static str = "slider";
    const CATEGORY: srs_plugin::Category = srs_sega::category::INPUT;
    const PLUGIN: &'static str = "emulate.slider";
    type Device = builtin::Slider;
    type Config = Settings;

    fn init(_ctx: Ctx, commands: Handlers, svc: Export, _: Settings) -> Result<()> {
        let touch = svc.state("touch", MergeMode::Max)?;
        // The upper and the lower cell of each column.
        let mut columns = Vec::with_capacity(SLIDER_COLUMNS);
        for c in 1..=SLIDER_COLUMNS {
            let parts = [(".up", ", upper", "上", "上"), (".down", ", lower", "下", "下")];
            let mut states = Vec::with_capacity(parts.len());
            for (at, (part, en, zh, ja)) in parts.into_iter().enumerate() {
                let name = format!("column.{c}{part}");
                let state = svc.state(&name, MergeMode::Max)?;
                svc.describe(
                    &name,
                    &Control::pressure()
                        .advanced()
                        .group("slider")
                        .group_texts(&[("en", "Slider"), ("zh", "滑条"), ("ja", "スライダー")])
                        .order((c * 2 + at) as u16)
                        .text("en", &format!("Slider column {c}{en}"), "")
                        .text("zh", &format!("滑条第 {c} 列{zh}"), "")
                        .text("ja", &format!("スライダー列 {c}{ja}"), ""),
                )?;
                commands.refresh_on(&state)?;
                states.push(state);
            }
            let [up, down] = <[_; 2]>::try_from(states).ok().expect("two of them");
            columns.push((up, down));
        }
        let lights = svc.state("slider.lights", MergeMode::Latest)?;
        commands.refresh_on(&touch)?;
        let snapshots = commands.snapshot_publisher();
        commands.on_command(move |cmd| {
            match cmd.opcode {
                builtin::Slider::REPORT => {
                    let mut cells = [0u8; SLIDER_CELLS];
                    touch.value(|data| {
                        if let Some(data) = data {
                            for (cell, &pressure) in cells.iter_mut().zip(data) {
                                *cell = pressure;
                            }
                        }
                    });
                    // Columns from the left, cells from the right, the upper one first.
                    let pressure = |state: &State| {
                        state.value(|data| data.and_then(|d| d.first().copied()).unwrap_or(0))
                    };
                    for (i, (up, down)) in columns.iter().enumerate() {
                        let at = (SLIDER_COLUMNS - 1 - i) * 2;
                        cells[at] = cells[at].max(pressure(up));
                        cells[at + 1] = cells[at + 1].max(pressure(down));
                    }
                    cmd.reply(&cells);
                }
                // Brightness, then the colors.
                0x02 => {
                    if let Some(colors) = cmd.data.get(1..) {
                        lights.set(colors);
                    }
                }
                0x03 | 0x04 | 0x09 | 0x0A | 0x10 => {}
                0xF0 => {
                    let mut info = [0u8; 32];
                    info[..BOARD_INFO.len()].copy_from_slice(BOARD_INFO);
                    cmd.reply(&info);
                }
                _ => return Flow::Continue,
            }
            cmd.keep();
            Flow::Stop
        })?;
        snapshots.publish();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use srs_sega::Slider as Touch;

    use super::*;
    use crate::emulate::test::Rig;
    use crate::frame::slider::{frames, request, Slider as Frame};

    #[test]
    fn reports_the_hardest_touch_of_all_plugins() {
        let rig = Rig::new("slider", "", "SDHD", Frame::new);
        let touch = rig.service_as::<Touch>().touch().unwrap();
        let mut cells = [0u8; SLIDER_CELLS];
        cells[0] = 40;
        touch.set(&cells);
        let (_, other) = rig.plugin_using("other", &["slider"]);
        let other = other.service_as::<Touch>().unwrap().touch().unwrap();
        cells[0] = 10;
        cells[31] = 128;
        other.set(&cells);

        let info = rig.device.process(&request(0xF0, &[]));
        assert_eq!(frames(&info)[0].1[..16], *BOARD_INFO);
        rig.device.process(&request(0x03, &[]));
        let mut out = [0u8; 256];
        let n = srs_plugin::device::RawDevice::on_read(&rig.device, &mut out).unwrap();
        let report = &frames(&out[..n])[0];
        assert_eq!(report.0 as u32, builtin::Slider::REPORT);
        assert_eq!((report.1[0], report.1[1], report.1[31]), (40, 0, 128));
    }

    #[test]
    fn columns_count_from_the_left() {
        let rig = Rig::new("slider", "", "SDHD", Frame::new);
        let slider = rig.service_as::<Touch>();
        let _c1 = [slider.column_up(1).unwrap(), slider.column_down(1).unwrap()];
        _c1.iter().for_each(|cell| {
            cell.set(&[128]);
        });
        let _c16 = [slider.column_up(16).unwrap(), slider.column_down(16).unwrap()];
        _c16.iter().for_each(|cell| {
            cell.set(&[60]);
        });
        rig.device.process(&request(0x03, &[]));
        let mut out = [0u8; 256];
        let n = srs_plugin::device::RawDevice::on_read(&rig.device, &mut out).unwrap();
        let cells = &frames(&out[..n])[0].1;
        // The cells count from the right, so the leftmost column is last.
        assert_eq!(cells[30..32], [128, 128]);
        assert_eq!(cells[0..2], [60, 60]);
        assert_eq!(cells[2..30], [0; 28]);
    }

    #[test]
    fn the_cells_of_a_column_are_pressed_alone() {
        let rig = Rig::new("slider", "", "SDHD", Frame::new);
        let slider = rig.service_as::<Touch>();
        let up = slider.column_up(1).unwrap();
        up.set(&[100]);
        let down = slider.column_down(16).unwrap();
        down.set(&[50]);
        let all = slider.touch().unwrap();
        let mut touch = [0u8; SLIDER_CELLS];
        touch[28..30].fill(70);
        all.set(&touch);
        let harder = slider.column_up(2).unwrap();
        harder.set(&[90]);
        rig.device.process(&request(0x03, &[]));
        let mut out = [0u8; 256];
        let n = srs_plugin::device::RawDevice::on_read(&rig.device, &mut out).unwrap();
        let cells = &frames(&out[..n])[0].1;
        // The cells count from the right, the upper one of a column first.
        assert_eq!(cells[30..32], [100, 0]);
        assert_eq!(cells[0..2], [0, 50]);
        // With what sets all cells at once, the harder one counts.
        assert_eq!(cells[28..30], [90, 70]);
    }

    #[test]
    fn lights_reach_plugins() {
        let rig = Rig::new("slider", "", "SDHD", Frame::new);
        let log = rig.record("slider", &["slider.lights"]);
        let mut payload = vec![0x28];
        payload.extend((0..96).map(|i| i as u8));
        assert!(rig.device.process(&request(0x02, &payload)).is_empty());
        assert_eq!(rig.recorded(&log)[0].1, payload[1..]);
    }

    #[test]
    fn slider_scan_mirror_tracks_scan_start_stop_and_touches() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        use bus::{MirrorKind, MirrorSink, ShmMirrorSpec, MAX_MIRROR_SLOTS};
        use srs_plugin::command::{serve_mux, Commands, Dispatcher, Mux};

        type Slots = [Option<(u8, Vec<u8>)>; MAX_MIRROR_SLOTS];
        #[derive(Default)]
        struct Sink(Mutex<Slots>);
        impl MirrorSink for Sink {
            fn set_active(&self, _active: bool) {}
            fn set_slot(&self, slot: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>) {
                self.0.lock().unwrap()[slot] = spec.zip(data).map(|(s, d)| (s.kind, d.to_vec()));
            }
        }

        let t = crate::host::test::TestBus::new("SDHD", "");
        let (_fp, frame_ctx) = t.plugin_with("frame.slider", &["frame.slider"], &[]);
        let dev = frame_ctx
            .register_transport(
                "slider",
                &srs_plugin::device::Transport::Serial {
                    port: 1,
                    baud_rate: 115200,
                    throttle_async_read: false,
                },
            )
            .unwrap();
        let sink = Arc::new(Sink::default());
        t.bus
            .find_device("slider")
            .unwrap()
            .attach_mirror_sink(Arc::downgrade(&sink) as std::sync::Weak<dyn MirrorSink>);
        let disp = Dispatcher::provide(frame_ctx, "frame.slider", &[]).unwrap();
        let raw = crate::frame::slider::Slider::attach(disp, dev).unwrap();
        dev.claim(raw).unwrap();

        let (_mp, mux_ctx) = t.plugin_with("mux.slider", &["mux.slider"], &["frame.slider"]);
        serve_mux(
            mux_ctx,
            "mux.slider",
            Commands::new(mux_ctx.service("frame.slider").unwrap()).unwrap(),
        )
        .unwrap();
        let (_ep, emu_ctx) = t.plugin_with("emulate.slider", &["slider"], &["mux.slider"]);
        let cmds = emu_ctx.service_as::<Mux<builtin::Slider>>().unwrap();
        Slider::init(emu_ctx, (*cmds).clone(), emu_ctx.provide("slider").unwrap(), Settings {})
            .unwrap();

        let (_, test_ctx) = t.plugin_with("tester", &[], &["slider"]);
        let touch = test_ctx.service_as::<Touch>().unwrap().touch().unwrap();
        let raw_dev = t.bus.find_device("slider").unwrap().raw().unwrap();

        let wait_stream = |pred: &dyn Fn(Option<&[u8]>) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let found = sink.0.lock().unwrap().iter().find_map(|s| {
                    s.as_ref()
                        .filter(|(k, _)| *k == MirrorKind::SerialStream as u8)
                        .map(|(_, d)| d.clone())
                });
                if pred(found.as_deref()) {
                    return found;
                }
                assert!(Instant::now() < deadline, "timed out waiting for slider stream slot");
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        // Initially not scanning -> SerialStream slot is empty; WriteBehind slot is active.
        wait_stream(&|s| s.is_none());
        assert_eq!(raw_dev.on_open(), 0);
        assert_eq!(raw_dev.on_write(&request(0x03, &[])), 0); // scan_start
        let body = wait_stream(&|s| s.is_some()).unwrap();
        assert_eq!(&body[..4], &[0xFF, 0x01, 32, 0]);

        let mut cells = [0u8; SLIDER_CELLS];
        cells[0] = 99;
        touch.set(&cells);
        wait_stream(&|s| s.is_some_and(|b| b.get(3) == Some(&99)));

        // Write-behind 0x02 updates slider.lights via `on_write_behind`.
        let mut led_payload = vec![0x28];
        led_payload.extend([7u8; 96]);
        let lights_state = test_ctx.service("slider").unwrap().state("slider.lights").unwrap();
        assert_eq!(raw_dev.on_write_behind(&request(0x02, &led_payload)), 0);
        let deadline = Instant::now() + Duration::from_millis(500);
        while !lights_state.value(|v| v.is_some_and(|b| b == vec![7u8; 96])) {
            assert!(Instant::now() < deadline, "write-behind did not update slider.lights");
            std::thread::sleep(Duration::from_millis(2));
        }

        // scan_stop clears SerialStream slot.
        assert_eq!(raw_dev.on_write(&request(0x04, &[])), 0);
        wait_stream(&|s| s.is_none());
    }
}
