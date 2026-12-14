use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{BOOL, E_FAIL, HWND, S_OK};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::Sleep;

use winhook::dprintf;
use winhook::pe::{hook_table_apply, pe_patch, HookSymbol};
use winhook::procaddr::proc_addr_table_push;

const D3DADAPTER_DEFAULT: u32 = 0;
const D3DERR_DEVICELOST: HRESULT = (0x8876_0000u32 | 2152) as i32;
const D3DERR_DEVICENOTRESET: HRESULT = (0x8876_0000u32 | 2153) as i32;
const D3DERR_INVALIDCALL: HRESULT = (0x8876_0000u32 | 2156) as i32;

const D3D9_RELEASE: usize = 2;
const D3D9_GET_ADAPTER_COUNT: usize = 4;
const D3D9_CREATE_DEVICE: usize = 16;

const DEV_RELEASE: usize = 2;
const DEV_TEST_COOPERATIVE_LEVEL: usize = 3;
const DEV_RESET: usize = 16;
const DEV_PRESENT: usize = 17;
const DEV_PRESENT_EX: usize = 121;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct D3dPresentParameters {
    pub back_buffer_width: u32,
    pub back_buffer_height: u32,
    pub back_buffer_format: u32,
    pub back_buffer_count: u32,
    pub multi_sample_type: u32,
    pub multi_sample_quality: u32,
    pub swap_effect: u32,
    pub device_window: HWND,
    pub windowed: BOOL,
    pub enable_auto_depth_stencil: BOOL,
    pub auto_depth_stencil_format: u32,
    pub flags: u32,
    pub fullscreen_refresh_rate_in_hz: u32,
    pub presentation_interval: u32,
}

unsafe impl Send for D3dPresentParameters {}

type Direct3DCreate9Fn = unsafe extern "system" fn(u32) -> *mut c_void;
type Direct3DCreate9ExFn = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;

type ComReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
type D3d9GetAdapterCountFn = unsafe extern "system" fn(*mut c_void) -> u32;
type D3d9CreateDeviceFn = unsafe extern "system" fn(
    *mut c_void,
    u32,
    u32,
    HWND,
    u32,
    *mut D3dPresentParameters,
    *mut *mut c_void,
) -> HRESULT;

type DevTestCooperativeLevelFn = unsafe extern "system" fn(*mut c_void) -> HRESULT;
type DevResetFn = unsafe extern "system" fn(*mut c_void, *mut D3dPresentParameters) -> HRESULT;
type DevPresentFn = unsafe extern "system" fn(
    *mut c_void,
    *const c_void,
    *const c_void,
    HWND,
    *const c_void,
) -> HRESULT;
type DevPresentExFn = unsafe extern "system" fn(
    *mut c_void,
    *const c_void,
    *const c_void,
    HWND,
    *const c_void,
    u32,
) -> HRESULT;

struct D3d9VtblOrig {
    release: usize,
    create_device: usize,
}

struct DevVtblOrig {
    release: usize,
    reset: usize,
    present: usize,
}

struct DeviceCtx {
    pp: Option<D3dPresentParameters>,
    ex: bool,
}

#[derive(Default)]
struct D3d9State {
    d3d9_vtbls: HashMap<usize, D3d9VtblOrig>,
    d3d9_ex_objs: HashSet<usize>,
    dev_vtbls: HashMap<usize, DevVtblOrig>,
    devices: HashMap<usize, DeviceCtx>,
}

static D3D9_STATE: OnceLock<Mutex<D3d9State>> = OnceLock::new();
static mut NEXT_DIRECT3D_CREATE9: *const c_void = ptr::null();
static mut NEXT_DIRECT3D_CREATE9_EX: *const c_void = ptr::null();

thread_local! {
    static IN_PRESENT: Cell<bool> = const { Cell::new(false) };
}

fn state() -> &'static Mutex<D3d9State> {
    D3D9_STATE.get_or_init(|| Mutex::new(D3d9State::default()))
}

fn widestr(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Resolves real D3D9 entry points only when a caller actually creates a D3D9 object, so
/// processes like `amdaemon` never load `d3d9.dll` unnecessarily.
unsafe fn ensure_d3d9_fns() {
    if !NEXT_DIRECT3D_CREATE9.is_null() && !NEXT_DIRECT3D_CREATE9_EX.is_null() {
        return;
    }
    let name = widestr("d3d9.dll");
    let mut hmod = GetModuleHandleW(name.as_ptr());
    if hmod.is_null() {
        hmod = LoadLibraryW(name.as_ptr());
    }
    if hmod.is_null() {
        dprintf!("Gfx: d3d9.dll not found or failed initialization\n");
        return;
    }
    if NEXT_DIRECT3D_CREATE9.is_null() {
        if let Some(f) = GetProcAddress(hmod, c"Direct3DCreate9".as_ptr().cast()) {
            NEXT_DIRECT3D_CREATE9 = f as *const c_void;
        }
    }
    if NEXT_DIRECT3D_CREATE9_EX.is_null() {
        if let Some(f) = GetProcAddress(hmod, c"Direct3DCreate9Ex".as_ptr().cast()) {
            NEXT_DIRECT3D_CREATE9_EX = f as *const c_void;
        }
    }
}

unsafe fn patch_slot(vtbl: *mut usize, index: usize, func: usize) {
    let target = vtbl.add(index) as *mut u8;
    let hr = pe_patch(target, &func.to_ne_bytes());
    if hr < 0 {
        dprintf!("Gfx: Failed to patch D3D9 vtable slot {index}: 0x{:08x}\n", hr as u32);
    }
}

unsafe fn install_d3d9_hooks(obj: *mut c_void, is_ex: bool) {
    if obj.is_null() {
        return;
    }
    let vtbl = *(obj as *const *mut usize);
    if vtbl.is_null() {
        return;
    }
    let mut guard = state().lock().unwrap();
    if is_ex {
        guard.d3d9_ex_objs.insert(obj as usize);
    } else {
        guard.d3d9_ex_objs.remove(&(obj as usize));
    }
    let rel_slot = *vtbl.add(D3D9_RELEASE);
    let create_slot = *vtbl.add(D3D9_CREATE_DEVICE);
    let hook_rel = hook_d3d9_release as *const () as usize;
    let hook_create = hook_d3d9_create_device as *const () as usize;
    let entry = guard.d3d9_vtbls.entry(vtbl as usize).or_insert(D3d9VtblOrig {
        release: rel_slot,
        create_device: create_slot,
    });
    if rel_slot != hook_rel {
        entry.release = rel_slot;
        patch_slot(vtbl, D3D9_RELEASE, hook_rel);
    }
    if create_slot != hook_create {
        entry.create_device = create_slot;
        patch_slot(vtbl, D3D9_CREATE_DEVICE, hook_create);
    }
}

unsafe fn install_device_hooks(dev: *mut c_void, pp: Option<D3dPresentParameters>, ex: bool) {
    if dev.is_null() {
        return;
    }
    let vtbl = *(dev as *const *mut usize);
    if vtbl.is_null() {
        return;
    }
    let mut guard = state().lock().unwrap();
    guard.devices.insert(dev as usize, DeviceCtx { pp, ex });

    let rel_slot = *vtbl.add(DEV_RELEASE);
    let reset_slot = *vtbl.add(DEV_RESET);
    let present_slot = *vtbl.add(DEV_PRESENT);
    let hook_rel = hook_dev_release as *const () as usize;
    let hook_reset = hook_dev_reset as *const () as usize;
    let hook_present = hook_dev_present as *const () as usize;
    let entry = guard.dev_vtbls.entry(vtbl as usize).or_insert(DevVtblOrig {
        release: rel_slot,
        reset: reset_slot,
        present: present_slot,
    });
    if rel_slot != hook_rel {
        entry.release = rel_slot;
        patch_slot(vtbl, DEV_RELEASE, hook_rel);
    }
    if reset_slot != hook_reset {
        entry.reset = reset_slot;
        patch_slot(vtbl, DEV_RESET, hook_reset);
    }
    if present_slot != hook_present {
        entry.present = present_slot;
        patch_slot(vtbl, DEV_PRESENT, hook_present);
    }
}

pub(crate) fn init() {
    let syms = [
        HookSymbol::new(
            "Direct3DCreate9",
            hook_direct3d_create9 as *const c_void,
            Some(ptr::addr_of_mut!(NEXT_DIRECT3D_CREATE9)),
        ),
        HookSymbol::new(
            "Direct3DCreate9Ex",
            hook_direct3d_create9_ex as *const c_void,
            Some(ptr::addr_of_mut!(NEXT_DIRECT3D_CREATE9_EX)),
        ),
    ];
    unsafe {
        hook_table_apply(ptr::null_mut(), "d3d9.dll", &syms);
        proc_addr_table_push(ptr::null_mut(), "d3d9.dll", &syms);
    }
}

unsafe extern "system" fn hook_direct3d_create9(sdk_ver: u32) -> *mut c_void {
    dprintf!("Gfx: Direct3DCreate9 hook hit\n");
    ensure_d3d9_fns();

    let cfg = super::config();
    if !cfg.windowed && !NEXT_DIRECT3D_CREATE9_EX.is_null() {
        let create_ex: Direct3DCreate9ExFn = std::mem::transmute(NEXT_DIRECT3D_CREATE9_EX);
        let mut api_ex = ptr::null_mut();
        let hr = create_ex(sdk_ver, &mut api_ex);
        if hr >= 0 && !api_ex.is_null() {
            dprintf!("Gfx: Using Direct3DCreate9Ex for fullscreen D3D9 device\n");
            install_d3d9_hooks(api_ex, true);
            return api_ex;
        }
        dprintf!("Gfx: Direct3DCreate9Ex returned 0x{:08x}, falling back to Direct3DCreate9\n", hr as u32);
    }

    if NEXT_DIRECT3D_CREATE9.is_null() {
        dprintf!("Gfx: next Direct3DCreate9 is null\n");
        return ptr::null_mut();
    }
    let create: Direct3DCreate9Fn = std::mem::transmute(NEXT_DIRECT3D_CREATE9);
    let api = create(sdk_ver);
    if !api.is_null() {
        install_d3d9_hooks(api, false);
    }
    api
}

unsafe extern "system" fn hook_direct3d_create9_ex(
    sdk_ver: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    dprintf!("Gfx: Direct3DCreate9Ex hook hit\n");
    ensure_d3d9_fns();

    if NEXT_DIRECT3D_CREATE9_EX.is_null() {
        dprintf!("Gfx: next Direct3DCreate9Ex is null\n");
        return E_FAIL;
    }
    let create_ex: Direct3DCreate9ExFn = std::mem::transmute(NEXT_DIRECT3D_CREATE9_EX);
    let hr = create_ex(sdk_ver, out);
    if hr >= 0 && !out.is_null() && !(*out).is_null() {
        install_d3d9_hooks(*out, true);
    }
    hr
}

unsafe extern "system" fn hook_d3d9_release(this: *mut c_void) -> u32 {
    let orig = {
        let vtbl = *(this as *const *const usize);
        state().lock().unwrap().d3d9_vtbls.get(&(vtbl as usize)).map(|v| v.release)
    };
    let Some(orig) = orig else {
        return 0;
    };
    let release: ComReleaseFn = std::mem::transmute(orig);
    let refs = release(this);
    if refs == 0 {
        state().lock().unwrap().d3d9_ex_objs.remove(&(this as usize));
    }
    refs
}

unsafe extern "system" fn hook_d3d9_create_device(
    this: *mut c_void,
    adapter: u32,
    dev_type: u32,
    hwnd: HWND,
    flags: u32,
    pp: *mut D3dPresentParameters,
    pdev: *mut *mut c_void,
) -> HRESULT {
    dprintf!("Gfx: IDirect3D9::CreateDevice hook hit\n");

    let (orig_create, is_ex) = {
        let guard = state().lock().unwrap();
        let vtbl = *(this as *const *const usize);
        let orig = guard.d3d9_vtbls.get(&(vtbl as usize)).map(|v| v.create_device);
        let is_ex = guard.d3d9_ex_objs.contains(&(this as usize));
        (orig, is_ex)
    };
    let Some(orig_create) = orig_create else {
        return D3DERR_INVALIDCALL;
    };

    let cfg = super::config();
    if cfg.windowed && !pp.is_null() {
        (*pp).windowed = 1;
        (*pp).fullscreen_refresh_rate_in_hz = 0;
    }
    if cfg.windowed && cfg.framed && !hwnd.is_null() {
        super::frame_window(hwnd);
    }

    let vtbl = *(this as *const *const usize);
    let get_adapter_count: D3d9GetAdapterCountFn =
        std::mem::transmute(*vtbl.add(D3D9_GET_ADAPTER_COUNT));
    let max_adapter = get_adapter_count(this);
    let selected_adapter = if cfg.monitor < max_adapter {
        dprintf!("Gfx: Using adapter {}\n", cfg.monitor);
        cfg.monitor
    } else {
        dprintf!(
            "Gfx: Requested adapter {} but maximum is {}. Using primary monitor\n",
            cfg.monitor,
            max_adapter.saturating_sub(1),
        );
        let _ = adapter;
        D3DADAPTER_DEFAULT
    };

    let create_device: D3d9CreateDeviceFn = std::mem::transmute(orig_create);
    let hr = create_device(this, selected_adapter, dev_type, hwnd, flags, pp, pdev);
    if hr >= 0 && !pdev.is_null() && !(*pdev).is_null() {
        let saved_pp = if pp.is_null() { None } else { Some(*pp) };
        install_device_hooks(*pdev, saved_pp, is_ex);
    }
    hr
}

unsafe extern "system" fn hook_dev_release(this: *mut c_void) -> u32 {
    let orig = {
        let vtbl = *(this as *const *const usize);
        state().lock().unwrap().dev_vtbls.get(&(vtbl as usize)).map(|v| v.release)
    };
    let Some(orig) = orig else {
        return 0;
    };
    let release: ComReleaseFn = std::mem::transmute(orig);
    let refs = release(this);
    if refs == 0 {
        state().lock().unwrap().devices.remove(&(this as usize));
    }
    refs
}

unsafe extern "system" fn hook_dev_reset(
    this: *mut c_void,
    pp: *mut D3dPresentParameters,
) -> HRESULT {
    let orig = {
        let vtbl = *(this as *const *const usize);
        state().lock().unwrap().dev_vtbls.get(&(vtbl as usize)).map(|v| v.reset)
    };
    let Some(orig) = orig else {
        return D3DERR_INVALIDCALL;
    };

    let cfg = super::config();
    if cfg.windowed && !pp.is_null() {
        (*pp).windowed = 1;
        (*pp).fullscreen_refresh_rate_in_hz = 0;
    }

    let reset: DevResetFn = std::mem::transmute(orig);
    let hr = reset(this, pp);
    if hr >= 0 && !pp.is_null() {
        if let Some(ctx) = state().lock().unwrap().devices.get_mut(&(this as usize)) {
            ctx.pp = Some(*pp);
        }
    }
    hr
}

unsafe fn recover_device(this: *mut c_void) -> HRESULT {
    let (orig_reset, mut pp) = {
        let guard = state().lock().unwrap();
        let Some(ctx) = guard.devices.get(&(this as usize)) else {
            return D3DERR_DEVICELOST;
        };
        let Some(pp) = ctx.pp else {
            return D3DERR_DEVICELOST;
        };
        let vtbl = *(this as *const *const usize);
        let Some(orig_reset) = guard.dev_vtbls.get(&(vtbl as usize)).map(|v| v.reset) else {
            return D3DERR_DEVICELOST;
        };
        (orig_reset, pp)
    };

    let vtbl = *(this as *const *const usize);
    let test_coop: DevTestCooperativeLevelFn =
        std::mem::transmute(*vtbl.add(DEV_TEST_COOPERATIVE_LEVEL));
    let mut hr = test_coop(this);
    while hr == D3DERR_DEVICELOST {
        Sleep(10);
        hr = test_coop(this);
    }
    if hr != D3DERR_DEVICENOTRESET {
        return D3DERR_DEVICELOST;
    }

    let reset: DevResetFn = std::mem::transmute(orig_reset);
    hr = reset(this, &mut pp);
    if hr == D3DERR_INVALIDCALL {
        return D3DERR_DEVICELOST;
    }
    if hr < 0 {
        return hr;
    }
    dprintf!("Gfx: D3D9 device reset successfully\n");
    S_OK
}

unsafe extern "system" fn hook_dev_present(
    this: *mut c_void,
    src: *const c_void,
    dest: *const c_void,
    hwnd: HWND,
    dirty: *const c_void,
) -> HRESULT {
    let (orig_present, ex) = {
        let guard = state().lock().unwrap();
        let vtbl = *(this as *const *const usize);
        let orig = guard.dev_vtbls.get(&(vtbl as usize)).map(|v| v.present);
        let ex = guard.devices.get(&(this as usize)).is_some_and(|ctx| ctx.ex);
        (orig, ex)
    };
    let Some(orig_present) = orig_present else {
        return D3DERR_INVALIDCALL;
    };

    let already_in = IN_PRESENT.with(|flag| {
        if flag.get() {
            true
        } else {
            flag.set(true);
            false
        }
    });
    if already_in {
        let present: DevPresentFn = std::mem::transmute(orig_present);
        return present(this, src, dest, hwnd, dirty);
    }
    struct ResetFlag;
    impl Drop for ResetFlag {
        fn drop(&mut self) {
            IN_PRESENT.with(|flag| flag.set(false));
        }
    }
    let _reset_flag = ResetFlag;

    let hr = if ex {
        let vtbl = *(this as *const *const usize);
        let present_ex: DevPresentExFn = std::mem::transmute(*vtbl.add(DEV_PRESENT_EX));
        present_ex(this, src, dest, hwnd, dirty, 0)
    } else {
        let present: DevPresentFn = std::mem::transmute(orig_present);
        present(this, src, dest, hwnd, dirty)
    };

    if hr == D3DERR_DEVICELOST {
        dprintf!("Gfx: D3D9 device lost, attempting reset\n");
        return recover_device(this);
    }
    hr
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GfxConfig;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows_sys::Win32::Foundation::E_FAIL;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    struct ConfigGuard;
    impl ConfigGuard {
        fn set(cfg: GfxConfig) -> Self {
            *crate::gfx::TEST_CONFIG.lock().unwrap() = Some(cfg);
            Self
        }
    }
    impl Drop for ConfigGuard {
        fn drop(&mut self) {
            *crate::gfx::TEST_CONFIG.lock().unwrap() = None;
        }
    }

    #[test]
    fn present_parameters_layout_matches_sdk() {
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(std::mem::size_of::<D3dPresentParameters>(), 56);
            assert_eq!(std::mem::offset_of!(D3dPresentParameters, device_window), 28);
            assert_eq!(std::mem::offset_of!(D3dPresentParameters, windowed), 32);
            assert_eq!(
                std::mem::offset_of!(D3dPresentParameters, fullscreen_refresh_rate_in_hz),
                48
            );
        }
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<D3dPresentParameters>(), 64);
            assert_eq!(std::mem::offset_of!(D3dPresentParameters, device_window), 32);
            assert_eq!(std::mem::offset_of!(D3dPresentParameters, windowed), 40);
            assert_eq!(
                std::mem::offset_of!(D3dPresentParameters, fullscreen_refresh_rate_in_hz),
                56
            );
        }
    }

    #[repr(C)]
    struct FakeD3d9 {
        vtbl: *mut usize,
        adapter_count: u32,
        refs: u32,
        last_adapter: u32,
        last_pp: Option<D3dPresentParameters>,
        device: *mut FakeDevice,
    }

    #[repr(C)]
    struct FakeDevice {
        vtbl: *mut usize,
        refs: u32,
        coop_calls: AtomicU32,
        reset_calls: AtomicU32,
        present_calls: AtomicU32,
        present_ex_calls: AtomicU32,
        lost_until: u32,
        last_reset_pp: Option<D3dPresentParameters>,
    }

    unsafe extern "system" fn fake_d3d9_release(this: *mut c_void) -> u32 {
        let obj = &mut *(this as *mut FakeD3d9);
        obj.refs = obj.refs.saturating_sub(1);
        obj.refs
    }

    unsafe extern "system" fn fake_d3d9_adapter_count(this: *mut c_void) -> u32 {
        (*(this as *mut FakeD3d9)).adapter_count
    }

    unsafe extern "system" fn fake_d3d9_create_device(
        this: *mut c_void,
        adapter: u32,
        _dev_type: u32,
        _hwnd: HWND,
        _flags: u32,
        pp: *mut D3dPresentParameters,
        pdev: *mut *mut c_void,
    ) -> HRESULT {
        let obj = &mut *(this as *mut FakeD3d9);
        obj.last_adapter = adapter;
        obj.last_pp = Some(*pp);
        *pdev = obj.device as *mut c_void;
        S_OK
    }

    unsafe extern "system" fn fake_dev_release(this: *mut c_void) -> u32 {
        let dev = &mut *(this as *mut FakeDevice);
        dev.refs = dev.refs.saturating_sub(1);
        dev.refs
    }

    unsafe extern "system" fn fake_dev_test_coop(this: *mut c_void) -> HRESULT {
        let dev = &*(this as *mut FakeDevice);
        let call = dev.coop_calls.fetch_add(1, Ordering::SeqCst);
        if call < dev.lost_until {
            D3DERR_DEVICELOST
        } else {
            D3DERR_DEVICENOTRESET
        }
    }

    unsafe extern "system" fn fake_dev_reset(
        this: *mut c_void,
        pp: *mut D3dPresentParameters,
    ) -> HRESULT {
        let dev = &mut *(this as *mut FakeDevice);
        dev.reset_calls.fetch_add(1, Ordering::SeqCst);
        dev.last_reset_pp = Some(*pp);
        S_OK
    }

    unsafe extern "system" fn fake_dev_present(
        this: *mut c_void,
        _src: *const c_void,
        _dest: *const c_void,
        _hwnd: HWND,
        _dirty: *const c_void,
    ) -> HRESULT {
        let dev = &*(this as *mut FakeDevice);
        dev.present_calls.fetch_add(1, Ordering::SeqCst);
        D3DERR_DEVICELOST
    }

    unsafe extern "system" fn fake_dev_present_ex(
        this: *mut c_void,
        _src: *const c_void,
        _dest: *const c_void,
        _hwnd: HWND,
        _dirty: *const c_void,
        _flags: u32,
    ) -> HRESULT {
        let dev = &*(this as *mut FakeDevice);
        dev.present_ex_calls.fetch_add(1, Ordering::SeqCst);
        S_OK
    }

    fn base_pp() -> D3dPresentParameters {
        D3dPresentParameters {
            back_buffer_width: 1920,
            back_buffer_height: 1080,
            back_buffer_format: 21,
            back_buffer_count: 1,
            multi_sample_type: 0,
            multi_sample_quality: 0,
            swap_effect: 1,
            device_window: ptr::null_mut(),
            windowed: 0,
            enable_auto_depth_stencil: 1,
            auto_depth_stencil_format: 75,
            flags: 0,
            fullscreen_refresh_rate_in_hz: 120,
            presentation_interval: 1,
        }
    }

    #[test]
    fn vtable_hooks_apply_windowed_monitor_ex_and_recover_device_lost() {
        let _lock = TEST_LOCK.lock().unwrap();
        let _cfg = ConfigGuard::set(GfxConfig {
            enable: true,
            windowed: true,
            framed: false,
            monitor: 1,
            dpi_aware: true,
        });

        let mut d3d9_vtbl = Box::new([0usize; 17]);
        d3d9_vtbl[D3D9_RELEASE] = fake_d3d9_release as *const () as usize;
        d3d9_vtbl[D3D9_GET_ADAPTER_COUNT] = fake_d3d9_adapter_count as *const () as usize;
        d3d9_vtbl[D3D9_CREATE_DEVICE] = fake_d3d9_create_device as *const () as usize;

        let mut dev_vtbl = Box::new([0usize; 122]);
        dev_vtbl[DEV_RELEASE] = fake_dev_release as *const () as usize;
        dev_vtbl[DEV_TEST_COOPERATIVE_LEVEL] = fake_dev_test_coop as *const () as usize;
        dev_vtbl[DEV_RESET] = fake_dev_reset as *const () as usize;
        dev_vtbl[DEV_PRESENT] = fake_dev_present as *const () as usize;
        dev_vtbl[DEV_PRESENT_EX] = fake_dev_present_ex as *const () as usize;

        let mut fake_dev = Box::new(FakeDevice {
            vtbl: dev_vtbl.as_mut_ptr(),
            refs: 1,
            coop_calls: AtomicU32::new(0),
            reset_calls: AtomicU32::new(0),
            present_calls: AtomicU32::new(0),
            present_ex_calls: AtomicU32::new(0),
            lost_until: 1,
            last_reset_pp: None,
        });
        let mut fake_d3d9 = Box::new(FakeD3d9 {
            vtbl: d3d9_vtbl.as_mut_ptr(),
            adapter_count: 2,
            refs: 1,
            last_adapter: 99,
            last_pp: None,
            device: fake_dev.as_mut(),
        });

        unsafe {
            let d3d9_ptr = fake_d3d9.as_mut() as *mut FakeD3d9 as *mut c_void;
            install_d3d9_hooks(d3d9_ptr, false);
            // Re-hooking the same vtable must stay idempotent.
            install_d3d9_hooks(d3d9_ptr, false);

            let mut pp = base_pp();
            let mut out_dev = ptr::null_mut();
            let create: D3d9CreateDeviceFn =
                std::mem::transmute(d3d9_vtbl[D3D9_CREATE_DEVICE]);
            assert_eq!(
                create(d3d9_ptr, 0, 1, ptr::null_mut(), 0, &mut pp, &mut out_dev),
                S_OK
            );
            assert_eq!(out_dev, fake_dev.as_mut() as *mut FakeDevice as *mut c_void);
            assert_eq!(fake_d3d9.last_adapter, 1);
            let sent_pp = fake_d3d9.last_pp.unwrap();
            assert_eq!(sent_pp.windowed, 1);
            assert_eq!(sent_pp.fullscreen_refresh_rate_in_hz, 0);

            // Present hits D3DERR_DEVICELOST and recovers via TestCooperativeLevel -> Reset.
            let present: DevPresentFn = std::mem::transmute(dev_vtbl[DEV_PRESENT]);
            assert_eq!(
                present(out_dev, ptr::null(), ptr::null(), ptr::null_mut(), ptr::null()),
                S_OK
            );
            assert_eq!(fake_dev.present_calls.load(Ordering::SeqCst), 1);
            assert_eq!(fake_dev.coop_calls.load(Ordering::SeqCst), 2);
            assert_eq!(fake_dev.reset_calls.load(Ordering::SeqCst), 1);
            assert_eq!(fake_dev.last_reset_pp.unwrap().windowed, 1);

            // Out-of-range monitor falls back to primary adapter 0.
            {
                let _cfg2 = ConfigGuard::set(GfxConfig {
                    enable: true,
                    windowed: true,
                    framed: false,
                    monitor: 5,
                    dpi_aware: true,
                });
                let mut pp2 = base_pp();
                assert_eq!(
                    create(d3d9_ptr, 3, 1, ptr::null_mut(), 0, &mut pp2, &mut out_dev),
                    S_OK
                );
                assert_eq!(fake_d3d9.last_adapter, D3DADAPTER_DEFAULT);
            }

            // Re-install with ex = true and verify Present dispatches to PresentEx.
            let ex_before = fake_dev.present_ex_calls.load(Ordering::SeqCst);
            install_d3d9_hooks(d3d9_ptr, true);
            let mut pp_ex = base_pp();
            assert_eq!(
                create(d3d9_ptr, 0, 1, ptr::null_mut(), 0, &mut pp_ex, &mut out_dev),
                S_OK
            );
            assert_eq!(
                present(out_dev, ptr::null(), ptr::null(), ptr::null_mut(), ptr::null()),
                S_OK
            );
            assert_eq!(fake_dev.present_ex_calls.load(Ordering::SeqCst), ex_before + 1);

            // Release returning 0 removes tracked device and d3d9_ex object.
            let dev_rel: ComReleaseFn = std::mem::transmute(dev_vtbl[DEV_RELEASE]);
            assert_eq!(dev_rel(out_dev), 0);
            let d3d9_rel: ComReleaseFn = std::mem::transmute(d3d9_vtbl[D3D9_RELEASE]);
            assert_eq!(d3d9_rel(d3d9_ptr), 0);

            let guard = state().lock().unwrap();
            assert!(!guard.devices.contains_key(&(out_dev as usize)));
            assert!(!guard.d3d9_ex_objs.contains(&(d3d9_ptr as usize)));
            // Keep E_FAIL referenced on non-win32 check paths if needed.
            let _ = E_FAIL;
        }
    }
}
