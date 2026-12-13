//! Calls the C functions of a DLL by name: in this process if it is of the same kind, or else in
//! a 32-bit process of its own (see [`host`]), as an x64 process cannot load x86 DLLs.
//!
//! Every argument and return value is as wide as a pointer, or narrower, which is what the DLLs of
//! segatools need: numbers, buffers the function reads or fills in, and one callback.

mod call;
#[cfg(target_pointer_width = "64")]
mod hosted;
mod local;
mod pipe;
mod wire;

pub mod host;

use std::sync::Arc;
#[cfg(target_pointer_width = "64")]
use {std::path::Path, winhook::pe::Arch};

#[cfg(target_pointer_width = "64")]
pub use hosted::Hosted;
pub use local::Local;

/// One argument of a call.
pub enum Arg<'a> {
    /// Also for `u8`, `u16` and `HRESULT`.
    Int(u32),
    /// A buffer that the function reads.
    In(&'a [u8]),
    /// A buffer that the function fills in. What is in it beforehand is passed, too.
    Out(&'a mut [u8]),
    /// A function the DLL calls back with a pointer to this many bytes, which go to
    /// [`Dll::on_callback`].
    Callback(usize),
}

/// What gets the bytes of a callback.
pub type Handler = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// A DLL whose functions can be called by name.
pub trait Dll: Send + Sync {
    fn has(&self, name: &str) -> bool;

    /// The return value, `None` if there is no such function or the DLL is gone.
    fn call(&self, name: &str, args: &mut [Arg<'_>]) -> Option<u32>;

    /// What the callback of [`Arg::Callback`] delivers. One per DLL.
    fn on_callback(&self, handler: Handler);
}

/// Loads `path`, here or in a process of its own (for srs.exe, which is x64). `exports` are its functions, which a host does
/// not need to be asked about; `x86_hook` is the
/// x86 hook of srs, which hosts x86 DLLs.
#[cfg(target_pointer_width = "64")]
pub fn open(
    path: &Path,
    exports: Vec<String>,
    x86_hook: Option<&Path>,
) -> Result<Arc<dyn Dll>, String> {
    match Arch::of_dll(path) {
        Some(arch) if arch == Arch::NATIVE => Ok(Arc::new(Local::load(path)?)),
        Some(Arch::X86) => {
            let hook = x86_hook.ok_or("there is no x86 hook to host it")?;
            Ok(Arc::new(Hosted::start(path, exports, hook)?))
        }
        Some(arch) => Err(format!("it is {arch}, which cannot run here")),
        None => Err("it is not a DLL".into()),
    }
}
