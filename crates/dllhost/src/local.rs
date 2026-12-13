//! A DLL in this process.

use std::ffi::CString;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH,
};

use crate::{call, Arg, Dll, Handler};

/// Never unloaded: the DLL may have threads running.
pub struct Local {
    module: usize,
    handler: Arc<Mutex<Option<Handler>>>,
    /// Made when the DLL first wants a callback.
    trampoline: Mutex<Option<usize>>,
}

impl Local {
    /// `path` must be absolute. DLLs next to it are found, too.
    pub fn load(path: &Path) -> Result<Self, String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let flags = LOAD_WITH_ALTERED_SEARCH_PATH;
        let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), flags) };
        if module.is_null() {
            let code = unsafe { GetLastError() };
            return Err(format!(
                "cannot load it: {}",
                std::io::Error::from_raw_os_error(code as i32)
            ));
        }
        Ok(Self { module: module as usize, handler: Arc::default(), trampoline: Mutex::new(None) })
    }

    fn address(&self, name: &str) -> Option<usize> {
        let name = CString::new(name).ok()?;
        let module = self.module as *mut std::ffi::c_void;
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }.map(|f| f as usize)
    }

    fn trampoline(&self, len: usize) -> Option<usize> {
        let mut trampoline = self.trampoline.lock().unwrap();
        if trampoline.is_none() {
            let handler = self.handler.clone();
            *trampoline = call::callback(Box::new(move |data| {
                let handler = handler.lock().unwrap().clone();
                if let (Some(handler), false) = (handler, data.is_null()) {
                    handler(unsafe { std::slice::from_raw_parts(data, len) });
                }
            }));
        }
        *trampoline
    }
}

impl Dll for Local {
    fn has(&self, name: &str) -> bool {
        self.address(name).is_some()
    }

    fn call(&self, name: &str, args: &mut [Arg<'_>]) -> Option<u32> {
        let address = self.address(name)?;
        let mut raw = Vec::with_capacity(args.len());
        for arg in args.iter_mut() {
            raw.push(match arg {
                Arg::Int(n) => *n as usize,
                Arg::In(data) => data.as_ptr() as usize,
                Arg::Out(data) => data.as_mut_ptr() as usize,
                Arg::Callback(len) => self.trampoline(*len)?,
            });
        }
        // The pointers in `raw` are those of `args`, which outlive the call. Only the low bits of
        // what comes back mean anything.
        unsafe { call::call(address, &raw) }.map(|value| value as u32)
    }

    fn on_callback(&self, handler: Handler) {
        *self.handler.lock().unwrap() = Some(handler);
    }
}

// The module is only used to look up functions, which any thread may do.
unsafe impl Send for Local {}
unsafe impl Sync for Local {}
