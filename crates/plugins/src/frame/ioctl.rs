//! Devices without frames: every IOCTL is a command already.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use srs_plugin::abi::{HResult, S_OK};
use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorKind, MirrorSpec, RawDevice};
use srs_plugin::{Result as PluginResult, State};

pub struct Ioctls {
    commands: Dispatcher,
    mirror_slot: Option<(u32, State)>,
    enabled: Arc<AtomicBool>,
}

impl Ioctls {
    pub fn new(commands: Dispatcher) -> Self {
        Self { commands, mirror_slot: None, enabled: Arc::new(AtomicBool::new(false)) }
    }

    pub fn hwmon(commands: Dispatcher, device: Device) -> PluginResult<Self> {
        let code = HWMON[0].0;
        let state = commands.answer_state("cpu_temp")?;
        device.mirror("cpu_temp", &MirrorSpec::ioctl(code), &state)?;
        let enabled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&enabled);
        let st = state.clone();
        let build = commands.clone();
        commands.on_snapshot(move |on| {
            flag.store(on, Ordering::Release);
            if !on {
                st.release();
                return;
            }
            let mut out = [0u8; 64];
            let ans = build.dispatch_mirror_build(0, 0, code, &[], &mut out, 0, true);
            if ans.answered && ans.status == 0 {
                st.set(&out[..ans.len]);
            } else {
                st.release();
            }
        })?;
        Ok(Self { commands, mirror_slot: Some((code, state)), enabled })
    }
}

impl RawDevice for Ioctls {
    fn on_open(&self) -> HResult {
        self.commands.opened(0, true);
        S_OK
    }

    fn on_close(&self) {
        self.commands.opened(0, false);
        if let Some((_, st)) = &self.mirror_slot {
            if !self.enabled.load(Ordering::Acquire) {
                st.release();
            }
        }
    }

    fn on_write(&self, _data: &[u8]) -> HResult {
        S_OK
    }

    fn on_read(&self, _out: &mut [u8]) -> Result<usize, HResult> {
        Ok(0)
    }

    fn on_ioctl(&self, code: u32, data: &[u8], out: &mut [u8]) -> Option<Result<usize, HResult>> {
        let answer = self.commands.dispatch(0, code, data, out, 0, true);
        match (answer.answered, answer.status) {
            (false, _) => None,
            (true, 0) => Some(Ok(answer.len)),
            (true, status) => Some(Err(winhook::hr_from_win32(status))),
        }
    }

    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        if event.kind == MirrorKind::Ioctl {
            self.commands.record_mirrored(0, 0, event.code, event.req, event.reply, 0);
        }
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.commands.record_mirror_overflow(delta, total);
    }
}

pub const HWMON: &[(u32, &str)] = &[((0x8000 << 16) | (1 << 14) | (0x800 << 2), "get_cpu_temp")];

/// Not real IOCTLs, but what the hook DLL asks on behalf of Windows
pub const NET: &[(u32, &str)] = &[(0x01, "dns_resolve"), (0x02, "get_netenv")];

const fn nusec_ioctl(function: u32, access: u32) -> u32 {
    (0x22 << 16) | (access << 14) | (function << 2)
}

pub const NUSEC: &[(u32, &str)] = &[
    (nusec_ioctl(0x845, 2), "ping"),
    (nusec_ioctl(0x854, 3), "get_play_count"),
    (nusec_ioctl(0x855, 3), "add_play_count"),
    (nusec_ioctl(0x862, 3), "erase_trace_log"),
    (nusec_ioctl(0x863, 3), "td_erase_used"),
    (nusec_ioctl(0x864, 3), "put_trace_log"),
    (nusec_ioctl(0x865, 3), "get_trace_log"),
    (nusec_ioctl(0x866, 3), "get_trace_log_state"),
    (nusec_ioctl(0x867, 3), "get_nvram_available"),
    (nusec_ioctl(0x871, 3), "get_billing_ca_cert"),
    (nusec_ioctl(0x872, 3), "get_billing_pubkey"),
    (nusec_ioctl(0x881, 3), "get_play_limit"),
    (nusec_ioctl(0x882, 3), "put_play_limit"),
    (nusec_ioctl(0x883, 3), "get_nearfull"),
    (nusec_ioctl(0x884, 3), "put_nearfull"),
    (nusec_ioctl(0x893, 3), "get_nvram_geometry"),
];
