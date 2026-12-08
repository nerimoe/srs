use std::sync::OnceLock;

use windows_sys::core::HRESULT;

use bus::{Bus, CommandNames};
use winhook::iohook::{iohook_invoke_next, iohook_push_handler, Irp};

use crate::device::IoctlDevice;

const COMMANDS: CommandNames = &[
    // CTL_CODE(0x8000, 0x800, METHOD_BUFFERED, FILE_READ_ACCESS)
    ((0x8000 << 16) | (1 << 14) | (0x800 << 2), "get_cpu_temp"),
];

static HWMON: OnceLock<IoctlDevice> = OnceLock::new();

pub fn init(bus: &Bus) -> HRESULT {
    match IoctlDevice::new(r"\\.\sghwmonitor", bus.add_device("hwmon", None, COMMANDS)) {
        Ok(dev) => _ = HWMON.set(dev),
        Err(hr) => return hr,
    }
    iohook_push_handler(handle_irp)
}

fn handle_irp(irp: &mut Irp) -> HRESULT {
    match HWMON.get() {
        Some(dev) if dev.matches(irp) => dev.handle_irp(irp),
        _ => iohook_invoke_next(irp),
    }
}
