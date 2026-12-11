//! Turns old `aimeio` / `mai2io` DLLs into plugins. A DLL that also is a real plugin never gets
//! here, so it can support both srs and segatools. Every symbol is optional.

mod aime;
mod mai2;

use srs_plugin::abi::HResult;
use srs_plugin::{Error, Registrar, Result};

use crate::loader::Library;

pub fn register(reg: &mut Registrar<'_>) {
    // The DLLs cannot be started again, so whoever loads them has to stay.
    reg.name("legacy").resident();
    reg.on_init(|host| {
        host.add_loader(|file, reg| {
            let has_aime = file.has_export("aime_io_nfc_poll");
            let has_mai2 = file.has_export("mai2_io_poll");
            if !has_aime && !has_mai2 {
                return false;
            }
            reg.name(file.stem()).resident();
            let path = file.path().to_path_buf();
            reg.on_init(move |host| {
                let lib = Library::load(&path).map_err(Error)?;
                // A DLL may implement both, and only one of them may work here.
                let results = [
                    has_aime.then(|| aime::attach(&lib, host)),
                    has_mai2.then(|| mai2::attach(&lib, host)),
                ];
                let works = results.iter().flatten().any(Result::is_ok);
                for result in results.into_iter().flatten() {
                    match result {
                        Err(Error(why)) if works => host.log(why),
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
