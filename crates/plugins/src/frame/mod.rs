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
    ChecksumKind, Declared, Device, Devices, EscapeMode, FramingMode, RawDevice, WireFraming,
};
use srs_plugin::plugin::register;
use srs_plugin::{Ctx, Import, Interface, Plugin, Registrar, Result};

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
    /// `raw.<kind>` of `devices`, for the kind of device that this speaks with. It is there
    /// while the cabinet has such a device that srs handles, and lists them: this takes them
    /// all, and without one, this plugin and all that build on it do not run.
    type Kind: Kind;
    /// Name of the plugin, and of its service
    const PLUGIN: &'static str;
    const COMMANDS: &'static [(u32, &'static str)];
    type Raw: RawDevice;

    fn raw(commands: Dispatcher, device: Device, unit: u32) -> Result<Self::Raw>;
}

/// A service `raw.<kind>` of `devices`.
pub trait Kind: Import + Copy + Send + Sync + 'static {
    fn interface(&self) -> Interface;
}

pub struct FrameParser<P>(PhantomData<fn() -> P>);

impl<P: Parser> Plugin for FrameParser<P> {
    const NAME: &'static str = P::PLUGIN;
    const PROVIDES: &'static [&'static str] = &[P::PLUGIN];
    type Config = ();
    type Uses = (Devices, P::Kind);

    fn start(ctx: Ctx, (): (), (devices, kind): Self::Uses) -> Result<Self> {
        let commands = Dispatcher::provide(ctx, P::PLUGIN, P::COMMANDS)?;
        // The mux says here whether answers may be kept, before there is a device to keep them.
        let _ = commands.snapshot()?;
        // Those of this kind that srs handles, of which more may come at any time: each is taken
        // once.
        let listed = kind.interface().state("devices")?;
        let (taken, of_kind) = (Mutex::new(BTreeSet::new()), listed.clone());
        let take = move || {
            let mut taken = taken.lock().unwrap();
            let devices_of: Vec<Declared> = of_kind.value(|data| {
                let text = String::from_utf8_lossy(data.unwrap_or_default());
                text.lines().filter_map(Declared::parse).collect()
            });
            for declared in devices_of {
                if taken.contains(&declared.id) {
                    continue;
                }
                let unit = declared.of().1;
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
        listed.subscribe(false, move |_| take())?;
        Ok(Self(PhantomData))
    }
}

macro_rules! parsers {
    ($($parser:ident / $kind:ident: $device:literal, $commands:path, $raw:ty, $make:expr;)+) => {
        $(
            struct $parser;
            #[derive(Clone, Copy)]
            pub struct $kind(Interface);
            impl Import for $kind {
                const INTERFACE: &'static str = concat!("raw.", $device);
                fn new(interface: Interface) -> Result<Self> {
                    Ok(Self(interface))
                }
            }
            impl Kind for $kind {
                fn interface(&self) -> Interface {
                    self.0
                }
            }
            impl Parser for $parser {
                type Kind = $kind;
                const PLUGIN: &'static str = concat!("frame.", $device);
                const COMMANDS: &'static [(u32, &'static str)] = $commands;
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
    Hwmon / RawHwmon: "hwmon", ioctl::HWMON, Arc<ioctl::Ioctls>, |c, d, _| ioctl::Ioctls::hwmon(c, d);
    Io4 / RawIo4: "io4", io4::COMMANDS, Arc<io4::Board>, |c, d, _| io4::Board::attach(c, d);
    Led15070 / RawLed15070: "led15070", led15070::COMMANDS, Arc<led15070::Board>, |c, d, u| led15070::Board::attach(c, d, u);
    Led15093 / RawLed15093: "led15093", led15093::COMMANDS, Arc<led15093::Board>, |c, d, u| led15093::Board::attach(c, d, u);
    Nfc / RawNfc: "nfc", nfc::COMMANDS, Arc<nfc::Reader>, |c, d, _| nfc::Reader::attach(c.waits(srs_sega::Nfc::WAIT_FOR_CARD), d);
    Nusec / RawNusec: "nusec", ioctl::NUSEC, Arc<ioctl::Ioctls>, |c, _, _| Ok(Arc::new(ioctl::Ioctls::new(c)));
    Slider / RawSlider: "slider", slider::COMMANDS, Arc<slider::Slider>, |c, d, _| slider::Slider::attach(c, d);
    Vfd / RawVfd: "vfd", vfd::COMMANDS, vfd::Display, |c, _, _| Ok(vfd::Display::new(c));
}
