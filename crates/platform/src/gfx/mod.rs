pub mod d3d9;

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    GetLastError, SetLastError, BOOL, ERROR_SUCCESS, HINSTANCE, HWND, RECT, S_FALSE, S_OK,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CreateWindowExA, GetClientRect, GetWindowLongW, SetProcessDPIAware,
    SetWindowLongW, SetWindowPos, ShowWindow, CW_USEDEFAULT, GWL_STYLE, HMENU, HWND_TOP,
    SWP_FRAMECHANGED, SWP_NOMOVE, SW_RESTORE, SW_SHOW, WS_BORDER, WS_CAPTION, WS_MINIMIZEBOX,
    WS_POPUP, WS_SYSMENU,
};

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};

use crate::config::GfxConfig;

static CONFIG: OnceLock<GfxConfig> = OnceLock::new();

#[cfg(test)]
pub(crate) static TEST_CONFIG: std::sync::Mutex<Option<GfxConfig>> = std::sync::Mutex::new(None);

static mut NEXT_SHOW_WINDOW: *const c_void = ptr::null();
static mut NEXT_CREATE_WINDOW_EX_A: *const c_void = ptr::null();

type ShowWindowFn = unsafe extern "system" fn(HWND, i32) -> BOOL;
type CreateWindowExAFn = unsafe extern "system" fn(
    u32,
    *const u8,
    *const u8,
    u32,
    i32,
    i32,
    i32,
    i32,
    HWND,
    HMENU,
    HINSTANCE,
    *const c_void,
) -> HWND;

const DEFAULT_CFG: GfxConfig = GfxConfig {
    enable: false,
    windowed: false,
    framed: true,
    monitor: 0,
    dpi_aware: true,
};

pub(crate) fn config() -> GfxConfig {
    #[cfg(test)]
    if let Some(cfg) = *TEST_CONFIG.lock().unwrap() {
        return cfg;
    }
    CONFIG.get().copied().unwrap_or(DEFAULT_CFG)
}

pub fn init(cfg: &GfxConfig) -> HRESULT {
    if !cfg.enable {
        return S_FALSE;
    }

    let _ = CONFIG.set(*cfg);

    if cfg.dpi_aware {
        unsafe {
            if SetProcessDPIAware() != 0 {
                dprintf!("Gfx: Game process set to DPI aware.\n");
            } else {
                dprintf!("Gfx: Failed to set process DPI aware\n");
            }
        }
    }

    let syms = [
        HookSymbol::new(
            "ShowWindow",
            hook_show_window as *const c_void,
            Some(ptr::addr_of_mut!(NEXT_SHOW_WINDOW)),
        ),
        HookSymbol::new(
            "CreateWindowExA",
            hook_create_window_ex_a as *const c_void,
            Some(ptr::addr_of_mut!(NEXT_CREATE_WINDOW_EX_A)),
        ),
    ];
    unsafe {
        hook_table_apply(ptr::null_mut(), "user32.dll", &syms);
    }

    d3d9::init();
    S_OK
}

unsafe extern "system" fn hook_show_window(hwnd: HWND, mut cmd_show: i32) -> BOOL {
    dprintf!("Gfx: ShowWindow hook hit\n");
    let cfg = config();
    if cfg.windowed && !cfg.framed && cmd_show == SW_RESTORE {
        cmd_show = SW_SHOW;
    }
    if NEXT_SHOW_WINDOW.is_null() {
        ShowWindow(hwnd, cmd_show)
    } else {
        let next: ShowWindowFn = std::mem::transmute(NEXT_SHOW_WINDOW);
        next(hwnd, cmd_show)
    }
}

unsafe extern "system" fn hook_create_window_ex_a(
    ex_style: u32,
    class_name: *const u8,
    window_name: *const u8,
    mut style: u32,
    mut x: i32,
    mut y: i32,
    mut width: i32,
    mut height: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    param: *const c_void,
) -> HWND {
    dprintf!("Gfx: CreateWindowExA hook hit\n");
    let cfg = config();
    if cfg.windowed {
        if cfg.framed {
            style |= WS_BORDER | WS_CAPTION | WS_MINIMIZEBOX | WS_SYSMENU;
        } else {
            style = WS_POPUP;
        }

        let left = if x == CW_USEDEFAULT { 0 } else { x };
        let top = if y == CW_USEDEFAULT { 0 } else { y };
        let mut rect = RECT {
            left,
            top,
            right: left.wrapping_add(width),
            bottom: top.wrapping_add(height),
        };
        AdjustWindowRect(&mut rect, style, i32::from(!menu.is_null()));

        if x != CW_USEDEFAULT {
            x = rect.left;
        }
        if y != CW_USEDEFAULT {
            y = rect.top;
        }
        width = rect.right.wrapping_sub(rect.left);
        height = rect.bottom.wrapping_sub(rect.top);
    }

    if NEXT_CREATE_WINDOW_EX_A.is_null() {
        CreateWindowExA(
            ex_style,
            class_name,
            window_name,
            style,
            x,
            y,
            width,
            height,
            parent,
            menu,
            instance,
            param,
        )
    } else {
        let next: CreateWindowExAFn = std::mem::transmute(NEXT_CREATE_WINDOW_EX_A);
        next(
            ex_style,
            class_name,
            window_name,
            style,
            x,
            y,
            width,
            height,
            parent,
            menu,
            instance,
            param,
        )
    }
}

pub(crate) unsafe fn frame_window(hwnd: HWND) {
    SetLastError(ERROR_SUCCESS);
    let raw_style = GetWindowLongW(hwnd, GWL_STYLE);
    let err = GetLastError();
    if raw_style == 0 && err != ERROR_SUCCESS {
        dprintf!("Gfx: GetWindowLongW({:?}, GWL_STYLE) failed: 0x{:08x}\n", hwnd, err);
        return;
    }

    let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    if GetClientRect(hwnd, &mut rect) == 0 {
        dprintf!("Gfx: GetClientRect({:?}) failed: 0x{:08x}\n", hwnd, GetLastError());
        return;
    }

    let style = (raw_style as u32) | WS_BORDER | WS_CAPTION | WS_MINIMIZEBOX | WS_SYSMENU;
    if AdjustWindowRect(&mut rect, style, 0) == 0 {
        dprintf!("Gfx: AdjustWindowRect failed: 0x{:08x}\n", GetLastError());
        return;
    }

    SetWindowLongW(hwnd, GWL_STYLE, style as i32);
    if SetWindowPos(
        hwnd,
        HWND_TOP,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        SWP_FRAMECHANGED | SWP_NOMOVE,
    ) == 0
    {
        dprintf!("Gfx: SetWindowPos({:?}) failed: 0x{:08x}\n", hwnd, GetLastError());
    }
}
