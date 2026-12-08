//! COM ports nothing else emulates, for plugins that bring their own device.

use std::sync::{Arc, Once, RwLock};

use windows_sys::core::HRESULT;

use bus::{Bus, Device};
use winhook::dprintf;
use winhook::iohook::{iohook_invoke_next, iohook_push_handler, Irp};

use crate::device::SerialDevice;

static PORTS: RwLock<Vec<Arc<SerialDevice>>> = RwLock::new(Vec::new());
static HOOK: Once = Once::new();

/// `used` are the ports of emulated devices.
pub fn init(used: Vec<u32>, bus: &Bus) {
    *USED.write().unwrap() = used;
    bus.set_port_factory(add);
}

static USED: RwLock<Vec<u32>> = RwLock::new(Vec::new());

fn add(bus: &Bus, port_no: u32) -> Option<Arc<Device>> {
    if USED.read().unwrap().contains(&port_no) {
        dprintf!("Ports: COM{port_no} belongs to an emulated device, use that device's name\n");
        return None;
    }
    let device = bus.add_device(&format!("com{port_no}"), None, &[]);
    let port = SerialDevice::new(port_no, 115200, device.clone()).ok()?;
    PORTS.write().unwrap().push(Arc::new(port));
    HOOK.call_once(|| _ = iohook_push_handler(handle_irp));
    Some(device)
}

fn handle_irp(irp: &mut Irp) -> HRESULT {
    let port = PORTS.read().unwrap().iter().find(|port| port.matches(irp)).cloned();
    match port {
        // Without a plugin behind it, the port swallows everything.
        Some(port) => port.handle_irp(irp, |received| {
            received.clear();
            Vec::new()
        }),
        None => iohook_invoke_next(irp),
    }
}
