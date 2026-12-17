//! The process that hosts a DLL for srs, which srs starts as
//! `rundll32 <hook>,DllHost <pipe name> <DLL path>`, which calls `DllHostW` of the hook with
//! the rest of the command line with the hook of the kind of the DLL. It
//! makes two pipes: on `<name>.calls` srs calls and it answers, on `<name>.events` it sends what
//! callbacks deliver. When srs is gone, so is it.

use std::path::Path;
use std::ptr;
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::{
    FreeLibrary, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, HMODULE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{PIPE_ACCESS_DUPLEX, PIPE_ACCESS_OUTBOUND};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    ExitProcess, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};

use crate::wire;
use crate::{pipe, Arg, Dll, Local};

fn listen(base: &str, which: &str, access: u32) -> Option<HANDLE> {
    let name = pipe::name(base, which);
    let mode = PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT;
    let size = 64 * 1024;
    let pipe =
        unsafe { CreateNamedPipeW(name.as_ptr(), access, mode, 1, size, size, 0, ptr::null()) };
    (pipe != INVALID_HANDLE_VALUE).then_some(pipe)
}

/// Waits for srs to connect.
fn accept(pipe: HANDLE) -> bool {
    unsafe {
        ConnectNamedPipe(pipe, ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED
    }
}

/// Serves srs until it is gone, then ends the process. `args` is what follows the entry point on
/// the command line of rundll32.
pub fn serve(args: &str) -> ! {
    let _ = run(args);
    unsafe { ExitProcess(0) }
}

type PeriodFn = unsafe extern "system" fn(u32) -> u32;

/// Requests 1 ms timer resolution while this `dllhost` process runs so x86 legacy DLL polling
/// threads using `Sleep(1)` do not drop to 15.625 ms ticks under Windows 10/11 per-process timer
/// resolution scoping. Loaded dynamically so `hook.dll` does not statically import `winmm`.
struct TimerPeriod {
    module: HMODULE,
    end: Option<PeriodFn>,
}

impl TimerPeriod {
    fn new() -> Self {
        let name: Vec<u16> = "winmm.dll\0".encode_utf16().collect();
        let module =
            unsafe { LoadLibraryExW(name.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return Self { module: ptr::null_mut(), end: None };
        }
        let sym = |sym_name: &std::ffi::CStr| -> Option<PeriodFn> {
            let addr = unsafe { GetProcAddress(module, sym_name.as_ptr().cast()) }?;
            Some(unsafe { std::mem::transmute::<usize, PeriodFn>(addr as usize) })
        };
        if let (Some(begin), Some(end)) = (sym(c"timeBeginPeriod"), sym(c"timeEndPeriod")) {
            if unsafe { begin(1) } == 0 {
                return Self { module, end: Some(end) };
            }
        }
        unsafe { FreeLibrary(module) };
        Self { module: ptr::null_mut(), end: None }
    }
}

impl Drop for TimerPeriod {
    fn drop(&mut self) {
        if let Some(end) = self.end {
            unsafe { end(1) };
        }
        if !self.module.is_null() {
            unsafe { FreeLibrary(self.module) };
        }
    }
}

fn run(args: &str) -> Option<()> {
    let _timer = TimerPeriod::new();
    let (base, path) = args.trim().split_once(' ')?;
    let calls = listen(base, "calls", PIPE_ACCESS_DUPLEX)?;
    let events = listen(base, "events", PIPE_ACCESS_OUTBOUND)?;
    if !accept(calls) {
        return None;
    }
    let dll = match Local::load(Path::new(path.trim().trim_matches('"'))) {
        Ok(dll) => dll,
        Err(why) => {
            pipe::write(calls, &[&[0u8][..], why.as_bytes()].concat());
            return None;
        }
    };
    pipe::write(calls, &[1]);
    if !accept(events) {
        return None;
    }
    let events = Arc::new(Mutex::new(events as usize));
    dll.on_callback(Arc::new(move |data| {
        let events = events.lock().unwrap();
        pipe::write(*events as HANDLE, data);
    }));

    let mut raised = false;
    while let Some(message) = pipe::read(calls) {
        let wire::Call { raised: caller_raised, name, args: mut owned } =
            wire::read_call(&message)?;
        if caller_raised && !raised {
            // This thread is the caller's other half: it runs as the caller does, from now on.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
            raised = true;
        }
        let returned = {
            let mut args: Vec<Arg<'_>> = owned.iter_mut().map(wire::Owned::as_arg).collect();
            dll.call(&name, &mut args)
        };
        if !pipe::write(calls, &wire::answer(returned, &owned)) {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::TimerPeriod;

    #[test]
    fn timer_period_acquires_1ms_resolution() {
        let timer = TimerPeriod::new();
        assert!(timer.end.is_some());
    }
}
