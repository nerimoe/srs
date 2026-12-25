//! Minimal plugin DLL built for the `srs` integration tests.
//!
//! Claims `com7` as a raw echo/IOCTL device, optionally puts an Aime card on the reader, and
//! optionally stalls `nfc.get_fw_version` to verify that a stuck device does not delay others, or
//! panics to verify that the game does not notice.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use srs_plugin::abi::{HResult, S_OK};
use srs_plugin::command::Mux;
use srs_plugin::device::{Declared, Devices, RawDevice, Transport};
use srs_plugin::{config, export, Ctx, Flow, Import, Plugin, Result};
use srs_sega::{Card, Io4, Nfc};

const TEST_IOCTL: u32 = 0x8000_2000;

config! {
    struct Settings {
        stall_nfc_ms: u64 = 0,
        present_card: bool = false,
        panic_in: String = "",
        io4_answer_byte: u64 = 0,
        io4_reply_byte: u64 = 0,
        io4_per_read: String = "",
        log_io4: bool = false,
        watch: String = "",
        game_devices: String = "",
    }
}

struct TestPlugin {
    #[allow(dead_code)]
    nfc: Nfc,
    /// What keeps `com7` declared and taken.
    #[allow(dead_code)]
    com7: (srs_plugin::State, srs_plugin::Subscription),
}
export!(TestPlugin);

struct EchoPort {
    buf: Mutex<Vec<u8>>,
}

impl RawDevice for EchoPort {
    fn on_write(&self, data: &[u8]) -> HResult {
        let mut buf = self.buf.lock().unwrap();
        buf.extend_from_slice(b"RAW:");
        buf.extend_from_slice(data);
        S_OK
    }

    fn on_read(&self, out: &mut [u8]) -> std::result::Result<usize, HResult> {
        let mut buf = self.buf.lock().unwrap();
        let n = buf.len().min(out.len());
        out[..n].copy_from_slice(&buf[..n]);
        buf.drain(..n);
        Ok(n)
    }

    fn on_ioctl(
        &self,
        code: u32,
        data: &[u8],
        out: &mut [u8],
    ) -> Option<std::result::Result<usize, HResult>> {
        if code != TEST_IOCTL {
            return None;
        }
        let reply = [b"IOCTL:".as_slice(), data].concat();
        let n = reply.len().min(out.len());
        out[..n].copy_from_slice(&reply[..n]);
        Some(Ok(n))
    }
}

impl Plugin for TestPlugin {
    const NAME: &'static str = "test_plugin";
    type Config = Settings;
    type Uses = (Devices, Nfc, Mux<Nfc>);

    fn start(
        ctx: Ctx,
        config: Settings,
        (devices, nfc, mux): (Devices, Nfc, Mux<Nfc>),
    ) -> Result<Self> {
        // A device of its own: a COM port that nothing else uses, which it declares and takes.
        let port = Transport::Serial { port: 7, baud_rate: 115200 };
        let declared = devices.declare(&[Declared::new("com7", Some(port))])?;
        let taken = devices
            .when_device(ctx, "com7", |_, com7| com7.claim(EchoPort { buf: Mutex::default() }))?;
        let com7 = (declared, taken);

        if config.present_card {
            nfc.set_card(Some(Card::aime([
                0x01, 0x23, 0x45, 0x67, 0x89, 0x01, 0x23, 0x45, 0x67, 0x89,
            ])));
        }

        let stall_ms = config.stall_nfc_ms;
        if stall_ms > 0 {
            mux.on_command(move |cmd| match cmd.opcode {
                0x030 => {
                    // Tells the test that the command is in here, see `fake_game_stuck_nfc`.
                    if let Some(marker) = std::env::var_os("SRS_TEST_NFC_STALLED") {
                        let _ = std::fs::write(marker, b"");
                    }
                    std::thread::sleep(Duration::from_millis(stall_ms));
                    cmd.reply(b"STALLED");
                    srs_plugin::Flow::Stop
                }
                _ => srs_plugin::Flow::Continue,
            })?;
        }

        let answer_byte = config.io4_answer_byte as u8;
        if answer_byte != 0 {
            ctx.when_service("frame.io4", move |_, frame| {
                let mut report = [0u8; 64];
                report[0] = 0x01;
                report[34] = answer_byte;
                frame.state("answer.poll")?.set(&report);
                Ok(())
            })?;
        }

        if config.log_io4 {
            ctx.when_service("mux.io4", move |_, svc| {
                Mux::<Io4>::new(svc)?.on_done(move |rec| {
                    ctx.log(format!("io4_done: op=0x{:02x} mirrored={}", rec.opcode, rec.mirrored));
                })?;
                Ok(())
            })?;
        }

        let reply_byte = config.io4_reply_byte as u8;
        if reply_byte != 0 {
            ctx.when_service("mux.io4", move |_, svc| {
                Mux::<Io4>::new(svc)?.on_reply(move |cmd| {
                    if cmd.opcode == Io4::POLL && cmd.out().len() >= 37 {
                        cmd.out_mut()[36] = reply_byte;
                    }
                    Flow::Continue
                })?;
                Ok(())
            })?;
        }
        let per_read_reason = config.io4_per_read.clone();
        if !per_read_reason.is_empty() {
            let calls = Arc::new(AtomicU8::new(0));
            ctx.when_service("mux.io4", move |_, svc| {
                let mux = Mux::<Io4>::new(svc)?;
                let guard = mux.require_per_read(&per_read_reason)?;
                // Intentional: plugin unload/stop closes the connection automatically.
                std::mem::forget(guard);
                let calls = Arc::clone(&calls);
                mux.on_reply(move |cmd| {
                    if cmd.opcode == Io4::POLL && cmd.out().len() >= 38 {
                        let n = calls.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                        cmd.out_mut()[37] = n;
                    }
                    Flow::Continue
                })?;
                Ok(())
            })?;
        }

        if !config.watch.is_empty() {
            let watch = config.watch.clone();
            ctx.when(move |ctx, srs: srs_plugin::srs::Srs| {
                srs.set_watched(&[&watch])?;
                srs.on_file_written(move |path| ctx.log(format!("written: {path}")))
            })?;
        }

        if !config.game_devices.is_empty() {
            let devices = config.game_devices.clone();
            ctx.when_service("launch", move |_, launch| {
                let state = launch.state("game_devices")?;
                state.set(devices.as_bytes());
                Ok(state)
            })?;
        }

        ctx.on_stop(move || ctx.log("cleaned up"));

        match config.panic_in.as_str() {
            "init" => panic!("oops in init"),
            "callbacks" => {
                mux.on_command(|cmd| {
                    cmd.reply(b"half a rep");
                    panic!("oops in on_command")
                })?;
                mux.on_reply(|_| panic!("oops in on_reply"))?;
                nfc.on_polling_changed(|_| panic!("oops in a subscriber"))?;
            }
            _ => {}
        }

        Ok(Self { nfc, com7 })
    }
}
