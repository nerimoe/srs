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
//! Input is raw input (`WM_INPUT`, of the keyboard, and of the mouse while a `Mouse` axis is
//! bound), which Windows sends to a window of a thread of its own whatever is in the foreground:
//! each event says which key went down or up, or how far the mouse moved. That is all there is
//! to the state of a key here. Nothing asks Windows how a key is, which it would answer with what
//! was before when asked while it tells of a change, and nothing waits on a timer.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, FALSE, HANDLE, HWND, LPARAM, POINT, TRUE, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent, INFINITE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VSC_TO_VK_EX};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RAWKEYBOARD, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorPos, GetSystemMetrics,
    MsgWaitForMultipleObjectsEx, PeekMessageW, HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE,
    QS_ALLINPUT, SM_CXSCREEN, WM_INPUT, WM_QUIT,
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
                    "Plays the game with the keyboard and the mouse. The usual controls have keys already. \"Mouse\" for a lever or another axis, \"\" for no key.",
                )
                .text(
                    "zh",
                    "键盘",
                    "用键盘和鼠标操作游戏。常用操作已有预设。摇杆等轴向操作可绑定为 \"Mouse\"，留空 \"\" 则不绑定。",
                )
                .text(
                    "ja",
                    "キーボード",
                    "キーボードとマウスでゲームを操作します。よく使う操作にはキーが割り当て済みです。レバーなどの軸には \"Mouse\"、割り当てない場合は \"\" とします。",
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
    const CATEGORY: srs_plugin::Category = srs_sega::category::INPUT;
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
        // Before the first rebuild, so that no change after it goes unnoticed: the coordinator
        // is woken when services, members, refs, or connections change.
        let topo_coord = Arc::clone(&coord);
        ctx.on_topology(move |_| topo_coord.signal_rebuild())?;
        coord.rebuild();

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

        // The thread that hears of keys and of the mouse, see `run_input`.
        let input_coord = Arc::clone(&coord);
        let stop_event = WinEvent::new_manual();
        let stop_signal = stop_event.as_ref().map(|e| e.0 as usize).unwrap_or(0);
        ctx.spawn("input", move |stop| {
            let _keep_stop = stop_event;
            if let Err(why) = run_input(&stop, &input_coord, stop_signal as HANDLE) {
                input_coord.ctx.log(format!("keys and the mouse are not heard: {why}"));
            }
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

/// What is down, and where the mouse is, as raw input has told: each key under its virtual key
/// code, both sides of Shift, Ctrl and Alt under their own and under the one that stands for
/// either.
struct InputProcessor {
    seen_gen: u64,
    snap: Arc<Snapshot>,
    /// Whether each key of `snap` was down, by position: nothing allocates per event.
    was_down: Vec<bool>,
    /// Whether each key there is is down.
    held: [bool; 256],
    last_mouse: Option<i16>,
    /// Where a mouse that says how far it has moved is, in pixels from the left of the screen.
    mouse_at: Option<i32>,
}

impl InputProcessor {
    fn new() -> Self {
        Self {
            seen_gen: u64::MAX,
            snap: Arc::default(),
            was_down: Vec::new(),
            held: [false; 256],
            last_mouse: None,
            mouse_at: None,
        }
    }

    /// Takes the bindings that there are now, if they have changed.
    fn sync(&mut self, coord: &Coordinator) {
        let gen = coord.snapshot_gen.load(Ordering::Acquire);
        if gen == self.seen_gen {
            return;
        }
        let next = coord.snapshot.read().unwrap().clone();
        // A key held on a handle that stays is still held; a key that is newly bound is as the
        // events have left it.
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
        let held = &self.held;
        poll_keys(&self.snap.keys, &mut self.was_down, |key| held[key.0 as usize & 0xFF]);
        if self.snap.mice.is_empty() {
            self.last_mouse = None;
            self.mouse_at = None;
        }
    }

    fn apply_vk(&mut self, target_vk: u16, down: bool) {
        self.held[target_vk as usize & 0xFF] = down;
        for (entry, prev) in self.snap.keys.iter().zip(self.was_down.iter_mut()) {
            if entry.key.0 == target_vk {
                apply_key_edge(entry, prev, down);
            }
        }
    }

    /// A key has gone down or up. Of Shift, Ctrl and Alt, `vk` is the left or the right one
    /// (`0xA0..=0xA5`), and the key that stands for either is down while one of them is.
    fn on_key(&mut self, vk: u16, down: bool) {
        self.apply_vk(vk, down);
        if let Some(idx) = (0xA0u16..=0xA5).position(|code| code == vk) {
            let pair = 0xA0 + (idx & !1);
            let generic_vk = 0x10 + (idx as u16 / 2);
            self.apply_vk(generic_vk, self.held[pair] || self.held[pair + 1]);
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

    /// The mouse has moved. One that says where it is (a tablet, a remote desktop) says it as
    /// `x` of 65535 across; any other says how many pixels it went, from where the pointer was
    /// (`pointer_x`) when it was first heard of, and no further than the screen is wide.
    fn on_mouse_move(&mut self, absolute: bool, x: i32, pointer_x: impl FnOnce() -> i32) {
        if self.snap.mice.is_empty() {
            self.mouse_at = None;
            return;
        }
        if absolute {
            return self.on_mouse_x(x, u16::MAX as i32);
        }
        let width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
        let at = self.mouse_at.unwrap_or_else(pointer_x).saturating_add(x).clamp(0, width);
        self.mouse_at = Some(at);
        self.on_mouse_x(at, width);
    }

    /// One `WM_INPUT`.
    fn on_raw(&mut self, input: LPARAM) {
        let mut raw: RAWINPUT = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of::<RAWINPUT>() as u32;
        let header = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let data = (&mut raw as *mut RAWINPUT).cast();
        let got =
            unsafe { GetRawInputData(input as HRAWINPUT, RID_INPUT, data, &mut size, header) };
        // What is neither a key nor the mouse does not fit, and is not asked for.
        if got == u32::MAX {
            return;
        }
        match raw.header.dwType {
            RIM_TYPEKEYBOARD => {
                let key = unsafe { raw.data.keyboard };
                if let Some(vk) = key_of(&key) {
                    self.on_key(vk, key.Flags & RI_KEY_BREAK == 0);
                }
            }
            RIM_TYPEMOUSE => {
                let mouse = unsafe { raw.data.mouse };
                let absolute = mouse.usFlags & MOUSE_MOVE_ABSOLUTE != 0;
                if absolute || mouse.lLastX != 0 {
                    self.on_mouse_move(absolute, mouse.lLastX, pointer_x);
                }
            }
            _ => {}
        }
    }
}

/// `RAWKEYBOARD::Flags`: the key went up.
const RI_KEY_BREAK: u16 = 1;
/// `RAWKEYBOARD::Flags`: of two keys of a kind, the one further right (Ctrl, Alt).
const RI_KEY_E0: u16 = 2;
/// `RAWMOUSE::usFlags`: the mouse says where it is, not how far it has moved.
const MOUSE_MOVE_ABSOLUTE: u16 = 1;

/// The key that a raw keyboard event is about. Shift, Ctrl and Alt come as the key that stands
/// for either side, and which side it was is in the scan code or in a flag. Nothing for what is no
/// key: a part of a longer sequence, as keyboards send them for some keys.
fn key_of(key: &RAWKEYBOARD) -> Option<u16> {
    let right = key.Flags & RI_KEY_E0 != 0;
    match key.VKey {
        0 | 0xFF => None,
        0x10 => match unsafe { MapVirtualKeyW(key.MakeCode as u32, MAPVK_VSC_TO_VK_EX) } {
            0xA1 => Some(0xA1),
            _ => Some(0xA0),
        },
        0x11 => Some(if right { 0xA3 } else { 0xA2 }),
        0x12 => Some(if right { 0xA5 } else { 0xA4 }),
        vk => Some(vk),
    }
}

fn pointer_x() -> i32 {
    let mut point = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut point) };
    point.x
}

/// A window that nobody sees, for Windows to send raw input to.
struct InputWindow(HWND);

impl Drop for InputWindow {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

/// Raw input devices: the usage page is 1, and the usage this.
const KEYBOARD: u16 = 6;
const MOUSE: u16 = 2;

impl InputWindow {
    fn new() -> std::result::Result<Self, String> {
        // A class that Windows has anyway: all that the window does is to be sent to.
        let class: Vec<u16> = "Static\0".encode_utf16().collect();
        let hwnd = unsafe {
            let (name, none) = (class.as_ptr(), std::ptr::null_mut());
            let instance = GetModuleHandleW(std::ptr::null());
            CreateWindowExW(0, name, name, 0, 0, 0, 0, 0, HWND_MESSAGE, none, instance, none)
        };
        match hwnd.is_null() {
            true => Err(format!("no window for raw input: {}", std::io::Error::last_os_error())),
            false => Ok(Self(hwnd)),
        }
    }

    /// Has Windows send the input of all devices of `usage` here, whatever is in the foreground,
    /// or no longer.
    fn listen(&self, usage: u16, on: bool) -> std::result::Result<(), String> {
        let device = RAWINPUTDEVICE {
            usUsagePage: 1,
            usUsage: usage,
            dwFlags: if on { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
            hwndTarget: if on { self.0 } else { std::ptr::null_mut() },
        };
        let size = std::mem::size_of::<RAWINPUTDEVICE>() as u32;
        match unsafe { RegisterRawInputDevices(&device, 1, size) } {
            0 => Err(format!("no raw input: {}", std::io::Error::last_os_error())),
            _ => Ok(()),
        }
    }
}

/// Hears of keys, and of the mouse while something is bound to it, until the plugin stops: what
/// Windows sends, and that the bindings have changed.
fn run_input(
    stop: &srs_plugin::Stop,
    coord: &Coordinator,
    stop_event: HANDLE,
) -> std::result::Result<(), String> {
    let wake = coord.input_wake.as_ref().filter(|_| !stop_event.is_null());
    let wake = wake.ok_or("no event to wake the thread with")?;
    let window = InputWindow::new()?;
    window.listen(KEYBOARD, true)?;
    let mut proc = InputProcessor::new();
    let mut mouse = false;
    let handles = [stop_event, wake.0];
    loop {
        wake.reset();
        proc.sync(coord);
        let need_mouse = !proc.snap.mice.is_empty();
        if need_mouse != mouse {
            window.listen(MOUSE, need_mouse)?;
            mouse = need_mouse;
        }
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            match msg.message {
                WM_QUIT => return Ok(()),
                WM_INPUT => proc.on_raw(msg.lParam),
                _ => {}
            }
            // Also for raw input, which Windows frees then.
            unsafe { DispatchMessageW(&msg) };
        }
        if stop.is_set() {
            return Ok(());
        }
        let count = handles.len() as u32;
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(
                count,
                handles.as_ptr(),
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if wait == WAIT_OBJECT_0 || wait == WAIT_FAILED || stop.is_set() {
            return Ok(());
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
        // Read as far as the list goes: how the line ends depends on how the file was checked out.
        let names = page.split_once("const NAMES = ").unwrap().1;
        let names: Vec<String> =
            serde_json::Deserializer::from_str(names).into_iter().next().unwrap().unwrap();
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
        proc.sync(&coord);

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

        // A mouse that says how far it has moved starts where the pointer is, and stops at the
        // edges of the screen; one that says where it is says so of 65535.
        let width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
        proc.on_mouse_move(false, -5, || 5);
        assert_eq!(axis.value(|d| d.map(<[u8]>::to_vec)), Some(i16::MIN.to_le_bytes().to_vec()));
        proc.on_mouse_move(false, 3 * width, || unreachable!("it is known where it is"));
        assert_eq!(axis.value(|d| d.map(<[u8]>::to_vec)), Some(i16::MAX.to_le_bytes().to_vec()));
        proc.on_mouse_move(true, 0, || unreachable!());
        assert_eq!(axis.value(|d| d.map(<[u8]>::to_vec)), Some(i16::MIN.to_le_bytes().to_vec()));

        drop(coord);
        context.instances.stop_all(context);
        unsafe { drop(Box::from_raw(user_data)) };
    }

    #[test]
    fn raw_keys_are_told_apart_by_their_side() {
        let key = |vk: u16, make: u16, flags: u16| RAWKEYBOARD {
            MakeCode: make,
            Flags: flags,
            Reserved: 0,
            VKey: vk,
            Message: 0,
            ExtraInformation: 0,
        };
        // Ctrl and Alt say which side in a flag, Shift in its scan code.
        assert_eq!(key_of(&key(0x11, 0x1D, 0)), Some(0xA2));
        assert_eq!(key_of(&key(0x11, 0x1D, RI_KEY_E0)), Some(0xA3));
        assert_eq!(key_of(&key(0x12, 0x38, RI_KEY_E0 | RI_KEY_BREAK)), Some(0xA5));
        assert_eq!(key_of(&key(0x10, 0x2A, 0)), Some(0xA0));
        assert_eq!(key_of(&key(0x10, 0x36, 0)), Some(0xA1));
        // One that was pressed by a program, without a scan code, is the left one.
        assert_eq!(key_of(&key(0x10, 0, 0)), Some(0xA0));
        assert_eq!(key_of(&key(0x72, 0x3D, 0)), Some(0x72));
        // What keyboards send in front of some keys is no key.
        assert_eq!(key_of(&key(0xFF, 0x2A, RI_KEY_E0)), None);
    }
}
