use srs_plugin::command::Handlers;
use srs_plugin::{config, Ctx, Export, Flow, MergeMode, Result};
use srs_sega as builtin;

use super::Emulator;

const GET_CPU_TEMP: u32 = (0x8000 << 16) | (1 << 14) | (0x800 << 2);
const DEFAULT_CPU_TEMP: [u8; 4] = 52u32.to_le_bytes();

pub struct Hwmon;

config! {
    #[name(en = "Temperatures (emulated)", zh = "温度监控（模拟）", ja = "温度（エミュレート）")]
    #[doc(
        en = "Reports the temperature of the board to the game, in place of the driver of SEGA.",
        zh = "向游戏报告主板温度，代替 SEGA 的驱动。",
        ja = "SEGA のドライバーの代わりに、基板の温度をゲームに通知します。",
    )]
    pub struct Settings {}
}

impl Emulator for Hwmon {
    const NAME: &'static str = "hwmon";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const PLUGIN: &'static str = "emulate.hwmon";
    type Device = builtin::Hwmon;
    type Config = Settings;

    fn init(_ctx: Ctx, commands: Handlers, svc: Export, _: Settings) -> Result<()> {
        let cpu_temp = svc.state("cpu_temp", MergeMode::Highest)?;
        commands.refresh_on(&cpu_temp)?;
        let snapshots = commands.snapshot_publisher();
        commands.on_command(move |cmd| match cmd.opcode {
            GET_CPU_TEMP => {
                let reply = cpu_temp.value(|data| {
                    data.and_then(|d| <[u8; 4]>::try_from(d).ok()).unwrap_or(DEFAULT_CPU_TEMP)
                });
                cmd.reply(&reply);
                cmd.keep();
                Flow::Stop
            }
            _ => Flow::Continue,
        })?;
        snapshots.publish();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::host::test::TestDevices as _;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use bus::{MirrorSink, ShmMirrorSpec, MAX_MIRROR_SLOTS};
    use srs_plugin::command::{serve_mux, Commands, Dispatcher, Mux};

    use super::*;

    #[test]
    fn hwmon_ioctl_answer_mirror_updates_when_cpu_temp_changes() {
        #[derive(Default)]
        struct Sink(Mutex<[Option<Vec<u8>>; MAX_MIRROR_SLOTS]>);
        impl MirrorSink for Sink {
            fn set_active(&self, _active: bool) {}
            fn set_slot(&self, slot: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>) {
                self.0.lock().unwrap()[slot] = spec.and(data).map(<[u8]>::to_vec);
            }
        }

        let t = crate::host::test::TestBus::new("SDEZ", "");
        let (_fp, frame_ctx) = t.plugin_with("frame.hwmon", &["frame.hwmon"], &[]);
        let dev = frame_ctx
            .register_transport(
                "hwmon",
                &srs_plugin::device::Transport::Ioctl { path: r"\\.\sghwmonitor".into() },
            )
            .unwrap();
        let sink = Arc::new(Sink::default());
        t.bus
            .find_device("hwmon")
            .unwrap()
            .attach_mirror_sink(Arc::downgrade(&sink) as std::sync::Weak<dyn MirrorSink>);
        let disp = Dispatcher::provide(frame_ctx, "frame.hwmon", &[]).unwrap();
        let raw = crate::frame::ioctl::Ioctls::hwmon(disp, dev).unwrap();
        dev.claim(raw).unwrap();

        let (_mp, mux_ctx) = t.plugin_with("mux.hwmon", &["mux.hwmon"], &["frame.hwmon"]);
        serve_mux(
            mux_ctx,
            "mux.hwmon",
            Commands::new(mux_ctx.service("frame.hwmon").unwrap()).unwrap(),
        )
        .unwrap();
        let (_ep, emu_ctx) = t.plugin_with("emulate.hwmon", &["hwmon"], &["mux.hwmon"]);
        let cmds = emu_ctx.service_as::<Mux<builtin::Hwmon>>().unwrap();
        Hwmon::init(emu_ctx, (*cmds).clone(), emu_ctx.provide("hwmon").unwrap(), Settings {})
            .unwrap();

        let (_, test_ctx) = t.plugin_with("tester", &[], &["hwmon"]);
        let temp_state = test_ctx.service("hwmon").unwrap().state("cpu_temp").unwrap();
        let wait_val = |expected: u32| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if sink
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|s| s.as_deref() == Some(&expected.to_le_bytes()))
                {
                    return;
                }
                assert!(Instant::now() < deadline, "timed out waiting for cpu_temp {expected}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        wait_val(52);
        temp_state.set(&67u32.to_le_bytes());
        wait_val(67);
    }
}
