use std::ffi::{c_void, CStr};
use std::ptr;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};

use crate::config::OpensslConfig;

static mut NEXT_GETENV: *const c_void = ptr::null();
static OVERRIDE_VAL: &[u8] = b"~0x20000000\0";

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn has_intel_sha_extension() -> bool {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::{__cpuid, __cpuid_count};
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::{__cpuid, __cpuid_count};

    let leaf0 = __cpuid(0);
    let mut vendor = [0u8; 12];
    vendor[0..4].copy_from_slice(&leaf0.ebx.to_le_bytes());
    vendor[4..8].copy_from_slice(&leaf0.edx.to_le_bytes());
    vendor[8..12].copy_from_slice(&leaf0.ecx.to_le_bytes());

    if &vendor != b"GenuineIntel" || leaf0.eax < 7 {
        return false;
    }

    let leaf7 = __cpuid_count(7, 0);
    (leaf7.ebx & (1 << 29)) != 0
}

#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
fn has_intel_sha_extension() -> bool {
    false
}

unsafe extern "C" fn hook_getenv(name: *const i8) -> *const i8 {
    if !name.is_null() {
        if let Ok(s) = CStr::from_ptr(name).to_str() {
            if s == "OPENSSL_ia32cap" {
                dprintf!("OpenSSL: Overriding OPENSSL_ia32cap -> ~0x20000000\n");
                return OVERRIDE_VAL.as_ptr() as *const i8;
            }
        }
    }
    if !NEXT_GETENV.is_null() {
        let next: unsafe extern "C" fn(*const i8) -> *const i8 = std::mem::transmute(NEXT_GETENV);
        return next(name);
    }
    ptr::null()
}

pub fn init(cfg: &OpensslConfig) -> HRESULT {
    if !cfg.enable {
        return S_FALSE;
    }
    if !cfg.force_override && !has_intel_sha_extension() {
        return S_FALSE;
    }

    dprintf!("OpenSSL: Enabling Intel SHA extension workaround\n");
    let syms = [HookSymbol::new(
        "getenv",
        hook_getenv as *const c_void,
        Some(std::ptr::addr_of_mut!(NEXT_GETENV)),
    )];
    unsafe {
        hook_table_apply(ptr::null_mut(), "msvcr110.dll", &syms);
    }
    S_OK
}
