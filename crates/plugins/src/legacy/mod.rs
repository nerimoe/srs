//! Turns old `aimeio` / `mai2io` DLLs into plugins. A DLL that also is a real plugin never gets
//! here, so it can support both srs and segatools. Every symbol is optional.

mod aime;
mod mai2;

use srs_plugin::abi::HResult;
use srs_plugin::builtin::{Io4, Nfc};
use srs_plugin::games::Mai2;
use srs_plugin::{Error, Host, OptionalHandle, Registrar, Result, TypedService};

use crate::loader::Library;

pub fn register(reg: &mut Registrar<'_>) {
    reg.name("legacy");
    let _cfg = reg.uses("config");
    let _emulate = reg.uses("emulate.transport");
    let _nfc = reg.optional("emulate.handler.nfc");
    let _io4 = reg.optional("emulate.handler.io4");
    let _vfd = reg.optional("emulate.handler.vfd");
    let _led = reg.optional("emulate.handler.led15070");
    reg.on_init(|host| {
        host.add_loader(|file, reg| {
            let has_aime = file.has_export("aime_io_nfc_poll");
            let has_mai2 = file.has_export("mai2_io_poll");
            if !has_aime && !has_mai2 {
                return false;
            }
            reg.name(file.stem());
            let nfc = has_aime.then(|| reg.uses_as::<Nfc>());
            let vfd = has_aime.then(|| reg.optional("emulate.handler.vfd"));
            let io4 = has_mai2.then(|| reg.uses_as::<Io4>());
            let mai2_svc = has_mai2.then(|| reg.uses_as::<Mai2>());
            let led = has_mai2.then(|| reg.optional("emulate.handler.led15070"));
            let path = file.path().to_path_buf();
            reg.on_init(move |host| {
                let lib = Library::load(&path).map_err(Error)?;
                attach(lib, host, nfc, vfd, io4, mai2_svc, led).map(|_| ())
            });
            true
        })
    });
}

fn attach(
    lib: Library,
    host: Host,
    nfc: Option<TypedService<Nfc>>,
    vfd: Option<OptionalHandle>,
    io4: Option<TypedService<Io4>>,
    mai2_svc: Option<TypedService<Mai2>>,
    led: Option<OptionalHandle>,
) -> Result<bool> {
    // A DLL may implement both, and only one of them may work here.
    let aime = match nfc {
        Some(nfc) => aime::attach(&lib, host, nfc, vfd),
        None => Ok(false),
    };
    let mai2 = match (io4, mai2_svc) {
        (Some(io4), Some(mai2_svc)) => mai2::attach(&lib, host, io4, mai2_svc, led),
        _ => Ok(false),
    };
    match (aime, mai2) {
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
