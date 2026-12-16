//! Turns `aimeio` / `mai2io` / `mu3io` / `chuniio` DLLs of segatools into plugins. A DLL that also
//! is a real plugin never gets here, so it can support both srs and segatools. Every symbol is
//! optional.
//!
//! x86 DLLs, such as most of those for CHUNITHM, run in a process of their own (see `dllhost`), as
//! srs.exe is x64; the parts here do not know the difference.
//!
//! A DLL is set up for everything it does, whatever the game, as one part of it may need another:
//! the aimeio of MU3Input only reads cards once its mu3io has been set up.

mod aime;
mod chuni;
mod mai2;
mod mu3;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dllhost::{Arg, Dll, Handler};
use srs_plugin::plugin::register as register_plugin;
use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::{Ctx, Error, Plugin, Registrar, Result, Stop, Update};
use winhook::pe::Arch;

use crate::exports::{self, Dll as ExportedDll};

/// The kinds of DLL: what to look for, and who handles them. Cards come last, as they may depend
/// on the others.
const KINDS: [(&str, fn(Io, Ctx) -> Result<()>, &str); 4] = [
    ("mai2_io_", mai2::attach, "mai2_io_poll"),
    ("mu3_io_", mu3::attach, "mu3_io_poll"),
    ("chuni_io_", chuni::attach, "chuni_io_jvs_poll"),
    ("aime_io_", aime::attach, "aime_io_nfc_poll"),
];

/// Strips trailing architecture tags (e.g. `_x86`, `_x64`, `-32`, `-64`) from a lowercased file
/// stem, returning `(base, Some(is_x64))` or `(stem_lower, None)`.
fn strip_arch_suffix(stem_lower: &str) -> (&str, Option<bool>) {
    const X86_SUFFIXES: &[&str] =
        &["_win32", "-win32", ".win32", "_x86", "-x86", ".x86", "_32", "-32", ".32", "x86", "32"];
    const X64_SUFFIXES: &[&str] =
        &["_win64", "-win64", ".win64", "_x64", "-x64", ".x64", "_64", "-64", ".64", "x64", "64"];
    for suffix in X86_SUFFIXES {
        if let Some(base) = stem_lower.strip_suffix(suffix) {
            return (base, Some(false));
        }
    }
    for suffix in X64_SUFFIXES {
        if let Some(base) = stem_lower.strip_suffix(suffix) {
            return (base, Some(true));
        }
    }
    (stem_lower, None)
}

fn find_native_twin_with(
    path: &Path,
    markers: &[&str],
    siblings: impl IntoIterator<Item = PathBuf>,
    mut inspect_dll: impl FnMut(&Path) -> ExportedDll,
) -> Option<String> {
    let my_stem = path.file_stem()?.to_string_lossy().to_ascii_lowercase();
    let (my_base, my_hint) = strip_arch_suffix(&my_stem);
    if my_base.is_empty() {
        return None;
    }
    for sib in siblings {
        if sib == path || !sib.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll")) {
            continue;
        }
        let sib_stem = sib.file_stem()?.to_string_lossy().to_ascii_lowercase();
        let (sib_base, sib_hint) = strip_arch_suffix(&sib_stem);
        if sib_base != my_base || sib_hint == Some(false) {
            continue;
        }
        if !(my_hint == Some(false) || sib_hint == Some(true)) {
            continue;
        }
        let ExportedDll::Exports { names, native: true } = inspect_dll(&sib) else {
            continue;
        };
        if markers.iter().all(|m| names.iter().any(|n| n == m)) {
            return sib.file_name().map(|n| n.to_string_lossy().into_owned());
        }
    }
    None
}

fn find_native_twin(path: &Path, markers: &[&str]) -> Option<String> {
    if Arch::of_dll(path) != Some(Arch::X86) {
        return None;
    }
    let parent = path.parent()?;
    let mut siblings: Vec<PathBuf> = std::fs::read_dir(parent)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.is_file())
        .collect();
    siblings.sort_by_key(|p| p.to_string_lossy().to_ascii_lowercase());
    find_native_twin_with(path, markers, siblings, |p| {
        std::fs::read(p).map_or(ExportedDll::Invalid, |bytes| exports::inspect(&bytes))
    })
}

const DEFAULT_POLL_RATE_HZ: i64 = 1000;
const MIN_POLL_RATE_HZ: i64 = 60;
const MAX_POLL_RATE_HZ: i64 = 4000;

/// `[legacy]`: settings shared by polled segatools IO DLLs.
pub struct LegacySettings {
    poll_rate_hz: i64,
}

impl LegacySettings {
    fn interval_us(&self) -> u64 {
        let hz = self.poll_rate_hz.clamp(MIN_POLL_RATE_HZ, MAX_POLL_RATE_HZ) as u64;
        (1_000_000 / hz).max(1)
    }
}

impl Config for LegacySettings {
    fn describe() -> Vec<Setting> {
        vec![
            Setting::section("")
                .text(
                    "en",
                    "Legacy IO",
                    "Segatools IO DLLs (mai2io, mu3io, chuniio, aimeio).",
                )
                .text("zh", "旧版 IO", "segatools IO DLL（mai2io、mu3io、chuniio、aimeio）。")
                .text(
                    "ja",
                    "レガシー IO",
                    "segatools IO DLL（mai2io、mu3io、chuniio、aimeio）。",
                ),
            Setting {
                range: (MIN_POLL_RATE_HZ, MAX_POLL_RATE_HZ),
                ..Setting::new("poll_rate_hz", Some(DEFAULT_POLL_RATE_HZ))
            }
            .text(
                    "en",
                    "Poll rate (Hz)",
                    "How often polled legacy IO DLLs are read (default 1000 Hz = 1 ms interval).\nLegacy DLLs only expose poll functions, so higher rates reduce input latency at the cost of higher CPU and dllhost IPC overhead; lower rates save CPU while adding up to one period of sampling delay.",
                )
                .text(
                    "zh",
                    "轮询频率 (Hz)",
                    "轮询旧版 IO DLL 的频率（默认 1000 Hz = 1 ms 间隔）。\n旧版 DLL 只提供轮询接口：提高频率可降低输入延迟，但会增加 CPU 与 dllhost IPC 开销；降低频率可节省资源，但会增加最多一个周期的采样延迟。",
                )
                .text(
                    "ja",
                    "ポーリングレート (Hz)",
                    "旧来のポーリング型 IO DLL を読み取る頻度（既定 1000 Hz = 1 ms 間隔）。\n旧型 DLL はポーリング API のみのため、高い値ほど入力遅延は減りますが CPU と dllhost IPC の負荷が増え、低い値では負荷を抑える代わりに最大 1 周期分の遅延が増えます。",
                ),
        ]
    }

    fn read(settings: &Settings) -> Self {
        let poll_rate_hz = settings
            .get::<i64>("poll_rate_hz")
            .unwrap_or(DEFAULT_POLL_RATE_HZ)
            .clamp(MIN_POLL_RATE_HZ, MAX_POLL_RATE_HZ);
        Self { poll_rate_hz }
    }
}

pub struct Legacy {
    poll_us: Arc<AtomicU64>,
}

impl Plugin for Legacy {
    const NAME: &'static str = "legacy";
    const RESIDENT: bool = true;
    type Config = LegacySettings;
    type Uses = ();

    fn start(ctx: Ctx, config: LegacySettings, (): ()) -> Result<Self> {
        let poll_us = Arc::new(AtomicU64::new(config.interval_us()));
        let loader_ctx = ctx;
        let loader_poll_us = Arc::clone(&poll_us);
        ctx.add_loader(move |file, reg| {
            let kinds: Vec<_> =
                KINDS.iter().filter(|(.., marker)| file.has_export(marker)).collect();
            if kinds.is_empty() {
                return false;
            }
            let markers: Vec<&str> = kinds.iter().map(|(.., marker)| *marker).collect();
            if let Some(twin) = find_native_twin(file.path(), &markers) {
                let name = file.path().file_name().unwrap_or_default().to_string_lossy();
                loader_ctx.log(format!(
                    "skipping {name}: native x64 sibling {twin} provides the same IO"
                ));
                return true;
            }
            reg.name(file.stem()).resident();
            let (path, exports) = (file.path().to_path_buf(), file.exports());
            let dll_poll_us = Arc::clone(&loader_poll_us);
            reg.on_init(move |ctx| {
                let hook = crate::core::x86_hook();
                let dll = dllhost::open(&path, exports.clone(), hook.as_deref()).map_err(Error)?;
                // A DLL may implement several, and only some of them may work here.
                let results: Vec<_> = kinds
                    .iter()
                    .map(|(prefix, attach, _)| {
                        let io = Io { dll: dll.clone(), prefix, poll_us: Arc::clone(&dll_poll_us) };
                        attach(io, ctx)
                    })
                    .collect();
                let works = results.iter().any(Result::is_ok);
                for result in results {
                    match result {
                        Err(Error(why)) if works => ctx.log(why),
                        other => other?,
                    }
                }
                Ok(())
            });
            true
        })?;
        Ok(Self { poll_us })
    }

    fn update(&mut self, _ctx: Ctx, config: LegacySettings) -> Result<Update> {
        self.poll_us.store(config.interval_us(), Ordering::Release);
        Ok(Update::Applied)
    }
}

pub fn register(reg: &mut Registrar<'_>) {
    register_plugin::<Legacy>(reg);
}

/// The functions of one kind of a DLL, such as those starting with `aime_io_`.
#[derive(Clone)]
pub struct Io {
    dll: Arc<dyn Dll>,
    prefix: &'static str,
    poll_us: Arc<AtomicU64>,
}

impl Io {
    /// Runs `body` at the configured `[legacy].poll_rate_hz`, adapting immediately on live config changes.
    pub fn poll_loop(&self, stop: Stop, mut body: impl FnMut()) {
        let mut us = self.poll_us.load(Ordering::Acquire).max(1);
        let mut tick = stop.every(Duration::from_micros(us));
        while tick.wait() {
            let next_us = self.poll_us.load(Ordering::Acquire).max(1);
            if next_us != us {
                us = next_us;
                tick = stop.every(Duration::from_micros(us));
            }
            body();
        }
    }
    fn name(&self, function: &str) -> String {
        format!("{}{function}", self.prefix)
    }

    pub fn has(&self, function: &str) -> bool {
        self.dll.has(&self.name(function))
    }

    /// What it returns, `None` if there is no such function.
    pub fn call(&self, function: &str, args: &mut [Arg<'_>]) -> Option<u32> {
        self.dll.call(&self.name(function), args)
    }

    /// For functions that return an `HRESULT`.
    pub fn hr(&self, function: &str, args: &mut [Arg<'_>]) -> Option<i32> {
        self.call(function, args).map(|value| value as i32)
    }

    /// What `Arg::Callback` delivers.
    pub fn on_callback(&self, handler: Handler) {
        self.dll.on_callback(handler);
    }

    /// Checks for `<marker>`, asks for the API version and calls `init`, as segatools does before
    /// anything else: some DLLs set up their logging in there. Returns the API version (`0x0100`
    /// if `get_api_version` is absent, matching segatools).
    pub fn start(&self, marker: &str, init: &str) -> Result<u16> {
        let api = self.prefix.trim_end_matches('_').replace('_', "");
        if !self.has(marker) {
            return Err(Error(format!("{} is missing", self.name(marker))));
        }
        let version = match self.call("get_api_version", &mut []) {
            Some(v) => match v as u16 {
                version @ 0..0x0200 => version,
                version => {
                    return Err(Error(format!("unsupported {api} API version 0x{version:04x}")))
                }
            },
            None => 0x0100,
        };
        self.init(init)?;
        Ok(version)
    }

    /// Calls a function that sets something up, if there is one.
    pub fn init(&self, function: &str) -> Result<()> {
        match self.hr(function, &mut []) {
            Some(hr) if hr < 0 => {
                Err(Error(format!("{} failed: 0x{:08x}", self.name(function), hr as u32)))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn test_twin(
        target: &str,
        markers: &[&str],
        entries: &[(&str, ExportedDll)],
    ) -> Option<String> {
        let dir = Path::new(r"C:\srs_plugins");
        let target_path = dir.join(target);
        let map: BTreeMap<PathBuf, ExportedDll> = entries
            .iter()
            .map(|(name, dll)| {
                let cloned = match dll {
                    ExportedDll::Invalid => ExportedDll::Invalid,
                    ExportedDll::Exports { names, native } => {
                        ExportedDll::Exports { names: names.clone(), native: *native }
                    }
                };
                (dir.join(name), cloned)
            })
            .collect();
        let siblings: Vec<PathBuf> = map.keys().cloned().collect();
        find_native_twin_with(&target_path, markers, siblings, |p| match map.get(p) {
            Some(ExportedDll::Exports { names, native }) => {
                ExportedDll::Exports { names: names.clone(), native: *native }
            }
            _ => ExportedDll::Invalid,
        })
    }

    fn x64(exports: &[&str]) -> ExportedDll {
        ExportedDll::Exports {
            names: exports.iter().map(|s| (*s).to_string()).collect(),
            native: true,
        }
    }

    fn x86(exports: &[&str]) -> ExportedDll {
        ExportedDll::Exports {
            names: exports.iter().map(|s| (*s).to_string()).collect(),
            native: false,
        }
    }

    #[test]
    fn skips_x86_twin_only_when_native_x64_sibling_covers_all_markers() {
        assert_eq!(
            test_twin(
                "brokenithm_x86.dll",
                &["chuni_io_jvs_poll"],
                &[
                    ("brokenithm_x86.dll", x86(&["chuni_io_jvs_poll"])),
                    ("brokenithm_x64.dll", x64(&["chuni_io_jvs_poll"])),
                ],
            ),
            Some("brokenithm_x64.dll".into())
        );

        assert_eq!(
            test_twin(
                "brokenithm_x86.dll",
                &["chuni_io_jvs_poll"],
                &[("brokenithm_x86.dll", x86(&["chuni_io_jvs_poll"]))],
            ),
            None
        );

        assert_eq!(
            test_twin(
                "brokenithm_x86.dll",
                &["chuni_io_jvs_poll"],
                &[
                    ("brokenithm_x86.dll", x86(&["chuni_io_jvs_poll"])),
                    ("tasoller_plus.dll", x64(&["chuni_io_jvs_poll"])),
                ],
            ),
            None
        );

        assert_eq!(
            test_twin(
                "foo_x86.dll",
                &["chuni_io_jvs_poll", "aime_io_nfc_poll"],
                &[
                    ("foo_x86.dll", x86(&["chuni_io_jvs_poll", "aime_io_nfc_poll"])),
                    ("foo_x64.dll", x64(&["chuni_io_jvs_poll"])),
                ],
            ),
            None
        );

        assert_eq!(
            test_twin(
                "chuniio_32.dll",
                &["chuni_io_jvs_poll"],
                &[
                    ("chuniio_32.dll", x86(&["chuni_io_jvs_poll"])),
                    ("chuniio_64.dll", x64(&["chuni_io_jvs_poll"])),
                ],
            ),
            Some("chuniio_64.dll".into())
        );

        assert_eq!(
            test_twin(
                "foo.dll",
                &["chuni_io_jvs_poll"],
                &[
                    ("foo.dll", x86(&["chuni_io_jvs_poll"])),
                    ("foo_x64.dll", x64(&["chuni_io_jvs_poll"])),
                ],
            ),
            Some("foo_x64.dll".into())
        );

        assert_eq!(
            test_twin(
                "foo_x86.dll",
                &["chuni_io_jvs_poll"],
                &[
                    ("foo_x86.dll", x86(&["chuni_io_jvs_poll"])),
                    ("foo.dll", x64(&["chuni_io_jvs_poll"])),
                ],
            ),
            Some("foo.dll".into())
        );

        // Mislabeled x86 sibling claiming `_x64` must not cause skipping.
        assert_eq!(
            test_twin(
                "foo_x86.dll",
                &["chuni_io_jvs_poll"],
                &[
                    ("foo_x86.dll", x86(&["chuni_io_jvs_poll"])),
                    ("foo_x64.dll", x86(&["chuni_io_jvs_poll"])),
                ],
            ),
            None
        );
    }

    #[test]
    fn legacy_poll_rate_defaults_clamps_and_live_updates() {
        assert_eq!(LegacySettings { poll_rate_hz: DEFAULT_POLL_RATE_HZ }.interval_us(), 1000);
        assert_eq!(LegacySettings { poll_rate_hz: 99999 }.interval_us(), 250);
        assert_eq!(LegacySettings { poll_rate_hz: 5 }.interval_us(), 16_666);

        let doc = Arc::new(winhook::toml::TomlDoc::parse("[legacy]\npoll_rate_hz = 2000\n"));
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let context: &'static crate::host::Context =
            Box::leak(Box::new(crate::host::Context::new(bus, doc, "SDEZ")));
        let mut spec = crate::loader::collect_builtin(bus::PluginOrder::builtin(10, 0), register);
        spec.name = "legacy".into();
        let captured: Arc<std::sync::Mutex<Option<u64>>> = Arc::default();
        let slot = Arc::clone(&captured);
        extern "C" fn capture_init(
            data: *mut std::ffi::c_void,
            ctx: *mut srs_plugin::abi::Handle,
        ) -> srs_plugin::abi::HResult {
            unsafe {
                let slot = &*(data as *const Arc<std::sync::Mutex<Option<u64>>>);
                let slot = Arc::clone(slot);
                srs_plugin::run_init(ctx, move |ctx| {
                    let cfg = LegacySettings::read(&ctx.settings());
                    *slot.lock().unwrap() = Some(cfg.interval_us());
                    Ok(())
                })
            }
        }
        let user_data = Box::into_raw(Box::new(slot));
        spec.init = capture_init;
        spec.init_data = crate::host::UserData(user_data.cast());
        context.instances.add([spec]);
        context.instances.configure_quietly(context);
        context.instances.settle(context);
        assert_eq!(*captured.lock().unwrap(), Some(500));
        context.instances.stop_all(context);
        unsafe { drop(Box::from_raw(user_data)) };
    }
}
