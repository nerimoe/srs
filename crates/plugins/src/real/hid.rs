//! HID devices of this PC, for the plugins that talk to real boards: finding one by what it is,
//! reading its reports and writing to it at the same time.

use std::io::{Error, Result};
use std::ptr;
use std::sync::{Arc, Mutex};

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW,
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CR_SUCCESS,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetHidGuid, HidD_GetPreparsedData, HidP_GetCaps, HIDP_CAPS,
    HIDP_STATUS_SUCCESS,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

struct Handle(HANDLE);

// A handle may be used from any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn event() -> Result<Handle> {
    let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if handle.is_null() {
        return Err(Error::last_os_error());
    }
    Ok(Handle(handle))
}

/// An open HID device.
pub struct Hid {
    file: Handle,
    /// One write at a time, each with this event.
    write: Mutex<Handle>,
    pub path: String,
    /// How long its reports are, with the report ID.
    pub input_len: usize,
    pub output_len: usize,
}

/// The paths of the HID devices that are there, in lower case.
fn paths() -> Vec<String> {
    let mut guid: GUID = unsafe { std::mem::zeroed() };
    unsafe { HidD_GetHidGuid(&mut guid) };
    let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
    let mut len = 0u32;
    if unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, &guid, ptr::null(), flags) }
        != CR_SUCCESS
    {
        return Vec::new();
    }
    let mut list = vec![0u16; len as usize];
    // Fails if a device came since: the next look finds it.
    if unsafe { CM_Get_Device_Interface_ListW(&guid, ptr::null(), list.as_mut_ptr(), len, flags) }
        != CR_SUCCESS
    {
        return Vec::new();
    }
    list.split(|&c| c == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf16_lossy(path).to_lowercase())
        .collect()
}

/// Whether `path` is that of an interface of a device with these IDs.
fn is_of(path: &str, vid: u16, pid: u16) -> bool {
    path.contains(&format!("vid_{vid:04x}&pid_{pid:04x}"))
}

/// The first device with these IDs whose input reports are `input_len` bytes long, and which can
/// be opened. `Err` says why none of those that are there could be.
pub fn find(vid: u16, pid: u16, input_len: usize) -> Result<Option<Hid>> {
    let mut failed = None;
    for path in paths().into_iter().filter(|path| is_of(path, vid, pid)) {
        match Hid::open(&path) {
            Ok(hid) if hid.input_len == input_len => return Ok(Some(hid)),
            Ok(_) => {}
            Err(e) => failed = Some(Error::new(e.kind(), format!("{path}: {e}"))),
        }
    }
    failed.map_or(Ok(None), Err)
}

impl Hid {
    fn open(path: &str) -> Result<Self> {
        let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
        let file = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if file == INVALID_HANDLE_VALUE {
            return Err(Error::last_os_error());
        }
        let file = Handle(file);
        let mut parsed = 0;
        if unsafe { HidD_GetPreparsedData(file.0, &mut parsed) } == 0 {
            return Err(Error::last_os_error());
        }
        let mut caps: HIDP_CAPS = unsafe { std::mem::zeroed() };
        let status = unsafe { HidP_GetCaps(parsed, &mut caps) };
        unsafe { HidD_FreePreparsedData(parsed) };
        if status != HIDP_STATUS_SUCCESS {
            return Err(Error::other("it does not say what its reports are like"));
        }
        Ok(Self {
            file,
            write: Mutex::new(event()?),
            path: path.to_string(),
            input_len: caps.InputReportByteLength.into(),
            output_len: caps.OutputReportByteLength.into(),
        })
    }

    /// Sends an output report, which starts with its ID. Shorter ones are filled up with zeros.
    pub fn write(&self, report: &[u8]) -> Result<()> {
        let mut data = report.to_vec();
        data.resize(self.output_len.max(report.len()), 0);
        let event = self.write.lock().unwrap();
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.0;
        let len = data.len() as u32;
        let sent =
            unsafe { WriteFile(self.file.0, data.as_ptr(), len, ptr::null_mut(), &mut overlapped) };
        if sent == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
            return Err(Error::last_os_error());
        }
        let mut written = 0;
        if unsafe { GetOverlappedResult(self.file.0, &overlapped, &mut written, 1) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    /// Reads its input reports, one after the other.
    pub fn reader(self: &Arc<Self>) -> Result<Reader> {
        let overlapped: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        Ok(Reader {
            hid: self.clone(),
            event: event()?,
            overlapped,
            report: vec![0; self.input_len].into_boxed_slice(),
            pending: false,
        })
    }
}

/// Reads the input reports of a device. A read that has not ended goes on with the next call.
pub struct Reader {
    hid: Arc<Hid>,
    event: Handle,
    /// Windows keeps a pointer to it, and to `report`, while a read is pending.
    overlapped: Box<OVERLAPPED>,
    report: Box<[u8]>,
    pending: bool,
}

// The pointers in `OVERLAPPED` are those of this reader.
unsafe impl Send for Reader {}

impl Reader {
    /// The next report, which starts with its ID. `None` if there was none for `timeout_ms`.
    /// `Err` if the device is gone.
    pub fn next(&mut self, timeout_ms: u32) -> Result<Option<&[u8]>> {
        let file = self.hid.file.0;
        if !self.pending {
            *self.overlapped = unsafe { std::mem::zeroed() };
            self.overlapped.hEvent = self.event.0;
            let len = self.report.len() as u32;
            let done = unsafe {
                ReadFile(
                    file,
                    self.report.as_mut_ptr(),
                    len,
                    ptr::null_mut(),
                    &mut *self.overlapped,
                )
            };
            if done == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                return Err(Error::last_os_error());
            }
            self.pending = true;
        }
        match unsafe { WaitForSingleObject(self.event.0, timeout_ms) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(None),
            _ => return Err(Error::last_os_error()),
        }
        self.pending = false;
        let mut read = 0;
        if unsafe { GetOverlappedResult(file, &*self.overlapped, &mut read, 0) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(Some(&self.report[..read as usize]))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if self.pending {
            // The read must have ended before what it points to is freed.
            let mut read = 0;
            unsafe {
                CancelIoEx(self.hid.file.0, &*self.overlapped);
                GetOverlappedResult(self.hid.file.0, &*self.overlapped, &mut read, 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_are_known_by_their_ids_in_the_path() {
        let path =
            r"\\?\hid#vid_0ca3&pid_0021#7&2a8d5a0&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert!(is_of(path, 0x0CA3, 0x0021));
        assert!(!is_of(path, 0x0CA3, 0x0022));
        // Whatever is there, looking for a device that does not exist finds none and fails not.
        assert!(find(0xFFFE, 0xFFFE, 64).unwrap().is_none());
    }
}
