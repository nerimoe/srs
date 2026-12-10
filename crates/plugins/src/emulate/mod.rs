//! Built-in `emulate` plugin namespace, split into two orthogonal layers:
//! - `emulate.protocol.<dev>`: wire-protocol codecs (`io4`, `nfc`, `led15070`, `vfd`) that claim
//!   raw OS devices from `devices` and translate byte/HID streams into synchronous Command-Reply
//!   (`provides("protocol.<dev>")`).
//! - `emulate.handler.<dev>`: default command implementations and simple abstractions (`io4`,
//!   `nfc`, `led15070`, `vfd`, `nusec`, `hwmon`, `net`) (`provides("<dev>")`).

pub mod handler;
pub mod protocol;