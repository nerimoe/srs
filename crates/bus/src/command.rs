use std::sync::Arc;

use windows_sys::core::HRESULT;

/// One command, decoded from the wire or taken straight from an IOCTL.
pub struct Command<'a> {
    /// Which unit it is for when there are several (LED board 0 or 1).
    pub unit: u32,
    /// Request payload, without framing or checksum.
    pub data: &'a [u8],
    /// Reply payload, at most `out_cap` bytes. The device adds framing.
    pub out: Vec<u8>,
    pub out_cap: usize,
    /// Result byte of the reply, for protocols that have one. Preset to the usual one.
    pub status: u32,
    /// Whether a reply is sent at all. Preset to what the real hardware does.
    pub reply: bool,
}

impl<'a> Command<'a> {
    pub fn new(data: &'a [u8], out_cap: usize) -> Self {
        Self {
            unit: 0,
            data,
            out: Vec::new(),
            out_cap,
            status: 0,
            reply: true,
        }
    }
}

/// `S_OK`: handled. `S_FALSE`: ask the plugin loaded before. Failure: the command failed.
pub type CommandFn = Arc<dyn Fn(&mut Command) -> HRESULT + Send + Sync>;
