//! COM ports nothing else emulates, for plugins that bring their own device.

use std::sync::{Arc, OnceLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use bus::{Bus, Endpoint};
use winhook::dprintf;
use winhook::iohook::{iohook_invoke_next, iohook_push_handler, Irp};

use crate::device::SerialDevice;

static PORTS: OnceLock<Vec<SerialDevice>> = OnceLock::new();

/// Registers the port factory on `bus` (in `srs.exe`). `used` are the ports of emulated devices.
pub fn register(used: Vec<u32>, bus: &Bus) {
    bus.set_port_factory(move |bus, port_no| {
        if used.contains(&port_no) {
            dprintf!("Ports: COM{port_no} belongs to an emulated device, use that device's name\n");
            return None;
        }
        Some(bus.add_device(&format!("com{port_no}"), None, &[]))
    });
}

/// Hooks the extra COM ports that plugins claimed in `srs.exe`.
pub fn init(ports: Vec<(u32, Arc<dyn Endpoint>)>) -> HRESULT {
    if ports.is_empty() {
        return S_OK;
    }
    let mut serials = Vec::with_capacity(ports.len());
    for (port_no, device) in ports {
        match SerialDevice::new(port_no, 115200, device) {
            Ok(serial) => {
                dprintf!("Ports: hooked COM{port_no} for plugin\n");
                serials.push(serial);
            }
            Err(hr) => return hr,
        }
    }
    let _ = PORTS.set(serials);
    iohook_push_handler(handle_irp)
}

fn handle_irp(irp: &mut Irp) -> HRESULT {
    let port = PORTS.get().into_iter().flatten().find(|port| port.matches(irp));
    match port {
        // Without a plugin behind it, the port swallows everything.
        Some(port) => port.handle_irp(irp, |received| {
            received.clear();
            Vec::new()
        }),
        None => iohook_invoke_next(irp),
    }
}
