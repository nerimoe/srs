//! Built-in `update` plugin (`provides = ["update"]`, config section `[update]`).
//!
//! Fetches a JSON update manifest from `[update] url` in the background after startup, compares
//! versions (plus commit/hash for rolling pre-release manifests), downloads the new `srs.exe`,
//! verifies its SHA-256 digest, x64 PE header, and `--self-check` metadata, and swaps it into
//! place so the next launch runs the updated executable.
//!
//! Any external plugin declaring `provides = ["update"]` replaces it.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use srs_plugin::builtin::Srs;
use srs_plugin::{config, Ctx, Plugin, Result, Stop, Update as PluginUpdate};
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
    HTTP_STATUS_OK, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
use winhook::dprintf;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const CURRENT_TARGET: &str = "x86_64-pc-windows-msvc";
const STARTUP_DELAY: Duration = Duration::from_secs(3);
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_BINARY_BYTES: usize = 64 * 1024 * 1024;
const SELF_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SELF_CHECK_OUTPUT: usize = 8 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static UPDATE_SEQ: AtomicU32 = AtomicU32::new(1);

config! {
    #[name(en = "Updates", zh = "自动更新", ja = "自動更新")]
    #[doc(
        en = "Checks for new versions of srs.exe in the background and stages them for the next launch.
              enable = false: srs never connects to check for updates.",
        zh = "启动后在后台检查新版 srs.exe 并就地替换，下次启动生效。
              enable = false 时不会联网检查更新。",
        ja = "起動後にバックグラウンドで新しい srs.exe を確認して置き換え、次回起動時から反映します。
              enable = false にすると更新を確認しません。",
    )]
    pub struct Settings {
        #[name(en = "Manifest URL", zh = "更新清单地址", ja = "更新マニフェスト URL")]
        #[doc(
            en = "JSON manifest describing the latest srs.exe (such as GitHub Releases update.json). Empty disables update checks.",
            zh = "描述最新版 srs.exe 的 JSON 清单地址（如 GitHub Releases 的 update.json）。留空则不检查更新。",
            ja = "最新の srs.exe を示す JSON マニフェストの URL（GitHub Releases の update.json など）。空欄にすると更新を確認しません。",
        )]
        url: String = "https://github.com/nerimoe/srs/releases/latest/download/update.json",
    }
}

pub struct Updater {
    url: String,
}

impl Plugin for Updater {
    const NAME: &'static str = "update";
    const PROVIDES: &'static [&'static str] = &["update"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        ctx.provide("update")?;
        let url = settings.url.trim().to_string();
        if srs.describing()? || !allowed("UPDATE") || url.is_empty() {
            return Ok(Self { url });
        }
        let current_version = srs.version().unwrap_or_default();
        let current_commit = srs.commit().unwrap_or_default();
        let lang = crate::config::language(&srs.language().unwrap_or_default());
        let cancel = Arc::new(Cancel::new());
        let worker_cancel = Arc::clone(&cancel);
        let worker_url = url.clone();

        ctx.spawn("update", move |stop| {
            if !stop.sleep(STARTUP_DELAY) {
                return;
            }
            let Ok(exe) = std::env::current_exe() else {
                return;
            };
            match apply_update_to_exe(
                &exe,
                &worker_url,
                &current_version,
                &current_commit,
                &worker_cancel,
                Some(&stop),
            ) {
                Ok(Some(version)) => {
                    dprintf!("Update: {}\n", staged_message(&version, lang));
                }
                Ok(None) => {}
                Err(err) => {
                    if !stop.is_set() && !worker_cancel.is_aborted() {
                        dprintf!("Update: {err}\n");
                    }
                }
            }
        })?;
        // Register after ctx.spawn so LIFO stop runs abort() first and unblocks active WinHTTP I/O.
        ctx.on_stop(move || {
            cancel.abort();
        });
        Ok(Self { url })
    }

    fn update(&mut self, _: Ctx, settings: Settings) -> Result<PluginUpdate> {
        if settings.url.trim() != self.url {
            return Ok(PluginUpdate::Restart);
        }
        Ok(PluginUpdate::Applied)
    }
}

fn allowed(name: &str) -> bool {
    std::env::var(format!("SRS_{name}"))
        .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

fn staged_message(version: &str, lang: &str) -> String {
    match lang {
        "zh" => format!("已下载新版 srs {version}，将在下次启动时生效"),
        "ja" => format!("新しい srs {version} を準備しました。次回起動時から有効になります"),
        _ => format!("srs {version} is ready and will apply on the next launch"),
    }
}

struct CancelState {
    aborted: bool,
    request: Option<usize>,
}

struct Cancel {
    state: Mutex<CancelState>,
}

impl Cancel {
    fn new() -> Self {
        Self { state: Mutex::new(CancelState { aborted: false, request: None }) }
    }

    fn is_aborted(&self) -> bool {
        self.state.lock().unwrap().aborted
    }

    fn set_request(&self, handle: *mut c_void) -> std::result::Result<(), ()> {
        let mut state = self.state.lock().unwrap();
        if state.aborted {
            return Err(());
        }
        state.request = Some(handle as usize);
        Ok(())
    }

    fn take_request(&self) -> Option<*mut c_void> {
        self.state.lock().unwrap().request.take().map(|h| h as *mut c_void)
    }

    fn abort(&self) {
        let handle = {
            let mut state = self.state.lock().unwrap();
            state.aborted = true;
            state.request.take()
        };
        if let Some(h) = handle {
            unsafe { WinHttpCloseHandle(h as *mut c_void) };
        }
    }
}

struct HInternet(*mut c_void);

impl Drop for HInternet {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Manifest {
    version: String,
    url: String,
    sha256: String,
    target: Option<String>,
    commit: String,
}

impl Manifest {
    fn parse(raw: &[u8]) -> std::result::Result<Self, String> {
        let json: Value =
            serde_json::from_slice(raw).map_err(|e| format!("invalid manifest JSON: {e}"))?;
        let obj = json.as_object().ok_or_else(|| "manifest JSON must be an object".to_string())?;
        let get_str = |key: &str| {
            obj.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        };
        let version =
            get_str("version").ok_or_else(|| "manifest missing 'version'".to_string())?.to_string();
        let url = get_str("url").ok_or_else(|| "manifest missing 'url'".to_string())?.to_string();
        let sha256_raw =
            get_str("sha256").ok_or_else(|| "manifest missing 'sha256'".to_string())?;
        let sha256 = sha256_raw.to_ascii_lowercase();
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("manifest 'sha256' must be 64 hex characters".to_string());
        }
        let target = get_str("target").map(str::to_string);
        if let Some(t) = &target {
            if t != CURRENT_TARGET {
                return Err(format!("update target mismatch ({t})"));
            }
        }
        let commit = get_str("commit").unwrap_or_default().to_string();
        Ok(Self { version, url, sha256, target, commit })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<String>,
}

impl SemVer {
    fn parse(raw: &str) -> std::result::Result<Self, String> {
        let s = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let no_build = s.split_once('+').map_or(s, |(before, _)| before);
        let (core, pre) = match no_build.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
            Some((_, _)) => return Err(format!("invalid semver '{raw}'")),
            None => (no_build, None),
        };
        let mut parts = core.split('.');
        let major = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| format!("invalid version '{raw}'"))?;
        let minor = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| format!("invalid version '{raw}'"))?;
        let patch = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| format!("invalid version '{raw}'"))?;
        if parts.next().is_some() {
            return Err(format!("invalid version '{raw}'"));
        }
        Ok(Self { major, minor, patch, pre })
    }

    fn base(&self) -> (u64, u64, u64) {
        (self.major, self.minor, self.patch)
    }
}

fn commits_match(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    let n = a.len().min(b.len());
    n >= 7
        && a.bytes().all(|c| c.is_ascii_hexdigit())
        && b.bytes().all(|c| c.is_ascii_hexdigit())
        && a[..n].eq_ignore_ascii_case(&b[..n])
}

fn should_update(
    manifest: &Manifest,
    remote_ver: &SemVer,
    current_ver: &SemVer,
    current_commit: &str,
    current_exe: Option<&Path>,
) -> bool {
    if remote_ver.base() > current_ver.base() {
        return true;
    }
    if remote_ver.base() < current_ver.base() || remote_ver.pre.is_none() {
        return false;
    }
    if !manifest.commit.is_empty()
        && !current_commit.is_empty()
        && commits_match(&manifest.commit, current_commit)
    {
        return false;
    }
    if let Some(exe) = current_exe {
        if let Ok(bytes) = std::fs::read(exe) {
            if sha256_hex(&bytes) == manifest.sha256 {
                return false;
            }
        }
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

impl ParsedUrl {
    fn parse(raw: &str) -> std::result::Result<Self, String> {
        let trimmed = raw.trim();
        let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
        let (https, rest) = if let Some(r) = no_frag.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = no_frag.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(format!("unsupported update URL scheme: '{trimmed}'"));
        };
        let (authority, path_raw) = match rest.find(['/', '?']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(format!("invalid update URL authority: '{trimmed}'"));
        }
        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let Some(close) = after_open.find(']') else {
                return Err(format!("invalid IPv6 host in URL: '{trimmed}'"));
            };
            let host = &after_open[..close];
            let tail = &after_open[close + 1..];
            let port = parse_optional_port(tail, https)?;
            (host.to_string(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            let port =
                p.parse::<u16>().map_err(|_| format!("invalid port in update URL: '{trimmed}'"))?;
            (h.to_string(), port)
        } else {
            (authority.to_string(), if https { 443 } else { 80 })
        };
        if host.is_empty() || port == 0 {
            return Err(format!("invalid update URL host/port: '{trimmed}'"));
        }
        let path_and_query =
            if path_raw.starts_with('?') { format!("/{path_raw}") } else { path_raw.to_string() };
        Ok(Self { https, host, port, path_and_query })
    }

    fn scheme(&self) -> &'static str {
        if self.https {
            "https"
        } else {
            "http"
        }
    }

    fn authority(&self) -> String {
        let default = if self.https { 443 } else { 80 };
        let host =
            if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == default {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

fn parse_optional_port(tail: &str, https: bool) -> std::result::Result<u16, String> {
    if tail.is_empty() {
        return Ok(if https { 443 } else { 80 });
    }
    let port_str =
        tail.strip_prefix(':').ok_or_else(|| format!("invalid authority suffix '{tail}'"))?;
    port_str.parse::<u16>().map_err(|_| format!("invalid port '{port_str}'"))
}

fn resolve_url(base: &str, target: &str) -> std::result::Result<String, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("empty update target URL".to_string());
    }
    if target.starts_with("https://") || target.starts_with("http://") {
        return Ok(target.to_string());
    }
    if target.contains("://") {
        return Err(format!("unsupported URL scheme: '{target}'"));
    }
    let parsed = ParsedUrl::parse(base)?;
    if target.starts_with("//") {
        return Ok(format!("{}:{target}", parsed.scheme()));
    }
    let origin = format!("{}://{}", parsed.scheme(), parsed.authority());
    if target.starts_with('/') {
        return Ok(format!("{origin}{target}"));
    }
    let base_path = parsed.path_and_query.split('?').next().unwrap_or("/");
    let dir = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    Ok(format!("{origin}{dir}{target}"))
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn winhttp_error(op: &str) -> String {
    let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    format!("{op} failed (win32 error {err})")
}

fn is_stopped(cancel: &Cancel, stop: Option<&Stop>) -> bool {
    cancel.is_aborted() || stop.is_some_and(Stop::is_set)
}

fn http_get(
    url: &str,
    max_bytes: usize,
    cancel: &Cancel,
    stop: Option<&Stop>,
) -> std::result::Result<Vec<u8>, String> {
    if is_stopped(cancel, stop) {
        return Err("update cancelled".to_string());
    }
    let parsed = ParsedUrl::parse(url)?;
    let agent = to_wide("srs-updater/1.0");
    let mut session_raw = unsafe {
        WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    };
    if session_raw.is_null() {
        session_raw = unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            )
        };
    }
    if session_raw.is_null() {
        return Err(winhttp_error("WinHttpOpen"));
    }
    let session = HInternet(session_raw);
    unsafe { WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000) };

    let host_w = to_wide(&parsed.host);
    let connect_raw = unsafe { WinHttpConnect(session.0, host_w.as_ptr(), parsed.port, 0) };
    if connect_raw.is_null() {
        return Err(winhttp_error("WinHttpConnect"));
    }
    let connect = HInternet(connect_raw);

    let verb_w = to_wide("GET");
    let path_w = to_wide(&parsed.path_and_query);
    let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { 0 };
    let req_raw = unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        )
    };
    if req_raw.is_null() {
        return Err(winhttp_error("WinHttpOpenRequest"));
    }

    if cancel.set_request(req_raw).is_err() {
        unsafe { WinHttpCloseHandle(req_raw) };
        return Err("update cancelled".to_string());
    }

    let result = read_winhttp_response(req_raw, max_bytes, cancel, stop);
    if let Some(h) = cancel.take_request() {
        unsafe { WinHttpCloseHandle(h) };
    }
    result
}

fn read_winhttp_response(
    req: *mut c_void,
    max_bytes: usize,
    cancel: &Cancel,
    stop: Option<&Stop>,
) -> std::result::Result<Vec<u8>, String> {
    let sent = unsafe { WinHttpSendRequest(req, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0) };
    if sent == 0 {
        return Err(winhttp_error("WinHttpSendRequest"));
    }
    let received = unsafe { WinHttpReceiveResponse(req, std::ptr::null_mut()) };
    if received == 0 {
        return Err(winhttp_error("WinHttpReceiveResponse"));
    }

    let mut status: u32 = 0;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    let queried = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&raw mut status).cast::<c_void>(),
            &mut status_len,
            std::ptr::null_mut(),
        )
    };
    if queried == 0 {
        return Err(winhttp_error("WinHttpQueryHeaders"));
    }
    if status != HTTP_STATUS_OK {
        return Err(format!("HTTP status {status}"));
    }

    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        if is_stopped(cancel, stop) {
            return Err("update cancelled".to_string());
        }
        let mut read: u32 = 0;
        let ok =
            unsafe { WinHttpReadData(req, buf.as_mut_ptr().cast(), buf.len() as u32, &mut read) };
        if ok == 0 {
            return Err(winhttp_error("WinHttpReadData"));
        }
        if read == 0 {
            break;
        }
        let next_len = out.len() + read as usize;
        if next_len > max_bytes {
            return Err(format!("response exceeds {max_bytes} byte limit"));
        }
        out.extend_from_slice(&buf[..read as usize]);
    }
    Ok(out)
}

fn sha256_hex(data: &[u8]) -> String {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (dst, chunk) in w.iter_mut().zip(block.chunks_exact(4)) {
            *dst = u32::from_be_bytes(chunk.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        let next = [a, b, c, d, e, f, g, hh];
        for i in 0..8 {
            h[i] = h[i].wrapping_add(next[i]);
        }
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

fn verify_pe_x64(bytes: &[u8]) -> std::result::Result<(), String> {
    if bytes.len() < 64 || &bytes[0..2] != b"MZ" {
        return Err("downloaded file is not a Windows executable".to_string());
    }
    let e_lfanew = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;
    if e_lfanew < 64 || e_lfanew.checked_add(6).is_none_or(|end| end > bytes.len()) {
        return Err("downloaded executable has an invalid PE header".to_string());
    }
    if &bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        return Err("downloaded file is not a valid PE binary".to_string());
    }
    let machine = u16::from_le_bytes([bytes[e_lfanew + 4], bytes[e_lfanew + 5]]);
    if machine != 0x8664 {
        return Err(format!("downloaded executable architecture mismatch (0x{machine:04x})"));
    }
    Ok(())
}

fn probe_candidate(
    candidate: &Path,
    expected_ver: &SemVer,
    expected_commit: &str,
    stop: Option<&Stop>,
) -> std::result::Result<(), String> {
    use std::io::Read as _;

    let mut cmd = Command::new(candidate);
    cmd.arg("--self-check").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(|e| format!("self-check spawn failed: {e}"))?;
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || -> Vec<u8> {
        let Some(mut pipe) = stdout else { return Vec::new() };
        let mut buf = Vec::new();
        let _ = pipe.by_ref().take((MAX_SELF_CHECK_OUTPUT + 1) as u64).read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + SELF_CHECK_TIMEOUT;
    let status = loop {
        if stop.is_some_and(Stop::is_set) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err("update cancelled".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err("candidate --self-check timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!("waiting for candidate --self-check failed: {e}"));
            }
        }
    };

    let output = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("candidate --self-check exited with {status}"));
    }
    if output.len() > MAX_SELF_CHECK_OUTPUT {
        return Err("candidate --self-check output too large".to_string());
    }
    let text =
        String::from_utf8(output).map_err(|_| "candidate --self-check is not UTF-8".to_string())?;
    verify_self_check_json(&text, expected_ver, expected_commit)
}

fn verify_self_check_json(
    raw: &str,
    expected_ver: &SemVer,
    expected_commit: &str,
) -> std::result::Result<(), String> {
    let json: Value =
        serde_json::from_str(raw.trim()).map_err(|e| format!("invalid --self-check JSON: {e}"))?;
    let obj =
        json.as_object().ok_or_else(|| "--self-check output must be a JSON object".to_string())?;
    let get = |k: &str| obj.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("");
    if get("app") != "srs" {
        return Err(format!("unexpected --self-check app '{}'", get("app")));
    }
    if get("target") != CURRENT_TARGET {
        return Err(format!("unexpected --self-check target '{}'", get("target")));
    }
    let actual_ver = SemVer::parse(get("version"))?;
    if actual_ver.base() != expected_ver.base() {
        return Err(format!(
            "candidate version {} does not match manifest {}.{}.{}",
            get("version"),
            expected_ver.major,
            expected_ver.minor,
            expected_ver.patch,
        ));
    }
    let actual_commit = get("commit");
    if !expected_commit.is_empty()
        && !actual_commit.is_empty()
        && !commits_match(expected_commit, actual_commit)
    {
        return Err(format!(
            "candidate commit '{actual_commit}' does not match manifest '{expected_commit}'"
        ));
    }
    Ok(())
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn replace_from_staged(exe: &Path, staged: &Path) -> std::io::Result<()> {
    let primary_old = append_suffix(exe, ".old");
    let _ = std::fs::remove_file(&primary_old);
    let backup = if primary_old.exists() {
        let seq = UPDATE_SEQ.fetch_add(1, Ordering::Relaxed);
        append_suffix(exe, &format!(".old.{}.{seq}", std::process::id()))
    } else {
        primary_old
    };
    std::fs::rename(exe, &backup)?;
    if let Err(e) = std::fs::rename(staged, exe) {
        let _ = std::fs::rename(&backup, exe);
        return Err(e);
    }
    Ok(())
}

fn apply_update_to_exe(
    exe: &Path,
    manifest_url: &str,
    current_version: &str,
    current_commit: &str,
    cancel: &Cancel,
    stop: Option<&Stop>,
) -> std::result::Result<Option<String>, String> {
    let current_ver = SemVer::parse(current_version)?;
    let raw_manifest = http_get(manifest_url, MAX_MANIFEST_BYTES, cancel, stop)?;
    let manifest = Manifest::parse(&raw_manifest)?;
    let remote_ver = SemVer::parse(&manifest.version)?;
    if !should_update(&manifest, &remote_ver, &current_ver, current_commit, Some(exe)) {
        return Ok(None);
    }

    let bin_url = resolve_url(manifest_url, &manifest.url)?;
    let bytes = http_get(&bin_url, MAX_BINARY_BYTES, cancel, stop)?;
    if sha256_hex(&bytes) != manifest.sha256 {
        return Err("update SHA-256 checksum mismatch".to_string());
    }
    verify_pe_x64(&bytes)?;

    let staged = append_suffix(exe, ".tmp");
    std::fs::write(&staged, &bytes).map_err(|e| format!("cannot write staged update: {e}"))?;
    let res = (|| -> std::result::Result<(), String> {
        probe_candidate(&staged, &remote_ver, &manifest.commit, stop)?;
        replace_from_staged(exe, &staged).map_err(|e| format!("cannot replace executable: {e}"))
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    Ok(Some(manifest.version))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    fn minimal_pe(machine: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 0x90];
        buf[0..2].copy_from_slice(b"MZ");
        buf[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        buf
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn url_parsing_and_relative_resolution() {
        let p = ParsedUrl::parse("https://example.com:8443/a/b/update.json?v=1#frag").unwrap();
        assert!(p.https);
        assert_eq!(p.host, "example.com");
        assert_eq!(p.port, 8443);
        assert_eq!(p.path_and_query, "/a/b/update.json?v=1");

        assert!(ParsedUrl::parse("ftp://example.com/a").is_err());
        assert!(ParsedUrl::parse("https://user@example.com/a").is_err());

        let base = "https://github.com/nerimoe/srs/releases/download/v0.1.0/update.json?x=1";
        assert_eq!(
            resolve_url(base, "srs.exe").unwrap(),
            "https://github.com/nerimoe/srs/releases/download/v0.1.0/srs.exe"
        );
        assert_eq!(
            resolve_url(base, "/nerimoe/srs/releases/download/v0.2.0/srs.exe").unwrap(),
            "https://github.com/nerimoe/srs/releases/download/v0.2.0/srs.exe"
        );
        assert_eq!(
            resolve_url(base, "//cdn.example.com/srs.exe").unwrap(),
            "https://cdn.example.com/srs.exe"
        );
    }

    #[test]
    fn update_decision_handles_stable_and_prerelease_channels() {
        let cur = SemVer::parse("0.1.0").unwrap();
        let make = |version: &str, commit: &str, sha256: &str| Manifest {
            version: version.into(),
            url: "https://example.com/srs.exe".into(),
            sha256: sha256.into(),
            target: Some(CURRENT_TARGET.into()),
            commit: commit.into(),
        };

        assert!(!should_update(
            &make("0.1.0", "aaaaaaa", &"0".repeat(64)),
            &SemVer::parse("0.1.0").unwrap(),
            &cur,
            "bbbbbbb",
            None
        ));
        assert!(should_update(
            &make("0.2.0", "", &"0".repeat(64)),
            &SemVer::parse("0.2.0").unwrap(),
            &cur,
            "aaaaaaa",
            None
        ));
        assert!(!should_update(
            &make("0.0.9", "", &"0".repeat(64)),
            &SemVer::parse("0.0.9").unwrap(),
            &cur,
            "aaaaaaa",
            None
        ));

        // Rolling pre-release: updates when commit differs, skips when commit or file hash matches.
        let pre = make("0.1.0-dev.bbbbbbb", "bbbbbbb123", &"a".repeat(64));
        let pre_ver = SemVer::parse(&pre.version).unwrap();
        assert!(should_update(&pre, &pre_ver, &cur, "aaaaaaa123", None));
        assert!(!should_update(&pre, &pre_ver, &cur, "bbbbbbb123", None));

        let dir = std::env::temp_dir().join(format!("srs-upd-decision-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let exe = dir.join("srs.exe");
        std::fs::write(&exe, b"same-binary").unwrap();
        let same_hash = sha256_hex(b"same-binary");
        let same_pre = make("0.1.0-dev.ccccccc", "ccccccc", &same_hash);
        assert!(!should_update(&same_pre, &pre_ver, &cur, "aaaaaaa", Some(&exe)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_pe_x64_and_manifest_reject_bad_inputs() {
        assert!(verify_pe_x64(&minimal_pe(0x8664)).is_ok());
        assert!(verify_pe_x64(&minimal_pe(0x014c)).is_err());
        assert!(verify_pe_x64(b"not-a-pe").is_err());

        let good = br#"{"version":"0.2.0","url":"https://example.com/srs.exe","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","target":"x86_64-pc-windows-msvc","commit":"abcdef12"}"#;
        let m = Manifest::parse(good).unwrap();
        assert_eq!(m.version, "0.2.0");
        assert_eq!(m.commit, "abcdef12");

        let bad_target = br#"{"version":"0.2.0","url":"https://example.com/srs.exe","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","target":"i686-pc-windows-msvc"}"#;
        assert!(Manifest::parse(bad_target).is_err());

        let self_ok = r#"{"app":"srs","version":"0.2.0","commit":"abcdef1234","target":"x86_64-pc-windows-msvc"}"#;
        assert!(
            verify_self_check_json(self_ok, &SemVer::parse("0.2.0").unwrap(), "abcdef12").is_ok()
        );
        assert!(
            verify_self_check_json(self_ok, &SemVer::parse("0.3.0").unwrap(), "abcdef12").is_err()
        );
        assert!(
            verify_self_check_json(self_ok, &SemVer::parse("0.2.0").unwrap(), "99999999").is_err()
        );
    }

    #[test]
    fn http_get_handles_ok_redirect_404_and_size_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let path =
                    req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                let resp = match path {
                    "/redirect" => format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    "/ok" => {
                        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                            .to_string()
                    }
                    "/big" => format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{}",
                        "a".repeat(100)
                    ),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = sock.write_all(resp.as_bytes());
            }
        });

        let cancel = Cancel::new();
        let body = http_get(&format!("http://{addr}/redirect"), 64, &cancel, None).unwrap();
        assert_eq!(body, b"hello");

        assert!(http_get(&format!("http://{addr}/big"), 16, &cancel, None).is_err());
        assert!(http_get(&format!("http://{addr}/missing"), 64, &cancel, None).is_err());

        server.join().unwrap();
    }

    #[test]
    fn replace_from_staged_swaps_running_executable() {
        if let Ok(marker) = std::env::var("SRS_UPDATE_TEST_MARKER") {
            std::fs::write(marker, b"ready").unwrap();
            std::thread::sleep(Duration::from_secs(30));
            return;
        }
        let dir = std::env::temp_dir().join(format!("srs-live-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("srs.exe");
        let staged = append_suffix(&exe, ".tmp");
        let marker = dir.join("ready");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();

        let mut child = Command::new(&exe)
            .args(["--exact", "update::tests::replace_from_staged_swaps_running_executable"])
            .env("SRS_UPDATE_TEST_MARKER", &marker)
            .spawn()
            .unwrap();
        for _ in 0..100 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(marker.exists());

        std::fs::write(&staged, b"new-srs-exe").unwrap();
        replace_from_staged(&exe, &staged).unwrap();
        let alive = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();

        assert!(alive);
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-srs-exe");
        assert!(append_suffix(&exe, ".old").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
