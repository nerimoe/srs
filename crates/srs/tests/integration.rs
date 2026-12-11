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
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};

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
    assert_ne!(
        h,
        INVALID_HANDLE_VALUE,
        "CreateFileW('{path}') failed: {}",
        unsafe { GetLastError() }
    );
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
    // `None` if nobody answers
    let version = || {
        write_bytes(&nfc, &sg_encode(0, 1, 0x30, &[]));
        let reply = read_bytes(&nfc, 256);
        (!reply.is_empty()).then(|| sg_decode(&reply).1)
    };
    let wait_for = |what: Option<&[u8]>| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while version().as_deref() != what {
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

    assert_eq!(version().unwrap(), b"\x94");
    edit("gen = 3", "gen = 1");
    wait_for(Some(b"TN32MSEC003S F/W Ver1.2"));
    edit("gen = 1", "gen = 1\nenable = false");
    wait_for(None);
    assert_eq!(version(), None); // This may wait for somebody to take over.
    let begin = Instant::now();
    assert_eq!(version(), None);
    assert!(begin.elapsed() < Duration::from_millis(200), "the game has to wait every time");
    edit("gen = 1\nenable = false", "gen = 3");
    wait_for(Some(b"\x94"));
    edit("baud = 38400", "baud = 115200");
    std::thread::sleep(Duration::from_millis(700));
    wait_for(Some(b"\x94"));

    let slowest = io4.join().unwrap();
    assert!(slowest < Duration::from_millis(300), "io4 was held up: {slowest:?}");
}

#[test]
#[ignore]
fn fake_game_live_source() {
    let nfc = open_device(r"\\.\COM1");
    assert_eq!(nfc_cmd(&nfc, 0x30, &[]).1, b"\x94");
    let text = std::fs::read_to_string("settings.txt").unwrap();
    std::fs::write("settings.txt", text.replace("nfc.gen 3", "nfc.gen 1")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // A reply may get lost while the plugin starts again.
        write_bytes(&nfc, &sg_encode(0, 1, 0x30, &[]));
        let reply = read_bytes(&nfc, 256);
        if !reply.is_empty() && sg_decode(&reply).1 == b"TN32MSEC003S F/W Ver1.2" {
            break;
        }
        assert!(Instant::now() < deadline, "nothing has changed");
    }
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
    std::thread::sleep(Duration::from_millis(100));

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
        nfc_elapsed >= Duration::from_millis(1200),
        "expected nfc stall >= 1200ms, got {nfc_elapsed:?}"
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
fn fake_game_unhooked() {
    // When game_hook = false, the hook DLL is not loaded so virtual devices do not exist.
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
        let dir = std::env::temp_dir().join(format!(
            "srs_integ_{}_{}_{}",
            std::process::id(),
            id,
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("plugins")).expect("create test dir");
        Self(dir)
    }

    fn write_config(&self, toml: &str) {
        std::fs::write(self.0.join("srs.toml"), toml).expect("write srs.toml");
    }

    fn install_test_plugin(&self) {
        self.install("test_plugin");
    }

    fn install(&self, example: &str) {
        let dll = example_dll(example);
        std::fs::copy(&dll, self.0.join("plugins").join(format!("{example}.dll")))
            .unwrap_or_else(|e| panic!("copy {} failed: {e}", dll.display()));
    }

    /// Runs one of the fake games above in `srs.exe`, and returns the log.
    fn run(&self, fake_game: &str) -> String {
        let out = Command::new(srs_exe())
            .current_dir(&self.0)
            .env("SRS_PLUGINS", self.0.join("plugins"))
            .env("SRS_LOG_STDERR", "1")
            .arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", fake_game, "--nocapture"])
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
[platform]
game_id = "SDEZ"
platform_id = "ACA1"

[vfs]
enable = false

[plugin.devices.io4]
type = "hid"
path = "$io4\\vid_0ca3"

[plugin.devices.nfc]
type = "serial"
port = 1
baud = 38400

[plugin.emulate.io4.keyboard]
enable = false

[plugin.game.mai2.keyboard]
enable = false

[plugin.emulate.nfc.card_file]
enable = false
"#;

// ============================================================================
// Actual integration tests
// ============================================================================

#[test]
fn io4_nfc_and_claimed_com_port_work_over_ipc() {
    let dir = TestDir::new("devices");
    dir.install_test_plugin();
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[plugin.test_plugin]\npresent_card = true\n"
    ));

    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_LOG_STDERR", "1")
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
    assert!(stderr.contains("Plugins: dev.com7 -> test_plugin.dll"), "stderr:\n{stderr}");
    assert!(stderr.contains("test_plugin: cleaned up"), "stderr:\n{stderr}");
    assert!(!stderr.contains("does not stop"), "stderr:\n{stderr}");
    assert!(!stderr.contains("Config: WARNING"), "unexpected unused config warning:\n{stderr}");
}

#[test]
fn a_plugin_can_bring_all_settings_and_change_them() {
    let dir = TestDir::new("own_config");
    dir.install_test_plugin();
    dir.install("config_plugin");
    // There is no srs.toml at all. SDGA rather than SDEZ, as that is the default.
    let settings = r"platform.game_id 'SDGA'
platform.platform_id 'ACA1'
vfs.enable false
plugin.devices.io4.type 'hid'
plugin.devices.io4.path '$io4\vid_0ca3'
plugin.devices.nfc.type 'serial'
plugin.devices.nfc.port 1
plugin.emulate.io4.keyboard.enable false
plugin.game.mai2.keyboard.enable false
plugin.emulate.nfc.card_file.enable false
plugin.test_plugin.present_card true
plugin.test_plugin.typo 1
vfs.typo 1
";
    std::fs::write(dir.0.join("settings.txt"), settings).unwrap();

    let log = dir.run("fake_game_devices");
    assert!(log.contains("srs hook startup (game=SDGA, platform=ACA1)"), "{log}");
    assert!(log.contains("game.mu3 is not used: it is only for SDDT"), "{log}");
    assert_eq!(log.matches("Config: WARNING").count(), 2, "{log}");
    assert!(log.contains("nothing uses 'vfs.typo'"), "{log}");
    assert!(log.contains("nothing uses 'plugin.test_plugin.typo'"), "{log}");
    assert!(!dir.0.join("srs.toml").exists());

    // Same as in `settings_take_effect_while_the_game_runs`, from another file
    let settings = settings.replace("present_card true", "present_card false");
    std::fs::write(dir.0.join("settings.txt"), settings + "plugin.emulate.nfc.gen 3\n").unwrap();
    dir.run("fake_game_live_source");
}

#[test]
fn panicking_plugins_do_not_take_the_game_with_them() {
    let dir = TestDir::new("panic");
    dir.install_test_plugin();

    dir.write_config(&format!("{BASE_CONFIG}\n[plugin.test_plugin]\npanic_in = 'init'\n"));
    let log = dir.run("fake_game_plain_nfc");
    assert!(log.contains("test_plugin: cannot start: it panicked: oops in init"), "{log}");
    assert!(log.contains("Plugins: test_plugin.dll is not used"), "{log}");

    dir.write_config(&format!("{BASE_CONFIG}\n[plugin.test_plugin]\npanic_in = 'callbacks'\n"));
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
        "{BASE_CONFIG}\n[plugin.emulate.io4]\nenable = false\n\
         [plugin.emulate.nfc]\ngen = '3'\n"
    ));
    let log = dir.run("fake_game_plain_nfc");
    assert!(
        log.contains("game.mai2 is not used: it needs service 'io4', which is not running"),
        "{log}"
    );
    assert!(
        log.contains("'plugin.emulate.nfc.gen' should be a number"),
        "{log}"
    );
    // Settings of plugins that are off are fine.
    assert_eq!(log.matches("Config: WARNING").count(), 1, "{log}");
}

#[test]
fn settings_take_effect_while_the_game_runs() {
    let dir = TestDir::new("live_config");
    dir.install_test_plugin();
    dir.write_config(&format!("{BASE_CONFIG}\n[plugin.emulate.nfc]\ngen = 3\n"));
    let log = dir.run("fake_game_live_config");
    for line in [
        "emulate.nfc starts again with new settings",
        "'nfc' is new or has changed, which takes effect once the game restarts",
        "emulate.nfc has stopped",
        "emulate.nfc is not used: it is disabled",
        // It uses `nfc`, so it has to go, too.
        "test_plugin.dll is not used: it needs service 'nfc', which is not running",
    ] {
        assert!(log.contains(line), "{line}\n{log}");
    }
    assert_eq!(log.matches("test_plugin: cleaned up").count(), 4, "{log}");
    assert_eq!(log.matches("starts again").count(), 2, "{log}");
}

#[test]
fn launch_game_hook_false_and_log_commands() {
    let dir = TestDir::new("unhooked_game");
    let marker = dir.0.join("daemon_ready.txt");
    let exe = self_exe_quoted();
    dir.write_config(&format!(
        "{BASE_CONFIG}\n\
         [launch]\n\
         daemon = '{exe} --ignored --exact fake_game_daemon --nocapture'\n\
         game = '{exe} --ignored --exact fake_game_unhooked --nocapture'\n\
         game_hook = false\n"
    ));

    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_LOG_STDERR", "1")
        .env("SRS_LOG_COMMANDS", "1")
        .env("SRS_TEST_DAEMON_READY", &marker)
        .output()
        .expect("run srs.exe");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(7), "stderr:\n{stderr}");
    assert!(stderr.contains("cmd.io4.poll[0]"), "missing command log:\n{stderr}");
    assert!(stderr.contains("cmd.nfc.get_fw_version[0]"), "missing command log:\n{stderr}");
}

#[test]
fn stuck_nfc_handler_does_not_delay_io4() {
    let dir = TestDir::new("stuck_nfc");
    dir.install_test_plugin();
    dir.write_config(&format!(
        "{BASE_CONFIG}\n[plugin.test_plugin]\nstall_nfc_ms = 1500\n"
    ));

    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_LOG_STDERR", "1")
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
    dir.write_config(&format!(
        "{BASE_CONFIG}\n\
         [launch]\n\
         daemon = '{exe} --ignored --exact fake_game_daemon --nocapture'\n\
         game = '{exe} --ignored --exact fake_game_second_proc --nocapture'\n\
         game_hook = true\n\
         typo_launch = 1\n\
         \n\
         [vfs]\n\
         enable = false\n\
         typo_vfs = 'oops'\n"
    ));

    let out = Command::new(srs_exe())
        .current_dir(&dir.0)
        .env("SRS_PLUGINS", dir.0.join("plugins"))
        .env("SRS_LOG_STDERR", "1")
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
        stderr.matches("Config: WARNING: nothing uses 'vfs.typo_vfs'").count(),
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
