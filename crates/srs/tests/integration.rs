//! End-to-end integration tests running a fake game process through the real `srs.exe`,
//! embedded `srs_hook.dll`, named-pipe IPC, built-in plugins, and `test_plugin.dll`.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
use windows_sys::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const TEST_IOCTL: u32 = 0x8000_2000;
static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn open_device(path: &str) -> Handle {
    let w = to_wide(path);
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    assert_ne!(h, INVALID_HANDLE_VALUE, "CreateFileW('{path}') failed: {}", unsafe {
        GetLastError()
    });
    Handle(h)
}

fn read_bytes(h: &Handle, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let mut n = 0u32;
    let ok = unsafe { ReadFile(h.0, buf.as_mut_ptr(), len as u32, &mut n, ptr::null_mut()) };
    assert_ne!(ok, 0, "ReadFile failed: {}", unsafe { GetLastError() });
    buf.truncate(n as usize);
    buf
}

fn write_bytes(h: &Handle, data: &[u8]) {
    let mut n = 0u32;
    let ok = unsafe { WriteFile(h.0, data.as_ptr(), data.len() as u32, &mut n, ptr::null_mut()) };
    assert_ne!(ok, 0, "WriteFile failed: {}", unsafe { GetLastError() });
    assert_eq!(n as usize, data.len());
}

fn ioctl_bytes(h: &Handle, code: u32, input: &[u8], out_cap: usize) -> Vec<u8> {
    let mut out = vec![0u8; out_cap];
    let mut n = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            code,
            input.as_ptr().cast::<c_void>(),
            input.len() as u32,
            out.as_mut_ptr().cast::<c_void>(),
            out_cap as u32,
            &mut n,
            ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "DeviceIoControl failed: {}", unsafe { GetLastError() });
    out.truncate(n as usize);
    out
}

/// Encodes an SG NFC frame: sync (0xE0), length, addr, seq, code, payload_len, payload, sum.
fn sg_encode(addr: u8, seq: u8, code: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = vec![5 + payload.len() as u8, addr, seq, code, payload.len() as u8];
    body.extend_from_slice(payload);
    let mut wire = vec![0xE0];
    let mut sum = 0u8;
    for b in body {
        sum = sum.wrapping_add(b);
        push_esc(&mut wire, b);
    }
    push_esc(&mut wire, sum);
    wire
}

fn push_esc(out: &mut Vec<u8>, b: u8) {
    if b == 0xE0 || b == 0xD0 {
        out.push(0xD0);
        out.push(b.wrapping_sub(1));
    } else {
        out.push(b);
    }
}

/// Decodes an SG NFC reply frame, returning `(status, payload)`.
fn sg_decode(raw: &[u8]) -> (u8, Vec<u8>) {
    assert_eq!(raw.first().copied(), Some(0xE0), "missing SG sync: {raw:02x?}");
    let mut out = Vec::new();
    let mut i = 1;
    while i < raw.len() {
        if raw[i] == 0xD0 {
            out.push(raw[i + 1].wrapping_add(1));
            i += 2;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    // len, addr, seq, code, status, payload_len, payload..., checksum
    assert!(out.len() >= 7, "short SG reply: {out:02x?}");
    let payload_len = out[5] as usize;
    (out[4], out[6..6 + payload_len].to_vec())
}

fn poll_io4(io4: &Handle) -> Vec<u8> {
    let report = read_bytes(io4, 64);
    assert_eq!(report.len(), 64);
    assert_eq!(report[0], 0x01);
    report
}

/// Runs `step` until srs.exe has logged `needle`, see [`run_logged`]. What the game does happens
/// on this side of the IPC, so this is how it knows that the other side has caught up.
fn until_logged(needle: &str, mut step: impl FnMut()) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let log = std::fs::read_to_string("srs.stderr").unwrap_or_default();
        if log.contains(needle) {
            return;
        }
        assert!(Instant::now() < deadline, "srs.exe never logged {needle:?}:\n{log}");
        step();
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Runs the fake game `game` under srs.exe in `dir`, which writes its log to `srs.stderr` there so
/// that the game can read it. Returns whether it succeeded, and the log.
fn run_logged(dir: &TestDir, game: &str) -> (bool, String) {
    let log = std::fs::File::create(dir.0.join("srs.stderr")).expect("create srs.stderr");
    let status = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_LOG_STDERR", "1")
        .env("SRS_LOG_COMMANDS", "1")
        .env("SRS_UPDATE", "0")
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", game, "--nocapture"])
        .stderr(log)
        .status()
        .expect("run srs.exe");
    let log = std::fs::read_to_string(dir.0.join("srs.stderr")).unwrap_or_default();
    (status.success(), log)
}

fn nfc_cmd(nfc: &Handle, code: u8, payload: &[u8]) -> (u8, Vec<u8>) {
    write_bytes(nfc, &sg_encode(0, 1, code, payload));
    let reply = read_bytes(nfc, 256);
    sg_decode(&reply)
}

// ============================================================================
// Fake game entrypoints (launched by `srs.exe`, never run directly by cargo test)
// ============================================================================

#[test]
#[ignore]
fn fake_game_devices() {
    // 1. IO4 poll + protocol state (system_status changes from 0x02 to 0x30 after set_comm_timeout)
    let io4 = open_device(r"$io4\vid_0ca3");
    let r1 = poll_io4(&io4);
    assert_eq!(u16::from_le_bytes([r1[29], r1[30]]), 0xF80D);
    assert_eq!(u16::from_le_bytes([r1[31], r1[32]]), 0xF80D);
    assert_eq!(r1[33], 0x02);
    write_bytes(&io4, &[0x10, 0x01]);
    let r2 = poll_io4(&io4);
    assert_eq!(r2[33], 0x30);

    // 2. NFC commands (get_fw_version passes through test_plugin to built-in `nfc`; card_detect requires
    //    start_polling first and then sees the card)
    let nfc = open_device(r"\\.\COM1");
    let (status, fw) = nfc_cmd(&nfc, 0x30, &[]);
    assert_eq!((status, fw.as_slice()), (0, b"\x94".as_slice()));
    let (status, _) = nfc_cmd(&nfc, 0x42, &[]);
    assert_eq!(status, 2); // kRES_NO_ACCEPT before START_POLLING
    let (status, _) = nfc_cmd(&nfc, 0x40, &[]);
    assert_eq!(status, 0);
    let (status, poll) = nfc_cmd(&nfc, 0x42, &[]);
    assert_eq!(status, 0);
    assert_eq!(poll, [1, 0x10, 4, 1, 2, 3, 4]);

    // 3. Raw claimed COM7 (write, read, custom IOCTL)
    let com7 = open_device(r"\\.\COM7");
    write_bytes(&com7, b"hello");
    assert_eq!(read_bytes(&com7, 64), b"RAW:hello");
    assert_eq!(ioctl_bytes(&com7, TEST_IOCTL, b"ping", 64), b"IOCTL:ping");
}

#[test]
#[ignore]
fn fake_game_plain_nfc() {
    let nfc = open_device(r"\\.\COM1");
    for _ in 0..3 {
        let (status, fw) = nfc_cmd(&nfc, 0x30, &[]);
        assert_eq!((status, fw.as_slice()), (0, b"\x94".as_slice()));
        assert_eq!(nfc_cmd(&nfc, 0x40, &[]).0, 0);
    }
}

/// Where the game finds `name`, as programs usually ask (`getaddrinfo`).
fn lookup(name: &str) -> Option<std::net::IpAddr> {
    use std::net::ToSocketAddrs;
    (name, 80).to_socket_addrs().ok()?.next().map(|addr| addr.ip())
}

/// The addresses of the network cards, as the game sees them.
fn adapter_addresses() -> Vec<String> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetAdaptersInfo, IP_ADAPTER_INFO};
    let mut size = 0u32;
    unsafe { GetAdaptersInfo(ptr::null_mut(), &mut size) };
    let mut buf = vec![0u64; (size as usize).div_ceil(8).max(1)];
    let first = buf.as_mut_ptr().cast::<IP_ADAPTER_INFO>();
    if unsafe { GetAdaptersInfo(first, &mut size) } != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut adapter = first.cast_const();
    while !adapter.is_null() {
        let text = unsafe { (*adapter).IpAddressList.IpAddress.String };
        let bytes: Vec<u8> = text.iter().map(|&c| c as u8).take_while(|&c| c != 0).collect();
        out.push(String::from_utf8_lossy(&bytes).into_owned());
        adapter = unsafe { (*adapter).Next };
    }
    out
}

/// `[dns]` and `[netenv]` reach the game, and so does what another plugin says of names.
#[test]
#[ignore]
fn fake_game_shop_network() {
    let ip = |text: &str| Some(text.parse::<std::net::IpAddr>().unwrap());
    assert_eq!(adapter_addresses(), ["192.168.77.12"]);
    assert_eq!(lookup("naominet.jp"), ip("10.9.8.7"));
    assert_eq!(lookup("NaomiNet.jp"), ip("10.9.8.7"));
    assert_eq!(lookup("aime.naominet.jp"), ip("10.9.8.8"));
    assert_eq!(lookup("x.amlog.sys-all.net"), ip("10.9.8.7"));
    assert_eq!(lookup("mobirouter.loc"), None);

    // What a plugin without code says: a name of its own, and another server for one of SEGA's.
    assert_eq!(lookup("my.name.test"), ip("10.9.8.9"));
    assert_eq!(lookup("ib.naominet.jp"), ip("10.9.8.9"));
}

/// With `[relay]`, what the game sends to a server reaches it through srs: the server is one that
/// this test is, at the port that the settings name.
#[test]
#[ignore]
fn fake_game_relay() {
    use std::io::{Read, Write};
    let text = std::fs::read_to_string("srs.toml").unwrap();
    let port = text.lines().find_map(|line| line.strip_prefix("ports = ")).unwrap();
    let port: u16 = port.trim_matches(['\'', '"']).parse().unwrap();
    let server = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let served = std::thread::spawn(move || {
        let (mut stream, from) = server.accept().unwrap();
        let mut got = [0; 4];
        stream.read_exact(&mut got).unwrap();
        stream.write_all(b"pong").unwrap();
        (got, from)
    });

    // An address that nobody has, since amdaemon does not take one of this PC for a server.
    let stand_in = lookup("naominet.jp").unwrap().to_string();
    assert!(stand_in.starts_with("192.0.2."), "{stand_in}");
    let mut stream = std::net::TcpStream::connect(("naominet.jp", port)).unwrap();
    stream.write_all(b"ping").unwrap();
    let mut back = [0; 4];
    stream.read_exact(&mut back).unwrap();
    assert_eq!(&back, b"pong");
    let (got, from) = served.join().unwrap();
    assert_eq!(&got, b"ping");
    // From srs, not from the game.
    assert_ne!(from.port(), stream.local_addr().unwrap().port());
}

/// With `[relay]`, the server of the game that the startup server names is at the relay as well.
#[test]
#[ignore]
fn fake_game_relay_startup() {
    use std::io::{Read, Write};
    let text = std::fs::read_to_string("srs.toml").unwrap();
    let port = text.lines().find_map(|line| line.strip_prefix("ports = ")).unwrap();
    let port: u16 = port.trim_matches(['\'', '"']).parse().unwrap();
    let server = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let served = std::thread::spawn(move || {
        let fields = format!("stat=1&uri=http://127.0.0.1:{port}/g/&host=x");
        [fields, "the game".to_string()].map(|answer| {
            let (mut stream, _) = server.accept().unwrap();
            let mut got = [0; 4096];
            let n = stream.read(&mut got).unwrap();
            let length = answer.len();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
            stream.write_all((head + &answer).as_bytes()).unwrap();
            String::from_utf8_lossy(&got[..n]).into_owned()
        })
    });
    let ask = |at: std::net::SocketAddr, question: &str| {
        let mut stream = std::net::TcpStream::connect(at).unwrap();
        stream.write_all(question.as_bytes()).unwrap();
        let mut back = String::new();
        stream.read_to_string(&mut back).unwrap();
        back.split_once("\r\n\r\n").unwrap().1.to_string()
    };

    let at = std::net::SocketAddr::from((lookup("naominet.jp").unwrap(), port));
    let fields = ask(at, "POST /sys/servlet/PowerOn HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc");
    let uri = fields.split('&').find_map(|field| field.strip_prefix("uri=http://")).unwrap();
    assert!(uri.starts_with("127.83.82."), "{fields}");
    assert!(fields.ends_with("&host=x"), "{fields}");
    assert_eq!(
        ask(uri.trim_end_matches('/').parse().unwrap(), "GET /x HTTP/1.1\r\n\r\n"),
        "the game"
    );
    let [startup, game] = served.join().unwrap();
    assert!(startup.ends_with("\r\n\r\nabc"), "{startup}");
    assert!(game.starts_with("GET /g/x HTTP/1.1\r\n"), "{game}");
}

/// With `[relay]`, another server in the settings counts while the game runs, which still goes to
/// the address that it has learned.
#[test]
#[ignore]
fn fake_game_relay_moves() {
    use std::io::{Read, Write};
    let text = std::fs::read_to_string("srs.toml").unwrap();
    let port = text.lines().find_map(|line| line.strip_prefix("ports = ")).unwrap();
    let port: u16 = port.trim_matches(['\'', '"']).parse().unwrap();
    for n in [1, 2] {
        let server =
            std::net::TcpListener::bind(std::net::SocketAddr::from(([127, 0, 0, n], port)))
                .unwrap();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                let mut got = [0; 4];
                if stream.read_exact(&mut got).is_ok() {
                    let _ = stream.write_all(&[n]);
                }
            }
        });
    }
    let at = std::net::SocketAddr::from((lookup("naominet.jp").unwrap(), port));
    let ask = || {
        let mut stream = std::net::TcpStream::connect(at).unwrap();
        stream.write_all(b"ping").unwrap();
        let mut back = Vec::new();
        let _ = stream.read_to_end(&mut back);
        back
    };
    assert_eq!(ask(), [1]);
    let moved = text.replace("default = \"127.0.0.1\"", "default = \"127.0.0.2\"");
    assert_ne!(moved, text);
    std::fs::write("srs.toml", moved).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while ask() != [2] {
        assert!(Instant::now() < deadline, "still at the first server");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Without them, the game sees the network as it is.
#[test]
#[ignore]
fn fake_game_actual_network() {
    assert!(!adapter_addresses().iter().any(|ip| ip.starts_with("192.168.77.")));
    assert_ne!(lookup("tenporouter.loc"), Some("10.9.8.7".parse().unwrap()));
    assert_eq!(lookup("localhost").map(|ip| ip.is_loopback()), Some(true));
}

/// A value of the registry as the game reads it: its type and bytes, or the error.
fn registry(key: &str, name: &str) -> Result<(u32, Vec<u8>), u32> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExA, RegQueryValueExA, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    };
    let (key, name) = (format!("{key}\0"), format!("{name}\0"));
    let mut handle: HKEY = ptr::null_mut();
    let opened =
        unsafe { RegOpenKeyExA(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_READ, &mut handle) };
    if opened != 0 {
        return Err(opened);
    }
    let (mut kind, mut data, mut len) = (0u32, [0u8; 256], 256u32);
    let read = unsafe {
        RegQueryValueExA(handle, name.as_ptr(), ptr::null(), &mut kind, data.as_mut_ptr(), &mut len)
    };
    unsafe { RegCloseKey(handle) };
    match read {
        0 => Ok((kind, data[..len as usize].to_vec())),
        error => Err(error),
    }
}

const SYSTEM_PROPERTY: &str = r"SYSTEM\SEGA\SystemProperty";

/// What plugins make up of the registry is what the game finds there.
#[test]
#[ignore]
fn fake_game_registry() {
    use windows_sys::Win32::System::Registry::{REG_BINARY, REG_DWORD, REG_SZ};
    let keychip = format!(r"{SYSTEM_PROPERTY}\keychip");
    assert_eq!(registry(&keychip, "keychipId"), Ok((REG_BINARY, b"A69E-01A00001234".to_vec())));
    assert_eq!(registry(&keychip, "gameId"), Ok((REG_BINARY, b"SDEZ".to_vec())));
    assert_eq!(registry(&keychip, "platformId"), Ok((REG_BINARY, b"ACA".to_vec())));
    assert_eq!(registry(&keychip, "modelType"), Ok((REG_DWORD, vec![1, 0, 0, 0])));
    assert_eq!(registry(&keychip, "serverIpIpv4"), Ok((REG_BINARY, vec![192, 168, 55, 0])));
    // Any case, as in the registry.
    assert_eq!(registry(&keychip.to_uppercase(), "REGION"), Ok((REG_DWORD, vec![1, 0, 0, 0])));
    let fixed = format!(r"{SYSTEM_PROPERTY}\static");
    assert_eq!(registry(&fixed, "PlatformName"), Ok((REG_SZ, b"ALLS MX2.1\0".to_vec())));
    assert_eq!(registry(&fixed, "PlatformId"), Ok((REG_SZ, b"ACA1\0".to_vec())));
    assert_eq!(registry(SYSTEM_PROPERTY, "OSVersion"), Ok((REG_SZ, b"0_0_0\0".to_vec())));
    // Listed, but not to be read.
    assert!(registry(&format!(r"{SYSTEM_PROPERTY}\Master"), "SystemError").is_err());
    // What a plugin of another kind says: a name with a space, and one more value of a key.
    let mine = r"SOFTWARE\srs test\a key";
    assert_eq!(registry(mine, "my value"), Ok((REG_SZ, b"50% of it\0".to_vec())));
    assert_eq!(registry(&keychip, "extra"), Ok((REG_DWORD, vec![7, 0, 0, 0])));
    // The shop network is that of the keychip.
    assert_eq!(adapter_addresses(), ["192.168.55.11"]);
    // The DLL for the screen is one that is not there.
    let name = registry(&format!(r"{SYSTEM_PROPERTY}\amVideo"), "name").unwrap().1;
    assert_eq!(name, b"$amvideo\0");
    let dll = unsafe { LoadLibraryA(name.as_ptr()) };
    assert!(!dll.is_null());
    let open = function(dll, c"amDllVideoOpen".as_ptr()).unwrap();
    // By its ordinal as well.
    assert_eq!(function(dll, 1 as *const i8).map(|f| f as usize), Some(open as usize));
    let version = function(dll, c"amDllVideoGetVBiosVersion".as_ptr()).unwrap();
    let mut text = [0xffu8; 32];
    unsafe {
        assert_eq!(open(0, ptr::null_mut(), 0), 0);
        assert_eq!(version(0, text.as_mut_ptr(), text.len()), 0);
    }
    assert_eq!(&text[..16], b"01.02.03.04.05\0\xff");
    assert!(function(dll, c"amDllVideoNothing".as_ptr()).is_none());
}

type Function = unsafe extern "C" fn(usize, *mut u8, usize) -> usize;

/// A function of `dll`, as the game finds it.
fn function(dll: windows_sys::Win32::Foundation::HMODULE, name: *const i8) -> Option<Function> {
    let found = unsafe { GetProcAddress(dll, name.cast()) };
    found.map(|f| unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, Function>(f)
    })
}

/// The name of this PC and how many minutes it is west of UTC, as the game sees it.
fn this_pc() -> (String, i32) {
    use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    use windows_sys::Win32::System::WindowsProgramming::GetComputerNameA;
    let mut name = [0u8; 64];
    let mut len = name.len() as u32;
    assert_ne!(unsafe { GetComputerNameA(name.as_mut_ptr(), &mut len) }, 0);
    let mut zone: TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
    unsafe { GetTimeZoneInformation(&mut zone) };
    (String::from_utf8_lossy(&name[..len as usize]).into_owned(), zone.Bias)
}

/// The name of the PC is the serial number of its board, and it is in Japan.
#[test]
#[ignore]
fn fake_game_pc() {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
    assert_eq!(this_pc(), ("ACAE01A12345678".to_string(), -9 * 60));
    let (mut utc, mut local): (SYSTEMTIME, SYSTEMTIME) = unsafe { std::mem::zeroed() };
    unsafe {
        GetSystemTime(&mut utc);
        GetLocalTime(&mut local);
    }
    let minutes = |t: &SYSTEMTIME| i32::from(t.wHour) * 60 + i32::from(t.wMinute);
    let ahead = (minutes(&local) - minutes(&utc)).rem_euclid(24 * 60);
    assert!((540..=541).contains(&ahead), "{ahead}");
    // What a plugin without code says of a function that is nowhere, and of one that leads to a
    // path that does not lead anywhere else.
    let kernel32 = unsafe { LoadLibraryA(c"kernel32.dll".as_ptr().cast()) };
    let seven = function(kernel32, c"srs_test".as_ptr()).unwrap();
    assert_eq!(unsafe { seven(0, ptr::null_mut(), 0) }, 7);
    assert!(function(kernel32, c"srs_nowhere".as_ptr()).is_none());
}

/// Without the plugins, the PC is as it is.
#[test]
#[ignore]
fn fake_game_actual_pc() {
    let (name, _) = this_pc();
    assert_eq!(name.to_lowercase(), std::env::var("COMPUTERNAME").unwrap().to_lowercase());
}

/// The drives of a cabinet are the folders of `[vfs]`, and paths that a plugin says lead elsewhere do.
#[test]
#[ignore]
fn fake_game_drives() {
    use windows_sys::Win32::System::Registry::REG_SZ;
    let read = |path: &str| std::fs::read_to_string(path).map_err(|e| e.kind());
    assert_eq!(read(r"E:\ICF1").as_deref(), Ok("system files"));
    assert_eq!(read("e:/sub/deep.txt").as_deref(), Ok("deep"));
    assert_eq!(read(r"C:\Mount\Option\A001\data").as_deref(), Ok("an option"));
    assert_eq!(read(r"Q:\srs test\note.txt").as_deref(), Ok("from a plugin"));
    // What the game saves is in appdata, which srs has made.
    std::fs::create_dir_all(r"Y:\SDEZ").unwrap();
    std::fs::write(r"Y:\SDEZ\save", "saved").unwrap();
    assert_eq!(std::fs::read_to_string(r"my appdata\SDEZ\save").unwrap(), "saved");
    std::fs::write(r"E:\tmpIcf.icf", "icf").unwrap();
    assert_eq!(std::fs::read_to_string(r"my appdata\tmpIcf.icf").unwrap(), "icf");
    assert!(!std::path::Path::new(r"amfs\tmpIcf.icf").exists());
    // What the board keeps is there before the game reads it: free play, and switch 1 alone.
    let board = std::fs::read(r"E:\sysfile.dat").unwrap();
    assert_eq!((board[10], board[0x2808], board[0x5808]), (1, 1, 1));
    let mount = format!(r"{SYSTEM_PROPERTY}\mount");
    assert_eq!(registry(&mount, "AMFS"), Ok((REG_SZ, b"E:\\\0".to_vec())));
    assert_eq!(registry(&mount, "APPDATA"), Ok((REG_SZ, b"Y:\\\0".to_vec())));
    // The functions of amdaemon say the same.
    let api = unsafe { LoadLibraryA(c".\\amdaemon_api.dll".as_ptr().cast()) };
    assert!(!api.is_null());
    let says = |name: &std::ffi::CStr| unsafe {
        let text = function(api, name.as_ptr()).unwrap()(0, ptr::null_mut(), 0) as *const u16;
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    };
    let app = says(c"System_getAppRootPath");
    assert!(app.ends_with(r"\my appdata\SDEZ\"), "{app}");
    let options = says(c"AppImage_getOptionMountRootPath");
    assert!(options.ends_with(r"\option\"), "{options}");
}

/// A game that opens one device itself and leaves all else to amdaemon: it has that device of
/// srs, and nothing more.
#[test]
#[ignore]
fn fake_game_only_devices() {
    let com7 = open_device(r"\\.\COM7");
    write_bytes(&com7, b"hello");
    assert_eq!(read_bytes(&com7, 64), b"RAW:hello");
    // No other device, and the PC is as it is.
    let io4 = to_wide(r"$io4\vid_0ca3");
    let none = unsafe {
        CreateFileW(io4.as_ptr(), GENERIC_READ, 0, ptr::null(), OPEN_EXISTING, 0, ptr::null_mut())
    };
    assert_eq!(none, INVALID_HANDLE_VALUE);
    let (name, _) = this_pc();
    assert_eq!(name.to_lowercase(), std::env::var("COMPUTERNAME").unwrap().to_lowercase());
}

/// A game that opens its device from a DLL that it loads when it already runs, as a game made
/// with Unity does: what is there for the game is there for that DLL too.
#[test]
#[ignore]
fn fake_game_late_dll() {
    let dll = unsafe { LoadLibraryA(c".\\late_dll.dll".as_ptr().cast()) };
    assert!(!dll.is_null());
    let talks = function(dll, c"talks".as_ptr()).unwrap();
    let com7 = to_wide(r"\\.\COM7");
    let talks: unsafe extern "system" fn(*const u16) -> u32 = unsafe { std::mem::transmute(talks) };
    assert_eq!(unsafe { talks(com7.as_ptr()) }, 0b11);
}

/// Sets the lights of the first 15070 board, as maimai does.
#[test]
#[ignore]
fn fake_game_lights() {
    let board = open_device(r"\\.\COM21");
    // To the board from the host: three bytes for command 0x39, and their sum.
    write_bytes(&board, &[0xE0, 0x11, 0x01, 0x04, 0x39, 1, 2, 3, 0x55]);
    // The plugins hear of it afterwards.
    std::thread::sleep(Duration::from_millis(500));
}

/// Writes a file over a longer one, as programs do that go by what Windows says of a file that
/// was there already: nothing of the old one is left.
#[test]
#[ignore]
fn fake_game_overwrites() {
    std::fs::write("some.txt", "a long text that was there").unwrap();
    std::fs::write("some.txt", "short").unwrap();
    assert_eq!(std::fs::read_to_string("some.txt").unwrap(), "short");
}

/// A game whose process srs stays out of: no device of srs is there.
#[test]
#[ignore]
fn fake_game_left_alone() {
    let io4 = to_wide(r"$io4\vid_0ca3");
    let none = unsafe {
        CreateFileW(io4.as_ptr(), GENERIC_READ, 0, ptr::null(), OPEN_EXISTING, 0, ptr::null_mut())
    };
    assert_eq!(none, INVALID_HANDLE_VALUE);
}

/// Writes to a file in a folder that a plugin watches, and to one next to it.
#[test]
#[ignore]
fn fake_game_writes() {
    let here = std::env::current_dir().unwrap();
    for file in [here.join("kept").join("note.txt"), here.join("other.txt")] {
        let file = open_device(&file.display().to_string());
        write_bytes(&file, b"more");
    }
    // The hook tells of it on a thread of its own.
    std::thread::sleep(Duration::from_millis(300));
}

/// A dump comes without this, and amdaemon does not go on without it.
#[test]
#[ignore]
fn fake_game_icf() {
    assert_eq!(std::fs::read(r"E:\ICF1").unwrap().len(), 0xc0);
}

/// Without `vfs`, paths are what they are.
#[test]
#[ignore]
fn fake_game_actual_drives() {
    assert_ne!(std::fs::read_to_string(r"E:\ICF1").ok().as_deref(), Some("system files"));
    assert!(registry(&format!(r"{SYSTEM_PROPERTY}\mount"), "AMFS").is_err());
}

/// Without the plugins, the registry is as it is.
#[test]
#[ignore]
fn fake_game_actual_registry() {
    assert!(registry(&format!(r"{SYSTEM_PROPERTY}\keychip"), "keychipId").is_err());
    assert!(registry(&format!(r"{SYSTEM_PROPERTY}\static"), "PlatformName").is_err());
    assert!(registry(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuild").is_ok());
}

/// Changes the config under way, as a user would, and keeps all devices open.
#[test]
#[ignore]
fn fake_game_live_config() {
    let edit = |from: &str, to: &str| {
        let text = std::fs::read_to_string("srs.toml").unwrap();
        assert!(text.contains(from), "{from}");
        std::fs::write("srs.toml", text.replace(from, to)).unwrap();
    };
    let nfc = open_device(r"\\.\COM1");
    // The game must always get an answer, or it gives up on the reader.
    let version = || {
        let (status, version) = nfc_cmd(&nfc, 0x30, &[]);
        assert_eq!(status, 0);
        version
    };
    let wait_for = |what: &[u8]| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while version() != what {
            assert!(Instant::now() < deadline, "still not {what:02x?}");
        }
    };
    // Somebody else's device must not notice any of this, except for what depends on `devices`.
    let io4 = std::thread::spawn(|| {
        let io4 = open_device(r"$io4\vid_0ca3");
        let (start, mut slowest) = (Instant::now(), Duration::ZERO);
        while start.elapsed() < Duration::from_secs(3) {
            let begin = Instant::now();
            poll_io4(&io4);
            slowest = slowest.max(begin.elapsed());
        }
        slowest
    });

    assert_eq!(version(), b"\x94");
    edit("gen = 3", "gen = 1");
    wait_for(b"TN32MSEC003S F/W Ver1.2");
    let detect = || nfc_cmd(&nfc, 0x42, &[]);
    assert_eq!((nfc_cmd(&nfc, 0x40, &[]).0, detect()), (0, (0, vec![0])));
    edit("gen = 1", "gen = 1\nenable = false");
    // Without any plugin, it is still a reader that has no card.
    let begin = Instant::now();
    while begin.elapsed() < Duration::from_secs(1) {
        assert_eq!(version(), b"TN32MSEC003S F/W Ver1.2");
        assert_eq!(detect(), (0, vec![0]));
    }
    edit("gen = 1\nenable = false", "gen = 3");
    wait_for(b"\x94");
    // A device that the game already knows changes the next time it starts. Meanwhile the reader
    // must keep answering, while the new config is read.
    edit("\nvfd = true", "\nvfd = false");
    let begin = Instant::now();
    while begin.elapsed() < Duration::from_millis(700) {
        assert_eq!(version(), b"\x94");
    }
    wait_for(b"\x94");

    let slowest = io4.join().unwrap();
    assert!(slowest < Duration::from_millis(300), "io4 was held up: {slowest:?}");
}

#[test]
#[ignore]
fn fake_game_stuck_nfc() {
    let nfc_thread = std::thread::spawn(|| {
        let nfc = open_device(r"\\.\COM1");
        let start = Instant::now();
        let (status, fw) = nfc_cmd(&nfc, 0x30, &[]);
        assert_eq!((status, fw.as_slice()), (0, b"STALLED".as_slice()));
        start.elapsed()
    });

    // Wait until the NFC request is blocked inside the plugin in srs.exe.
    let marker = std::env::var("SRS_TEST_NFC_STALLED").expect("SRS_TEST_NFC_STALLED");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !Path::new(&marker).exists() {
        assert!(Instant::now() < deadline, "the nfc request never reached the plugin");
        std::thread::sleep(Duration::from_millis(2));
    }

    let io4 = open_device(r"$io4\vid_0ca3");
    let start = Instant::now();
    for _ in 0..20 {
        let report = poll_io4(&io4);
        assert_eq!(report[33], 0x02);
    }
    let io4_elapsed = start.elapsed();
    assert!(
        io4_elapsed < Duration::from_millis(400),
        "io4 was delayed by stuck nfc handler: {io4_elapsed:?}"
    );

    let nfc_elapsed = nfc_thread.join().expect("nfc thread panicked");
    assert!(
        nfc_elapsed >= Duration::from_millis(700),
        "expected nfc stall >= 700ms, got {nfc_elapsed:?}"
    );
}

#[test]
#[ignore]
fn fake_game_daemon() {
    let marker = std::env::var("SRS_TEST_DAEMON_READY").expect("SRS_TEST_DAEMON_READY");
    let io4 = open_device(r"$io4\vid_0ca3");
    let nfc = open_device(r"\\.\COM1");
    let _ = poll_io4(&io4);
    let (status, fw) = nfc_cmd(&nfc, 0x30, &[]);
    assert_eq!((status, fw.as_slice()), (0, b"\x94".as_slice()));

    std::fs::write(&marker, format!("{}", std::process::id())).expect("write daemon marker");
    // Keep polling while the second process runs alongside us, until srs.exe ends us.
    loop {
        let _ = poll_io4(&io4);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore]
fn fake_game_second_proc() {
    let marker = std::env::var("SRS_TEST_DAEMON_READY").expect("SRS_TEST_DAEMON_READY");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !Path::new(&marker).exists() {
        assert!(Instant::now() < deadline, "daemon never became ready");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Both processes are connected to the same srs.exe simultaneously.
    let io4 = open_device(r"$io4\vid_0ca3");
    let r = poll_io4(&io4);
    assert_eq!(r[0], 0x01);

    let nfc = open_device(r"\\.\COM1");
    let (status, fw) = nfc_cmd(&nfc, 0x30, &[]);
    assert_eq!((status, fw.as_slice()), (0, b"\x94".as_slice()));

    let com7 = open_device(r"\\.\COM7");
    write_bytes(&com7, b"proc2");
    assert_eq!(read_bytes(&com7, 64), b"RAW:proc2");

    // Exit with a distinct code so we verify srs.exe returns the game's exit code.
    std::process::exit(42);
}

#[test]
#[ignore]
fn fake_game_wait_for_kill() {
    let pid_file = std::env::var("SRS_TEST_PID_FILE").expect("SRS_TEST_PID_FILE");
    let io4 = open_device(r"$io4\vid_0ca3");
    let _ = poll_io4(&io4);
    std::fs::write(&pid_file, format!("{}", std::process::id())).expect("write pid file");
    loop {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore]
fn fake_game_io4_mirror_and_fallback() {
    let io4 = open_device(r"$io4\vid_0ca3");

    // 1. External plugin (`test_plugin`) overrides `frame.io4.answer.poll` directly and is
    //    mirrored into the game process' shared-memory page.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = poll_io4(&io4);
        if r[34] == 0x5A {
            break;
        }
        assert!(Instant::now() < deadline, "never saw mirrored answer.poll override: {r:02x?}");
    }

    // 2. Disable `test_plugin` live: `MergeMode::Highest` falls back to `frame.io4`'s answer.
    let edit = |from: &str, to: &str| {
        let text = std::fs::read_to_string("srs.toml").unwrap();
        assert!(text.contains(from), "{from}");
        std::fs::write("srs.toml", text.replace(from, to)).unwrap();
    };
    edit("io4_answer_byte = 90", "io4_answer_byte = 0\nenable = false");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = poll_io4(&io4);
        if r[34] == 0 && r[33] == 0x02 && u16::from_le_bytes([r[29], r[30]]) == 0xF80D {
            break;
        }
        assert!(Instant::now() < deadline, "never fell back to emulate.io4 answer: {r:02x?}");
    }

    // 3. Write OUT report and verify `write_gen` invalidation + refresh consistency.
    let r3 = poll_io4(&io4);
    assert_eq!(r3[33], 0x02, "unexpected r3: {r3:02x?}");
    write_bytes(&io4, &[0x10, 0x01]);
    assert_eq!(poll_io4(&io4)[33], 0x30);

    // 4. Disable `emulate.io4` live so `answer.poll` is withdrawn: game still gets valid reports
    //    via IPC fallback without stalling, and re-enabling restores `game.mai2` + mirrored answer.
    edit("[emulate.io4]\nenable = true", "[emulate.io4]\nenable = false");
    let begin = Instant::now();
    while begin.elapsed() < Duration::from_millis(700) {
        let r = poll_io4(&io4);
        assert_eq!(r[33], 0x30);
    }
    edit("[emulate.io4]\nenable = false", "[emulate.io4]\nenable = true");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = poll_io4(&io4);
        if u16::from_le_bytes([r[29], r[30]]) == 0xF80D {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never restored mirrored 0xF80D after re-enable: {r:02x?}"
        );
    }
}

#[test]
#[ignore]
fn fake_game_io4_mirror_observe() {
    let io4 = open_device(r"$io4\vid_0ca3");
    write_bytes(&io4, &[0x10, 0x01]);
    // The reports follow the write, and srs.exe has seen them answered by the mirror.
    until_logged("test_plugin: io4_done: op=0x100 mirrored=true", || {
        let r = poll_io4(&io4);
        assert_eq!(r[33], 0x30, "unexpected io4 report: {r:02x?}");
    });
}

#[test]
#[ignore]
fn fake_game_io4_mux_chain_and_per_read_opt_out() {
    let io4 = open_device(r"$io4\vid_0ca3");

    // 1. Wait for `io4_reply_byte = 0x5B` applied via `mux.io4.on_reply` and mirrored in SHM.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = poll_io4(&io4);
        if r[36] == 0x5B {
            break;
        }
        assert!(Instant::now() < deadline, "never saw on_reply byte in mirror: {r:02x?}");
    }

    // 2. Enable explicit per-read opt-out live: consecutive reads now execute in srs and increment r[37].
    let edit = |from: &str, to: &str| {
        let text = std::fs::read_to_string("srs.toml").unwrap();
        assert!(text.contains(from), "{from}\n{text}");
        std::fs::write("srs.toml", text.replace(from, to)).unwrap();
    };
    edit("io4_per_read = \"\"", "io4_per_read = \"counter per poll\"");
    let deadline = Instant::now() + Duration::from_secs(5);
    let first = loop {
        let r = poll_io4(&io4);
        if r[37] != 0 {
            break r[37];
        }
        assert!(Instant::now() < deadline, "per-read opt-out never activated");
    };
    let next = poll_io4(&io4)[37];
    assert!(next > first, "expected incrementing counter per read: first={first}, next={next}");

    // 3. Clearing opt-out restores fast mirrored answer with r[37] == 0.
    edit("io4_per_read = \"counter per poll\"", "io4_per_read = \"\"");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = poll_io4(&io4);
        if r[36] == 0x5B && r[37] == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "mirror never restored after releasing per-read: {r:02x?}"
        );
    }
}

#[test]
#[ignore]
fn fake_game_device_mirrors_sdez() {
    // 1. hwmon IOCTL query answered via SHM mirror (`0x8000_6000`).
    let hwmon = open_device(r"\\.\sghwmonitor");
    const GET_CPU_TEMP: u32 = (0x8000 << 16) | (1 << 14) | (0x800 << 2);
    for _ in 0..3 {
        assert_eq!(ioctl_bytes(&hwmon, GET_CPU_TEMP, &[], 4), 52u32.to_le_bytes());
    }
    until_logged("frame.hwmon: get_cpu_temp[0] [] -> [mirror]", || {
        assert_eq!(ioctl_bytes(&hwmon, GET_CPU_TEMP, &[], 4), 52u32.to_le_bytes());
    });

    // 2. NFC start_polling -> idle card_detect (with SG sequence patching including 0xE0/0xD0),
    //    plus LED RGB write-behind (`0x08`, `0x81`).
    let nfc = open_device(r"\\.\COM1");
    assert_eq!(nfc_cmd(&nfc, 0x40, &[]).0, 0);
    // The mirror slots are published as srs.exe learns that polling has started.
    until_logged("frame.nfc: card_detect[0] [] -> [mirror] status=0 [00]", || {
        for seq in [7u8, 0xD0, 0xE0] {
            write_bytes(&nfc, &sg_encode(0, seq, 0x42, &[]));
            let raw = read_bytes(&nfc, 64);
            assert_eq!(sg_decode_full(&raw), (0, seq, 0x42, 0, vec![0]));
        }
    });
    write_bytes(&nfc, &sg_encode(8, 1, 0x81, &[10, 20, 30]));
    until_logged("frame.nfc: led_rgb@08[0] [0a, 14, 1e] -> [mirror]", || {});

    // 3. LED15070 reset (sync, enables acks) -> 0x31 write-behind returns patched ack immediately.
    let led0 = open_device(r"\\.\COM21");
    let led_req = |op: u8, payload: &[u8]| -> Vec<u8> {
        let mut body = vec![0x11, 0x01, payload.len() as u8 + 1, op];
        body.extend_from_slice(payload);
        let sum: u8 = body.iter().fold(0, |a, &b| a.wrapping_add(b));
        let mut wire = vec![0xE0];
        for b in body.into_iter().chain([sum]) {
            push_esc(&mut wire, b);
        }
        wire
    };
    write_bytes(&led0, &led_req(0x10, &[]));
    let _reset_ack = read_bytes(&led0, 64);
    write_bytes(&led0, &led_req(0x31, &[0, 1, 2, 3]));
    let ack = read_bytes(&led0, 64);
    assert_eq!(ack[..8], [0xE0, 0x01, 0x11, 0x03, 0x01, 0x31, 0x01, 0x48]);
    // Subsequent synchronous `get_board_status` (0xF1) flushes write-behind before running on srs.
    write_bytes(&led0, &led_req(0xF1, &[]));
    let st = read_bytes(&led0, 64);
    assert_eq!(st[5], 0xF1);
    until_logged("frame.led15070: set_normal_8bit[0]", || {});
}

#[test]
#[ignore]
fn fake_game_device_mirrors_sdhd() {
    let slider_req = |op: u8, payload: &[u8]| -> Vec<u8> {
        let mut wire = vec![0xFF];
        let mut sum = 0xFFu8;
        for &b in [op, payload.len() as u8].iter().chain(payload) {
            sum = sum.wrapping_add(b);
            if b == 0xFF || b == 0xFD {
                wire.push(0xFD);
                wire.push(b.wrapping_sub(1));
            } else {
                wire.push(b);
            }
        }
        let chk = sum.wrapping_neg();
        if chk == 0xFF || chk == 0xFD {
            wire.push(0xFD);
            wire.push(chk.wrapping_sub(1));
        } else {
            wire.push(chk);
        }
        wire
    };

    // 1. Slider scan-mode streaming + 0x02 set_led write-behind.
    let slider = open_device(r"\\.\COM1");
    write_bytes(&slider, &slider_req(0x03, &[])); // scan_start
    let deadline = Instant::now() + Duration::from_secs(2);
    let report = loop {
        std::thread::sleep(Duration::from_millis(2));
        let r = read_bytes(&slider, 128);
        if !r.is_empty() {
            break r;
        }
        assert!(Instant::now() < deadline, "never received slider stream report");
    };
    assert_eq!((report[0], report[1], report[2]), (0xFF, 0x01, 32));
    until_logged("frame.slider: report[0] [] -> [mirror]", || {
        read_bytes(&slider, 128);
    });
    write_bytes(&slider, &slider_req(0x02, &[0x28; 97]));
    until_logged("frame.slider: set_led[0]", || {});

    // 2. LED15093 set_imm_led write-behind (`0x82`).
    let led = open_device(r"\\.\COM20");
    let mut body = vec![0x02, 0x01, 7, 0x82, 1, 2, 3, 4, 5, 6];
    let sum: u8 = body.iter().fold(0, |a, &b| a.wrapping_add(b));
    body.push(sum);
    let mut wire = vec![0xE0];
    for b in body {
        push_esc(&mut wire, b);
    }
    write_bytes(&led, &wire);
    let ack = read_bytes(&led, 64);
    assert_eq!(ack[..7], [0xE0, 0x01, 0x02, 0x03, 0x01, 0x82, 0x01]);
    until_logged("frame.led15093: set_imm_led[0]", || {});
}

fn sg_decode_full(raw: &[u8]) -> (u8, u8, u8, u8, Vec<u8>) {
    assert_eq!(raw.first().copied(), Some(0xE0), "missing SG sync: {raw:02x?}");
    let mut out = Vec::new();
    let mut i = 1;
    while i < raw.len() {
        if raw[i] == 0xD0 {
            out.push(raw[i + 1].wrapping_add(1));
            i += 2;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    assert!(out.len() >= 7, "short SG reply: {out:02x?}");
    let dlen = out[5] as usize;
    (out[1], out[2], out[3], out[4], out[6..6 + dlen].to_vec())
}

#[test]
#[ignore]
fn fake_game_unhooked() {
    // The game of maimai only gets its light boards of srs, so the I/O board is not there for it.
    let w = to_wide(r"$io4\vid_0ca3");
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    assert_eq!(h, INVALID_HANDLE_VALUE, "unhooked game unexpectedly saw virtual io4 device");
    std::process::exit(7);
}

// ============================================================================
// Test harness & temp environment helpers
// ============================================================================

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("srs_integ_{}_{}_{}", std::process::id(), id, name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("plugins")).expect("create test dir");
        Self(dir)
    }

    fn write_config(&self, toml: &str) {
        std::fs::write(self.0.join("srs.toml"), toml).expect("write srs.toml");
    }

    fn install_test_plugin(&self) {
        let dll = example_dll("test_plugin");
        std::fs::copy(&dll, self.0.join("plugins").join("test_plugin.dll"))
            .unwrap_or_else(|e| panic!("copy {} failed: {e}", dll.display()));
    }

    /// Runs one of the fake games above in `srs.exe`, and returns the log.
    fn run(&self, fake_game: &str) -> String {
        let game = std::env::current_exe().unwrap();
        self.run_with(&[game.to_str().unwrap(), "--ignored", "--exact", fake_game, "--nocapture"])
    }

    /// What `[launch]` says how to start one of the fake games above.
    fn launch_of(fake_game: &str) -> String {
        let game = std::env::current_exe().unwrap();
        format!(
            "[launch]\ngame = '\"{}\" --ignored --exact {fake_game} --nocapture'\n",
            game.display()
        )
    }

    /// Runs `srs.exe` with `args`, and returns the log. Without any, it starts what the config says.
    fn run_with(&self, args: &[&str]) -> String {
        let out = Command::new(srs_exe())
            .current_dir(&self.0)
            .env("SRS_PLUGINS", self.0.join("plugins"))
            .env("SRS_LOG_STDERR", "1")
            .env("SRS_UPDATE", "0")
            .args(args)
            .output()
            .expect("run srs.exe");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "srs.exe failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status.code()
        );
        stderr
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn srs_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_srs"))
}

fn example_dll(name: &str) -> PathBuf {
    let bin_dir = srs_exe().parent().expect("srs.exe parent").to_path_buf();
    let candidate = bin_dir.join("examples").join(format!("{name}.dll"));
    if candidate.exists() {
        return candidate;
    }
    // Fallback when running `cargo test --test integration` without building examples first.
    let target_dir = std::env::temp_dir().join(format!("srs_{name}_{}", std::process::id()));
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let status = Command::new(env!("CARGO"))
        .current_dir(&manifest_dir)
        .args(["build", "--example", name, "--target-dir"])
        .arg(&target_dir)
        .status()
        .expect("build example");
    assert!(status.success(), "building {name} example failed");
    target_dir.join("debug").join("examples").join(format!("{name}.dll"))
}

fn self_exe_quoted() -> String {
    format!("\"{}\"", std::env::current_exe().unwrap().display())
}

const BASE_CONFIG: &str = r#"
[srs.platform]
game_id = "SDEZ"
platform_id = "ACA1"

[vfs]
enable = false

[devices]
vfd = true

[keyboard]
enable = false

# Tests run side by side, and there is one port.
[http]
enable = false

[emulate.nfc.card_file]
enable = false
"#;

// ============================================================================
// Actual integration tests
// ============================================================================

#[test]
fn io4_nfc_and_claimed_com_port_work_over_ipc() {
    let dir = TestDir::new("devices");
    dir.install_test_plugin();
    dir.write_config(&format!("{BASE_CONFIG}\n[test_plugin]\npresent_card = true\n"));

    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_LOG_STDERR", "1")
        .env("SRS_UPDATE", "0")
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "fake_game_devices", "--nocapture"])
        .output()
        .expect("run srs.exe");

    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "srs.exe failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    assert!(stderr.contains("Devices: com7 serial 7 115200"), "stderr:\n{stderr}");
    assert!(stderr.contains("test_plugin: cleaned up"), "stderr:\n{stderr}");
    assert!(!stderr.contains("does not stop"), "stderr:\n{stderr}");
    assert!(!stderr.contains("Config: WARNING"), "unexpected unused config warning:\n{stderr}");
}

#[test]
fn panicking_plugins_do_not_take_the_game_with_them() {
    let dir = TestDir::new("panic");
    dir.install_test_plugin();

    dir.write_config(&format!("{BASE_CONFIG}\n[test_plugin]\npanic_in = 'init'\n"));
    let log = dir.run("fake_game_plain_nfc");
    assert!(log.contains("test_plugin: cannot start: it panicked: oops in init"), "{log}");
    assert!(log.contains("Plugins: test_plugin.dll is not used"), "{log}");

    dir.write_config(&format!("{BASE_CONFIG}\n[test_plugin]\npanic_in = 'callbacks'\n"));
    let log = dir.run("fake_game_plain_nfc");
    for callback in ["on_command", "on_reply", "a subscriber"] {
        let message = format!("test_plugin: a callback panicked: oops in {callback}");
        assert_eq!(log.matches(&message).count(), 1, "{log}");
    }
}

#[test]
fn plugins_hear_about_missing_services_and_bad_settings() {
    let dir = TestDir::new("disabled_io4");
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[emulate.io4]\nenable = false\n\
         [emulate.nfc]\ngen = '3'\n"
    ));
    let log = dir.run("fake_game_plain_nfc");
    assert!(
        log.contains("real.io4 is not used: it needs service 'io4', which is not running"),
        "{log}"
    );
    assert!(log.contains("'emulate.nfc.gen' should be a number"), "{log}");
    // Settings of plugins that are off are fine.
    assert_eq!(log.matches("Config: WARNING").count(), 1, "{log}");
}

#[test]
fn servers_and_the_shop_network_are_plugins_that_can_be_turned_off() {
    let network = "default = '10.9.8.7'\naimedb = '10.9.8.8'\n\
                   [netenv]\nsubnet = '192.168.77.0'\naddr_suffix = 12\n";
    let dir = TestDir::new("shop_network");
    // A plugin without code says more, see `data` in docs/plugins.md.
    std::fs::write(
        dir.0.join("plugins").join("more.toml"),
        "[srs]\nnames = ['my.name.test 10.9.8.9', 'ib.naominet.jp 10.9.8.9']\n",
    )
    .unwrap();
    dir.write_config(&format!("{BASE_CONFIG}\n[dns]\n{network}"));
    let log = dir.run("fake_game_shop_network");
    assert!(!log.contains("Config: WARNING"), "{log}");
    assert!(!log.contains("starts again"), "{log}");

    let dir = TestDir::new("actual_network");
    dir.write_config(&format!("{BASE_CONFIG}\n[dns]\nenable = false\n{network}enable = false\n"));
    let log = dir.run("fake_game_actual_network");
    for plugin in ["dns", "netenv"] {
        assert!(log.contains(&format!("Plugins: {plugin} is not used: it is disabled")), "{log}");
    }
}

#[test]
fn what_the_game_sends_to_its_servers_goes_through_the_relay() {
    let run = |name: &str, server: &str, plugin: &str, game: &str| {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let dir = TestDir::new(name);
        if !plugin.is_empty() {
            std::fs::write(dir.0.join("plugins").join("route.toml"), plugin).unwrap();
        }
        dir.write_config(&format!(
            "{BASE_CONFIG}\n[dns]\ndefault = '{server}'\n[relay]\nenable = true\nports = '{port}'\n"
        ));
        let log = dir.run(game);
        assert!(!log.contains("Config: WARNING") && !log.contains("ERROR"), "{log}");
        (log, port)
    };
    let pong = |(log, port): (String, u16)| {
        assert!(log.contains(&format!("relay: 127.0.0.1:{port}: 4 bytes there, 4 back")), "{log}")
    };
    pong(run("relay", "127.0.0.1", "", "fake_game_relay"));
    // Wherever a plugin leads names, also one that counts before any that srs comes with.
    let route = "[srs]\nnames = ['naominet.jp 127.0.0.1']\n";
    pong(run("relay_routed", "192.0.2.200", route, "fake_game_relay"));
    let (log, port) = run("relay_startup", "127.0.0.1", "", "fake_game_relay_startup");
    assert!(log.contains(&format!("http://127.0.0.1:{port}/g/ is at 127.83.82.")), "{log}");
    let (log, _) = run("relay_moves", "127.0.0.1", "", "fake_game_relay_moves");
    assert!(log.contains("what went to 127.0.0.1 goes to 127.0.0.2 from now on"), "{log}");
}

#[test]
fn the_registry_that_the_game_sees_is_what_plugins_say() {
    let dir = TestDir::new("registry");
    // A plugin without code says more, see `data` in docs/plugins.md.
    std::fs::write(
        dir.0.join("plugins").join("more.toml"),
        "[srs]\nregistry = [\n  'HKLM\\SOFTWARE\\srs%20test\\a%20key\\my%20value sz 50% of it',\n  \
         'HKLM\\SYSTEM\\SEGA\\SystemProperty\\keychip\\extra dword 7',\n]\n",
    )
    .unwrap();
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[keychip]\nid = 'A69E-01A00001234'\nsubnet = '192.168.55.0'\n"
    ));
    let log = dir.run("fake_game_registry");
    assert!(!log.contains("Config: WARNING"), "{log}");
    assert!(!log.contains("Registry:"), "{log}");

    let dir = TestDir::new("actual_registry");
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[keychip]\nenable = false\n[system_info]\nenable = false\n"
    ));
    let log = dir.run("fake_game_actual_registry");
    assert!(log.contains("Plugins: keychip is not used: it is disabled"), "{log}");
}

#[test]
fn the_pc_that_the_game_sees_is_what_plugins_say() {
    let dir = TestDir::new("pc");
    std::fs::write(
        dir.0.join("plugins").join("more.toml"),
        "[srs]\nfunctions = ['kernel32.dll!srs_test number 7', \
         'kernel32.dll!srs_nowhere path Q:\\nowhere\\']\n",
    )
    .unwrap();
    dir.write_config(&format!("{BASE_CONFIG}\n[pcbid]\nserial_no = 'ACAE01A12345678'\n"));
    let log = dir.run("fake_game_pc");
    assert!(!log.contains("Config: WARNING") && !log.contains("ERROR"), "{log}");
    assert!(!log.contains("PC: '") && !log.contains("Functions: '"), "{log}");

    let dir = TestDir::new("actual_pc");
    dir.write_config(&format!("{BASE_CONFIG}\n[pcbid]\nenable = false\n[clock]\nenable = false\n"));
    let log = dir.run("fake_game_actual_pc");
    for plugin in ["pcbid", "clock"] {
        assert!(log.contains(&format!("Plugins: {plugin} is not used: it is disabled")), "{log}");
    }
}

#[test]
fn a_game_that_opens_some_devices_itself_gets_those_and_nothing_more() {
    let dir = TestDir::new("only_devices");
    dir.install_test_plugin();
    let launch = TestDir::launch_of("fake_game_only_devices");
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[amdaemon]\nenable = false\n{launch}[test_plugin]\ngame_devices = 'com7'\n"
    ));
    let log = dir.run_with(&[]);
    assert!(log.contains("srs hook startup (only com7)"), "{log}");
    assert!(log.contains("Transport: hooked COM7") && !log.contains("for 'io4'"), "{log}");
}

#[test]
fn a_dll_that_the_game_loads_later_gets_what_the_game_gets() {
    let dir = TestDir::new("late_dll");
    dir.install_test_plugin();
    std::fs::copy(example_dll("late_dll"), dir.0.join("late_dll.dll")).unwrap();
    let launch = TestDir::launch_of("fake_game_late_dll");
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[amdaemon]\nenable = false\n{launch}[test_plugin]\ngame_devices = 'com7'\n"
    ));
    let log = dir.run_with(&[]);
    // srs.exe ends as the game does: it would have failed with it.
    assert!(log.contains("srs hook startup (only com7)"), "{log}");
}

#[test]
fn real_light_boards_are_looked_for_where_told_when_the_game_sets_its_lights() {
    let dir = TestDir::new("real_led");
    let launch = TestDir::launch_of("fake_game_lights");
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[amdaemon]\nenable = false\n{launch}\
         [real]\nled_1p = 250\n"
    ));
    let log = dir.run_with(&[]);
    assert!(log.contains("real.led15070: led_1p is not there: COM250: "), "{log}");
    assert!(!log.contains("led_2p is"), "{log}");
    // The config has a port for each board, under the name that the game gives the board.
    let toml = std::fs::read_to_string(dir.0.join("srs.toml")).unwrap();
    assert!(
        toml.contains("[real]") && toml.contains("led_1p = 250") && toml.contains("# led_2p = 0"),
        "{toml}"
    );
}

/// `[devices]` has a setting for each device, under its name, and nothing else: srs writes none
/// besides, and what a player has written there that is none goes as `devices` says.
#[test]
fn devices_has_a_setting_for_each_device_and_what_is_none_does_not_stay() {
    let dir = TestDir::new("only_devices_there");
    let toml = || std::fs::read_to_string(dir.0.join("srs.toml")).unwrap();
    dir.write_config(BASE_CONFIG);
    let log = dir.run("fake_game_overwrites");
    assert!(!log.contains("Devices: WARNING"), "{log}");
    let devices = |toml: &str| {
        let at = toml.find("\n[devices]\n").unwrap_or_else(|| panic!("{toml}")) + 1;
        toml[at..].split("\n[").next().unwrap().to_string()
    };
    let section = devices(&toml());
    for device in ["# io4 = true", "# nfc = true", "vfd = true", "# nusec = true"] {
        assert!(section.lines().any(|line| line.trim() == device), "{device}\n{section}");
    }
    assert!(!section.contains("enable") && !toml().contains("[devices."), "{}", toml());

    // A name that is not that of a device, and what is no name: a table, as of a device.
    let named = "[devices]\nvfd = true";
    let config = BASE_CONFIG.replace(named, &format!("{named}\nnfcc = false"));
    dir.write_config(&format!("{config}\n[devices.nfc]\nenable = false\n"));
    let log = dir.run("fake_game_overwrites");
    for name in ["nfcc", "nfc.enable"] {
        let told = format!("Devices: WARNING: there is no device '{name}'");
        assert_eq!(log.matches(&told).count(), 1, "{name}\n{log}");
    }
    let after = toml();
    assert!(!devices(&after).contains("nfcc") && !after.contains("[devices."), "{after}");
    assert!(after.contains("#~ devices.nfcc = false") && !after.contains("nfc.enable"), "{after}");
    // The one stays aside as long as nobody declares such a device, and the other is gone.
    let log = dir.run("fake_game_overwrites");
    assert!(!log.contains("Devices: WARNING") && !log.contains("in use again"), "{log}");
    assert_eq!(toml(), after);

    // What is aside comes back once a plugin declares a device of that name.
    dir.install_test_plugin();
    dir.write_config(&format!("{after}#~ devices.com7 = false\n"));
    let log = dir.run("fake_game_overwrites");
    assert!(log.contains("Auto: devices.com7 in use again"), "{log}");
    let (section, after) = (devices(&toml()), toml());
    assert!(section.lines().any(|line| line.trim() == "com7 = false"), "{after}\n{log}");
    assert!(after.contains("#~ devices.nfcc = false") && !after.contains("#~ devices.com7"));
}

/// A plugin DLL says which interface of srs it was made for, where srs reads it before it loads
/// the DLL. One that is for another, and one that does not say, are not loaded: srs runs
/// without them, and says so.
#[test]
fn a_plugin_for_another_interface_is_left_out_and_srs_runs() {
    let dir = TestDir::new("other_interface");
    dir.install_test_plugin();
    let dll = std::fs::read(example_dll("test_plugin")).unwrap();
    let says = |at: &usize| dll[at + 8..at + 12] == 400u32.to_le_bytes();
    let found: Vec<usize> =
        (0..dll.len() - 12).filter(|at| &dll[*at..at + 8] == b"srs-plug").collect();
    let at = found.into_iter().find(says).expect("the DLL says its interface");
    // What it says its entries of the first table are, with one bit another.
    let mut other = dll.clone();
    other[at + 24] ^= 1;
    std::fs::write(dir.0.join("plugins").join("other.dll"), other).unwrap();
    // As one made before plugins said anything.
    let mut silent = dll.clone();
    silent[at] = b'S';
    std::fs::write(dir.0.join("plugins").join("silent.dll"), silent).unwrap();
    // One that is for this interface, but says another name in its file than it registers with.
    let mut renamed = dll.clone();
    renamed[at + 48..at + 54].copy_from_slice(b"twin\0\0");
    std::fs::write(dir.0.join("plugins").join("renamed.dll"), renamed).unwrap();
    dir.write_config(BASE_CONFIG);
    let log = dir.run("fake_game_overwrites");
    let renamed = "Plugins: renamed.dll is not used: it registers with the name 'test_plugin', \
                   and says 'twin' in what it exports";
    assert!(log.contains(renamed), "{log}");
    let other = "Plugins: other.dll is not used: it is test_plugin ";
    assert!(log.contains(other) && log.contains("for another interface of srs"), "{log}");
    let silent = "Plugins: silent.dll is not used: it does not say which interface of srs";
    assert!(log.contains(silent), "{log}");
    assert!(log.contains("Plugins: test_plugin.dll runs as 'test_plugin'"), "{log}");

    // One that says in its file what it is called and where its updates are can be updated, as
    // a later version may be for this srs: plugins such as `update` learn of it.
    let mut named = std::fs::read(dir.0.join("plugins").join("other.dll")).unwrap();
    let mut write = |from: usize, text: &[u8]| {
        named[at + from..at + from + text.len()].copy_from_slice(text);
    };
    write(48, b"elsewhere\0");
    write(112, b"0.9.0\0");
    write(144, b"https://example.invalid/elsewhere.json\0");
    std::fs::write(dir.0.join("plugins").join("other.dll"), named).unwrap();
    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_UPDATE", "0")
        .arg("--describe")
        .output()
        .expect("run srs.exe --describe");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    let says = "elsewhere\t0.9.0\thttps://example.invalid/elsewhere.json\t";
    let listed = stdout.lines().find(|line| line.contains(says)).unwrap_or_default();
    assert!(listed.contains("other.dll\tunused"), "{stdout}");
}

#[test]
fn a_file_that_the_game_writes_anew_has_nothing_of_the_old_one() {
    let dir = TestDir::new("overwrites");
    dir.write_config(BASE_CONFIG);
    dir.run("fake_game_overwrites");
}

/// Some games are 32-bit programs, such as CHUNITHM: they get the 32-bit hook, which nothing else
/// here runs. Any 32-bit program will do for the game, such as the command line of Windows.
#[test]
fn the_hook_goes_into_a_32_bit_game_too() {
    let dir = TestDir::new("x86");
    let system = std::env::var("SystemRoot").unwrap();
    // The game of CHUNITHM gets all of srs, as amdaemon does.
    let base = BASE_CONFIG.replace("SDEZ", "SDHD");
    dir.write_config(&format!(
        "{base}\n[amdaemon]\nenable = false\n\
         [launch]\ngame = '{system}\\SysWOW64\\cmd.exe /c exit 0'\ngame_new_console = false\n"
    ));
    let log = dir.run_with(&[]);
    assert!(!log.contains("LoadLibraryW"), "{log}");
    assert!(log.contains("End  srs hook startup (game=SDHD"), "{log}");
    assert!(log.contains("Transport: hooked HID"), "{log}");
}

/// The folder of the game has DLLs that are named like those of Windows, which loaders of mods
/// put there for the game: srs.exe is in that folder too, and must not take them for its own.
#[test]
fn srs_takes_the_dlls_of_windows_from_windows() {
    let dir = TestDir::new("own_dlls");
    let system = std::env::var("SystemRoot").unwrap();
    let srs = dir.0.join("srs.exe");
    std::fs::copy(srs_exe(), &srs).unwrap();
    // Any DLL that is no winhttp.dll: srs.exe could not even start with it.
    std::fs::copy(format!(r"{system}\System32\version.dll"), dir.0.join("winhttp.dll")).unwrap();
    let out = Command::new(&srs).arg("--version").output().unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("srs "));
}

#[test]
fn srs_stays_out_of_the_game_itself_when_told_so() {
    let dir = TestDir::new("left_alone");
    let launch = TestDir::launch_of("fake_game_left_alone");
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[amdaemon]\nenable = false\n{launch}game_without_srs = true\n"
    ));
    let log = dir.run_with(&[]);
    assert!(!log.contains("srs hook startup"), "{log}");
}

#[test]
fn plugins_hear_when_the_game_writes_to_files_they_watch() {
    let dir = TestDir::new("written");
    dir.install_test_plugin();
    let (kept, other) = (dir.0.join("kept"), dir.0.join("other.txt"));
    let note = kept.join("note.txt");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(&note, "").unwrap();
    std::fs::write(&other, "").unwrap();
    dir.write_config(&format!("{BASE_CONFIG}\n[test_plugin]\nwatch = '{}'\n", kept.display()));
    let log = dir.run("fake_game_writes");
    let told: Vec<&str> = log.lines().filter(|line| line.contains("written: ")).collect();
    assert_eq!(told.len(), 1, "{log}");
    assert!(told[0].ends_with(&format!("written: {}", note.display())), "{log}");
    assert_eq!(std::fs::read(&note).unwrap(), b"more");
    assert_eq!(std::fs::read(&other).unwrap(), b"more");
}

#[test]
fn the_drives_that_the_game_sees_are_what_plugins_say() {
    let config = BASE_CONFIG.replace("[vfs]\nenable = false\n", "");
    assert_ne!(config, BASE_CONFIG);
    let folders = "[vfs]\namfs = 'amfs'\nappdata = 'my appdata'\noption = 'option'\n\
                   [system]\nfreeplay = true\n";
    let dir = TestDir::new("drives");
    let at = |path: &str| dir.0.join(path);
    std::fs::create_dir_all(at("amfs/sub")).unwrap();
    std::fs::create_dir_all(at("option/A001")).unwrap();
    std::fs::create_dir_all(at("elsewhere")).unwrap();
    std::fs::write(at("amfs/ICF1"), "system files").unwrap();
    std::fs::write(at("amfs/sub/deep.txt"), "deep").unwrap();
    std::fs::write(at("amfs/sysfile.dat"), vec![0; 0x6000]).unwrap();
    std::fs::write(at("option/A001/data"), "an option").unwrap();
    std::fs::write(at("elsewhere/note.txt"), "from a plugin").unwrap();
    // Any DLL will do for that of amdaemon.
    let system = std::env::var("SystemRoot").unwrap();
    std::fs::copy(format!(r"{system}\System32\version.dll"), at("amdaemon_api.dll")).unwrap();
    std::fs::write(
        at("plugins/more.toml"),
        format!("[srs]\npaths = ['Q:\\srs%20test {}']\n", at("elsewhere").display()),
    )
    .unwrap();
    dir.write_config(&format!("{config}\n{folders}"));
    let log = dir.run("fake_game_drives");
    assert!(log.contains("vfs: made the folder") && log.contains("my appdata"), "{log}");
    assert!(!log.contains("Config: WARNING") && !log.contains("Paths:"), "{log}");

    let dir = TestDir::new("actual_drives");
    dir.write_config(&format!("{BASE_CONFIG}\n{}", folders.replace("[vfs]\n", "")));
    let log = dir.run("fake_game_actual_drives");
    assert!(log.contains("Plugins: vfs is not used: it is disabled"), "{log}");
}

#[test]
fn a_dump_without_an_icf_gets_one_and_one_that_is_there_stays() {
    let config = BASE_CONFIG.replace("[vfs]\nenable = false\n", "");
    let dir = TestDir::new("icf");
    let at = |path: &str| dir.0.join(path);
    std::fs::create_dir_all(at("plugins")).unwrap();
    std::fs::write(at("plugins/version.toml"), "[srs]\ngame_version = '1.70.00'\n").unwrap();
    dir.write_config(&config);
    let log = dir.run("fake_game_icf");
    assert!(log.contains("ICF1 for SDEZ 1.70.00"), "{log}");
    let made = std::fs::read(at("amfs/ICF1")).unwrap();
    assert!(!at("amfs/ICF1.tmp").exists());

    std::fs::write(at("plugins/version.toml"), "[srs]\ngame_version = '1.75.00'\n").unwrap();
    let log = dir.run("fake_game_icf");
    assert!(!log.contains("ICF1 for SDEZ"), "{log}");
    assert_eq!(std::fs::read(at("amfs/ICF1")).unwrap(), made);
}

#[test]
fn settings_take_effect_while_the_game_runs() {
    let dir = TestDir::new("live_config");
    dir.install_test_plugin();
    dir.write_config(&format!("{BASE_CONFIG}\n[emulate.nfc]\ngen = 3\n"));
    let log = dir.run("fake_game_live_config");
    for line in [
        "emulate.nfc starts again with new settings",
        "Devices: vfd changes for games that start from now on",
        "emulate.nfc has stopped",
        "emulate.nfc is not used: it is disabled",
        // It uses `nfc`, so it has to go, too.
        "test_plugin.dll is not used: it needs service 'nfc', which is not running",
    ] {
        assert!(log.contains(line), "{line}\n{log}");
    }
    // `devices` takes what it is told without starting again, and so do those that use it.
    assert_eq!(log.matches("test_plugin: cleaned up").count(), 3, "{log}");
    assert_eq!(log.matches("starts again").count(), 1, "{log}");
}

#[test]
fn the_game_has_only_its_own_devices_and_commands_are_logged() {
    let dir = TestDir::new("unhooked_game");
    let marker = dir.0.join("daemon_ready.txt");
    let exe = self_exe_quoted();
    dir.write_config(&format!(
        "{BASE_CONFIG}\n\
         [launch]\n\
         daemon = '{exe} --ignored --exact fake_game_daemon --nocapture'\n\
         game = '{exe} --ignored --exact fake_game_unhooked --nocapture'\n"
    ));

    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_LOG_STDERR", "1")
        .env("SRS_LOG_COMMANDS", "1")
        .env("SRS_UPDATE", "0")
        .env("SRS_TEST_DAEMON_READY", &marker)
        .output()
        .expect("run srs.exe");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(7), "stderr:\n{stderr}");
    assert!(stderr.contains("frame.io4: poll[0]"), "missing command log:\n{stderr}");
    assert!(stderr.contains("frame.nfc: get_fw_version[0]"), "missing command log:\n{stderr}");
}

#[test]
fn stuck_nfc_handler_does_not_delay_io4() {
    let dir = TestDir::new("stuck_nfc");
    dir.install_test_plugin();
    dir.write_config(&format!("{BASE_CONFIG}\n[test_plugin]\nstall_nfc_ms = 1000\n"));

    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_LOG_STDERR", "1")
        .env("SRS_UPDATE", "0")
        .env("SRS_TEST_NFC_STALLED", dir.0.join("nfc_stalled"))
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "fake_game_stuck_nfc", "--nocapture"])
        .output()
        .expect("run srs.exe");

    assert!(
        out.status.success(),
        "stuck nfc test failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn two_processes_at_once_via_launch_and_unused_warnings_once() {
    let dir = TestDir::new("two_procs");
    dir.install_test_plugin();
    let marker = dir.0.join("daemon_ready.txt");
    let exe = self_exe_quoted();
    // The game of CHUNITHM talks to devices itself, too.
    let base = BASE_CONFIG.replace("SDEZ", "SDBT");
    dir.write_config(&format!(
        "{base}\n\
         [launch]\n\
         daemon = '{exe} --ignored --exact fake_game_daemon --nocapture'\n\
         game = '{exe} --ignored --exact fake_game_second_proc --nocapture'\n\
         typo_launch = 1\n\
         \n\
         [srs.openssl]\n\
         typo_openssl = 'oops'\n\
         \n\
         # The processes below look for the current reader, not the first one of this cabinet.\n\
         [emulate.nfc]\n\
         gen = 3\n"
    ));

    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_LOG_STDERR", "1")
        .env("SRS_UPDATE", "0")
        .env("SRS_TEST_DAEMON_READY", &marker)
        .output()
        .expect("run srs.exe in [launch] mode");

    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(42),
        "expected game exit code 42\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    // Verify daemon was terminated when the game exited.
    let daemon_pid: u32 = std::fs::read_to_string(&marker)
        .expect("read daemon pid")
        .trim()
        .parse()
        .expect("parse daemon pid");
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, daemon_pid);
        if !h.is_null() {
            let wait = WaitForSingleObject(h, 3000);
            CloseHandle(h);
            assert_eq!(wait, WAIT_OBJECT_0, "daemon process did not exit after game ended");
        }
    }

    // Each config typo must be warned about exactly once, even with two hooked processes.
    assert_eq!(
        stderr.matches("Config: WARNING: nothing uses 'launch.typo_launch'").count(),
        1,
        "stderr:\n{stderr}"
    );
    assert_eq!(
        stderr.matches("Config: WARNING: nothing uses 'srs.openssl.typo_openssl'").count(),
        1,
        "stderr:\n{stderr}"
    );
}

#[test]
fn killing_srs_kills_the_game_process() {
    let dir = TestDir::new("kill_srs");
    dir.write_config(BASE_CONFIG);
    let pid_file = dir.0.join("game_pid.txt");

    let mut srs = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_UPDATE", "0")
        .env("SRS_TEST_PID_FILE", &pid_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "fake_game_wait_for_kill"])
        .spawn()
        .expect("spawn srs.exe");

    let deadline = Instant::now() + Duration::from_secs(10);
    let game_pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = text.trim().parse() {
                break pid;
            }
        }
        assert!(Instant::now() < deadline, "fake game never started");
        assert!(srs.try_wait().unwrap().is_none(), "srs.exe exited prematurely");
        std::thread::sleep(Duration::from_millis(20));
    };

    let game_handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, game_pid) };
    assert!(!game_handle.is_null(), "OpenProcess({game_pid}) failed");

    srs.kill().expect("kill srs.exe");
    let _ = srs.wait();

    let wait = unsafe { WaitForSingleObject(game_handle, 5000) };
    unsafe { CloseHandle(game_handle) };
    assert_eq!(wait, WAIT_OBJECT_0, "game process survived after srs.exe was killed");
}

#[test]
fn self_check_outputs_valid_json() {
    let out =
        Command::new(srs_exe()).arg("--self-check").output().expect("run srs.exe --self-check");
    assert!(out.status.success(), "status: {:?}", out.status);
    let text = String::from_utf8(out.stdout).expect("utf-8 stdout");
    let trimmed = text.trim();
    assert!(trimmed.starts_with('{') && trimmed.ends_with('}'), "{trimmed}");
    assert!(trimmed.contains(r#""app":"srs""#), "{trimmed}");
    assert!(
        trimmed.contains(&format!(r#""version":"{}""#, env!("CARGO_PKG_VERSION"))),
        "{trimmed}"
    );
    assert!(trimmed.contains(r#""target":"x86_64-pc-windows-msvc""#), "{trimmed}");
    assert!(trimmed.contains(r#""commit":"#), "{trimmed}");

    let ver = Command::new(srs_exe()).arg("--version").output().expect("run srs.exe --version");
    assert!(ver.status.success());
    let ver_text = String::from_utf8(ver.stdout).expect("utf-8 stdout");
    assert!(ver_text.starts_with(&format!("srs {}", env!("CARGO_PKG_VERSION"))), "{ver_text}");
}

#[test]
fn describe_prints_refs_controls_and_connections() {
    let dir = TestDir::new("describe");
    dir.write_config(
        "[srs.platform]\ngame_id = 'SDEZ'\nplatform_id = 'ACA1'\n[vfs]\nenable = false\n",
    );
    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_UPDATE", "0")
        .arg("--describe")
        .output()
        .expect("run srs.exe --describe");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    assert!(stdout.contains("[mai2]"), "stdout:\n{stdout}");
    assert!(stdout.contains("  p1_button1 -> io4.switch.0.2"), "stdout:\n{stdout}");
    assert!(stdout.contains("  coin -> io4.coin"), "stdout:\n{stdout}");
    assert!(stdout.contains("  conn coin <- keyboard [F3]"), "stdout:\n{stdout}");
    assert!(stdout.contains("keyboard"), "stdout:\n{stdout}");
}

/// srs has no word of the game: its plugin says how to tell it.
#[test]
fn a_plugin_brings_a_game_that_srs_does_not_know() {
    let dir = TestDir::new("new_game");
    std::fs::copy(example_dll("test_game"), dir.0.join("plugins").join("test_game.dll")).unwrap();
    std::fs::create_dir_all(dir.0.join("bin").join("data")).unwrap();
    let at = |name: &str| dir.0.join("bin").join(name);
    std::fs::write(at("New Game.exe"), "").unwrap();
    std::fs::write(at("data/game.conf"), "[Main]\nID = SDXY\n").unwrap();
    std::fs::write(at("data/version.xml"), "<game><version>3.1.0</version></game>").unwrap();
    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_UPDATE", "0")
        .arg("--describe")
        .output()
        .expect("run srs.exe --describe");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let all = format!("stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(out.status.success(), "{all}");
    let toml = std::fs::read_to_string(dir.0.join("srs.toml")).expect(&all);
    assert!(toml.contains("game_id = \"SDXY\""), "{toml}");
    assert!(toml.contains("platform_id = \"ACA2\""), "{toml}");
    for said in ["game_version = 3.01.00", "game = bin\\New Game.exe -new"] {
        assert!(stdout.contains(said), "{said}\n{all}");
    }
    // It is for that game, so it runs, and the plugins of other games do not.
    assert!(stdout.contains("  here = yes  <- test_game"), "{all}");
    assert!(!stdout.contains("[mai2]"), "{all}");
}

#[test]
fn io4_mirror_state_overrides_and_falls_back_over_ipc() {
    let dir = TestDir::new("io4_mirror");
    dir.install_test_plugin();
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[emulate.io4]\nenable = true\n\n[test_plugin]\nio4_answer_byte = 90\n"
    ));
    let log = dir.run("fake_game_io4_mirror_and_fallback");
    assert!(log.contains("test_plugin has stopped"), "{log}");
    assert!(log.contains("test_plugin: cleaned up"), "{log}");
    assert!(log.contains("emulate.io4 has stopped"), "{log}");
}

#[test]
fn io4_mirror_observes_commands_and_logs_without_disabling_fast_path() {
    let dir = TestDir::new("io4_mirror_obs");
    dir.install_test_plugin();
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[emulate.io4]\nenable = true\n\n[test_plugin]\nlog_io4 = true\n"
    ));
    let (ok, stderr) = run_logged(&dir, "fake_game_io4_mirror_observe");
    assert!(ok, "srs.exe failed\nstderr:\n{stderr}");
    assert!(
        stderr.contains("frame.io4: poll[0]") && stderr.contains("[mirror]"),
        "expected [mirror] SRS_LOG_COMMANDS output:\n{stderr}"
    );
    assert!(
        stderr.contains("test_plugin: io4_done: op=0x100 mirrored=true"),
        "expected mirrored CommandRecord on mux.io4.commands:\n{stderr}"
    );
}

#[test]
fn io4_mux_chain_mirrors_and_per_read_opt_out_work_end_to_end() {
    let dir = TestDir::new("io4_mux_opt_out");
    dir.install_test_plugin();
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[emulate.io4]\nenable = true\n\n[test_plugin]\nio4_reply_byte = 91\nio4_per_read = \"\"\n"
    ));
    let log = dir.run("fake_game_io4_mux_chain_and_per_read_opt_out");
    assert!(log.contains("Plugins: test_plugin starts again with new settings"), "{log}");
    assert!(log.contains("test_plugin: cleaned up"), "{log}");
}

#[test]
fn other_device_mirrors_and_write_behind_work_end_to_end() {
    let run_game = |name: &str, cfg: &str, game: &str| -> String {
        let dir = TestDir::new(name);
        dir.write_config(cfg);
        let (ok, stderr) = run_logged(&dir, game);
        assert!(ok, "{game} failed\nstderr:\n{stderr}");
        stderr
    };

    let sdez = run_game("dev_mirrors_sdez", BASE_CONFIG, "fake_game_device_mirrors_sdez");
    assert!(sdez.contains("frame.hwmon: get_cpu_temp[0] [] -> [mirror]"), "{sdez}");
    assert!(sdez.contains("frame.nfc: card_detect[0] [] -> [mirror] status=0 [00]"), "{sdez}");
    assert!(sdez.contains("frame.nfc: led_rgb@08[0] [0a, 14, 1e] -> [mirror]"), "{sdez}");
    assert!(sdez.contains("frame.led15070: set_normal_8bit[0]"), "{sdez}");
    assert!(sdez.contains("[mirror]"), "{sdez}");

    let sdhd_cfg = format!(
        "{}\n",
        BASE_CONFIG.replace("[devices]\nvfd = true", "[devices]\nvfd = true\nnfc = false").replace(
            "game_id = \"SDEZ\"\nplatform_id = \"ACA1\"",
            "game_id = \"SDHD\"\nplatform_id = \"ACA2\"",
        )
    );
    let sdhd = run_game("dev_mirrors_sdhd", &sdhd_cfg, "fake_game_device_mirrors_sdhd");
    assert!(sdhd.contains("frame.slider: report[0] [] -> [mirror]"), "{sdhd}");
    assert!(sdhd.contains("frame.slider: set_led[0]"), "{sdhd}");
    assert!(sdhd.contains("frame.led15093: set_imm_led[0]"), "{sdhd}");
}
