use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use shared::{NamedEvent, ShmHandle, Stats, SHM_ENV};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_ALL_ACCESS,
};

struct Paths {
    target_dir: PathBuf,
    bench_game: PathBuf,
    bench_io_x64: PathBuf,
    bench_io_x86: PathBuf,
    bench_plugin: PathBuf,
    srs_exe: PathBuf,
    inject_exe: PathBuf,
    mai2hook_dll: PathBuf,
}

fn find_repo_root() -> Result<PathBuf, String> {
    let mut cur = std::env::current_dir().map_err(|e| e.to_string())?;
    loop {
        if cur.join("crates").join("srs").exists() && cur.join("tools").join("iobench").exists() {
            return Ok(cur);
        }
        if cur.join("Cargo.toml").exists() && cur.join("shared").exists() && cur.join("iobench").exists() {
            if let Some(root) = cur.parent().and_then(|p| p.parent()) {
                if root.join("crates").join("srs").exists() {
                    return Ok(root.to_path_buf());
                }
            }
        }
        if !cur.pop() {
            break;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut p = exe.as_path();
        while let Some(parent) = p.parent() {
            if parent.join("crates").join("srs").exists() {
                return Ok(parent.to_path_buf());
            }
            p = parent;
        }
    }
    Err("cannot locate srs repository root".into())
}

fn resolve_paths() -> Result<Paths, String> {
    let root = find_repo_root()?;
    let target_dir = root.join("tools").join("iobench").join("target");
    let rel = target_dir.join("release");
    let sdez = Path::new(r"D:\Games\SDEZ170\Package");
    let paths = Paths {
        target_dir: target_dir.clone(),
        bench_game: rel.join("bench_game.exe"),
        bench_io_x64: rel.join("bench_io.dll"),
        bench_io_x86: target_dir.join("i686-pc-windows-msvc").join("release").join("bench_io.dll"),
        bench_plugin: rel.join("bench_srs_plugin.dll"),
        srs_exe: root.join("target").join("release").join("srs.exe"),
        inject_exe: sdez.join("inject.exe"),
        mai2hook_dll: sdez.join("mai2hook.dll"),
    };
    for (label, p) in [
        ("bench_game.exe", &paths.bench_game),
        ("bench_io.dll (x64)", &paths.bench_io_x64),
        ("bench_io.dll (x86)", &paths.bench_io_x86),
        ("bench_srs_plugin.dll", &paths.bench_plugin),
        ("srs.exe", &paths.srs_exe),
        ("inject.exe", &paths.inject_exe),
        ("mai2hook.dll", &paths.mai2hook_dll),
    ] {
        if !p.exists() {
            return Err(format!("missing {label} at {}", p.display()));
        }
    }
    Ok(paths)
}

struct Job(HANDLE);
impl Job {
    fn new() -> Result<Self, String> {
        unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return Err(format!("CreateJobObjectW failed: {}", GetLastError()));
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                CloseHandle(h);
                return Err(format!("SetInformationJobObject failed: {}", GetLastError()));
            }
            Ok(Self(h))
        }
    }

    fn assign_pid(&self, pid: u32) -> Result<HANDLE, String> {
        unsafe {
            let proc = OpenProcess(PROCESS_ALL_ACCESS, 0, pid);
            if proc.is_null() {
                return Err(format!("OpenProcess({pid}) failed: {}", GetLastError()));
            }
            if AssignProcessToJobObject(self.0, proc) == 0 {
                let err = GetLastError();
                CloseHandle(proc);
                return Err(format!("AssignProcessToJobObject failed: {err}"));
            }
            Ok(proc)
        }
    }

    fn cpu_time_ms(&self) -> f64 {
        unsafe {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let ok = QueryInformationJobObject(
                self.0,
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            );
            if ok == 0 {
                return 0.0;
            }
            (info.TotalUserTime + info.TotalKernelTime) as f64 / 10_000.0
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[derive(Clone)]
struct Scenario {
    name: &'static str,
    profile: &'static str,
    kind: ScenarioKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScenarioKind {
    SegatoolsMai2,
    SrsMai2Legacy,
    SrsMai2Native,
    SrsMai2FastRead,
    SrsChusanLegacyX86,
    SrsChusanNative,
}

struct RunResult {
    name: &'static str,
    profile: &'static str,
    wall_ms: f64,
    cpu_ms: f64,
    cpu_pct: f64,
    metrics: BTreeMap<String, String>,
}

impl RunResult {
    fn stat(&self, key: &str) -> Option<Stats> {
        self.metrics.get(key).and_then(|v| Stats::parse(v))
    }
    fn num(&self, key: &str) -> String {
        self.metrics.get(key).cloned().unwrap_or_else(|| "-".into())
    }
}

fn segatools_ini() -> &'static str {
    r#"[vfs]
amfs=amfs
option=option
appdata=appdata

[io4]
enable=1
foreground=0

[button]
enable=1

[led15070]
enable=1
portNo1=21
portNo2=23

[aime]
enable=1
portNo=1

[vfd]
enable=0

[dns]
enable=0

[netenv]
enable=0

[keychip]
enable=0

[pcbid]
enable=0

[system]
enable=0

[unity]
enable=0

[touch]
p1Enable=0
p2Enable=0

[mai2io]
path=bench_io.dll

[aimeio]
path=bench_io.dll
"#
}

fn srs_toml(kind: ScenarioKind) -> String {
    match kind {
        ScenarioKind::SrsMai2Legacy | ScenarioKind::SrsMai2Native => r#"[srs.platform]
game_id = "SDEZ"
platform_id = "ACA1"

[vfs]
enable = false

[display]
enable = false

[auto]
enable = false

[launch]
game_new_console = false

[keyboard.mai2]
enable = false

[emulate.nfc.card_file]
enable = false
"#
        .into(),
        ScenarioKind::SrsMai2FastRead => r#"[srs.platform]
game_id = "SDEZ"
platform_id = "ACA1"

[vfs]
enable = false

[display]
enable = false

[auto]
enable = false

[launch]
game_new_console = false

[mux.nfc]
fast_read = true

[keyboard.mai2]
enable = false

[emulate.nfc.card_file]
enable = false
"#
        .into(),
        ScenarioKind::SrsChusanLegacyX86 | ScenarioKind::SrsChusanNative => r#"[srs.platform]
game_id = "SDHD"
platform_id = "ACA2"

[vfs]
enable = false

[display]
enable = false

[auto]
enable = false

[launch]
game_new_console = false

[devices.nfc]
enable = false

[keyboard.chusan]
enable = false

[emulate.nfc.card_file]
enable = false

[game.chusan]
cabinet = "sp"
"#
        .into(),
        ScenarioKind::SegatoolsMai2 => unreachable!(),
    }
}

/// What every scenario runs with: `IOBENCH_LOAD=<n>` busy threads in the game process (`cores`
/// for one per logical processor), `IOBENCH_LONG=<k>` times the trials of the latency
/// measurements.
#[derive(Clone, Copy)]
struct Options {
    load: usize,
    scale: u32,
    /// `IOBENCH_IO_PRIORITY=normal` runs the bench's I/O threads at normal priority.
    normal_io: bool,
}

impl Options {
    fn from_env() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let load = match std::env::var("IOBENCH_LOAD").unwrap_or_default().trim() {
            "" => 0,
            "cores" => cores,
            n => n.parse().unwrap_or_else(|_| panic!("IOBENCH_LOAD: '{n}' is no number")),
        };
        let scale = match std::env::var("IOBENCH_LONG").unwrap_or_default().trim() {
            "" => 1,
            k => k.parse::<u32>().unwrap_or_else(|_| panic!("IOBENCH_LONG: '{k}' is no number")),
        };
        let normal_io = std::env::var("IOBENCH_IO_PRIORITY").is_ok_and(|p| p.trim() == "normal");
        Self { load, scale: scale.max(1), normal_io }
    }

    fn game_args(&self) -> [String; 6] {
        [
            "--load".into(),
            self.load.to_string(),
            "--scale".into(),
            self.scale.to_string(),
            "--io-priority".into(),
            if self.normal_io { "normal" } else { "highest" }.into(),
        ]
    }
}

fn run_scenario(
    paths: &Paths,
    sc: &Scenario,
    run_idx: usize,
    opts: Options,
) -> Result<RunResult, String> {
    let run_dir = paths.target_dir.join("run").join(sc.name);
    if run_dir.exists() {
        fs::remove_dir_all(&run_dir).map_err(|e| format!("clean {}: {e}", run_dir.display()))?;
    }
    fs::create_dir_all(&run_dir).map_err(|e| e.to_string())?;

    let shm_name = format!(r"Local\srs_iobench_{}_{}", std::process::id(), run_idx);
    let _shm = ShmHandle::create(&shm_name)?;
    let _ev_io4 = NamedEvent::create(&shm_name, "io4")?;
    let _ev_nfc = NamedEvent::create(&shm_name, "nfc")?;
    let _ev_slider = NamedEvent::create(&shm_name, "slider")?;

    let out_file = run_dir.join("metrics.txt");
    let job = Job::new()?;

    let mut cmd = if sc.kind == ScenarioKind::SegatoolsMai2 {
        fs::create_dir_all(run_dir.join("amfs")).map_err(|e| e.to_string())?;
        fs::create_dir_all(run_dir.join("option")).map_err(|e| e.to_string())?;
        fs::create_dir_all(run_dir.join("appdata")).map_err(|e| e.to_string())?;
        fs::create_dir_all(run_dir.join("DEVICE")).map_err(|e| e.to_string())?;
        fs::copy(&paths.inject_exe, run_dir.join("inject.exe")).map_err(|e| e.to_string())?;
        fs::copy(&paths.mai2hook_dll, run_dir.join("mai2hook.dll")).map_err(|e| e.to_string())?;
        fs::copy(&paths.bench_io_x64, run_dir.join("bench_io.dll")).map_err(|e| e.to_string())?;
        fs::copy(&paths.bench_game, run_dir.join("bench_game.exe")).map_err(|e| e.to_string())?;
        fs::write(run_dir.join("segatools.ini"), segatools_ini()).map_err(|e| e.to_string())?;

        let mut c = Command::new(run_dir.join("inject.exe"));
        c.args(["-w", "-k", "mai2hook.dll", "bench_game.exe", "--profile", sc.profile, "--out"])
            .arg(&out_file)
            .args(opts.game_args());
        c
    } else {
        let plugins_dir = run_dir.join("srs_plugins");
        fs::create_dir_all(&plugins_dir).map_err(|e| e.to_string())?;
        match sc.kind {
            ScenarioKind::SrsMai2Legacy => {
                fs::copy(&paths.bench_io_x64, plugins_dir.join("bench_io.dll"))
                    .map_err(|e| e.to_string())?;
            }
            ScenarioKind::SrsChusanLegacyX86 => {
                fs::copy(&paths.bench_io_x86, plugins_dir.join("bench_io.dll"))
                    .map_err(|e| e.to_string())?;
            }
            ScenarioKind::SrsMai2Native
            | ScenarioKind::SrsMai2FastRead
            | ScenarioKind::SrsChusanNative => {
                fs::copy(&paths.bench_plugin, plugins_dir.join("bench_srs_plugin.dll"))
                    .map_err(|e| e.to_string())?;
            }
            ScenarioKind::SegatoolsMai2 => unreachable!(),
        }
        let toml_path = run_dir.join("srs.toml");
        let extra = std::env::var("IOBENCH_SRS_EXTRA").unwrap_or_default().replace("\\n", "\n");
        fs::write(&toml_path, srs_toml(sc.kind) + "\n" + &extra).map_err(|e| e.to_string())?;

        let mut c = Command::new(&paths.srs_exe);
        c.env("SRS_UPDATE", "0")
            .env("SRS_CONFIG", &toml_path)
            .env("SRS_PLUGINS", &plugins_dir)
            .arg(&paths.bench_game)
            .args(["--profile", sc.profile, "--out"])
            .arg(&out_file)
            .args(opts.game_args());
        c
    };

    cmd.current_dir(&run_dir)
        .env(SHM_ENV, &shm_name)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let t0 = Instant::now();
    let child = cmd.spawn().map_err(|e| format!("spawn {}: {e}", sc.name))?;
    let pid = child.id();
    let hproc = job.assign_pid(pid)?;

    // Ensure child output is drained concurrently so pipes don't block
    let out_wait = std::thread::spawn(move || child.wait_with_output());
    let timeout_s = 60 * opts.scale;
    let wait_res = unsafe { WaitForSingleObject(hproc, timeout_s * 1000) };
    if wait_res == WAIT_TIMEOUT {
        unsafe { TerminateProcess(hproc, 1) };
        unsafe { CloseHandle(hproc) };
        let output = out_wait.join().ok().and_then(|r| r.ok());
        let log_tail = fs::read_to_string(run_dir.join("srs.log")).unwrap_or_default();
        return Err(format!(
            "scenario '{}' timed out after {timeout_s}s.\nsrs.log:\n{}\nstderr:\n{}",
            sc.name,
            log_tail,
            output.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default()
        ));
    }
    unsafe { CloseHandle(hproc) };
    if wait_res != WAIT_OBJECT_0 {
        return Err(format!("WaitForSingleObject failed for {}", sc.name));
    }
    let output = out_wait
        .join()
        .map_err(|_| "output reader panicked".to_string())?
        .map_err(|e| format!("wait_with_output: {e}"))?;
    let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cpu_ms = job.cpu_time_ms();

    if !output.status.success() || !out_file.exists() {
        let log_tail = fs::read_to_string(run_dir.join("srs.log")).unwrap_or_default();
        return Err(format!(
            "scenario '{}' failed (status={:?}):\nstdout:\n{}\nstderr:\n{}\nsrs.log:\n{}",
            sc.name,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            log_tail,
        ));
    }

    let raw = fs::read_to_string(&out_file).map_err(|e| e.to_string())?;
    let mut metrics = BTreeMap::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once('=') {
            metrics.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    // What srs (or segatools) and the bench use, without the busy threads of `--load`.
    let load_cpu_ms: f64 = metrics.get("load_cpu_ms").and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let cpu_ms = (cpu_ms - load_cpu_ms).max(0.0);
    let cpu_pct = if wall_ms > 0.0 { cpu_ms * 100.0 / wall_ms } else { 0.0 };

    Ok(RunResult { name: sc.name, profile: sc.profile, wall_ms, cpu_ms, cpu_pct, metrics })
}

fn fmt_us_stat(st: Option<Stats>) -> String {
    match st {
        Some(s) => format!(
            "{:.1} / {:.1} / {:.1} / {:.1}",
            s.p50 / 1000.0,
            s.p95 / 1000.0,
            s.p99 / 1000.0,
            s.max / 1000.0
        ),
        None => "-".into(),
    }
}

fn fmt_exact_us(st: Option<Stats>) -> String {
    match st {
        Some(s) => format!("{:.1} / {:.1} / {:.1} us", s.p50, s.p95, s.max),
        None => "-".into(),
    }
}

fn format_report(results: &[RunResult]) -> String {
    let mut out = String::new();
    out.push_str("=== I/O Benchmark Summary ===\n\n");

    out.push_str("[Timer Resolution & Resource Usage]\n");
    out.push_str(&format!(
        "{:<24} {:>10} {:>14} {:>10} {:>10} {:>8}\n",
        "Scenario", "GameSleep1", "BackendSleep1", "Wall(ms)", "CPU(ms)", "CPU%"
    ));
    for r in results {
        out.push_str(&format!(
            "{:<24} {:>8}us {:>12}us {:>10.1} {:>10.1} {:>7.2}%\n",
            r.name,
            r.num("game_sleep_1ms_us"),
            r.num("backend_sleep_1ms_us"),
            r.wall_ms,
            r.cpu_ms,
            r.cpu_pct
        ));
    }

    let mai2: Vec<_> = results.iter().filter(|r| r.profile == "mai2").collect();
    if !mai2.is_empty() {
        out.push_str("\n[maimai DX (SDEZ) Latency: P50 / P95 / P99 / Max (ms)]\n");
        out.push_str(&format!(
            "{:<20} {:<26} {:<16} {:<26} {:<24} {:<18}\n",
            "Scenario", "IO4_E2E(ms)", "IO4_Hz/PollHz", "LED_E2E(ms)", "NFC_Tx(ms)", "NFC_Tap(ms)"
        ));
        for r in &mai2 {
            let io4_hz = format!("{}/{}", r.num("io4_report_hz"), r.num("io4_backend_poll_hz"));
            out.push_str(&format!(
                "{:<20} {:<26} {:<16} {:<26} {:<24} {:<18}\n",
                r.name,
                fmt_us_stat(r.stat("io4_e2e_us")),
                io4_hz,
                fmt_us_stat(r.stat("led_e2e_us")),
                fmt_us_stat(r.stat("nfc_tx_us")),
                fmt_us_stat(r.stat("nfc_tap_ms").map(|mut s| {
                    // already in ms
                    s.p50 *= 1000.0;
                    s.p95 *= 1000.0;
                    s.p99 *= 1000.0;
                    s.max *= 1000.0;
                    s
                }))
            ));
        }

        out.push_str("\n[maimai DX Syscall RTT (us): P50 / P95 / Max]\n");
        out.push_str(&format!(
            "{:<20} {:<22} {:<22} {:<22} {:<10}\n",
            "Scenario", "HID_Read_RTT", "LED15070_0xF1_RTT", "NFC_0x30_RTT", "LED_Deliv"
        ));
        for r in &mai2 {
            let deliv = format!("{}/{}", r.num("led_delivered"), r.num("led_sent"));
            out.push_str(&format!(
                "{:<20} {:<22} {:<22} {:<22} {:<10}\n",
                r.name,
                fmt_exact_us(r.stat("io4_read_rtt_us")),
                fmt_exact_us(r.stat("led_cmd_rtt_us")),
                fmt_exact_us(r.stat("nfc_cmd_rtt_us")),
                deliv
            ));
        }
    }

    let chusan: Vec<_> = results.iter().filter(|r| r.profile == "chusan").collect();
    if !chusan.is_empty() {
        out.push_str("\n[CHUNITHM (SDHD) Latency: P50 / P95 / P99 / Max (ms)]\n");
        out.push_str(&format!(
            "{:<24} {:<26} {:<26} {:<26} {:<10}\n",
            "Scenario", "IO4_IR_E2E(ms)", "Slider_E2E(ms)", "SliderLED_E2E(ms)", "LED_Deliv"
        ));
        for r in &chusan {
            let deliv = format!("{}/{}", r.num("led_delivered"), r.num("led_sent"));
            out.push_str(&format!(
                "{:<24} {:<26} {:<26} {:<26} {:<10}\n",
                r.name,
                fmt_us_stat(r.stat("io4_e2e_us")),
                fmt_us_stat(r.stat("slider_e2e_us")),
                fmt_us_stat(r.stat("led_e2e_us")),
                deliv
            ));
        }
        out.push_str("\n[CHUNITHM Syscall RTT (us) & Hz]\n");
        out.push_str(&format!(
            "{:<24} {:<22} {:<22} {:<12} {:<12}\n",
            "Scenario", "HID_Read_RTT", "Slider_Read_RTT", "Slider_Hz", "LED_Write_us"
        ));
        for r in &chusan {
            out.push_str(&format!(
                "{:<24} {:<22} {:<22} {:<12} {:<12}\n",
                r.name,
                fmt_exact_us(r.stat("io4_read_rtt_us")),
                fmt_exact_us(r.stat("slider_read_rtt_us")),
                r.num("slider_report_hz"),
                r.stat("led_write_us").map_or("-".into(), |s| format!("{:.1}us", s.p50))
            ));
        }
    }

    out.push_str("\n[IO4 Accuracy & Async Readiness: 4ms Pulse, Chord Tearing, amdaemon Non-Blocking, Unthrottled RTT]\n");
    out.push_str(&format!(
        "{:<24} {:<10} {:<10} {:<18} {:<11} {:<24} {:<12}\n",
        "Scenario", "Pulse4ms", "ChordTorn", "ChordSkew(us)", "AmdReady", "Unthrottled_RTT(us)", "UnthrottledHz"
    ));
    for r in results {
        let pulse = format!("{}/{}", r.num("io4_pulse_detected"), r.num("io4_pulse_sent"));
        let torn = format!("{}/{}", r.num("io4_chord_torn"), r.num("io4_chord_trials"));
        let skew = r
            .stat("io4_chord_skew_us")
            .map_or("-".into(), |s| format!("{:.0} / {:.0} / {:.0}", s.p50, s.p95, s.max));
        let amd = format!("{}/{}", r.num("amdaemon_ready"), r.num("amdaemon_total"));
        out.push_str(&format!(
            "{:<24} {:<10} {:<10} {:<18} {:<11} {:<24} {:<12}\n",
            r.name,
            pulse,
            torn,
            skew,
            amd,
            fmt_exact_us(r.stat("unthrottled_hid_rtt_us")),
            r.num("unthrottled_hid_hz"),
        ));
    }

    if !mai2.is_empty() {
        out.push_str("\n[maimai DX Concurrent Cabinet Load (IO4 + 125Hz LED + 250Hz NFC)]\n");
        out.push_str(&format!(
            "{:<20} {:<26} {:<24} {:<10} {:<10}\n",
            "Scenario", "Conc_IO4_E2E(ms)", "Conc_HID_RTT(us)", "LED_Sent", "NFC_Cmds"
        ));
        for r in &mai2 {
            out.push_str(&format!(
                "{:<20} {:<26} {:<24} {:<10} {:<10}\n",
                r.name,
                fmt_us_stat(r.stat("conc_io4_e2e_us")),
                fmt_exact_us(r.stat("conc_io4_read_rtt_us")),
                r.num("conc_led_frames"),
                r.num("conc_nfc_cmds"),
            ));
        }
    }

    out.push_str("\n[Tails (us): P50 / P99 / P99.9 / Max (count)]\n");
    out.push_str(&format!(
        "{:<24} {:<14} {:<36} {:<36}\n",
        "Scenario", "Metric", "", ""
    ));
    for r in results {
        for key in [
            "io4_e2e_us",
            "io4_read_rtt_us",
            "conc_io4_read_rtt_us",
            "slider_e2e_us",
            "slider_interval_us",
            "led_write_us",
            "led_write_pcore_us",
            "led_write_ecore_us",
        ] {
            if let Some(st) = r.stat(key) {
                out.push_str(&format!(
                    "{:<24} {:<22} {:.1} / {:.1} / {:.1} / {:.1} ({})\n",
                    r.name,
                    key.trim_end_matches("_us"),
                    st.p50,
                    st.p99,
                    st.p999,
                    st.max,
                    st.count
                ));
            }
        }
        if let Some(hz) = r.metrics.get("slider_report_hz") {
            out.push_str(&format!("{:<24} {:<22} {hz}\n", r.name, "slider_report_hz"));
        }
        if let Some(cpu) = r.metrics.get("slider_reader_cpu_pct") {
            out.push_str(&format!("{:<24} {:<22} {cpu} %\n", r.name, "slider_reader_cpu"));
        }
        out.push_str(&format!(
            "{:<24} {:<22} {:.0} ms in {:.0} ms ({:.1} %)\n",
            r.name, "cpu_without_load", r.cpu_ms, r.wall_ms, r.cpu_pct
        ));
        if let Some(game) = r.metrics.get("game_cpu_ms").and_then(|v| v.parse::<f64>().ok()) {
            // srs.exe and its DLL host, or segatools' inject.exe: what is not the game process.
            let outside = (r.cpu_ms - game).max(0.0);
            out.push_str(&format!(
                "{:<24} {:<22} {:.0} ms ({:.1} %)\n",
                r.name,
                "cpu_outside_game",
                outside,
                outside * 100.0 / r.wall_ms
            ));
        }
    }

    out.push_str("\n[Raw Metrics]\n");
    for r in results {
        out.push_str(&format!("--- {} (wall={:.1}ms, cpu={:.1}ms) ---\n", r.name, r.wall_ms, r.cpu_ms));
        for (k, v) in &r.metrics {
            out.push_str(&format!("  {k}={v}\n"));
        }
    }

    out
}

fn main() {
    let paths = match resolve_paths() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("iobench setup error: {e}");
            std::process::exit(1);
        }
    };

    let scenarios = [
        Scenario { name: "segatools-mai2", profile: "mai2", kind: ScenarioKind::SegatoolsMai2 },
        Scenario { name: "srs-mai2-legacy", profile: "mai2", kind: ScenarioKind::SrsMai2Legacy },
        Scenario { name: "srs-mai2-native", profile: "mai2", kind: ScenarioKind::SrsMai2Native },
        Scenario { name: "srs-mai2-fastread", profile: "mai2", kind: ScenarioKind::SrsMai2FastRead },
        Scenario {
            name: "srs-chusan-legacy-x86",
            profile: "chusan",
            kind: ScenarioKind::SrsChusanLegacyX86,
        },
        Scenario { name: "srs-chusan-native", profile: "chusan", kind: ScenarioKind::SrsChusanNative },
    ];

    // `IOBENCH_ONLY=srs-chusan-native,srs-mai2-native` runs only those scenarios.
    let only = std::env::var("IOBENCH_ONLY").unwrap_or_default();
    let opts = Options::from_env();
    eprintln!(
        "load: {} busy threads in the game process, trials x{}, bench I/O threads at {} priority",
        opts.load,
        opts.scale,
        if opts.normal_io { "normal" } else { "highest" }
    );
    let wanted = |name: &str| only.is_empty() || only.split(',').any(|n| n.trim() == name);
    let mut results = Vec::new();
    for (idx, sc) in scenarios.iter().enumerate().filter(|(_, sc)| wanted(sc.name)) {
        eprintln!("[{}/{}] Running {}...", idx + 1, scenarios.len(), sc.name);
        match run_scenario(&paths, sc, idx + 1, opts) {
            Ok(res) => {
                eprintln!(
                    "  done in {:.1} ms (CPU {:.1} ms, {:.2}%)",
                    res.wall_ms, res.cpu_ms, res.cpu_pct
                );
                results.push(res);
            }
            Err(e) => {
                eprintln!("  FAILED: {e}");
                std::process::exit(1);
            }
        }
        // Small pause between runs to let OS clean up phantom devices/pipes cleanly
        std::thread::sleep(Duration::from_millis(150));
    }

    let mut report = format!(
        "load={} busy threads (normal/above-normal), trials x{}, bench I/O threads at {} priority\n",
        opts.load,
        opts.scale,
        if opts.normal_io { "normal" } else { "highest" }
    );
    report.push_str(&format_report(&results));
    println!("\n{report}");
    let report_path = paths.target_dir.join("latest_report.txt");
    if let Err(e) = fs::write(&report_path, &report) {
        eprintln!("warning: cannot write {}: {e}", report_path.display());
    } else {
        eprintln!("Saved report to {}", report_path.display());
    }
}
