//! Built-in `mux.*` plugins: let any number of plugins answer the commands of a device. They know
//! nothing about the device, so there is only one for all.

use std::marker::PhantomData;

use srs_plugin::builtin::{Hwmon, Io4, Led15070, Led15093, Net, Nfc, Nusec, Slider, Vfd};
use srs_plugin::command::{serve_mux, HasCommands};
use srs_plugin::plugin::register;
use srs_plugin::{Ctx, Frame, Plugin, Registrar, Result};

pub struct Multiplexer<D>(PhantomData<fn() -> D>);

impl<D: HasCommands> Plugin for Multiplexer<D> {
    const NAME: &'static str = D::MUX;
    const PROVIDES: &'static [&'static str] = &[D::MUX];
    type Config = ();
    type Uses = Frame<D>;

    fn start(ctx: Ctx, (): (), commands: Frame<D>) -> Result<Self> {
        serve_mux(ctx, D::MUX, *commands)?;
        Ok(Self(PhantomData))
    }
}

pub const ALL: &[fn(&mut Registrar<'_>)] = &[
    register::<Multiplexer<Hwmon>>,
    register::<Multiplexer<Io4>>,
    register::<Multiplexer<Led15070>>,
    register::<Multiplexer<Led15093>>,
    register::<Multiplexer<Net>>,
    register::<Multiplexer<Nfc>>,
    register::<Multiplexer<Nusec>>,
    register::<Multiplexer<Slider>>,
    register::<Multiplexer<Vfd>>,
];
