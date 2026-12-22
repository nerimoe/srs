//! Built-in `keyboard` plugin: maps keyboard keys (and mouse movement for axis controls) onto
//! any member in the bus [`Graph`](srs_plugin::graph::Graph).
//!
//! Configuration lives in `[keyboard]`:
//! - `enable = true`
//! - `<service>.<member> = "<key>"` (or `"Mouse"` for `Axis`, `""` to disable), e.g.
//!   `mai2.p1_button1 = "W"`, `io4.switch.0.2 = "Space"`, `chusan.slider.1.up = "S"`,
//!   `nfc.scan = "Enter"` (TOML `[keyboard.mai2]\np1_button1 = "W"` flattens identically).
//!
//! Default presets cover all built-in game services (`mai2`, `mu3`, `chusan`, `chuni`) and
//! `nfc.scan`. Hardware services (`io4`, `slider`) never get default bindings.
//!
//! Input delivery uses low-level Windows hooks (`WH_KEYBOARD_LL`, plus `WH_MOUSE_LL` when a
//! `Mouse` axis is bound) on a dedicated message-loop thread so key presses reach the bus
//! immediately instead of on a 1 ms poll; if hook installation fails, UIPI hides foreground
//! input, or cross-checking detects missed events, it logs why and falls back to 1 ms polling.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, FALSE, HANDLE, HWND, LPARAM, LRESULT, POINT,
    TRUE, WAIT_FAILED, WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
    ResetEvent, SetEvent, INFINITE, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    GetWindowThreadProcessId, MsgWaitForMultipleObjectsEx, PeekMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
    MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, SM_CXSCREEN, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_KEYDOWN, WM_KEYUP, WM_MOUSEMOVE, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use srs_plugin::abi::VALUE_STR;
use srs_plugin::control::ControlKind;
use srs_plugin::graph::{MemberInfo, MemberKind};
use srs_plugin::plugin::register;
use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::web::{Http, Page, Place, WebUi};
use srs_plugin::{Ctx, Interface, Plugin, Registrar, Result, State, Update};

use crate::keys::Key;

pub const ALL: [fn(&mut Registrar<'_>); 1] = [register::<Keyboard>];

/// How hard a key presses a `Pressure` control (e.g. CHUNITHM slider columns).
const PRESSURE: u8 = 128;
/// Delay after the last topology/config change before warning about unmatched user bindings.
const UNMATCHED_SETTLE_DELAY: Duration = Duration::from_millis(250);
/// Interval between OS key-state / foreground-integrity cross-checks while LL hooks are active.
const HOOK_CHECK_INTERVAL_MS: u32 = 25;

/// Built-in default bindings keyed by full `<service>.<member>` control ID.
const PRESETS: &[(&str, &str)] = &[
    ("nfc.scan", "Enter"),
    // maimai DX (`mai2`)
    ("mai2.test", "F1"),
    ("mai2.service", "F2"),
    ("mai2.coin", "F3"),
    ("mai2.p1_button1", "W"),
    ("mai2.p1_button2", "E"),
    ("mai2.p1_button3", "D"),
    ("mai2.p1_button4", "C"),
    ("mai2.p1_button5", "X"),
    ("mai2.p1_button6", "Z"),
    ("mai2.p1_button7", "A"),
    ("mai2.p1_button8", "Q"),
    ("mai2.p1_select", "3"),
    ("mai2.p2_button1", "Numpad8"),
    ("mai2.p2_button2", "Numpad9"),
    ("mai2.p2_button3", "Numpad6"),
    ("mai2.p2_button4", "Numpad3"),
    ("mai2.p2_button5", "Numpad2"),
    ("mai2.p2_button6", "Numpad1"),
    ("mai2.p2_button7", "Numpad4"),
    ("mai2.p2_button8", "Numpad7"),
    ("mai2.p2_select", "NumpadMultiply"),
    // O.N.G.E.K.I. (`mu3`)
    ("mu3.test", "F1"),
    ("mu3.service", "F2"),
    ("mu3.coin", "F3"),
    ("mu3.left1", "A"),
    ("mu3.left2", "S"),
    ("mu3.left3", "D"),
    ("mu3.right1", "J"),
    ("mu3.right2", "K"),
    ("mu3.right3", "L"),
    ("mu3.left_side", "Q"),
    ("mu3.right_side", "E"),
    ("mu3.left_menu", "U"),
    ("mu3.right_menu", "O"),
    ("mu3.lever", "Mouse"),
    // CHUNITHM NEW+ (`chusan`)
    ("chusan.test", "F1"),
    ("chusan.service", "F2"),
    ("chusan.coin", "F3"),
    ("chusan.ir1", "4"),
    ("chusan.ir2", "5"),
    ("chusan.ir3", "6"),
    ("chusan.ir4", "7"),
    ("chusan.ir5", "8"),
    ("chusan.ir6", "9"),
    // As segatools has them: a key for two columns of the slider, both cells of each.
    ("chusan.slider.1.up", "S"),
    ("chusan.slider.1.down", "S"),
    ("chusan.slider.2.up", "S"),
    ("chusan.slider.2.down", "S"),
    ("chusan.slider.3.up", "D"),
    ("chusan.slider.3.down", "D"),
    ("chusan.slider.4.up", "D"),
    ("chusan.slider.4.down", "D"),
    ("chusan.slider.5.up", "F"),
    ("chusan.slider.5.down", "F"),
    ("chusan.slider.6.up", "F"),
    ("chusan.slider.6.down", "F"),
    ("chusan.slider.7.up", "G"),
    ("chusan.slider.7.down", "G"),
    ("chusan.slider.8.up", "G"),
    ("chusan.slider.8.down", "G"),
    ("chusan.slider.9.up", "H"),
    ("chusan.slider.9.down", "H"),
    ("chusan.slider.10.up", "H"),
    ("chusan.slider.10.down", "H"),
    ("chusan.slider.11.up", "J"),
    ("chusan.slider.11.down", "J"),
    ("chusan.slider.12.up", "J"),
    ("chusan.slider.12.down", "J"),
    ("chusan.slider.13.up", "K"),
    ("chusan.slider.13.down", "K"),
    ("chusan.slider.14.up", "K"),
    ("chusan.slider.14.down", "K"),
    ("chusan.slider.15.up", "L"),
    ("chusan.slider.15.down", "L"),
    ("chusan.slider.16.up", "L"),
    ("chusan.slider.16.down", "L"),
    // Legacy CHUNITHM (`chuni`)
    ("chuni.test", "F1"),
    ("chuni.service", "F2"),
    ("chuni.coin", "F3"),
    ("chuni.ir1", "4"),
    ("chuni.ir2", "5"),
    ("chuni.ir3", "6"),
    ("chuni.ir4", "7"),
    ("chuni.ir5", "8"),
    ("chuni.ir6", "9"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum BindingValue {
    Key(Key),
    Mouse,
    Disabled,
}

impl BindingValue {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Some(Self::Disabled);
        }
        if trimmed.eq_ignore_ascii_case("mouse") {
            return Some(Self::Mouse);
        }
        Key::parse(trimmed).map(|k| if k.0 == 0 { Self::Disabled } else { Self::Key(k) })
    }
}

#[derive(Clone)]
struct DesiredBinding {
    value: BindingValue,
    user_configured: bool,
}

#[derive(Clone)]
struct KeyboardConfig {
    enable: bool,
    bindings: BTreeMap<String, DesiredBinding>,
    invalid: Vec<(String, String)>,
}

impl Config for KeyboardConfig {
    fn describe() -> Vec<Setting> {
        let mut star = Setting::new::<String>("*", None).hidden();
        star.kind = VALUE_STR;
        vec![
            Setting::section("")
                .text(
                    "en",
                    "Keyboard",
                    "Plays games and triggers controls using keys or the mouse. Map any control by full ID (<service>.<member> = \"Key\"), such as mai2.test = \"F1\", chusan.slider.1.up = \"S\", nfc.scan = \"Enter\", or io4.switch.0.2 = \"Space\"; use \"Mouse\" for axis controls or \"\" to disable. Built-in presets cover standard game keys automatically. Run `srs.exe --describe` to inspect all live controls and IDs.",
                )
                .text(
                    "zh",
                    "键盘",
                    "用键盘或鼠标控制游戏。按完整 ID（<服务>.<成员> = \"按键\"）绑定任意操作，例如 mai2.test = \"F1\"、chusan.slider.1.up = \"S\"、nfc.scan = \"Enter\"、io4.switch.0.2 = \"Space\"；摇杆/轴向可用 \"Mouse\"，留空 \"\" 可禁用。常用游戏按键已自带预设。运行 `srs.exe --describe` 可查看所有可用操作及其 ID。",
                )
                .text(
                    "ja",
                    "キーボード",
                    "キーボードやマウスでゲームを操作します。完全 ID（<サービス>.<メンバー> = \"キー\"）で任意の操作を割り当てられます（例: mai2.test = \"F1\"、chusan.slider.1.up = \"S\"、nfc.scan = \"Enter\"、io4.switch.0.2 = \"Space\"）。軸操作には \"Mouse\"、無効化には \"\" を使います。標準キーはプリセット済みです。`srs.exe --describe` で全コントロールと ID を確認できます。",
                ),
            Setting::new("enable", Some(true))
                .text("en", "On", "")
                .text("zh", "启用", "")
                .text("ja", "有効", ""),
            star,
        ]
    }

    fn read(settings: &Settings) -> Self {
        let enable = settings.get("enable").unwrap_or(true);
        let mut bindings: BTreeMap<String, DesiredBinding> = PRESETS
            .iter()
            .filter_map(|&(id, val)| {
                Some((
                    id.to_string(),
                    DesiredBinding { value: BindingValue::parse(val)?, user_configured: false },
                ))
            })
            .collect();
        let mut invalid = Vec::new();
        for raw_key in settings.keys() {
            if raw_key == "enable" {
                continue;
            }
            let Some(val) = settings.get::<String>(&raw_key) else {
                continue;
            };
            let key = raw_key.replace('"', "");
            match BindingValue::parse(&val) {
                Some(parsed) => {
                    bindings.insert(key, DesiredBinding { value: parsed, user_configured: true });
                }
                None => invalid.push((key, val)),
            }
        }
        Self { enable, bindings, invalid }
    }
}

#[derive(Clone)]
enum BoundHandle {
    Button { key: Key, state: State, down_byte: u8 },
    Pulse { key: Key, state: State },
    Mouse { state: State },
}

#[derive(Clone)]
struct PollKey {
    key: Key,
    mode: PollMode,
}

#[derive(Clone)]
enum PollMode {
    State { state: State, down_byte: u8 },
    Pulse { state: State },
}

impl PollMode {
    fn is_same(&self, other: &PollMode) -> bool {
        match (self, other) {
            (Self::State { state: a, .. }, Self::State { state: b, .. }) => a.is_same(b),
            (Self::Pulse { state: a }, Self::Pulse { state: b }) => a.is_same(b),
            _ => false,
        }
    }
}

#[derive(Default)]
struct Snapshot {
    keys: Vec<PollKey>,
    mice: Vec<State>,
}

struct LiveService {
    /// Distinguishes restarts of the same service name.
    generation: u64,
    iface: Interface,
}

/// Bindings by `(full_id, label)`: service generation, kind, handle.
type Bound = BTreeMap<(String, String), (u64, BoundKind, BoundHandle)>;

struct WinEvent(HANDLE);

unsafe impl Send for WinEvent {}
unsafe impl Sync for WinEvent {}

impl WinEvent {
    fn new_manual() -> Option<Self> {
        let h = unsafe { CreateEventW(std::ptr::null(), TRUE, FALSE, std::ptr::null()) };
        (!h.is_null()).then_some(Self(h))
    }

    fn set(&self) {
        unsafe { SetEvent(self.0) };
    }

    fn reset(&self) {
        unsafe { ResetEvent(self.0) };
    }
}

impl Drop for WinEvent {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

struct WakeState {
    rebuild: bool,
    unmatched_pending: bool,
    last_change: Instant,
}

enum CoordAction {
    Stop,
    Rebuild,
    CheckUnmatched,
}

struct Coordinator {
    ctx: Ctx,
    config: Mutex<KeyboardConfig>,
    live_services: Mutex<BTreeMap<String, LiveService>>,
    service_gen: AtomicU64,
    watched_services: Mutex<BTreeSet<String>>,
    /// Keyed by `(full_id, label)` so unchanged connections keep their exact bus handle.
    bound: Mutex<Bound>,
    rebuild_lock: Mutex<()>,
    /// The presets that the user has been told of, see [`Self::describe_presets`].
    described: Mutex<Vec<&'static str>>,
    unmatched_user_ids: Mutex<Vec<String>>,
    warned_unmatched: Mutex<BTreeSet<String>>,
    snapshot: RwLock<Arc<Snapshot>>,
    snapshot_gen: AtomicU64,
    input_wake: Option<WinEvent>,
    rebuilds: Arc<AtomicUsize>,
    wake: (Mutex<WakeState>, Condvar),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundKind {
    Button(u8),
    Pulse,
    Mouse,
}

impl Coordinator {
    fn new(ctx: Ctx, config: KeyboardConfig, rebuilds: Arc<AtomicUsize>) -> Self {
        Self {
            ctx,
            config: Mutex::new(config),
            live_services: Mutex::default(),
            service_gen: AtomicU64::new(0),
            watched_services: Mutex::default(),
            bound: Mutex::default(),
            rebuild_lock: Mutex::default(),
            described: Mutex::default(),
            unmatched_user_ids: Mutex::default(),
            warned_unmatched: Mutex::default(),
            snapshot: RwLock::new(Arc::default()),
            snapshot_gen: AtomicU64::new(0),
            input_wake: WinEvent::new_manual(),
            rebuilds,
            wake: (
                Mutex::new(WakeState {
                    rebuild: false,
                    unmatched_pending: false,
                    last_change: Instant::now(),
                }),
                Condvar::new(),
            ),
        }
    }

    fn signal_rebuild(&self) {
        let mut wake = self.wake.0.lock().unwrap();
        wake.rebuild = true;
        wake.last_change = Instant::now();
        self.wake.1.notify_all();
    }

    fn arm_unmatched_check(&self) {
        let mut wake = self.wake.0.lock().unwrap();
        wake.unmatched_pending = true;
        wake.last_change = Instant::now();
        self.wake.1.notify_all();
    }

    fn signal_wake(&self) {
        let _guard = self.wake.0.lock().unwrap();
        self.wake.1.notify_all();
    }

    fn log_invalid(ctx: Ctx, invalid: &[(String, String)]) {
        for (id, val) in invalid {
            ctx.log(format!("invalid key '{val}' for '{id}'"));
        }
    }

    fn watch_service(self: &Arc<Self>, service: &str) {
        if !self.watched_services.lock().unwrap().insert(service.to_string()) {
            return;
        }
        let coord = Arc::clone(self);
        let svc_name = service.to_string();
        let _ = self.ctx.when_service(service, move |scope_ctx, iface| {
            let gen = coord.service_gen.fetch_add(1, Ordering::Relaxed) + 1;
            coord
                .live_services
                .lock()
                .unwrap()
                .insert(svc_name.clone(), LiveService { generation: gen, iface });

            let on_stop_coord = Arc::clone(&coord);
            let stop_svc = svc_name.clone();
            scope_ctx.on_stop(move || {
                let mut live = on_stop_coord.live_services.lock().unwrap();
                if live.get(&stop_svc).is_some_and(|s| s.generation == gen) {
                    live.remove(&stop_svc);
                }
                drop(live);
                on_stop_coord.drop_service_bindings(&stop_svc, gen);
            });

            coord.rebuild();
            Ok(())
        });
    }

    fn drop_service_bindings(&self, service: &str, generation: u64) {
        let mut bound = self.bound.lock().unwrap();
        let before = bound.len();
        bound.retain(|(id, _), (g, _, _)| {
            !(id.starts_with(service)
                && id.as_bytes().get(service.len()) == Some(&b'.')
                && *g == generation)
        });
        if bound.len() != before {
            self.publish_snapshot(&bound);
        }
        self.signal_rebuild();
    }

    fn publish_snapshot(&self, bound: &Bound) {
        let mut keys = Vec::new();
        let mut mice = Vec::new();
        for (_, _, handle) in bound.values() {
            match handle {
                BoundHandle::Button { key, state, down_byte } => keys.push(PollKey {
                    key: *key,
                    mode: PollMode::State { state: state.clone(), down_byte: *down_byte },
                }),
                BoundHandle::Pulse { key, state } => {
                    keys.push(PollKey {
                        key: *key,
                        mode: PollMode::Pulse { state: state.clone() },
                    });
                }
                BoundHandle::Mouse { state } => mice.push(state.clone()),
            }
        }
        *self.snapshot.write().unwrap() = Arc::new(Snapshot { keys, mice });
        self.snapshot_gen.fetch_add(1, Ordering::Release);
        if let Some(ev) = &self.input_wake {
            ev.set();
        }
    }

    /// Tells the user, in the config, of the preset key of each control that is there now, under
    /// the name that the control has: a game has its keys in the config, and not those of others.
    fn describe_presets(&self, services: &[String], members: &[MemberInfo]) {
        let mut ids = Vec::new();
        let mut settings = Vec::new();
        for &(id, key) in PRESETS {
            let control = resolve_member(id, services, members).and_then(MemberInfo::control);
            let Some(control) = control else { continue };
            let mut setting = Setting::new(id, Some(key.to_string()));
            for text in &control.texts {
                setting = setting.text(&text.lang, &text.name, &text.doc);
            }
            ids.push(id);
            settings.push(setting);
        }
        let mut described = self.described.lock().unwrap();
        if *described != ids && self.ctx.describe_settings(&settings).is_ok() {
            *described = ids;
        }
    }

    /// Reconciles live Graph members and `live_services` with active config bindings.
    fn rebuild(self: &Arc<Self>) {
        let _rebuild_guard = self.rebuild_lock.lock().unwrap();
        self.rebuilds.fetch_add(1, Ordering::Relaxed);
        let config = self.config.lock().unwrap().clone();
        if !config.enable {
            let mut bound = self.bound.lock().unwrap();
            if !bound.is_empty() {
                bound.clear();
                self.publish_snapshot(&bound);
            }
            self.unmatched_user_ids.lock().unwrap().clear();
            self.wake.0.lock().unwrap().unmatched_pending = false;
            return;
        }

        let graph = self.ctx.graph();
        let services: Vec<String> = graph.services().into_iter().map(|s| s.name).collect();
        let members = graph.members(None);
        self.describe_presets(&services, &members);

        struct Resolved<'a> {
            id: &'a str,
            member: &'a MemberInfo,
            value: &'a BindingValue,
            user_configured: bool,
        }

        let mut resolved = Vec::new();
        let mut unmatched_user_ids = Vec::new();
        let mut unbindable = Vec::new();

        for (id, desired) in &config.bindings {
            if desired.value == BindingValue::Disabled {
                continue;
            }
            let matched = resolve_member(id, &services, &members);
            match matched {
                Some(member) => resolved.push(Resolved {
                    id,
                    member,
                    value: &desired.value,
                    user_configured: desired.user_configured,
                }),
                None if desired.user_configured => unmatched_user_ids.push(id.clone()),
                None => {}
            }
        }

        // Ensure every needed service has a registered `when_service` watcher.
        for item in &resolved {
            self.watch_service(&item.member.service);
        }

        let live_snapshot: HashMap<String, (u64, Interface)> = self
            .live_services
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), (v.generation, v.iface)))
            .collect();

        let mut next_keys: BTreeSet<(String, String)> = BTreeSet::new();
        let mut bound = self.bound.lock().unwrap();
        let mut changed = false;

        for item in &resolved {
            let Some(&(svc_gen, iface)) = live_snapshot.get(&item.member.service) else {
                continue;
            };
            let Some((kind, label)) = binding_kind(item.member, item.value) else {
                if item.user_configured {
                    unbindable.push(item.id.to_string());
                }
                continue;
            };
            let map_key = (item.id.to_string(), label.clone());
            next_keys.insert(map_key.clone());

            let keep = bound.get(&map_key).is_some_and(|(existing_gen, existing_kind, _)| {
                *existing_gen == svc_gen && *existing_kind == kind
            });
            if keep {
                continue;
            }

            let handle = match (kind, item.value) {
                (BoundKind::Button(down_byte), BindingValue::Key(key)) => {
                    match iface.state_as(&item.member.name, &label) {
                        Ok(state) => Some(BoundHandle::Button { key: *key, state, down_byte }),
                        Err(_) => None,
                    }
                }
                (BoundKind::Pulse, BindingValue::Key(key)) => {
                    match iface.state_as(&item.member.name, &label) {
                        Ok(state) => Some(BoundHandle::Pulse { key: *key, state }),
                        Err(_) => None,
                    }
                }
                (BoundKind::Mouse, BindingValue::Mouse) => {
                    match iface.state_as(&item.member.name, &label) {
                        Ok(state) => {
                            state.set(&mouse_position().to_le_bytes());
                            Some(BoundHandle::Mouse { state })
                        }
                        Err(_) => None,
                    }
                }
                _ => None,
            };
            if let Some(handle) = handle {
                bound.insert(map_key, (svc_gen, kind, handle));
                changed = true;
            }
        }

        let prev_len = bound.len();
        bound.retain(|k, _| next_keys.contains(k));
        if bound.len() != prev_len {
            changed = true;
        }
        if changed {
            self.publish_snapshot(&bound);
        }
        drop(bound);

        {
            let mut warned = self.warned_unmatched.lock().unwrap();
            for id in unbindable {
                if warned.insert(id.clone()) {
                    self.ctx.log(format!("'{id}' is not a control that takes this key"));
                }
            }
        }
        let has_unwarned = {
            let warned = self.warned_unmatched.lock().unwrap();
            unmatched_user_ids.iter().any(|id| !warned.contains(id))
        };
        *self.unmatched_user_ids.lock().unwrap() = unmatched_user_ids;
        let mut wake = self.wake.0.lock().unwrap();
        if has_unwarned {
            wake.unmatched_pending = true;
            wake.last_change = Instant::now();
            self.wake.1.notify_all();
        } else {
            wake.unmatched_pending = false;
        }
    }

    fn warn_unmatched(&self) {
        if self.wake.0.lock().unwrap().rebuild {
            return;
        }
        let unmatched = self.unmatched_user_ids.lock().unwrap().clone();
        if unmatched.is_empty() {
            return;
        }
        let mut warned = self.warned_unmatched.lock().unwrap();
        for id in unmatched {
            if warned.insert(id.clone()) {
                self.ctx.log(format!("no control matches '{id}'"));
            }
        }
    }
}

/// How a key or the mouse works a control. Only described controls are bound, and only in a way
/// their kind takes: internal states and other events are never written by the keyboard.
fn binding_kind(member: &MemberInfo, value: &BindingValue) -> Option<(BoundKind, String)> {
    let kind = member.control()?.kind;
    match (member.kind, kind, value) {
        (MemberKind::State, ControlKind::Axis, BindingValue::Mouse) => {
            Some((BoundKind::Mouse, "Mouse".into()))
        }
        (MemberKind::State, ControlKind::Pressure, BindingValue::Key(k)) => {
            Some((BoundKind::Button(PRESSURE), k.label()))
        }
        (MemberKind::State, ControlKind::Button, BindingValue::Key(k)) => {
            Some((BoundKind::Button(1), k.label()))
        }
        (MemberKind::State, ControlKind::Pulse, BindingValue::Key(k)) => {
            Some((BoundKind::Pulse, k.label()))
        }
        _ => None,
    }
}

/// Resolves `full_id` (`<service>.<member>`) against live services longest-prefix first.
fn resolve_member<'a>(
    full_id: &str,
    services: &[String],
    members: &'a [MemberInfo],
) -> Option<&'a MemberInfo> {
    let mut matching: Vec<&str> = services
        .iter()
        .map(String::as_str)
        .filter(|svc| {
            full_id.len() > svc.len() + 1
                && full_id.starts_with(svc)
                && full_id.as_bytes()[svc.len()] == b'.'
        })
        .collect();
    matching.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for svc in matching {
        let mem = &full_id[svc.len() + 1..];
        if let Some(found) = members.iter().find(|m| m.service == svc && m.name == mem) {
            return Some(found);
        }
    }
    None
}

/// The page of the settings, with what each key is called here.
fn page_html() -> String {
    let names: Vec<String> = (0..=255u16).map(|code| Key(code).label()).collect();
    let names = serde_json::to_string(&names).expect("names of keys are text");
    include_str!("keyboard.html").replacen("/*KEYS*/[]", &names, 1)
}

struct Keyboard {
    coord: Arc<Coordinator>,
}

impl Plugin for Keyboard {
    const NAME: &'static str = "keyboard";
    type Config = KeyboardConfig;
    type Uses = ();

    fn start(ctx: Ctx, config: KeyboardConfig, (): ()) -> Result<Self> {
        // Where there are pages, its settings are one on which a key is picked by pressing it.
        ctx.when(|_, (http, webui): (Http, WebUi)| {
            let page = Page::new("keyboard")
                .place(Place::Settings)
                .text("en", "Keys")
                .text("zh", "按键")
                .text("ja", "キー");
            webui.page(&http, &page, &page_html())
        })?;
        Self::start_with_counter(ctx, config, Arc::new(AtomicUsize::new(0)))
    }

    fn update(&mut self, ctx: Ctx, config: KeyboardConfig) -> Result<Update> {
        Coordinator::log_invalid(ctx, &config.invalid);
        *self.coord.config.lock().unwrap() = config;
        self.coord.warned_unmatched.lock().unwrap().clear();
        self.coord.rebuild();
        Ok(Update::Applied)
    }
}

impl Keyboard {
    fn start_with_counter(
        ctx: Ctx,
        config: KeyboardConfig,
        rebuilds: Arc<AtomicUsize>,
    ) -> Result<Self> {
        Coordinator::log_invalid(ctx, &config.invalid);
        let coord = Arc::new(Coordinator::new(ctx, config, rebuilds));
        let stopped = Arc::new(AtomicBool::new(false));
        // Taken before the first rebuild, so that no change after it goes unnoticed while the
        // watcher thread starts.
        let first_seen = ctx.graph().topology_seq();
        coord.rebuild();

        // Topology watcher: wakes coordinator only when services, members, refs, or connections change.
        let topo_coord = Arc::clone(&coord);
        let topo_stop = Arc::clone(&stopped);
        ctx.spawn("topology", move |stop| {
            let graph = ctx.graph();
            let mut seen = first_seen;
            while !stop.is_set() {
                let next = graph.wait_changed(seen, Duration::from_secs(60));
                if stop.is_set() || topo_stop.load(Ordering::Acquire) {
                    break;
                }
                if next != seen {
                    seen = next;
                    topo_coord.signal_rebuild();
                }
            }
        })?;

        // Coordinator thread: rebuilds only when signalled, and warns once after changes settle.
        let run_coord = Arc::clone(&coord);
        let run_stop = Arc::clone(&stopped);
        ctx.spawn("coord", move |stop| {
            while !stop.is_set() && !run_stop.load(Ordering::Acquire) {
                let action = {
                    let mut guard = run_coord.wake.0.lock().unwrap();
                    loop {
                        if stop.is_set() || run_stop.load(Ordering::Acquire) {
                            break CoordAction::Stop;
                        }
                        if guard.rebuild {
                            guard.rebuild = false;
                            break CoordAction::Rebuild;
                        }
                        if guard.unmatched_pending {
                            let due = guard.last_change + UNMATCHED_SETTLE_DELAY;
                            let now = Instant::now();
                            if now >= due {
                                guard.unmatched_pending = false;
                                break CoordAction::CheckUnmatched;
                            }
                            let (g, _) = run_coord.wake.1.wait_timeout(guard, due - now).unwrap();
                            guard = g;
                            continue;
                        }
                        guard = run_coord.wake.1.wait(guard).unwrap();
                    }
                };
                match action {
                    CoordAction::Stop => break,
                    CoordAction::Rebuild => run_coord.rebuild(),
                    CoordAction::CheckUnmatched => {
                        if ctx.wait_for_changes(Duration::from_millis(500)) {
                            run_coord.arm_unmatched_check();
                            continue;
                        }
                        run_coord.warn_unmatched();
                    }
                }
            }
        })?;

        // Event-driven input thread (`WH_KEYBOARD_LL` / `WH_MOUSE_LL`), falling back to 1 ms
        // polling if hook installation fails or hook delivery stops working.
        let input_coord = Arc::clone(&coord);
        let stop_event = WinEvent::new_manual();
        let stop_signal = stop_event.as_ref().map(|e| e.0 as usize).unwrap_or(0);
        let install_hooks = stop_event.is_some() && input_coord.input_wake.is_some();
        ctx.spawn("input", move |stop| {
            let _keep_stop = stop_event;
            let mut proc = InputProcessor::new();
            if install_hooks {
                match run_hook_loop(&stop, &input_coord, stop_signal as HANDLE, &mut proc) {
                    Ok(()) => return,
                    Err(reason) => {
                        input_coord
                            .ctx
                            .log(format!("{}; switching to 1 ms polling", reason.message()));
                    }
                }
            } else {
                input_coord
                    .ctx
                    .log("keyboard input wake event unavailable; switching to 1 ms polling");
            }
            run_poll_loop(&stop, &input_coord, proc);
        })?;

        let stop_flag = Arc::clone(&stopped);
        let wake_coord = Arc::clone(&coord);
        ctx.on_stop(move || {
            stop_flag.store(true, Ordering::Release);
            wake_coord.signal_wake();
            if let Some(ev) = &wake_coord.input_wake {
                ev.set();
            }
            if stop_signal != 0 {
                unsafe { SetEvent(stop_signal as HANDLE) };
            }
        });

        Ok(Self { coord })
    }
}

struct HookGuard(HHOOK);

impl Drop for HookGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { UnhookWindowsHookEx(self.0) };
        }
    }
}

fn install_hook(
    kind: i32,
    proc: windows_sys::Win32::UI::WindowsAndMessaging::HOOKPROC,
) -> Option<HookGuard> {
    let h = unsafe { SetWindowsHookExW(kind, proc, std::ptr::null_mut(), 0) };
    (!h.is_null()).then_some(HookGuard(h))
}

#[derive(Default)]
struct InputProcessor {
    seen_gen: u64,
    snap: Arc<Snapshot>,
    /// Whether each key of `snap` was down, by position: nothing allocates per event.
    was_down: Vec<bool>,
    last_mouse: Option<i16>,
    /// Left/right Shift, Ctrl, Alt state so side-specific hook VKs keep `0x10..=0x12` accurate.
    mod_sides: [bool; 6],
}

impl InputProcessor {
    fn new() -> Self {
        Self { seen_gen: u64::MAX, ..Self::default() }
    }

    fn sync(&mut self, coord: &Coordinator, mut is_down: impl FnMut(Key) -> bool) {
        let gen = coord.snapshot_gen.load(Ordering::Acquire);
        if gen == self.seen_gen {
            return;
        }
        let next = coord.snapshot.read().unwrap().clone();
        // A key held on a handle that stays is still held; newly bound keys sync from OS state.
        let mut next_down = Vec::with_capacity(next.keys.len());
        for new in &next.keys {
            let held = self
                .snap
                .keys
                .iter()
                .position(|old| old.key == new.key && old.mode.is_same(&new.mode))
                .is_some_and(|at| self.was_down[at]);
            next_down.push(held);
        }
        self.snap = next;
        self.was_down = next_down;
        self.seen_gen = gen;
        for (idx, vk) in (0xA0u16..=0xA5).enumerate() {
            self.mod_sides[idx] = is_down(Key(vk));
        }
        poll_keys(&self.snap.keys, &mut self.was_down, is_down);
        if self.snap.mice.is_empty() {
            self.last_mouse = None;
        }
    }

    fn apply_vk(&mut self, target_vk: u16, down: bool) {
        for (entry, prev) in self.snap.keys.iter().zip(self.was_down.iter_mut()) {
            if entry.key.0 == target_vk {
                apply_key_edge(entry, prev, down);
            }
        }
    }

    fn on_key(&mut self, vk: u16, down: bool) {
        self.apply_vk(vk, down);
        if let Some(idx) = (0xA0u16..=0xA5).position(|code| code == vk) {
            self.mod_sides[idx] = down;
            let pair = idx & !1;
            let generic_vk = 0x10 + (pair as u16 / 2);
            let combined = self.mod_sides[pair] || self.mod_sides[pair + 1];
            self.apply_vk(generic_vk, combined);
        }
    }

    fn on_mouse_x(&mut self, x: i32, width: i32) {
        if self.snap.mice.is_empty() {
            self.last_mouse = None;
            return;
        }
        let pos = scale_mouse_x(x, width);
        if self.last_mouse != Some(pos) {
            self.last_mouse = Some(pos);
            let bytes = pos.to_le_bytes();
            for mouse in &self.snap.mice {
                mouse.set(&bytes);
            }
        }
    }

    /// Reconciles hook-tracked key/mouse state with OS polling, updating any missed edges without
    /// double-triggering and returning `true` when any discrepancy was seen.
    fn reconcile(
        &mut self,
        mut is_down: impl FnMut(Key) -> bool,
        mouse_x: Option<i32>,
        width: i32,
    ) -> bool {
        let mut mismatch = false;
        for (entry, prev) in self.snap.keys.iter().zip(self.was_down.iter_mut()) {
            let down = is_down(entry.key);
            if down != *prev {
                mismatch = true;
                apply_key_edge(entry, prev, down);
            }
        }
        if mismatch {
            for (idx, vk) in (0xA0u16..=0xA5).enumerate() {
                self.mod_sides[idx] = is_down(Key(vk));
            }
        }
        if let Some(x) = mouse_x {
            if !self.snap.mice.is_empty() {
                let pos = scale_mouse_x(x, width);
                if self.last_mouse.is_some_and(|prev| prev != pos) {
                    mismatch = true;
                }
                self.on_mouse_x(x, width);
            }
        }
        mismatch
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FallbackReason {
    InstallFailed(&'static str),
    HigherIntegrityForeground,
    HookSilentMismatch,
}

impl FallbackReason {
    fn message(self) -> String {
        match self {
            Self::InstallFailed(kind) => format!("{kind} installation failed"),
            Self::HigherIntegrityForeground => {
                "foreground window has higher integrity level than srs (UIPI blocks low-level hooks)"
                    .into()
            }
            Self::HookSilentMismatch => {
                "low-level hook missed key/mouse changes seen by GetAsyncKeyState".into()
            }
        }
    }
}

#[derive(Default)]
struct HookHealth {
    last_hook_events: u64,
    mismatch_streak: u32,
}

impl HookHealth {
    fn observe(
        &mut self,
        hook_events: u64,
        mismatch: bool,
        higher_integrity_fg: bool,
    ) -> Option<FallbackReason> {
        if higher_integrity_fg {
            return Some(FallbackReason::HigherIntegrityForeground);
        }
        if hook_events != self.last_hook_events {
            self.last_hook_events = hook_events;
            self.mismatch_streak = u32::from(mismatch);
            return None;
        }
        if mismatch {
            self.mismatch_streak += 1;
            if self.mismatch_streak >= 2 {
                return Some(FallbackReason::HookSilentMismatch);
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
enum HookEvent {
    Key { vk: u16, down: bool },
    MouseX(i32),
}

struct HookThreadState {
    events: Vec<HookEvent>,
    hook_events: u64,
}

impl HookThreadState {
    fn new() -> Self {
        Self { events: Vec::with_capacity(64), hook_events: 0 }
    }
}

thread_local! {
    static HOOK_QUEUE: RefCell<Option<HookThreadState>> = const { RefCell::new(None) };
}

struct HookQueueGuard;

impl Drop for HookQueueGuard {
    fn drop(&mut self) {
        HOOK_QUEUE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

fn flush_hook_events(proc: &mut InputProcessor) -> u64 {
    HOOK_QUEUE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(st) = slot.as_mut() else { return 0 };
        if !st.events.is_empty() {
            let mut width = None;
            for ev in st.events.drain(..) {
                match ev {
                    HookEvent::Key { vk, down } => proc.on_key(vk, down),
                    HookEvent::MouseX(x) => {
                        let w = *width
                            .get_or_insert_with(|| unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1));
                        proc.on_mouse_x(x, w);
                    }
                }
            }
        }
        st.hook_events
    })
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let down = match wparam as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
            WM_KEYUP | WM_SYSKEYUP => Some(false),
            _ => None,
        };
        if let Some(down) = down {
            let vk = (*(lparam as *const KBDLLHOOKSTRUCT)).vkCode as u16;
            HOOK_QUEUE.with(|cell| {
                if let Ok(mut slot) = cell.try_borrow_mut() {
                    if let Some(st) = slot.as_mut() {
                        st.hook_events = st.hook_events.wrapping_add(1);
                        st.events.push(HookEvent::Key { vk, down });
                    }
                }
            });
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wparam as u32 == WM_MOUSEMOVE {
        let x = (*(lparam as *const MSLLHOOKSTRUCT)).pt.x;
        HOOK_QUEUE.with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                if let Some(st) = slot.as_mut() {
                    st.hook_events = st.hook_events.wrapping_add(1);
                    st.events.push(HookEvent::MouseX(x));
                }
            }
        });
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn token_integrity_rid(token: HANDLE) -> Option<u32> {
    let mut buf = [0u64; 16];
    let mut needed = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    unsafe {
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        if label.Label.Sid.is_null() {
            return None;
        }
        let count = *GetSidSubAuthorityCount(label.Label.Sid);
        (count > 0).then(|| *GetSidSubAuthority(label.Label.Sid, (count - 1) as u32))
    }
}

fn self_integrity_rid() -> Option<u32> {
    static SELF_RID: OnceLock<Option<u32>> = OnceLock::new();
    *SELF_RID.get_or_init(|| unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let _guard = HandleGuard(token);
        token_integrity_rid(token)
    })
}

fn is_foreground_higher_integrity(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let Some(self_rid) = self_integrity_rid() else {
        return false;
    };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return false;
    }
    let proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    if proc.is_null() {
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let _proc_guard = HandleGuard(proc);
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(proc, TOKEN_QUERY, &mut token) } == 0 {
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let _tok_guard = HandleGuard(token);
    token_integrity_rid(token).is_some_and(|target_rid| target_rid > self_rid)
}

/// Runs the event-driven Win32 hook message loop. Returns `Err(reason)` if hook registration
/// fails or periodic cross-checking detects that hook delivery stopped working.
fn run_hook_loop(
    stop: &srs_plugin::Stop,
    coord: &Coordinator,
    stop_event: HANDLE,
    proc: &mut InputProcessor,
) -> std::result::Result<(), FallbackReason> {
    let Some(_kbd_hook) = install_hook(WH_KEYBOARD_LL, Some(keyboard_hook_proc)) else {
        return Err(FallbackReason::InstallFailed("WH_KEYBOARD_LL"));
    };
    let Some(wake_ev) = coord.input_wake.as_ref() else {
        return Err(FallbackReason::InstallFailed("input wake event"));
    };
    let mut mouse_hook: Option<HookGuard> = None;
    HOOK_QUEUE.with(|cell| {
        *cell.borrow_mut() = Some(HookThreadState::new());
    });
    let _queue_guard = HookQueueGuard;
    let handles = [stop_event, wake_ev.0];
    let mut health = HookHealth::default();
    let mut last_fg_hwnd: HWND = std::ptr::null_mut();
    let mut last_fg_higher = false;

    loop {
        wake_ev.reset();
        proc.sync(coord, Key::down);
        let need_mouse = !proc.snap.mice.is_empty();
        if need_mouse && mouse_hook.is_none() {
            mouse_hook = install_hook(WH_MOUSE_LL, Some(mouse_hook_proc));
            if mouse_hook.is_none() {
                return Err(FallbackReason::InstallFailed("WH_MOUSE_LL"));
            }
        } else if !need_mouse {
            mouse_hook = None;
        }

        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_QUIT {
                let _ = flush_hook_events(proc);
                return Ok(());
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let hook_events = flush_hook_events(proc);
        if stop.is_set() {
            return Ok(());
        }

        let has_bindings = !proc.snap.keys.is_empty() || !proc.snap.mice.is_empty();
        if has_bindings {
            let fg_hwnd = unsafe { GetForegroundWindow() };
            if fg_hwnd != last_fg_hwnd {
                last_fg_hwnd = fg_hwnd;
                last_fg_higher = is_foreground_higher_integrity(fg_hwnd);
            }
            let (mouse_x, width) = if proc.snap.mice.is_empty() {
                (None, 1)
            } else {
                let mut point = POINT { x: 0, y: 0 };
                let w = unsafe {
                    GetCursorPos(&mut point);
                    GetSystemMetrics(SM_CXSCREEN).max(1)
                };
                (Some(point.x), w)
            };
            let mismatch = proc.reconcile(Key::down, mouse_x, width);
            if let Some(reason) = health.observe(hook_events, mismatch, last_fg_higher) {
                return Err(reason);
            }
        }

        let timeout_ms = if has_bindings { HOOK_CHECK_INTERVAL_MS } else { INFINITE };
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(
                handles.len() as u32,
                handles.as_ptr(),
                timeout_ms,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if wait == WAIT_OBJECT_0 || wait == WAIT_FAILED || stop.is_set() {
            return Ok(());
        }
    }
}

/// 1 ms fallback poll loop used when low-level hooks cannot deliver input.
fn run_poll_loop(stop: &srs_plugin::Stop, coord: &Coordinator, mut proc: InputProcessor) {
    let mut tick = stop.every(Duration::from_millis(1));
    while tick.wait() {
        proc.sync(coord, Key::down);
        poll_keys(&proc.snap.keys, &mut proc.was_down, Key::down);
        if !proc.snap.mice.is_empty() {
            let mut point = POINT { x: 0, y: 0 };
            let width = unsafe {
                GetCursorPos(&mut point);
                GetSystemMetrics(SM_CXSCREEN).max(1)
            };
            proc.on_mouse_x(point.x, width);
        } else {
            proc.last_mouse = None;
        }
    }
}

fn apply_key_edge(entry: &PollKey, prev: &mut bool, down: bool) {
    if down == *prev {
        return;
    }
    *prev = down;
    match &entry.mode {
        PollMode::State { state, down_byte } => {
            state.set(&[if down { *down_byte } else { 0 }]);
        }
        PollMode::Pulse { state } if down => {
            state.set(&[]);
        }
        PollMode::Pulse { .. } => {}
    }
}

/// Processes one tick of key state transitions without allocating.
fn poll_keys(keys: &[PollKey], was_down: &mut [bool], mut is_down: impl FnMut(Key) -> bool) {
    for (entry, prev) in keys.iter().zip(was_down.iter_mut()) {
        apply_key_edge(entry, prev, is_down(entry.key));
    }
}

fn scale_mouse_x(x: i32, width: i32) -> i16 {
    let width = width.max(1) as i64;
    let clamped = (x as i64).clamp(0, width);
    (clamped * u16::MAX as i64 / width + i16::MIN as i64) as i16
}

/// Where the mouse is, from the left of the screen to the right, as the lever has it.
fn mouse_position() -> i16 {
    let mut point = POINT { x: 0, y: 0 };
    let width = unsafe {
        GetCursorPos(&mut point);
        GetSystemMetrics(SM_CXSCREEN).max(1)
    };
    scale_mouse_x(point.x, width)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use srs_plugin::control::Level;
    use srs_plugin::settings::Config;

    use super::*;
    use crate::games;
    use crate::host::test::TestBus;
    use crate::host::Context;
    use crate::loader::{builtin_spec, collect_builtin};
    use bus::PluginOrder;
    use srs_plugin::{MergeMode, RefTransform};
    use winhook::toml::TomlDoc;

    #[test]
    fn the_page_knows_the_keys_by_the_names_that_the_config_has() {
        let page = page_html();
        assert!(!page.contains("/*KEYS*/"));
        let names = page.split_once("const NAMES = ").unwrap().1.split_once(";\n").unwrap().0;
        let names: Vec<String> = serde_json::from_str(names).unwrap();
        assert_eq!(names.len(), 256);
        for (code, name) in names.iter().enumerate().skip(1) {
            assert_eq!(Key::parse(name), Some(Key(code as u16)), "{name}");
        }
        assert_eq!((&*names[0], &*names[0x68], &*names[0xBC]), ("", "Numpad8", "0xBC"));
    }

    #[test]
    fn only_controls_of_a_fitting_kind_are_bound() {
        let member = |kind, control: Option<srs_plugin::control::Control>| MemberInfo {
            service: "svc".into(),
            name: "m".into(),
            kind,
            merge_mode: Some(MergeMode::Highest),
            ref_target: None,
            transform: None,
            descriptor: control.map(|c| c.encode()).unwrap_or_default(),
        };
        let key = BindingValue::parse("A").unwrap();
        let bound = |m: &MemberInfo, v: &BindingValue| binding_kind(m, v).map(|(k, _)| k);
        use srs_plugin::control::Control;
        // Internal states without a description are never written.
        assert!(bound(&member(MemberKind::State, None), &key).is_none());
        assert!(bound(&member(MemberKind::Hook, None), &key).is_none());
        // A key does not move an axis, nor the mouse press a button.
        assert!(bound(&member(MemberKind::State, Some(Control::axis())), &key).is_none());
        let mouse = BindingValue::Mouse;
        assert!(bound(&member(MemberKind::State, Some(Control::button())), &mouse).is_none());
        assert!(
            bound(&member(MemberKind::State, Some(Control::button())), &key)
                == Some(BoundKind::Button(1))
        );
        assert!(
            bound(&member(MemberKind::State, Some(Control::pulse())), &key)
                == Some(BoundKind::Pulse)
        );
        assert!(
            bound(&member(MemberKind::State, Some(Control::axis())), &mouse)
                == Some(BoundKind::Mouse)
        );
    }

    #[test]
    fn presets_match_declared_controls_and_do_not_collide_within_a_game() {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = Arc::new(TomlDoc::default());
        let context: &'static Context = Box::leak(Box::new(Context::new(bus, doc, "")));
        let t = TestBus { bus, context };

        let mut specs = vec![
            builtin_spec(|reg| {
                reg.name("mock.io4").provides("io4").on_init(|ctx| {
                    let exp = ctx.provide("io4")?;
                    let mut keep = Vec::new();
                    for g in 0..2 {
                        for b in 0..16 {
                            let name = format!("switch.{g}.{b}");
                            keep.push(exp.state(&name, MergeMode::Or)?);
                            exp.describe(
                                &name,
                                &srs_plugin::control::Control::button()
                                    .advanced()
                                    .text("en", &name, ""),
                            )?;
                        }
                    }
                    exp.control(
                        "test",
                        exp.target("switch.0.9"),
                        RefTransform::Identity,
                        srs_plugin::control::Control::button().advanced().text("en", "Test", ""),
                    )?;
                    exp.control(
                        "service",
                        exp.target("switch.0.6"),
                        RefTransform::Identity,
                        srs_plugin::control::Control::button().advanced().text("en", "Service", ""),
                    )?;
                    keep.push(exp.state("switches", MergeMode::Or)?);
                    keep.push(exp.state("active_low", MergeMode::Highest)?);
                    keep.push(exp.state("adc.0", MergeMode::Latest)?);
                    keep.push(exp.state("coin", MergeMode::Latest)?);
                    exp.describe(
                        "coin",
                        &srs_plugin::control::Control::pulse().advanced().text("en", "Coin", ""),
                    )?;
                    ctx.on_stop(move || drop(keep));
                    Ok(())
                });
            }),
            builtin_spec(|reg| {
                reg.name("mock.slider").provides("slider").on_init(|ctx| {
                    let exp = ctx.provide("slider")?;
                    let mut keep = vec![exp.state("touch", MergeMode::Max)?];
                    for c in 1..=16 {
                        for part in [".up", ".down"] {
                            let name = format!("column.{c}{part}");
                            keep.push(exp.state(&name, MergeMode::Max)?);
                            exp.describe(
                                &name,
                                &srs_plugin::control::Control::pressure()
                                    .advanced()
                                    .text("en", &name, ""),
                            )?;
                        }
                    }
                    ctx.on_stop(move || drop(keep));
                    Ok(())
                });
            }),
            builtin_spec(|reg| {
                reg.name("mock.nfc").provides("nfc").on_init(|ctx| {
                    let exp = ctx.provide("nfc")?;
                    let scan = exp.state("scan", MergeMode::Or)?;
                    exp.describe(
                        "scan",
                        &srs_plugin::control::Control::button().text("en", "Scan card", ""),
                    )?;
                    ctx.on_stop(move || drop(scan));
                    Ok(())
                });
            }),
        ];

        // Strip `games` filter so all four built-in game plugins start simultaneously on one bus.
        for (idx, &reg) in games::ALL.iter().enumerate() {
            let mut spec = collect_builtin(PluginOrder::builtin(idx as i64 + 1, 0), reg);
            spec.games.clear();
            specs.push(spec);
        }
        context.instances.add(specs);
        context.instances.configure_quietly(context);

        let (_, viewer) = t.plugin("viewer");
        let graph = viewer.graph();
        let services: Vec<String> = graph.services().into_iter().map(|s| s.name).collect();
        let members = graph.members(None);

        // A key is that of one control of a service, or of several cells of its slider.
        let mut per_service_keys: HashMap<String, BTreeSet<(u16, String)>> = HashMap::new();
        let among = |id: &str, control: &srs_plugin::control::Control| match control.kind {
            ControlKind::Pressure => control.group.clone(),
            _ => id.to_string(),
        };
        for &(id, raw_val) in PRESETS {
            assert!(!id.starts_with("io4.") && !id.starts_with("slider."), "raw preset: {id}");
            let member = resolve_member(id, &services, &members)
                .unwrap_or_else(|| panic!("preset '{id}' not declared by any service"));
            let ctrl = member.control().unwrap_or_else(|| panic!("preset '{id}' has no Control"));
            assert_eq!(ctrl.level, Level::Normal, "preset '{id}' must be Normal");

            let val = BindingValue::parse(raw_val).expect("preset value parses");
            match (ctrl.kind, val) {
                (ControlKind::Axis, BindingValue::Mouse) => {}
                (ControlKind::Pulse, BindingValue::Key(k)) => {
                    assert_eq!(member.kind, MemberKind::State);
                    let keys = per_service_keys.entry(member.service.clone()).or_default();
                    assert!(
                        keys.iter().all(|(key, of)| *key != k.0 || *of == among(id, &ctrl)),
                        "key collision on {id} ({raw_val})"
                    );
                    keys.insert((k.0, among(id, &ctrl)));
                }
                (ControlKind::Button | ControlKind::Pressure, BindingValue::Key(k)) => {
                    assert_eq!(member.kind, MemberKind::State);
                    let keys = per_service_keys.entry(member.service.clone()).or_default();
                    assert!(
                        keys.iter().all(|(key, of)| *key != k.0 || *of == among(id, &ctrl)),
                        "key collision on {id} ({raw_val})"
                    );
                    keys.insert((k.0, among(id, &ctrl)));
                }
                other => panic!("mismatch on preset '{id}': {other:?}"),
            }
        }
        context.instances.stop_all(context);
    }

    #[test]
    fn dotted_ids_and_subtables_resolve_regardless_of_dots() {
        let doc = TomlDoc::parse(
            "[keyboard]\n\
             chusan.slider.1 = 'Z'\n\
             io4.switch.0.2 = 'Space'\n\
             [keyboard.mai2]\n\
             p1_button1 = 'Q'\n",
        );
        let cfg_specs: Vec<_> = KeyboardConfig::describe()
            .into_iter()
            .map(|s| crate::config::Setting {
                key: s.key,
                kind: s.kind,
                default: None,
                range: s.range,
                level: crate::config::Level::Normal,
                secret: false,
                texts: Vec::new(),
            })
            .collect();
        let names = ["keyboard".to_string()].into();
        let (vals, complaints) = crate::config::resolve("keyboard", &cfg_specs, &doc, &names);
        assert!(complaints.is_empty(), "{complaints:?}");
        assert_eq!(vals.get("chusan.slider.1").and_then(|v| v.as_str()), Some("Z"));
        assert_eq!(vals.get("io4.switch.0.2").and_then(|v| v.as_str()), Some("Space"));
        assert_eq!(vals.get("mai2.p1_button1").and_then(|v| v.as_str()), Some("Q"));

        let services = vec!["io4".into(), "chusan".into(), "mai2".into(), "my.svc".into()];
        let members = vec![
            MemberInfo {
                service: "io4".into(),
                name: "switch.0.2".into(),
                kind: MemberKind::State,
                merge_mode: Some(MergeMode::Or),
                ref_target: None,
                transform: None,
                descriptor: Vec::new(),
            },
            MemberInfo {
                service: "chusan".into(),
                name: "slider.1".into(),
                kind: MemberKind::State,
                merge_mode: Some(MergeMode::Max),
                ref_target: None,
                transform: None,
                descriptor: Vec::new(),
            },
            MemberInfo {
                service: "my.svc".into(),
                name: "sub.btn".into(),
                kind: MemberKind::State,
                merge_mode: Some(MergeMode::Highest),
                ref_target: None,
                transform: None,
                descriptor: Vec::new(),
            },
        ];
        assert_eq!(
            resolve_member("io4.switch.0.2", &services, &members).unwrap().name,
            "switch.0.2"
        );
        assert_eq!(
            resolve_member("chusan.slider.1", &services, &members).unwrap().name,
            "slider.1"
        );
        assert_eq!(
            resolve_member("my.svc.sub.btn", &services, &members).unwrap().id(),
            "my.svc.sub.btn"
        );
    }

    #[test]
    fn rebinds_and_releases_connections_on_topology_changes() {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::parse("[keyboard]\n\"io4.switch.0.2\" = \"Space\"\n");
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDHD")));

        let io4_spec = builtin_spec(|reg| {
            reg.name("mock.io4").provides("io4").on_init(|ctx| {
                let exp = ctx.provide("io4")?;
                let sw = exp.state("switch.0.2", MergeMode::Or)?;
                exp.describe("switch.0.2", &srs_plugin::control::Control::button().advanced())?;
                let test = exp.state("test", MergeMode::Or)?;
                exp.describe("test", &srs_plugin::control::Control::button().advanced())?;
                let coin = exp.state("coin", MergeMode::Latest)?;
                exp.describe("coin", &srs_plugin::control::Control::pulse().advanced())?;
                ctx.on_stop(move || drop((sw, test, coin)));
                Ok(())
            });
        });
        let game_spec = builtin_spec(|reg| {
            reg.name("mock.game").provides("chusan").uses("io4").on_init(|ctx| {
                let io4 = ctx.service("io4")?;
                let exp = ctx.provide("chusan")?;
                exp.control(
                    "test",
                    io4.target("test"),
                    RefTransform::Identity,
                    srs_plugin::control::Control::button(),
                )?;
                exp.control(
                    "coin",
                    io4.target("coin"),
                    RefTransform::Identity,
                    srs_plugin::control::Control::pulse(),
                )?;
                Ok(())
            });
        });
        let kbd_spec = collect_builtin(PluginOrder::builtin(10, 0), register::<Keyboard>);

        context.instances.add([io4_spec, kbd_spec]);
        context.instances.configure_quietly(context);

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if bus.connections().iter().any(|c| {
                c.via_service == "io4" && c.via_member == "switch.0.2" && c.label == "Space"
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(bus
            .connections()
            .iter()
            .any(|c| c.via_service == "io4" && c.via_member == "switch.0.2" && c.label == "Space"));
        assert!(!bus.connections().iter().any(|c| c.via_service == "chusan"));

        // Dynamically add game service; settle and verify keyboard binds chusan.test + chusan.coin!
        context.instances.add([game_spec]);
        context.instances.configure_quietly(context);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            context.instances.settle(context);
            let conns = bus.connections();
            if conns
                .iter()
                .any(|c| c.via_service == "chusan" && c.via_member == "test" && c.label == "F1")
                && conns
                    .iter()
                    .any(|c| c.via_service == "chusan" && c.via_member == "coin" && c.label == "F3")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let conns = bus.connections();
        assert!(conns
            .iter()
            .any(|c| c.via_service == "chusan" && c.via_member == "test" && c.label == "F1"));
        assert!(conns
            .iter()
            .any(|c| c.via_service == "chusan" && c.via_member == "coin" && c.label == "F3"));

        // Disable mock.game; verify chusan connections disappear cleanly while io4.switch.0.2 stays!
        context.set_doc(Arc::new(TomlDoc::parse(
            "[keyboard]\n\"io4.switch.0.2\" = \"Space\"\n[mock.game]\nenable = false\n",
        )));
        context.instances.configure_quietly(context);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            context.instances.settle(context);
            if !bus.connections().iter().any(|c| c.via_service == "chusan") {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let conns = bus.connections();
        assert!(!conns.iter().any(|c| c.via_service == "chusan"));
        assert!(conns
            .iter()
            .any(|c| c.via_service == "io4" && c.via_member == "switch.0.2" && c.label == "Space"));

        context.instances.stop_all(context);
    }

    #[test]
    fn idle_keyboard_does_not_rebuild_periodically() {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::parse(
            "[keyboard]\n\"io4.switch.0.2\" = \"Space\"\n\"missing.control\" = \"A\"\n",
        );
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDHD")));

        let io4_spec = builtin_spec(|reg| {
            reg.name("mock.io4").provides("io4").on_init(|ctx| {
                let exp = ctx.provide("io4")?;
                let sw = exp.state("switch.0.2", MergeMode::Or)?;
                exp.describe("switch.0.2", &srs_plugin::control::Control::button().advanced())?;
                ctx.on_stop(move || drop(sw));
                Ok(())
            });
        });

        let rebuilds = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&rebuilds);
        let mut kbd_spec = collect_builtin(PluginOrder::builtin(10, 0), register::<Keyboard>);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        extern "C" fn init_counted(
            data: *mut std::ffi::c_void,
            ctx: *mut srs_plugin::abi::Handle,
        ) -> srs_plugin::abi::HResult {
            unsafe {
                let state = &*(data as *const (
                    Arc<AtomicUsize>,
                    Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>>,
                ));
                let rebuilds = Arc::clone(&state.0);
                let tx = Arc::clone(&state.1);
                srs_plugin::run_init(ctx, move |ctx| {
                    let config = KeyboardConfig::read(&ctx.settings());
                    let kbd = Keyboard::start_with_counter(ctx, config, rebuilds)?;
                    ctx.on_stop(move || drop(kbd));
                    if let Some(tx) = tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    Ok(())
                })
            }
        }
        let user_data = Box::into_raw(Box::new((counter, tx)));
        kbd_spec.init = init_counted;
        kbd_spec.init_data = crate::host::UserData(user_data.cast());

        context.instances.add([io4_spec, kbd_spec]);
        context.instances.configure_quietly(context);

        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if bus.connections().iter().any(|c| {
                c.via_service == "io4" && c.via_member == "switch.0.2" && c.label == "Space"
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // Let any single no-op topology wakeup from our own writer open + unmatched settle finish.
        std::thread::sleep(Duration::from_millis(350));
        let settled_count = rebuilds.load(Ordering::SeqCst);
        assert!(settled_count <= 4, "unexpected startup rebuild count: {settled_count}");

        // Idle for longer than the old 250ms/500ms polling intervals: zero additional rebuilds.
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(rebuilds.load(Ordering::SeqCst), settled_count);

        context.instances.stop_all(context);
        unsafe { drop(Box::from_raw(user_data)) };
    }

    #[test]
    fn pulse_event_control_delivers_key_press_with_label() {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::default();
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDHD")));

        let received = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&received);
        let io4_spec = builtin_spec(move |reg| {
            let seen = Arc::clone(&seen);
            reg.name("mock.io4").provides("io4").on_init(move |ctx| {
                let exp = ctx.provide("io4")?;
                let seen = Arc::clone(&seen);
                exp.state("coin", MergeMode::Latest)?.subscribe(false, move |u| {
                    if let Some(data) = u.data {
                        seen.lock().unwrap().push((
                            u.plugin_id,
                            u.label.to_string(),
                            data.to_vec(),
                        ));
                    }
                })?;
                exp.describe("coin", &srs_plugin::control::Control::pulse().advanced())?;
                Ok(())
            });
        });
        let game_spec = builtin_spec(|reg| {
            reg.name("mock.game").provides("chusan").uses("io4").on_init(|ctx| {
                let io4 = ctx.service("io4")?;
                let exp = ctx.provide("chusan")?;
                exp.control(
                    "coin",
                    io4.target("coin"),
                    RefTransform::Identity,
                    srs_plugin::control::Control::pulse(),
                )?;
                Ok(())
            });
        });
        let mut kbd_spec = collect_builtin(PluginOrder::builtin(10, 0), register::<Keyboard>);
        let coord_slot: Arc<Mutex<Option<Arc<Coordinator>>>> = Arc::default();
        let slot_for_init = Arc::clone(&coord_slot);
        extern "C" fn init_capture(
            data: *mut std::ffi::c_void,
            ctx: *mut srs_plugin::abi::Handle,
        ) -> srs_plugin::abi::HResult {
            unsafe {
                let slot = &*(data as *const Arc<Mutex<Option<Arc<Coordinator>>>>);
                let slot = Arc::clone(slot);
                srs_plugin::run_init(ctx, move |ctx| {
                    let config = KeyboardConfig::read(&ctx.settings());
                    let kbd =
                        Keyboard::start_with_counter(ctx, config, Arc::new(AtomicUsize::new(0)))?;
                    *slot.lock().unwrap() = Some(Arc::clone(&kbd.coord));
                    ctx.on_stop(move || drop(kbd));
                    Ok(())
                })
            }
        }
        let user_data = Box::into_raw(Box::new(slot_for_init));
        kbd_spec.init = init_capture;
        kbd_spec.init_data = crate::host::UserData(user_data.cast());

        context.instances.add([io4_spec, game_spec, kbd_spec]);
        context.instances.configure_quietly(context);

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            context.instances.settle(context);
            if bus
                .connections()
                .iter()
                .any(|c| c.via_service == "chusan" && c.via_member == "coin" && c.label == "F3")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let kbd_plugin = bus.find_plugin("keyboard").expect("keyboard plugin");
        let io4_plugin = bus.find_plugin("mock.io4").expect("mock.io4 plugin");
        let conn = bus
            .connections()
            .into_iter()
            .find(|c| c.via_service == "chusan" && c.via_member == "coin" && c.label == "F3")
            .expect("F3 coin publisher connection");
        assert_eq!(conn.plugin_id, kbd_plugin.id as u32);

        let coord = coord_slot.lock().unwrap().take().expect("captured keyboard coordinator");
        let snap = coord.snapshot.read().unwrap().clone();
        assert!(!snap.keys.is_empty());

        let f3 = Key::parse("F3").unwrap();
        let mut was_down = vec![false; snap.keys.len()];
        poll_keys(&snap.keys, &mut was_down, |k| k == f3);
        // Holding F3 down must not re-trigger pulse; release + press again triggers a second time.
        poll_keys(&snap.keys, &mut was_down, |k| k == f3);
        poll_keys(&snap.keys, &mut was_down, |_| false);
        poll_keys(&snap.keys, &mut was_down, |k| k == f3);

        io4_plugin.flush();
        assert_eq!(
            *received.lock().unwrap(),
            vec![
                (kbd_plugin.id as u32, "F3".to_string(), vec![]),
                (kbd_plugin.id as u32, "F3".to_string(), vec![]),
            ]
        );

        drop(coord);
        context.instances.stop_all(context);
        unsafe { drop(Box::from_raw(user_data)) };
    }

    #[test]
    fn event_driven_input_processor_sets_states_and_aliases_modifiers_immediately() {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        let doc = TomlDoc::parse(
            "[keyboard]\n\"game.btn\" = \"Shift\"\n\"game.pulse\" = \"F3\"\n\"game.axis\" = \"Mouse\"\n",
        );
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(doc), "SDEZ")));

        let svc_spec = builtin_spec(|reg| {
            reg.name("mock.game").provides("game").on_init(|ctx| {
                let exp = ctx.provide("game")?;
                let btn = exp.state("btn", MergeMode::Or)?;
                exp.describe("btn", &srs_plugin::control::Control::button())?;
                let pulse = exp.state("pulse", MergeMode::Latest)?;
                exp.describe("pulse", &srs_plugin::control::Control::pulse())?;
                let axis = exp.state("axis", MergeMode::Latest)?;
                exp.describe("axis", &srs_plugin::control::Control::axis())?;
                ctx.on_stop(move || drop((btn, pulse, axis)));
                Ok(())
            });
        });

        let mut kbd_spec = collect_builtin(PluginOrder::builtin(10, 0), register::<Keyboard>);
        let coord_slot: Arc<Mutex<Option<Arc<Coordinator>>>> = Arc::default();
        let slot_for_init = Arc::clone(&coord_slot);
        extern "C" fn init_capture(
            data: *mut std::ffi::c_void,
            ctx: *mut srs_plugin::abi::Handle,
        ) -> srs_plugin::abi::HResult {
            unsafe {
                let slot = &*(data as *const Arc<Mutex<Option<Arc<Coordinator>>>>);
                let slot = Arc::clone(slot);
                srs_plugin::run_init(ctx, move |ctx| {
                    let config = KeyboardConfig::read(&ctx.settings());
                    let kbd =
                        Keyboard::start_with_counter(ctx, config, Arc::new(AtomicUsize::new(0)))?;
                    *slot.lock().unwrap() = Some(Arc::clone(&kbd.coord));
                    ctx.on_stop(move || drop(kbd));
                    Ok(())
                })
            }
        }
        let user_data = Box::into_raw(Box::new(slot_for_init));
        kbd_spec.init = init_capture;
        kbd_spec.init_data = crate::host::UserData(user_data.cast());

        context.instances.add([svc_spec, kbd_spec]);
        context.instances.configure_quietly(context);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            context.instances.settle(context);
            if coord_slot
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| !c.snapshot.read().unwrap().keys.is_empty())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let coord = coord_slot.lock().unwrap().take().unwrap();
        let mut proc = InputProcessor::new();
        proc.sync(&coord, |_| false);

        let (_, watch_ctx) = TestBus { bus, context }.plugin_with("watcher", &[], &["game"]);
        let game = watch_ctx.service("game").unwrap();
        let btn = game.state("btn").unwrap();
        let pulse = game.state("pulse").unwrap();
        let axis = game.state("axis").unwrap();
        let pulse_hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&pulse_hits);
        let _sub = pulse
            .subscribe(false, move |u| {
                if u.data.is_some() {
                    hits_cb.fetch_add(1, Ordering::Relaxed);
                }
            })
            .unwrap();

        // Left Shift down -> generic Shift (0x10) pressed; Right Shift down then Left Shift up
        // must keep Shift held until Right Shift also releases.
        proc.on_key(0xA0, true);
        assert_eq!(btn.value(|d| d.map(<[u8]>::to_vec)), Some(vec![1]));
        proc.on_key(0xA1, true);
        proc.on_key(0xA0, false);
        assert_eq!(btn.value(|d| d.map(<[u8]>::to_vec)), Some(vec![1]));
        proc.on_key(0xA1, false);
        assert_eq!(btn.value(|d| d.map(<[u8]>::to_vec)), Some(vec![0]));

        // Repeated WM_KEYDOWN does not re-trigger pulse until key up + down.
        proc.on_key(Key::parse("F3").unwrap().0, true);
        proc.on_key(Key::parse("F3").unwrap().0, true);
        proc.on_key(Key::parse("F3").unwrap().0, false);
        proc.on_key(Key::parse("F3").unwrap().0, true);
        bus.find_plugin("watcher").unwrap().flush();
        assert_eq!(pulse_hits.load(Ordering::Relaxed), 2);

        // Mouse coordinate scaling updates axis immediately and deduplicates identical positions.
        proc.on_mouse_x(0, 1000);
        assert_eq!(axis.value(|d| d.map(<[u8]>::to_vec)), Some(i16::MIN.to_le_bytes().to_vec()));
        proc.on_mouse_x(1000, 1000);
        assert_eq!(axis.value(|d| d.map(<[u8]>::to_vec)), Some(i16::MAX.to_le_bytes().to_vec()));

        // Reconciling a missed pulse release + press delivers once without double-triggering on poll handoff.
        let f3 = Key::parse("F3").unwrap();
        assert!(proc.reconcile(|_| false, None, 1000));
        assert!(proc.reconcile(|k| k == f3, None, 1000));
        bus.find_plugin("watcher").unwrap().flush();
        assert_eq!(pulse_hits.load(Ordering::Relaxed), 3);
        // Polling the same held state does not re-trigger the pulse.
        poll_keys(&proc.snap.keys, &mut proc.was_down, |k| k == f3);
        bus.find_plugin("watcher").unwrap().flush();
        assert_eq!(pulse_hits.load(Ordering::Relaxed), 3);
        assert!(proc.reconcile(|_| false, None, 1000));
        assert!(!proc.reconcile(|_| false, None, 1000));

        drop(coord);
        context.instances.stop_all(context);
        unsafe { drop(Box::from_raw(user_data)) };
    }

    #[test]
    fn hook_health_decision_logic_handles_uipi_transient_races_and_silent_hooks() {
        let mut health = HookHealth::default();

        // Healthy hook with matching state stays in hook mode.
        assert_eq!(health.observe(0, false, false), None);
        assert_eq!(health.observe(5, false, false), None);

        // Single transient race followed by hook delivery resets streak and does not switch.
        assert_eq!(health.observe(5, true, false), None);
        assert_eq!(health.observe(6, false, false), None);

        // Two mismatches with zero hook deliveries in between (even with idle ticks between)
        // triggers HookSilentMismatch.
        assert_eq!(health.observe(6, true, false), None);
        assert_eq!(health.observe(6, false, false), None);
        assert_eq!(health.observe(6, true, false), Some(FallbackReason::HookSilentMismatch));

        // Higher-integrity foreground triggers immediately regardless of mismatch streak.
        let mut fresh = HookHealth::default();
        assert_eq!(fresh.observe(10, false, true), Some(FallbackReason::HigherIntegrityForeground));
    }
}
