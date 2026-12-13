//! Turns `aimeio` / `mai2io` / `mu3io` / `chuniio` DLLs of segatools into plugins. A DLL that also
//! is a real plugin never gets here, so it can support both srs and segatools. Every symbol is
//! optional.
//!
//! x86 DLLs, such as most of those for CHUNITHM, run in a process of their own (see `dllhost`), as
//! srs.exe is x64; the parts here do not know the difference.
//!
//! A DLL is set up for everything it does, whatever the game, as one part of it may need another:
//! the aimeio of MU3Input only reads cards once its mu3io has been set up.

mod aime;
mod chuni;
mod mai2;
mod mu3;

use std::sync::Arc;

use dllhost::{Arg, Dll, Handler};
use srs_plugin::{Ctx, Error, Registrar, Result};

/// The kinds of DLL: what to look for, and who handles them. Cards come last, as they may depend
/// on the others.
const KINDS: [(&str, fn(Io, Ctx) -> Result<()>, &str); 4] = [
    ("mai2_io_", mai2::attach, "mai2_io_poll"),
    ("mu3_io_", mu3::attach, "mu3_io_poll"),
    ("chuni_io_", chuni::attach, "chuni_io_jvs_poll"),
    ("aime_io_", aime::attach, "aime_io_nfc_poll"),
];

pub fn register(reg: &mut Registrar<'_>) {
    // The DLLs cannot be started again, so whoever loads them has to stay.
    reg.name("legacy").resident();
    reg.on_init(|ctx| {
        ctx.add_loader(|file, reg| {
            let kinds: Vec<_> =
                KINDS.iter().filter(|(.., marker)| file.has_export(marker)).collect();
            if kinds.is_empty() {
                return false;
            }
            reg.name(file.stem()).resident();
            let (path, exports) = (file.path().to_path_buf(), file.exports());
            reg.on_init(move |ctx| {
                let hook = crate::kernel::x86_hook();
                let dll = dllhost::open(&path, exports.clone(), hook.as_deref()).map_err(Error)?;
                // A DLL may implement several, and only some of them may work here.
                let results: Vec<_> = kinds
                    .iter()
                    .map(|(prefix, attach, _)| attach(Io { dll: dll.clone(), prefix }, ctx))
                    .collect();
                let works = results.iter().any(Result::is_ok);
                for result in results {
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

/// The functions of one kind of a DLL, such as those starting with `aime_io_`.
#[derive(Clone)]
pub struct Io {
    dll: Arc<dyn Dll>,
    prefix: &'static str,
}

impl Io {
    fn name(&self, function: &str) -> String {
        format!("{}{function}", self.prefix)
    }

    pub fn has(&self, function: &str) -> bool {
        self.dll.has(&self.name(function))
    }

    /// What it returns, `None` if there is no such function.
    pub fn call(&self, function: &str, args: &mut [Arg<'_>]) -> Option<u32> {
        self.dll.call(&self.name(function), args)
    }

    /// For functions that return an `HRESULT`.
    pub fn hr(&self, function: &str, args: &mut [Arg<'_>]) -> Option<i32> {
        self.call(function, args).map(|value| value as i32)
    }

    /// What `Arg::Callback` delivers.
    pub fn on_callback(&self, handler: Handler) {
        self.dll.on_callback(handler);
    }

    /// Checks for `<marker>`, asks for the API version and calls `init`, as segatools does before
    /// anything else: some DLLs set up their logging in there.
    pub fn start(&self, marker: &str, init: &str) -> Result<()> {
        let api = self.prefix.trim_end_matches('_').replace('_', "");
        if !self.has(marker) {
            return Err(Error(format!("{} is missing", self.name(marker))));
        }
        if let Some(version) = self.call("get_api_version", &mut []) {
            match version as u16 {
                0..0x0200 => {}
                version => {
                    return Err(Error(format!("unsupported {api} API version 0x{version:04x}")))
                }
            }
        }
        self.init(init)
    }

    /// Calls a function that sets something up, if there is one.
    pub fn init(&self, function: &str) -> Result<()> {
        match self.hr(function, &mut []) {
            Some(hr) if hr < 0 => {
                Err(Error(format!("{} failed: 0x{:08x}", self.name(function), hr as u32)))
            }
            _ => Ok(()),
        }
    }
}
