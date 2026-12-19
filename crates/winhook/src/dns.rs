use std::ffi::{c_void, CStr, CString};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::NetworkManagement::Dns::{
    DnsQueryEx, DnsQuery_A, DnsQuery_W, DNS_QUERY_REQUEST,
};
use windows_sys::Win32::Networking::WinHttp::WinHttpConnect;
use windows_sys::Win32::Networking::WinSock::{
    getaddrinfo, GetAddrInfoExA, GetAddrInfoExW, GetAddrInfoW,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use crate::dprintf;
use crate::pe::{hook_table_apply, HookSymbol};

/// Where a name that the game looks up leads, as a line of the state `names` of `srs` has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DnsDecision {
    /// To this host or address instead.
    Redirect(String),
    /// Nowhere (`DNS_ERROR_RCODE_NAME_ERROR` / `WSAHOST_NOT_FOUND`).
    Block,
    /// Where Windows says.
    Passthrough,
}

/// What srs.exe told of names when the game started. Nothing here knows any name: without a
/// line, there are no hooks.
static NAMES: OnceLock<Mutex<Vec<(String, DnsDecision)>>> = OnceLock::new();
static INIT: OnceLock<()> = OnceLock::new();

static mut NEXT_DNS_QUERY_A: *const c_void = ptr::null();
static mut NEXT_DNS_QUERY_W: *const c_void = ptr::null();
static mut NEXT_DNS_QUERY_EX: *const c_void = ptr::null();
static mut NEXT_GETADDRINFO_EX_A: *const c_void = ptr::null();
static mut NEXT_GETADDRINFO_EX_W: *const c_void = ptr::null();
static mut NEXT_GETADDRINFO: *const c_void = ptr::null();
static mut NEXT_GETADDRINFO_W: *const c_void = ptr::null();
static mut NEXT_WINHTTP_CONNECT: *const c_void = ptr::null();

/// A line `<name> <where>`: the name alone leads nowhere, and `*` in place of where is what
/// Windows says. A name that starts with `*` is every name that ends with the rest.
pub fn parse_line(line: &str) -> Result<(String, DnsDecision), String> {
    let mut parts = line.split_whitespace();
    let name = parts.next().ok_or("no name")?.to_ascii_lowercase();
    let decision = match parts.next() {
        None => DnsDecision::Block,
        Some("*") => DnsDecision::Passthrough,
        Some(to) => DnsDecision::Redirect(to.to_string()),
    };
    match parts.next() {
        Some(more) => Err(format!("'{more}' after where it leads")),
        None => Ok((name, decision)),
    }
}

/// Makes names lead where `lines` say, and installs the hooks if there are any. What is wrong
/// with the lines that say nothing is returned.
pub fn dns_hook_push_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut names = Vec::new();
    for line in lines {
        match parse_line(line) {
            Ok(name) => names.push(name),
            Err(why) => wrong.push(format!("'{line}': {why}")),
        }
    }
    if !names.is_empty() {
        NAMES.get_or_init(Mutex::default).lock().unwrap().extend(names);
        dns_hook_init();
    }
    wrong
}

/// Where `host` leads by `names`: the line of the name itself, or else of the longest ending.
pub fn decide(names: &[(String, DnsDecision)], host: &str) -> DnsDecision {
    let host = host.to_ascii_lowercase();
    if let Some((_, decision)) = names.iter().find(|(name, _)| *name == host) {
        return decision.clone();
    }
    let ending =
        |name: &str| name.strip_prefix('*').filter(|end| host.ends_with(end)).map(str::len);
    let fits = names.iter().filter_map(|(name, decision)| Some((ending(name)?, decision)));
    fits.max_by_key(|(len, _)| *len).map_or(DnsDecision::Passthrough, |(_, d)| d.clone())
}

/// Where `host` goes instead: `Some("")` for nowhere, `None` for where it would by itself.
fn match_rule(host: &str) -> Option<String> {
    let names = NAMES.get()?.lock().ok()?;
    match decide(&names, host) {
        DnsDecision::Redirect(to) => Some(to),
        DnsDecision::Block => Some(String::new()),
        DnsDecision::Passthrough => None,
    }
}

unsafe fn wstr_to_string(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

unsafe extern "system" fn hook_dns_query_w(
    name: *const u16,
    wtype: u16,
    opts: u32,
    extra: *mut c_void,
    out: *mut *mut c_void,
    reserved: *mut c_void,
) -> i32 {
    let mut mapped: Option<Vec<u16>> = None;
    if !name.is_null() {
        let host = wstr_to_string(name);
        if let Some(to) = match_rule(&host) {
            if to.is_empty() {
                dprintf!("DNS: Blocked {host}\n");
                return 9003; // DNS_ERROR_RCODE_NAME_ERROR
            }
            dprintf!("DNS: Redirect {host} -> {to}\n");
            mapped = Some(to.encode_utf16().chain(std::iter::once(0)).collect());
        }
    }
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(name);
    let next: unsafe extern "system" fn(
        *const u16,
        u16,
        u32,
        *mut c_void,
        *mut *mut c_void,
        *mut c_void,
    ) -> i32 = std::mem::transmute(NEXT_DNS_QUERY_W);
    next(ptr, wtype, opts, extra, out, reserved)
}

unsafe extern "system" fn hook_dns_query_a(
    name: *const u8,
    wtype: u16,
    opts: u32,
    extra: *mut c_void,
    out: *mut *mut c_void,
    reserved: *mut c_void,
) -> i32 {
    let mut mapped: Option<CString> = None;
    if !name.is_null() {
        let host = CStr::from_ptr(name as *const i8).to_string_lossy();
        if let Some(to) = match_rule(&host) {
            if to.is_empty() {
                dprintf!("DNS: Blocked {host}\n");
                return 9003;
            }
            dprintf!("DNS: Redirect {host} -> {to}\n");
            mapped = CString::new(to).ok();
        }
    }
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(name);
    let next: unsafe extern "system" fn(
        *const u8,
        u16,
        u32,
        *mut c_void,
        *mut *mut c_void,
        *mut c_void,
    ) -> i32 = std::mem::transmute(NEXT_DNS_QUERY_A);
    next(ptr, wtype, opts, extra, out, reserved)
}

unsafe extern "system" fn hook_getaddrinfo(
    node: *const u8,
    service: *const u8,
    hints: *const c_void,
    res: *mut *mut c_void,
) -> i32 {
    let mut mapped: Option<CString> = None;
    if !node.is_null() {
        let host = CStr::from_ptr(node as *const i8).to_string_lossy();
        if let Some(to) = match_rule(&host) {
            if to.is_empty() {
                return 11001; // WSAHOST_NOT_FOUND
            }
            dprintf!("DNS(getaddrinfo): Redirect {host} -> {to}\n");
            mapped = CString::new(to).ok();
        }
    }
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(node);
    let next: unsafe extern "system" fn(
        *const u8,
        *const u8,
        *const c_void,
        *mut *mut c_void,
    ) -> i32 = std::mem::transmute(NEXT_GETADDRINFO);
    next(ptr, service, hints, res)
}

unsafe extern "system" fn hook_getaddrinfo_w(
    node: *const u16,
    service: *const u16,
    hints: *const c_void,
    res: *mut *mut c_void,
) -> i32 {
    let mut mapped: Option<Vec<u16>> = None;
    if !node.is_null() {
        let host = wstr_to_string(node);
        if let Some(to) = match_rule(&host) {
            if to.is_empty() {
                return 11001;
            }
            dprintf!("DNS(GetAddrInfoW): Redirect {host} -> {to}\n");
            mapped = Some(to.encode_utf16().chain(std::iter::once(0)).collect());
        }
    }
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(node);
    let next: unsafe extern "system" fn(
        *const u16,
        *const u16,
        *const c_void,
        *mut *mut c_void,
    ) -> i32 = std::mem::transmute(NEXT_GETADDRINFO_W);
    next(ptr, service, hints, res)
}

unsafe extern "system" fn hook_dns_query_ex(
    request: *mut DNS_QUERY_REQUEST,
    results: *mut c_void,
    cancel: *mut c_void,
) -> i32 {
    let next: unsafe extern "system" fn(*mut DNS_QUERY_REQUEST, *mut c_void, *mut c_void) -> i32 =
        std::mem::transmute(NEXT_DNS_QUERY_EX);
    if request.is_null() || (*request).QueryName.is_null() {
        return next(request, results, cancel);
    }
    let original = (*request).QueryName;
    let host = wstr_to_string(original);
    let Some(to) = match_rule(&host) else {
        return next(request, results, cancel);
    };
    if to.is_empty() {
        dprintf!("DNS(DnsQueryEx): Blocked {host}\n");
        return 9003;
    }
    dprintf!("DNS(DnsQueryEx): Redirect {host} -> {to}\n");
    // Windows copies the request, so the name only has to last for the call.
    let mapped: Vec<u16> = to.encode_utf16().chain(std::iter::once(0)).collect();
    (*request).QueryName = mapped.as_ptr();
    let status = next(request, results, cancel);
    (*request).QueryName = original;
    status
}

/// Everything after the host name is passed on unchanged.
type GetAddrInfoExFn<C> = unsafe extern "system" fn(
    *const C,
    *const C,
    u32,
    *const c_void,
    *const c_void,
    *mut *mut c_void,
    *const c_void,
    *const c_void,
    *const c_void,
    *mut c_void,
) -> i32;

macro_rules! getaddrinfo_ex_hook {
    ($name:ident, $next:ident, $char:ty, $read:expr, $encode:expr) => {
        unsafe extern "system" fn $name(
            host_ptr: *const $char,
            service: *const $char,
            namespace: u32,
            provider: *const c_void,
            hints: *const c_void,
            result: *mut *mut c_void,
            timeout: *const c_void,
            overlapped: *const c_void,
            completion: *const c_void,
            handle: *mut c_void,
        ) -> i32 {
            let mut mapped: Option<Vec<$char>> = None;
            if !host_ptr.is_null() {
                let host: String = $read(host_ptr);
                if let Some(to) = match_rule(&host) {
                    if to.is_empty() {
                        return 11001; // WSAHOST_NOT_FOUND
                    }
                    dprintf!("DNS(GetAddrInfoEx): Redirect {host} -> {to}\n");
                    mapped = Some($encode(&to));
                }
            }
            let next: GetAddrInfoExFn<$char> = std::mem::transmute($next);
            let host_ptr = mapped.as_ref().map_or(host_ptr, |v| v.as_ptr());
            next(
                host_ptr, service, namespace, provider, hints, result, timeout, overlapped,
                completion, handle,
            )
        }
    };
}

getaddrinfo_ex_hook!(
    hook_getaddrinfo_ex_a,
    NEXT_GETADDRINFO_EX_A,
    u8,
    |p: *const u8| CStr::from_ptr(p.cast()).to_string_lossy().into_owned(),
    |s: &str| s.bytes().chain([0]).collect()
);
getaddrinfo_ex_hook!(
    hook_getaddrinfo_ex_w,
    NEXT_GETADDRINFO_EX_W,
    u16,
    |p: *const u16| wstr_to_string(p),
    |s: &str| s.encode_utf16().chain([0]).collect()
);

unsafe extern "system" fn hook_winhttp_connect(
    session: *mut c_void,
    server: *const u16,
    port: u16,
    reserved: u32,
) -> *mut c_void {
    let mut mapped: Option<Vec<u16>> = None;
    if !server.is_null() {
        let host = wstr_to_string(server);
        if let Some(to) = match_rule(&host) {
            if !to.is_empty() {
                dprintf!("WinHttpConnect: Redirect {host} -> {to}\n");
                mapped = Some(to.encode_utf16().chain(std::iter::once(0)).collect());
            }
        }
    }
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(server);
    let next: unsafe extern "system" fn(*mut c_void, *const u16, u16, u32) -> *mut c_void =
        std::mem::transmute(NEXT_WINHTTP_CONNECT);
    next(session, ptr, port, reserved)
}

fn dns_hook_init() {
    INIT.get_or_init(|| unsafe {
        let resolve = |dll: &str, sym: &str, fallback: *const c_void| -> *const c_void {
            let w: Vec<u16> = dll.encode_utf16().chain(std::iter::once(0)).collect();
            let hmod = GetModuleHandleW(w.as_ptr());
            if !hmod.is_null() {
                let c = format!("{sym}\0");
                if let Some(f) = GetProcAddress(hmod, c.as_ptr()) {
                    return f as *const c_void;
                }
            }
            fallback
        };
        NEXT_DNS_QUERY_A = resolve("dnsapi.dll", "DnsQuery_A", DnsQuery_A as *const c_void);
        NEXT_DNS_QUERY_W = resolve("dnsapi.dll", "DnsQuery_W", DnsQuery_W as *const c_void);
        NEXT_DNS_QUERY_EX = resolve("dnsapi.dll", "DnsQueryEx", DnsQueryEx as *const c_void);
        NEXT_GETADDRINFO_EX_A =
            resolve("ws2_32.dll", "GetAddrInfoExA", GetAddrInfoExA as *const c_void);
        NEXT_GETADDRINFO_EX_W =
            resolve("ws2_32.dll", "GetAddrInfoExW", GetAddrInfoExW as *const c_void);
        NEXT_GETADDRINFO = resolve("ws2_32.dll", "getaddrinfo", getaddrinfo as *const c_void);
        NEXT_GETADDRINFO_W = resolve("ws2_32.dll", "GetAddrInfoW", GetAddrInfoW as *const c_void);
        NEXT_WINHTTP_CONNECT =
            resolve("winhttp.dll", "WinHttpConnect", WinHttpConnect as *const c_void);
        dns_hook_apply_hooks(ptr::null_mut());
    });
}

pub fn dns_hook_apply_hooks(target: HMODULE) {
    let dns_syms = [
        HookSymbol::new(
            "DnsQuery_A",
            hook_dns_query_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_DNS_QUERY_A)),
        ),
        HookSymbol::new(
            "DnsQuery_W",
            hook_dns_query_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_DNS_QUERY_W)),
        ),
        HookSymbol::new(
            "DnsQueryEx",
            hook_dns_query_ex as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_DNS_QUERY_EX)),
        ),
    ];
    let ws2_syms = [
        HookSymbol::with_ordinal(
            "getaddrinfo",
            176,
            hook_getaddrinfo as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GETADDRINFO)),
        ),
        HookSymbol::new(
            "GetAddrInfoW",
            hook_getaddrinfo_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GETADDRINFO_W)),
        ),
        HookSymbol::new(
            "GetAddrInfoExA",
            hook_getaddrinfo_ex_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GETADDRINFO_EX_A)),
        ),
        HookSymbol::new(
            "GetAddrInfoExW",
            hook_getaddrinfo_ex_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GETADDRINFO_EX_W)),
        ),
    ];
    let http_syms = [HookSymbol::new(
        "WinHttpConnect",
        hook_winhttp_connect as *const c_void,
        Some(std::ptr::addr_of_mut!(NEXT_WINHTTP_CONNECT)),
    )];
    unsafe {
        hook_table_apply(target, "dnsapi.dll", &dns_syms);
        hook_table_apply(target, "ws2_32.dll", &ws2_syms);
        hook_table_apply(target, "winhttp.dll", &http_syms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_leads_where_its_line_says_and_the_longest_ending_counts() {
        let lines = ["Naominet.jp 10.0.0.5", "*.loc", "*.shop.loc 10.0.0.6", "direct.loc *"];
        let names: Vec<_> = lines.iter().map(|l| parse_line(l).unwrap()).collect();
        let to = |host: &str| decide(&names, host);
        assert_eq!(to("NAOMINET.jp"), DnsDecision::Redirect("10.0.0.5".into()));
        assert_eq!(to("ib.naominet.jp"), DnsDecision::Passthrough);
        assert_eq!(to("router.loc"), DnsDecision::Block);
        assert_eq!(to("a.shop.loc"), DnsDecision::Redirect("10.0.0.6".into()));
        assert_eq!(to("direct.loc"), DnsDecision::Passthrough);
        assert!(parse_line("").is_err());
        assert!(parse_line("a b c").is_err());
    }
}
