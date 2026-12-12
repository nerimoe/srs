//! Turns `aimeio` / `mai2io` / `mu3io` DLLs of segatools into plugins. A DLL that also is a real
//! plugin never gets here, so it can support both srs and segatools. Every symbol is optional.
//!
//! A DLL is set up for everything it does, whatever the game, as one part of it may need another:
//! the aimeio of MU3Input only reads cards once its mu3io has been set up.

mod aime;
mod mai2;
mod mu3;

use srs_plugin::abi::HResult;
use srs_plugin::{Error, Registrar, Result};

use crate::loader::Library;

pub fn register(reg: &mut Registrar<'_>) {
    // The DLLs cannot be started again, so whoever loads them has to stay.
    reg.name("legacy").resident();
    reg.on_init(|ctx| {
        ctx.add_loader(|file, reg| {
            let has_aime = file.has_export("aime_io_nfc_poll");
            let has_mai2 = file.has_export("mai2_io_poll");
            let has_mu3 = file.has_export("mu3_io_poll");
            if !has_aime && !has_mai2 && !has_mu3 {
                return false;
            }
            reg.name(file.stem()).resident();
            let path = file.path().to_path_buf();
            reg.on_init(move |ctx| {
                let lib = Library::load(&path).map_err(Error)?;
                // A DLL may implement several, and only some of them may work here. Cards come
                // last, as they may depend on the others.
                let results = [
                    has_mai2.then(|| mai2::attach(&lib, ctx)),
                    has_mu3.then(|| mu3::attach(&lib, ctx)),
                    has_aime.then(|| aime::attach(&lib, ctx)),
                ];
                let works = results.iter().flatten().any(Result::is_ok);
                for result in results.into_iter().flatten() {
                    match result {
                        Err(Error(why)) if works => ctx.log(why),
                        other => other?,
                    }
                }
                Ok(())
            });
            true
        })
    });
}

fn check_version(api: &str, version: u16) -> Result<()> {
    match version {
        0..0x0200 => Ok(()),
        _ => Err(Error(format!("unsupported {api} API version 0x{version:04x}"))),
    }
}

fn check_init(function: &str, hr: HResult) -> Result<()> {
    match hr {
        0.. => Ok(()),
        _ => Err(Error(format!("{function} failed: 0x{:08x}", hr as u32))),
    }
}
