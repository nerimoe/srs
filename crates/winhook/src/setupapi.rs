use std::ffi::c_void;
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsA,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailA, SetupDiGetDeviceInterfaceDetailW,
    HDEVINFO, SPINT_ACTIVE, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_A,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
};
use windows_sys::Win32::Foundation::{
    SetLastError, BOOL, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HMODULE,
    HWND,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use crate::pe::{hook_table_apply, HookSymbol};

#[derive(Clone)]
struct PhantomDevice {
    guid: GUID,
    path: String,
}

struct OpenDevInfo {
    handle: isize,
    guid: GUID,
}

struct SetupApiState {
    devices: Vec<PhantomDevice>,
    open_sets: Vec<OpenDevInfo>,
    next_handle: isize,
}

static STATE: OnceLock<Mutex<SetupApiState>> = OnceLock::new();
static INIT: OnceLock<()> = OnceLock::new();

static mut NEXT_GET_CLASS_DEVS_A: *const c_void = ptr::null();
static mut NEXT_GET_CLASS_DEVS_W: *const c_void = ptr::null();
static mut NEXT_ENUM_INTERFACES: *const c_void = ptr::null();
static mut NEXT_GET_DETAIL_A: *const c_void = ptr::null();
static mut NEXT_GET_DETAIL_W: *const c_void = ptr::null();
static mut NEXT_DESTROY_LIST: *const c_void = ptr::null();

fn state() -> &'static Mutex<SetupApiState> {
    STATE.get_or_init(|| {
        Mutex::new(SetupApiState {
            devices: Vec::new(),
            open_sets: Vec::new(),
            next_handle: 0x7D00_0001,
        })
    })
}

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

pub fn setupapi_add_phantom_dev(guid: GUID, path: impl Into<String>) {
    setupapi_hook_init();
    if let Ok(mut st) = state().lock() {
        st.devices.push(PhantomDevice { guid, path: path.into() });
    }
}

fn try_open_set(class_guid: *const GUID) -> Option<HDEVINFO> {
    if class_guid.is_null() {
        return None;
    }
    let g = unsafe { *class_guid };
    let mut st = state().lock().ok()?;
    if !st.devices.iter().any(|d| guid_eq(&d.guid, &g)) {
        return None;
    }
    let handle = st.next_handle;
    st.next_handle += 1;
    st.open_sets.push(OpenDevInfo { handle, guid: g });
    Some(handle as HDEVINFO)
}

unsafe extern "system" fn hook_get_class_devs_w(
    class_guid: *const GUID,
    enumerator: *const u16,
    hwnd: HWND,
    flags: u32,
) -> HDEVINFO {
    if let Some(h) = try_open_set(class_guid) {
        SetLastError(ERROR_SUCCESS);
        return h;
    }
    let next: unsafe extern "system" fn(*const GUID, *const u16, HWND, u32) -> HDEVINFO =
        std::mem::transmute(NEXT_GET_CLASS_DEVS_W);
    next(class_guid, enumerator, hwnd, flags)
}

unsafe extern "system" fn hook_get_class_devs_a(
    class_guid: *const GUID,
    enumerator: *const u8,
    hwnd: HWND,
    flags: u32,
) -> HDEVINFO {
    if let Some(h) = try_open_set(class_guid) {
        SetLastError(ERROR_SUCCESS);
        return h;
    }
    let next: unsafe extern "system" fn(*const GUID, *const u8, HWND, u32) -> HDEVINFO =
        std::mem::transmute(NEXT_GET_CLASS_DEVS_A);
    next(class_guid, enumerator, hwnd, flags)
}

unsafe extern "system" fn hook_enum_interfaces(
    dev_info: HDEVINFO,
    dev_data: *const SP_DEVINFO_DATA,
    iface_guid: *const GUID,
    member_index: u32,
    out_iface: *mut SP_DEVICE_INTERFACE_DATA,
) -> BOOL {
    let found = state().lock().ok().and_then(|st| {
        let set = st.open_sets.iter().find(|s| s.handle == dev_info)?;
        let matching: Vec<usize> = st
            .devices
            .iter()
            .enumerate()
            .filter(|(_, d)| guid_eq(&d.guid, &set.guid))
            .map(|(i, _)| i)
            .collect();
        Some((set.guid, matching.get(member_index as usize).copied()))
    });

    if let Some((guid, dev_idx)) = found {
        return match dev_idx {
            Some(idx) => {
                if !out_iface.is_null() {
                    (*out_iface).InterfaceClassGuid = guid;
                    (*out_iface).Flags = SPINT_ACTIVE;
                    (*out_iface).Reserved = idx + 1;
                }
                SetLastError(ERROR_SUCCESS);
                1
            }
            None => {
                SetLastError(ERROR_NO_MORE_ITEMS);
                0
            }
        };
    }

    let next: unsafe extern "system" fn(
        HDEVINFO,
        *const SP_DEVINFO_DATA,
        *const GUID,
        u32,
        *mut SP_DEVICE_INTERFACE_DATA,
    ) -> BOOL = std::mem::transmute(NEXT_ENUM_INTERFACES);
    next(dev_info, dev_data, iface_guid, member_index, out_iface)
}

unsafe extern "system" fn hook_get_detail_w(
    dev_info: HDEVINFO,
    iface_data: *const SP_DEVICE_INTERFACE_DATA,
    detail: *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    detail_size: u32,
    required_size: *mut u32,
    dev_data: *mut SP_DEVINFO_DATA,
) -> BOOL {
    let path_opt = state().lock().ok().and_then(|st| {
        st.open_sets.iter().find(|s| s.handle == dev_info)?;
        if iface_data.is_null() || (*iface_data).Reserved == 0 {
            return None;
        }
        st.devices.get((*iface_data).Reserved - 1).map(|d| d.path.clone())
    });

    if let Some(path) = path_opt {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let header_size = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
        let needed = (header_size + wide.len() * 2) as u32;
        if !required_size.is_null() {
            *required_size = needed;
        }
        if !dev_data.is_null() {
            (*dev_data).DevInst = (*iface_data).Reserved as u32;
        }
        if detail.is_null() || detail_size < needed {
            SetLastError(ERROR_INSUFFICIENT_BUFFER);
            return 0;
        }
        // The struct is packed on x86, so the path is written through a byte pointer.
        let dest = detail.cast::<u8>().add(header_size);
        ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), dest, wide.len() * 2);
        SetLastError(ERROR_SUCCESS);
        return 1;
    }

    let next: unsafe extern "system" fn(
        HDEVINFO,
        *const SP_DEVICE_INTERFACE_DATA,
        *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W,
        u32,
        *mut u32,
        *mut SP_DEVINFO_DATA,
    ) -> BOOL = std::mem::transmute(NEXT_GET_DETAIL_W);
    next(dev_info, iface_data, detail, detail_size, required_size, dev_data)
}

unsafe extern "system" fn hook_get_detail_a(
    dev_info: HDEVINFO,
    iface_data: *const SP_DEVICE_INTERFACE_DATA,
    detail: *mut SP_DEVICE_INTERFACE_DETAIL_DATA_A,
    detail_size: u32,
    required_size: *mut u32,
    dev_data: *mut SP_DEVINFO_DATA,
) -> BOOL {
    let path_opt = state().lock().ok().and_then(|st| {
        st.open_sets.iter().find(|s| s.handle == dev_info)?;
        if iface_data.is_null() || (*iface_data).Reserved == 0 {
            return None;
        }
        st.devices.get((*iface_data).Reserved - 1).map(|d| d.path.clone())
    });

    if let Some(path) = path_opt {
        let mut bytes = path.into_bytes();
        bytes.push(0);
        let header_size = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_A, DevicePath);
        let needed = (header_size + bytes.len()) as u32;
        if !required_size.is_null() {
            *required_size = needed;
        }
        if detail.is_null() || detail_size < needed {
            SetLastError(ERROR_INSUFFICIENT_BUFFER);
            return 0;
        }
        ptr::copy_nonoverlapping(
            bytes.as_ptr() as *const i8,
            (*detail).DevicePath.as_mut_ptr(),
            bytes.len(),
        );
        SetLastError(ERROR_SUCCESS);
        return 1;
    }

    let next: unsafe extern "system" fn(
        HDEVINFO,
        *const SP_DEVICE_INTERFACE_DATA,
        *mut SP_DEVICE_INTERFACE_DETAIL_DATA_A,
        u32,
        *mut u32,
        *mut SP_DEVINFO_DATA,
    ) -> BOOL = std::mem::transmute(NEXT_GET_DETAIL_A);
    next(dev_info, iface_data, detail, detail_size, required_size, dev_data)
}

unsafe extern "system" fn hook_destroy_list(dev_info: HDEVINFO) -> BOOL {
    let removed = state()
        .lock()
        .ok()
        .map(|mut st| {
            let before = st.open_sets.len();
            st.open_sets.retain(|s| s.handle != dev_info);
            st.open_sets.len() != before
        })
        .unwrap_or(false);

    if removed {
        SetLastError(ERROR_SUCCESS);
        return 1;
    }

    let next: unsafe extern "system" fn(HDEVINFO) -> BOOL = std::mem::transmute(NEXT_DESTROY_LIST);
    next(dev_info)
}

fn setupapi_hook_init() {
    INIT.get_or_init(|| unsafe {
        let lib: Vec<u16> = "setupapi.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(lib.as_ptr());
        if !hmod.is_null() {
            macro_rules! res {
                ($slot:ident, $name:literal, $fb:expr) => {
                    $slot = GetProcAddress(hmod, concat!($name, "\0").as_ptr())
                        .map(|f| f as *const c_void)
                        .unwrap_or($fb as *const c_void);
                };
            }
            res!(NEXT_GET_CLASS_DEVS_A, "SetupDiGetClassDevsA", SetupDiGetClassDevsA);
            res!(NEXT_GET_CLASS_DEVS_W, "SetupDiGetClassDevsW", SetupDiGetClassDevsW);
            res!(NEXT_ENUM_INTERFACES, "SetupDiEnumDeviceInterfaces", SetupDiEnumDeviceInterfaces);
            res!(
                NEXT_GET_DETAIL_A,
                "SetupDiGetDeviceInterfaceDetailA",
                SetupDiGetDeviceInterfaceDetailA
            );
            res!(
                NEXT_GET_DETAIL_W,
                "SetupDiGetDeviceInterfaceDetailW",
                SetupDiGetDeviceInterfaceDetailW
            );
            res!(NEXT_DESTROY_LIST, "SetupDiDestroyDeviceInfoList", SetupDiDestroyDeviceInfoList);
        }
        setupapi_hook_insert_hooks(ptr::null_mut());
    });
}

pub fn setupapi_hook_insert_hooks(target: HMODULE) {
    let syms = [
        HookSymbol::new(
            "SetupDiGetClassDevsA",
            hook_get_class_devs_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_CLASS_DEVS_A)),
        ),
        HookSymbol::new(
            "SetupDiGetClassDevsW",
            hook_get_class_devs_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_CLASS_DEVS_W)),
        ),
        HookSymbol::new(
            "SetupDiEnumDeviceInterfaces",
            hook_enum_interfaces as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_ENUM_INTERFACES)),
        ),
        HookSymbol::new(
            "SetupDiGetDeviceInterfaceDetailA",
            hook_get_detail_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_DETAIL_A)),
        ),
        HookSymbol::new(
            "SetupDiGetDeviceInterfaceDetailW",
            hook_get_detail_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_DETAIL_W)),
        ),
        HookSymbol::new(
            "SetupDiDestroyDeviceInfoList",
            hook_destroy_list as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_DESTROY_LIST)),
        ),
    ];
    unsafe {
        hook_table_apply(target, "setupapi.dll", &syms);
    }
}
