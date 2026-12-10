//! The `emulate` plugin namespace, split into three orthogonal layers:
//! - `emulate.transport`: declarative physical OS transports (`serial`, `hid`, `ioctl`, `net`).
//! - `emulate.protocol.<dev>`: wire-protocol codecs (`io4`, `nfc`, `led15070`, `vfd`) that claim
//!   raw transports and translate byte/HID streams into synchronous Command-Reply dispatches.
//! - `emulate.handler.<dev>`: default command implementations and simple abstractions (`io4`,
//!   `nfc`, `led15070`, `vfd`, `nusec`, `hwmon`, `net`).

pub mod handler;
pub mod protocol;
pub mod transport;