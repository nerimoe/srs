//! A DLL in a process of its own, see [`crate::host`].

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::{SetNamedPipeHandleState, PIPE_READMODE_MESSAGE};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetCurrentThread, GetThreadPriority, ResumeThread, WaitForSingleObject,
    CREATE_NO_WINDOW, CREATE_SUSPENDED, PROCESS_INFORMATION, STARTUPINFOW, THREAD_PRIORITY_HIGHEST,
};

use crate::{pipe, wire, Arg, Dll, Handler};

/// Whether the calling thread runs raised, which the host then does for the call, see
/// [`wire::Call::raised`].
fn runs_raised() -> bool {
    /// What `GetThreadPriority` returns on failure.
    const ERROR_RETURN: i32 = i32::MAX;
    let priority = unsafe { GetThreadPriority(GetCurrentThread()) };
    priority != ERROR_RETURN && priority >= THREAD_PRIORITY_HIGHEST
}

/// How long the host may take to load the DLL.
const START_TIMEOUT: Duration = Duration::from_secs(15);

pub struct Hosted {
    /// One call at a time.
    calls: Mutex<usize>,
    exports: Vec<String>,
    handler: Arc<Mutex<Option<Handler>>>,
}

fn last_error(what: &str) -> String {
    format!(
        "{what} failed: {}",
        std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
    )
}

/// The host and everything it does end with srs, however srs ends.
fn job() -> Result<HANDLE, String> {
    unsafe {
        let job = CreateJobObjectW(ptr::null(), ptr::null());
        if job.is_null() {
            return Err(last_error("CreateJobObjectW"));
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = std::mem::size_of_val(&info) as u32;
        let info = (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast();
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, info, size);
        Ok(job)
    }
}

/// Starts the host, which is suspended until it belongs to `job`.
fn spawn(base: &str, path: &Path, hook: &Path, job: HANDLE) -> Result<HANDLE, String> {
    let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let rundll32 = format!(r"{system}\SysWOW64\rundll32.exe");
    let command = format!(r#""{rundll32}" "{}",DllHost {base} {}"#, hook.display(), path.display());
    let mut command: Vec<u16> = std::ffi::OsStr::new(&command).encode_wide().chain([0]).collect();
    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let flags = CREATE_NO_WINDOW | CREATE_SUSPENDED;
        let ok = CreateProcessW(
            ptr::null(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            flags,
            ptr::null(),
            ptr::null(),
            &si,
            &mut pi,
        );
        if ok == 0 {
            return Err(last_error("starting rundll32"));
        }
        AssignProcessToJobObject(job, pi.hProcess);
        ResumeThread(pi.hThread);
        CloseHandle(pi.hThread);
        Ok(pi.hProcess)
    }
}

/// Connects to a pipe of the host, once it is there.
fn connect(base: &str, which: &str, access: u32, process: HANDLE) -> Result<HANDLE, String> {
    let name = pipe::name(base, which);
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        let pipe = unsafe {
            CreateFileW(name.as_ptr(), access, 0, ptr::null(), OPEN_EXISTING, 0, ptr::null_mut())
        };
        if pipe != INVALID_HANDLE_VALUE {
            let mode = PIPE_READMODE_MESSAGE;
            unsafe { SetNamedPipeHandleState(pipe, &mode, ptr::null(), ptr::null()) };
            return Ok(pipe);
        }
        if unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0 {
            return Err("the host has ended".into());
        }
        if Instant::now() > deadline {
            return Err("the host did not answer".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Hosted {
    /// `hook` is the hook of srs of the kind of the DLL.
    pub fn start(path: &Path, exports: Vec<String>, hook: &Path) -> Result<Self, String> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let base =
            format!("srs-dllhost-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        // Kept open for as long as srs runs.
        let job = job()?;
        let process = spawn(&base, path, hook, job)?;
        let calls = connect(&base, "calls", GENERIC_READ | GENERIC_WRITE, process)?;
        match pipe::read(calls).as_deref() {
            Some([1]) => {}
            Some([0, why @ ..]) => return Err(String::from_utf8_lossy(why).into_owned()),
            _ => return Err("the host has ended".into()),
        }
        let events = connect(&base, "events", GENERIC_READ, process)? as usize;
        unsafe { CloseHandle(process) };

        let handler: Arc<Mutex<Option<Handler>>> = Arc::default();
        let deliver = handler.clone();
        std::thread::Builder::new()
            .name("dllhost events".into())
            .spawn(move || {
                while let Some(data) = pipe::read(events as HANDLE) {
                    let handler = deliver.lock().unwrap().clone();
                    if let Some(handler) = handler {
                        handler(&data);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { calls: Mutex::new(calls as usize), exports, handler })
    }
}

impl Dll for Hosted {
    fn has(&self, name: &str) -> bool {
        self.exports.iter().any(|export| export == name)
    }

    fn call(&self, name: &str, args: &mut [Arg<'_>]) -> Option<u32> {
        if !self.has(name) {
            return None;
        }
        let calls = self.calls.lock().unwrap();
        if !pipe::write(*calls as HANDLE, &wire::call(runs_raised(), name, args)) {
            return None;
        }
        wire::read_answer(&pipe::read(*calls as HANDLE)?, args)
    }

    fn on_callback(&self, handler: Handler) {
        *self.handler.lock().unwrap() = Some(handler);
    }
}
