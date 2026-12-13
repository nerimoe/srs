use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_FAIL, S_OK};

use crate::pe::{get_nt_headers, pe_patch};

pub type ProcessEntryFn = extern "system" fn() -> u32;

/// `jmp qword ptr [rip+0]` followed by the address.
#[cfg(target_pointer_width = "64")]
const DETOUR_SIZE: usize = 14;
/// `push <address>; ret`.
#[cfg(target_pointer_width = "32")]
const DETOUR_SIZE: usize = 6;

static ORIG_ENTRY_ADDR: AtomicUsize = AtomicUsize::new(0);
static PRE_STARTUP_FN: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(ptr::null_mut());
static mut SAVED_PROLOGUE: [u8; DETOUR_SIZE] = [0u8; DETOUR_SIZE];

extern "system" fn entry_trampoline() -> u32 {
    unsafe {
        let entry_addr = ORIG_ENTRY_ADDR.load(Ordering::Acquire);
        if entry_addr != 0 {
            let saved = std::ptr::read(std::ptr::addr_of!(SAVED_PROLOGUE));
            let _ = pe_patch(entry_addr as *mut u8, &saved);
        }

        let pre = PRE_STARTUP_FN.load(Ordering::Acquire);
        if !pre.is_null() {
            let pre_fn: ProcessEntryFn = std::mem::transmute(pre);
            return pre_fn();
        }

        if entry_addr != 0 {
            let orig: ProcessEntryFn = std::mem::transmute(entry_addr);
            return orig();
        }
    }
    0
}

/// Loader-Lock-safe startup hijacking called from `DllMain(DLL_PROCESS_ATTACH)`.
///
/// Patches the host EXE's original entry point (OEP) with an absolute jump to
/// `entry_trampoline`. When Windows
/// finishes DLL initialization and releases the Loader Lock, it jumps to OEP ->
/// `entry_trampoline` -> restores the original OEP bytes -> invokes `pre_startup`.
/// `pre_startup` can then safely call `LoadLibrary`, spawn threads, and finally
/// invoke `*orig_entry_out`.
pub unsafe fn process_hijack_startup(
    pre_startup: ProcessEntryFn,
    orig_entry_out: &mut Option<ProcessEntryFn>,
) -> HRESULT {
    let Some((base, nt)) = get_nt_headers(ptr::null_mut()) else {
        return E_FAIL;
    };

    let entry_rva = (*nt).OptionalHeader.AddressOfEntryPoint as usize;
    if entry_rva == 0 {
        return E_FAIL;
    }

    let entry_ptr = base.add(entry_rva) as *mut u8;

    // Save original bytes so trampoline can restore them cleanly before running OEP.
    ptr::copy_nonoverlapping(
        entry_ptr,
        std::ptr::addr_of_mut!(SAVED_PROLOGUE) as *mut u8,
        DETOUR_SIZE,
    );

    ORIG_ENTRY_ADDR.store(entry_ptr as usize, Ordering::Release);
    PRE_STARTUP_FN.store(pre_startup as *mut std::ffi::c_void, Ordering::Release);
    *orig_entry_out = Some(std::mem::transmute::<usize, ProcessEntryFn>(entry_ptr as usize));

    let target = (entry_trampoline as *const () as usize).to_le_bytes();
    let mut patch = [0u8; DETOUR_SIZE];
    #[cfg(target_pointer_width = "64")]
    {
        patch[..6].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
        patch[6..].copy_from_slice(&target);
    }
    #[cfg(target_pointer_width = "32")]
    {
        patch[0] = 0x68;
        patch[1..5].copy_from_slice(&target);
        patch[5] = 0xC3;
    }

    let hr = pe_patch(entry_ptr, &patch);
    if hr != S_OK {
        return hr;
    }

    S_OK
}
