use std::sync::Arc;

use crate::interface::HookFlow;
use crate::plugin::Plugin;

pub type CommandFn = Arc<dyn Fn(&mut Command) -> HookFlow + Send + Sync>;

/// Ordered device hook chain: non-default handlers first (last-loaded first), then default
/// handlers (last-loaded first). Matches `bus::Hook` ordering exactly.
pub(crate) type Chain = Arc<[(Arc<Plugin>, bool, CommandFn)]>;

/// One command, decoded from the wire or taken straight from an IOCTL.
pub struct Command<'a> {
    pub opcode: u32,
    /// Which unit it is for when there are several (LED board 0 or 1).
    pub unit: u32,
    /// Request payload, without framing or checksum.
    pub data: &'a [u8],
    /// Reply payload, at most `out_cap` bytes. The device adds framing.
    pub out: Vec<u8>,
    pub out_cap: usize,
    /// Protocol status byte (serial devices) or Win32 error code (IOCTL devices). Preset to 0 / OK.
    pub status: u32,
    /// Whether a reply is sent at all. Preset to what the real hardware does.
    pub reply: bool,
    pub(crate) handled: bool,
}

impl<'a> Command<'a> {
    pub fn new(data: &'a [u8], out_cap: usize) -> Self {
        Self::with_buffer(data, out_cap, Vec::new())
    }

    /// Like `new`, but writes the reply into `buffer`, so a caller that runs many commands
    /// allocates only once. Get it back with `into_out`.
    pub fn with_buffer(data: &'a [u8], out_cap: usize, mut buffer: Vec<u8>) -> Self {
        buffer.clear();
        Self {
            opcode: 0,
            unit: 0,
            data,
            out: buffer,
            out_cap,
            status: 0,
            reply: true,
            handled: false,
        }
    }

    pub fn into_out(self) -> Vec<u8> {
        self.out
    }

    pub fn handled(&self) -> bool {
        self.handled
    }

    pub fn set_handled(&mut self, handled: bool) {
        self.handled = handled;
    }
}
