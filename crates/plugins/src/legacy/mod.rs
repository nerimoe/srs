//! Turns old `aimeio` / `mai2io` DLLs into plugins. A DLL that also is a real plugin never gets
//! here, so it can support both srs and segatools. Every symbol is optional.

mod aime;
mod mai2;

use srs_plugin::abi::HResult;
use srs_plugin::{Error, Host, Plugin, Result};

use crate::loader::Library;

pub fn init(host: Host) -> Result<()> {
    host.add_loader(|file| {
        if !file.has_export("aime_io_nfc_poll") && !file.has_export("mai2_io_poll") {
            return None;
        }
        let path = file.path().to_path_buf();
        Some(Plugin::new(file.stem(), move |host| {
            let lib = Library::load(&path).map_err(Error)?;
            attach(lib, host).map(|_| ())
        }))
    })
}

fn attach(lib: Library, host: Host) -> Result<bool> {
    // A DLL may implement both, and only one of them may work here.
    match (aime::attach(&lib, host), mai2::attach(&lib, host)) {
        (Err(Error(why)), Ok(true)) | (Ok(true), Err(Error(why))) => {
            host.log(why);
            Ok(true)
        }
        (Err(e), _) | (_, Err(e)) => Err(e),
        (Ok(aime), Ok(mai2)) => Ok(aime || mai2),
    }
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
