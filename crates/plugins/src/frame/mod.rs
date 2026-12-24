//! Built-in `frame.*` plugins: each claims its devices and turns what the game writes and reads into
//! commands and answers. They know how a device is spoken to, but not what any command does.

mod io4;
pub(crate) mod ioctl;
pub mod led15070;
pub mod led15093;
mod mirror;
pub(crate) mod nfc;
pub(crate) mod sg;
pub mod slider;
mod vfd;

use std::collections::BTreeSet;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use srs_plugin::command::Dispatcher;
use srs_plugin::device::{
    ChecksumKind, Device, Devices, EscapeMode, FramingMode, RawDevice, WireFraming,
};
use srs_plugin::plugin::register;
use srs_plugin::{Ctx, Plugin, Registrar, Result};

pub(crate) const fn sdk_framing(f: bus::WireFraming) -> WireFraming {
    WireFraming {
        mode: match f.mode {
            bus::FramingMode::Raw => FramingMode::Raw,
            bus::FramingMode::Delimited => FramingMode::Delimited,
        },
        sync: f.sync,
        escape: match f.escape {
            bus::EscapeMode::None => EscapeMode::None,
            bus::EscapeMode::Add => EscapeMode::Add,
            bus::EscapeMode::Sub => EscapeMode::Sub,
            bus::EscapeMode::Xor => EscapeMode::Xor,
        },
        esc: f.esc,
        esc_arg: f.esc_arg,
        include_sync: f.include_sync,
        len_offset: f.len_offset,
        len_bias: f.len_bias,
        min_body_len: f.min_body_len,
        checksum: match f.checksum {
            bus::ChecksumKind::None => ChecksumKind::None,
            bus::ChecksumKind::Sum => ChecksumKind::Sum,
            bus::ChecksumKind::NegSum => ChecksumKind::NegSum,
            bus::ChecksumKind::Xor => ChecksumKind::Xor,
        },
        checksum_start: f.checksum_start,
    }
}

#[cfg(test)]
pub(crate) use {io4::Board as Io4Board, nfc::Reader, vfd::Display};

/// How to speak to a device. Becomes a plugin as [`FrameParser`].
pub trait Parser: 'static {
    const DEVICE: &'static str;
    /// Name of the plugin, and of its service
    const PLUGIN: &'static str;
    const COMMANDS: &'static [(u32, &'static str)];
    /// Whether there may be several: those that plugins declare as of the kind `DEVICE`, under
    /// names of their own.
    const UNITS: bool = false;
    type Raw: RawDevice;

    fn raw(commands: Dispatcher, device: Device, unit: u32) -> Result<Self::Raw>;
}

pub struct FrameParser<P>(PhantomData<fn() -> P>);

impl<P: Parser> Plugin for FrameParser<P> {
    const NAME: &'static str = P::PLUGIN;
    const PROVIDES: &'static [&'static str] = &[P::PLUGIN];
    type Config = ();
    type Uses = Devices;

    fn start(ctx: Ctx, (): (), devices: Devices) -> Result<Self> {
        let commands = Dispatcher::provide(ctx, P::PLUGIN, P::COMMANDS)?;
        if !P::UNITS {
            let device = devices.get(P::DEVICE)?;
            device.claim(P::raw(commands, device, 0)?)?;
            return Ok(Self(PhantomData));
        }
        // The mux says here whether answers may be kept, before there is a device to keep them.
        let _ = commands.snapshot()?;
        // Those of this kind that the cabinet has, which the plugin of the game may say at any
        // time: each is taken once.
        let taken = Mutex::new(BTreeSet::new());
        let take = move || {
            let mut taken = taken.lock().unwrap();
            for declared in devices.declared() {
                let Some((_, unit)) = declared.kind.filter(|(kind, _)| kind == P::DEVICE) else {
                    continue;
                };
                if taken.contains(&declared.id) {
                    continue;
                }
                let raw = devices
                    .get(&declared.id)
                    .and_then(|device| device.claim(P::raw(commands.clone(), device, unit)?));
                match raw {
                    Ok(()) => drop(taken.insert(declared.id)),
                    Err(why) => ctx.log(format!("{}: {why}", declared.id)),
                }
            }
        };
        take();
        devices.interface().state("declare")?.subscribe(false, move |_| take())?;
        Ok(Self(PhantomData))
    }
}

macro_rules! parsers {
    ($($parser:ident: $device:literal, $commands:path, $raw:ty, $make:expr $(, units: $units:literal)?;)+) => {
        $(
            struct $parser;
            impl Parser for $parser {
                const DEVICE: &'static str = $device;
                const PLUGIN: &'static str = concat!("frame.", $device);
                const COMMANDS: &'static [(u32, &'static str)] = $commands;
                $(const UNITS: bool = $units;)?
                type Raw = $raw;
                fn raw(commands: Dispatcher, device: Device, unit: u32) -> Result<$raw> {
                    let make: fn(Dispatcher, Device, u32) -> Result<$raw> = $make;
                    make(commands, device, unit)
                }
            }
        )+
        pub const ALL: &[fn(&mut Registrar<'_>)] = &[$(register::<FrameParser<$parser>>),+];
    };
}

parsers! {
    Hwmon: "hwmon", ioctl::HWMON, Arc<ioctl::Ioctls>, |c, d, _| ioctl::Ioctls::hwmon(c, d);
    Io4: "io4", io4::COMMANDS, Arc<io4::Board>, |c, d, _| io4::Board::attach(c, d);
    Led15070: "led15070", led15070::COMMANDS, Arc<led15070::Board>, |c, d, u| led15070::Board::attach(c, d, u), units: true;
    Led15093: "led15093", led15093::COMMANDS, Arc<led15093::Board>, |c, d, u| led15093::Board::attach(c, d, u), units: true;
    Nfc: "nfc", nfc::COMMANDS, Arc<nfc::Reader>, |c, d, _| nfc::Reader::attach(c.waits(srs_sega::Nfc::WAIT_FOR_CARD), d);
    Nusec: "nusec", ioctl::NUSEC, Arc<ioctl::Ioctls>, |c, _, _| Ok(Arc::new(ioctl::Ioctls::new(c)));
    Slider: "slider", slider::COMMANDS, Arc<slider::Slider>, |c, d, _| slider::Slider::attach(c, d);
    Vfd: "vfd", vfd::COMMANDS, vfd::Display, |c, _, _| Ok(vfd::Display::new(c));
}
