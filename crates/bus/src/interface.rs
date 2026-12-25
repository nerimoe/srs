//! What plugins offer each other. An interface has two kinds of members:
//!
//! - state: multi-source merged state with core-executed merge modes and async change subscriptions
//! - hook: single ordered chain (`Flow::Continue` / `Flow::Stop`), ordered by plugin priority. Of an
//!   exclusive one, only the first handler is ever called

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use winhook::dprintf;

use crate::plugin::{Entered, HandleToken, Plugin};

const SLOW_HANDLER: Duration = Duration::from_millis(50);
const SLOW_LOG_INTERVAL: Duration = Duration::from_secs(5);

fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = EPOCH.get_or_init(Instant::now);
    (epoch.elapsed().as_millis() as u64).saturating_add(1)
}

fn should_warn(last_ms: &AtomicU64) -> bool {
    let now = now_ms();
    let interval = SLOW_LOG_INTERVAL.as_millis() as u64;
    let prev = last_ms.load(Ordering::Relaxed);
    if prev != 0 && now.saturating_sub(prev) < interval {
        return false;
    }
    last_ms.compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
}

fn empty_bytes() -> Arc<[u8]> {
    static EMPTY: OnceLock<Arc<[u8]>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::from(&[][..])).clone()
}

/// Removes everything of `plugin` from a copy-on-write list.
pub(crate) fn without<T: Clone>(
    list: &[T],
    plugin: &Plugin,
    owner: fn(&T) -> &Arc<Plugin>,
) -> Arc<[T]> {
    list.iter().filter(|e| !std::ptr::eq(Arc::as_ptr(owner(e)), plugin)).cloned().collect()
}

pub type HookHandler = dyn Fn(&mut HookBuf<'_>) -> HookFlow + Send + Sync;
pub type HookFn = Arc<HookHandler>;

/// How multiple connection sources of a [`State`] are merged into its value by the core.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MergeMode {
    /// Highest-priority plugin first, breaking ties by newest connection.
    #[default]
    Highest = 0,
    /// Bitwise OR across all sources.
    Or = 1,
    /// Bytewise maximum across all sources.
    Max = 2,
    /// Source whose data last actually changed (`changed_rev`), ties broken by highest priority.
    Latest = 3,
    /// Text lines merged by their first whitespace-separated token, highest priority wins per key.
    Keyed = 4,
}

impl MergeMode {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Highest),
            1 => Some(Self::Or),
            2 => Some(Self::Max),
            3 => Some(Self::Latest),
            4 => Some(Self::Keyed),
            _ => None,
        }
    }
}

/// Declarative transform executed by the core on a [`State`] reference.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RefTransform {
    #[default]
    Identity,
    /// Maps individual bits between little-endian bitmaps of `src_len` and `dst_len` bytes (`1..=8`).
    BitRemap { src_len: u8, dst_len: u8, pairs: Arc<[(u8, u8)]> },
    /// Converts `i16` LE (`self`) <-> `u16` LE (`target`): `u16 = (i16 as i32 + offset)`, then `!` if `invert`.
    IntConvert { offset: i32, invert: bool },
}

impl RefTransform {
    pub fn encode<'a>(&self, data: &'a [u8], scratch: &'a mut [u8; 8]) -> Option<&'a [u8]> {
        match self {
            Self::Identity => Some(data),
            Self::BitRemap { src_len, dst_len, pairs } => {
                let (s_len, d_len) = (*src_len as usize, *dst_len as usize);
                if !(1..=8).contains(&s_len) || !(1..=8).contains(&d_len) || data.len() != s_len {
                    return None;
                }
                let mut src = 0u64;
                for (i, &b) in data.iter().enumerate() {
                    src |= u64::from(b) << (i * 8);
                }
                let mut dst = 0u64;
                for &(from, to) in pairs.iter() {
                    if (from as usize) < s_len * 8
                        && (to as usize) < d_len * 8
                        && (src & (1u64 << from)) != 0
                    {
                        dst |= 1u64 << to;
                    }
                }
                scratch[..d_len].copy_from_slice(&dst.to_le_bytes()[..d_len]);
                Some(&scratch[..d_len])
            }
            Self::IntConvert { offset, invert } => {
                let &[a, b] = data else { return None };
                let val = i16::from_le_bytes([a, b]) as i32;
                let shifted = val.checked_add(*offset)?.clamp(0, u16::MAX as i32) as u16;
                let out = if *invert { !shifted } else { shifted };
                scratch[..2].copy_from_slice(&out.to_le_bytes());
                Some(&scratch[..2])
            }
        }
    }

    pub fn decode<'a>(&self, data: &'a [u8], scratch: &'a mut [u8; 8]) -> Option<&'a [u8]> {
        match self {
            Self::Identity => Some(data),
            Self::BitRemap { src_len, dst_len, pairs } => {
                let (s_len, d_len) = (*src_len as usize, *dst_len as usize);
                if !(1..=8).contains(&s_len) || !(1..=8).contains(&d_len) || data.len() != d_len {
                    return None;
                }
                let mut dst = 0u64;
                for (i, &b) in data.iter().enumerate() {
                    dst |= u64::from(b) << (i * 8);
                }
                let mut src = 0u64;
                for &(from, to) in pairs.iter() {
                    if (from as usize) < s_len * 8
                        && (to as usize) < d_len * 8
                        && (dst & (1u64 << to)) != 0
                    {
                        src |= 1u64 << from;
                    }
                }
                scratch[..s_len].copy_from_slice(&src.to_le_bytes()[..s_len]);
                Some(&scratch[..s_len])
            }
            Self::IntConvert { offset, invert } => {
                let &[a, b] = data else { return None };
                let raw = u16::from_le_bytes([a, b]);
                let uninverted = if *invert { !raw } else { raw };
                let val = (uninverted as i32)
                    .checked_sub(*offset)?
                    .clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                scratch[..2].copy_from_slice(&val.to_le_bytes());
                Some(&scratch[..2])
            }
        }
    }
}

/// Kind of a member offered on a service [`Interface`].
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberKind {
    State = 0,
    Hook = 1,
}

/// Metadata for a live service on the bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceInfo {
    pub name: String,
    pub provider_id: u32,
    pub provider_name: String,
}

/// Metadata for a member on a service, including merge mode, ref edge, transform, and descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberInfo {
    pub service: String,
    pub name: String,
    pub kind: MemberKind,
    pub merge_mode: Option<MergeMode>,
    pub ref_target: Option<(String, String)>,
    pub transform: Option<RefTransform>,
    pub descriptor: Arc<[u8]>,
}

/// Metadata for an active writer connection on the bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionInfo {
    pub id: u64,
    pub plugin_id: u32,
    pub plugin_name: String,
    pub via_service: String,
    pub via_member: String,
    pub label: String,
    /// The state does not hear it, see [`crate::Ignore`].
    pub ignored: bool,
}

/// A plugin that hears a member: what a state is set to, or the calls of a hook, which it handles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerInfo {
    pub plugin_id: u32,
    pub plugin_name: String,
    pub service: String,
    pub member: String,
}

/// Snapshot of a single source row passed to [`State::for_each_source`].
pub struct StateSource<'a> {
    pub plugin_id: u32,
    pub plugin_name: &'a CStr,
    pub label: &'a CStr,
    pub conn_id: u64,
    pub rev: u64,
    pub changed_rev: u64,
    pub data: &'a [u8],
}

/// Asynchronous state change notification delivered to subscribers on their own plugin queue.
pub struct StateUpdate<'a> {
    pub plugin_id: u32,
    pub plugin_name: &'a CStr,
    /// The connection that set or released, as in [`StateSource::conn_id`] and
    /// [`ConnectionInfo::id`]: one plugin may hold several with the same label.
    pub conn_id: u64,
    pub label: &'a CStr,
    /// `Some(bytes)` on `set`, `None` on `release` / connection close / plugin stop.
    pub data: Option<&'a [u8]>,
    /// Merged state value right after this update (a consistent snapshot).
    pub value: Option<&'a [u8]>,
    /// `true` if the merged `value` changed as a result of this update.
    pub changed: bool,
}

pub type StateUpdateFn = Arc<dyn Fn(StateUpdate<'_>) + Send + Sync>;

/// An active writer handle registered on the bus for a [`State`].
pub struct Connection {
    pub id: u64,
    pub plugin: Arc<Plugin>,
    pub via_service: String,
    pub via_member: String,
    pub label: String,
    pub c_label: CString,
    state_root: Arc<State>,
    alive: AtomicBool,
    /// The state does not hear it, see [`crate::Ignore`]. Changed under the lock of the state.
    ignored: AtomicBool,
    bus_connections: Weak<RwLock<Vec<Arc<Connection>>>>,
    topology: Weak<ChangeWatch>,
}

impl Connection {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: u64,
        plugin: Arc<Plugin>,
        via_service: String,
        via_member: String,
        label: String,
        state_root: Arc<State>,
        bus_connections: Weak<RwLock<Vec<Arc<Connection>>>>,
        topology: Weak<ChangeWatch>,
    ) -> Self {
        let c_label = CString::new(label.as_str()).unwrap_or_default();
        Self {
            id,
            plugin,
            via_service,
            via_member,
            label,
            c_label,
            state_root,
            alive: AtomicBool::new(true),
            ignored: AtomicBool::new(false),
            bus_connections,
            topology,
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && self.plugin.alive()
    }

    /// Whether the state does not hear what this connection sets, see [`crate::Ignore`].
    pub fn is_ignored(&self) -> bool {
        self.ignored.load(Ordering::Acquire)
    }

    /// The state that it sets, whichever reference it was opened by.
    pub(crate) fn root(&self) -> &Arc<State> {
        &self.state_root
    }

    /// Removes this connection and any state row it owns from the bus.
    pub fn close(&self) {
        if !self.alive.swap(false, Ordering::AcqRel) {
            return;
        }
        self.state_root.remove_connection(self.id);
        if let Some(conns) = self.bus_connections.upgrade() {
            conns.write().unwrap().retain(|c| c.id != self.id);
        }
        if let Some(topo) = self.topology.upgrade() {
            topo.notify();
        }
    }

    pub fn info(&self) -> ConnectionInfo {
        ConnectionInfo {
            ignored: self.is_ignored(),
            id: self.id,
            plugin_id: self.plugin.id as u32,
            plugin_name: self.plugin.name.clone(),
            via_service: self.via_service.clone(),
            via_member: self.via_member.clone(),
            label: self.label.clone(),
        }
    }
}

#[derive(Clone)]
struct Entry {
    conn: Arc<Connection>,
    rev: u64,
    changed_rev: u64,
    data: Arc<[u8]>,
}

#[derive(Clone)]
struct Subscriber {
    id: u64,
    plugin: Arc<Plugin>,
    callback: StateUpdateFn,
    feeds: Arc<Feeds>,
}

/// The states that a subscription's callback may set, see [`Subscription::feeds`].
#[derive(Default)]
struct Feeds(Mutex<Vec<Weak<State>>>);

impl Feeds {
    fn targets(&self) -> Vec<Arc<State>> {
        self.0.lock().unwrap().iter().filter_map(Weak::upgrade).collect()
    }
}

/// Pending marks for the deliveries of one `set`, by subscriber, see [`State::plan_marks`].
type JobMarks = Vec<(u64, Vec<PendingMark>)>;

struct StateInner {
    mode: MergeMode,
    next_rev: u64,
    next_sub_id: u64,
    /// Highest-priority plugin first, breaking ties by newest connection.
    entries: Vec<Entry>,
    /// Cached immutable slice of `entries` for lock-free iteration in `for_each_source`.
    entries_cache: Option<Arc<[Entry]>>,
    /// Synchronously recomputed merge result.
    value: Option<Arc<[u8]>>,
    subs: Vec<Subscriber>,
}

impl StateInner {
    fn new(mode: MergeMode) -> Self {
        Self {
            mode,
            next_rev: 0,
            next_sub_id: 0,
            entries: Vec::new(),
            entries_cache: None,
            value: None,
            subs: Vec::new(),
        }
    }

    fn entries_snapshot(&mut self) -> Arc<[Entry]> {
        if let Some(cache) = &self.entries_cache {
            return cache.clone();
        }
        let arc: Arc<[Entry]> = self.entries.as_slice().into();
        self.entries_cache = Some(arc.clone());
        arc
    }

    fn recompute(&mut self) -> bool {
        let next = if self.entries.iter().any(|e| e.conn.is_ignored()) {
            let heard: Vec<Entry> =
                self.entries.iter().filter(|e| !e.conn.is_ignored()).cloned().collect();
            merge_entries(self.mode, &heard)
        } else {
            merge_entries(self.mode, &self.entries)
        };
        let changed = self.value.as_deref() != next.as_deref();
        self.value = next;
        changed
    }

    /// Queues the update for every subscriber. A delivery whose callback feeds mirrored answers
    /// takes their pending marks along, which keeps them pending until the callback has run.
    fn post_update(
        &self,
        conn: &Connection,
        data: Option<Arc<[u8]>>,
        value: Option<Arc<[u8]>>,
        changed: bool,
        marks: &mut JobMarks,
    ) {
        if self.subs.is_empty() {
            return;
        }
        let plugin_id = conn.plugin.id as u32;
        let conn_id = conn.id;
        let plugin_name = conn.plugin.c_name.clone();
        let label = conn.c_label.clone();
        for sub in &self.subs {
            if !sub.plugin.alive() {
                continue;
            }
            let held = match marks.iter_mut().find(|(id, _)| *id == sub.id) {
                Some((_, held)) => std::mem::take(held),
                None => Vec::new(),
            };
            let (plugin_name, label) = (plugin_name.clone(), label.clone());
            let (data, value, callback) = (data.clone(), value.clone(), sub.callback.clone());
            let marked = !held.is_empty();
            let job = move || {
                callback(StateUpdate {
                    plugin_id,
                    plugin_name: &plugin_name,
                    conn_id,
                    label: &label,
                    data: data.as_deref(),
                    value: value.as_deref(),
                    changed,
                });
                drop(held);
            };
            sub.plugin.post_marked(job, marked);
        }
    }
}

fn merge_entries(mode: MergeMode, entries: &[Entry]) -> Option<Arc<[u8]>> {
    if entries.is_empty() {
        return None;
    }
    match mode {
        MergeMode::Highest => Some(entries[0].data.clone()),
        MergeMode::Latest => {
            let mut best = &entries[0];
            for e in &entries[1..] {
                if e.changed_rev > best.changed_rev {
                    best = e;
                }
            }
            Some(best.data.clone())
        }
        MergeMode::Or => {
            if entries.len() == 1 {
                return Some(entries[0].data.clone());
            }
            let max_len = entries.iter().map(|e| e.data.len()).max().unwrap_or(0);
            let mut out = vec![0u8; max_len];
            for e in entries {
                for (dst, &src) in out.iter_mut().zip(e.data.iter()) {
                    *dst |= src;
                }
            }
            Some(out.into())
        }
        MergeMode::Max => {
            if entries.len() == 1 {
                return Some(entries[0].data.clone());
            }
            let max_len = entries.iter().map(|e| e.data.len()).max().unwrap_or(0);
            let mut out = vec![0u8; max_len];
            for e in entries {
                for (dst, &src) in out.iter_mut().zip(e.data.iter()) {
                    *dst = (*dst).max(src);
                }
            }
            Some(out.into())
        }
        MergeMode::Keyed => {
            let mut seen = HashSet::new();
            let mut merged: BTreeMap<&str, &str> = BTreeMap::new();
            for e in entries {
                let Ok(text) = std::str::from_utf8(&e.data) else { continue };
                for raw_line in text.lines() {
                    let trimmed = raw_line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Some(key) = trimmed.split_whitespace().next() else {
                        continue;
                    };
                    if seen.insert(key) {
                        merged.insert(key, trimmed);
                    }
                }
            }
            if merged.is_empty() {
                return Some(empty_bytes());
            }
            let out: Vec<&str> = merged.into_values().collect();
            Some(out.join("\n").into_bytes().into())
        }
    }
}

/// Coalesces mutations into a lightweight monotonic version number with wakeups.
#[derive(Default)]
pub struct ChangeWatch {
    seq: AtomicU64,
    waiters: AtomicUsize,
    wake: (Mutex<u64>, Condvar),
}

struct WaiterGuard<'a>(&'a AtomicUsize);

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ChangeWatch {
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub fn notify(&self) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        if self.waiters.load(Ordering::SeqCst) > 0 {
            *self.wake.0.lock().unwrap() = seq;
            self.wake.1.notify_all();
        }
    }

    pub fn wait_changed(&self, seen: u64, timeout: Duration) -> u64 {
        self.wait_changed_while(seen, timeout, || true)
    }

    pub fn wait_changed_while(
        &self,
        seen: u64,
        timeout: Duration,
        mut keep_waiting: impl FnMut() -> bool,
    ) -> u64 {
        self.waiters.fetch_add(1, Ordering::SeqCst);
        let _guard = WaiterGuard(&self.waiters);
        if self.seq.load(Ordering::SeqCst) == seen && keep_waiting() {
            let guard = self.wake.0.lock().unwrap();
            let _ = self.wake.1.wait_timeout_while(guard, timeout, |_| {
                self.seq.load(Ordering::Acquire) == seen && keep_waiting()
            });
        }
        self.seq.load(Ordering::Acquire)
    }
}

/// A subscription that ends when dropped, see [`State::subscribe`].
#[must_use = "dropping a bus::Subscription immediately unsubscribes"]
pub struct Subscription {
    state: Arc<State>,
    id: u64,
    gate: Arc<Gate>,
    plugin: Arc<Plugin>,
    token: Option<HandleToken>,
    feeds: Arc<Feeds>,
}

impl Subscription {
    /// Declares that the callback may set `target`, so that answers mirrored from `target` count
    /// as pending from the moment this subscription gets an update until its callback has run.
    pub fn feeds(&self, target: &Arc<State>) {
        let target = Arc::downgrade(&target.root());
        let StateKind::Owned { inner, edges, .. } = &self.state.kind else {
            return;
        };
        // A subscription counts as one edge while it feeds anything, see `State::unsubscribe`,
        // which takes it back under the same lock; one that has ended counts no more.
        let guard = inner.lock().unwrap();
        if !guard.subs.iter().any(|s| s.id == self.id) {
            return;
        }
        let mut list = self.feeds.0.lock().unwrap();
        let counted = !list.is_empty();
        list.retain(|w| w.strong_count() > 0);
        if !list.iter().any(|w| w.ptr_eq(&target)) {
            list.push(target);
        }
        if !counted {
            edges.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl Drop for Subscription {
    /// Once this returns, the callback runs no more and is not running, unless it is the one
    /// dropping it or the plugin hung while stopping, so that whatever it uses may go.
    fn drop(&mut self) {
        if self.plugin.is_hung() {
            self.gate.stop();
        } else {
            self.gate.close();
        }
        if let Some(token) = self.token.take() {
            self.plugin.disown_handle(token);
        }
        self.state.unsubscribe(self.id);
    }
}

/// Whether a subscription still delivers, whether its callback is running and where, and the
/// callback itself so it can be dropped as soon as no call can run.
struct Gate {
    /// `(closed, the thread running the callback, the callback)`
    state: Mutex<(bool, Option<std::thread::ThreadId>, Option<StateUpdateFn>)>,
    left: Condvar,
}

impl Gate {
    fn new(callback: StateUpdateFn) -> Self {
        Self { state: Mutex::new((false, None, Some(callback))), left: Condvar::new() }
    }

    fn enter(&self) -> Option<StateUpdateFn> {
        let mut state = self.state.lock().unwrap();
        if state.0 {
            return None;
        }
        let cb = state.2.clone()?;
        state.1 = Some(std::thread::current().id());
        Some(cb)
    }

    fn leave(&self) {
        self.state.lock().unwrap().1 = None;
        self.left.notify_all();
    }

    /// Stops deliveries, waits for one running on another thread, and drops the callback.
    fn close(&self) {
        let me = std::thread::current().id();
        let cb = {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            while state.1.is_some_and(|running| running != me) {
                state = self.left.wait(state).unwrap();
            }
            state.2.take()
        };
        drop(cb);
    }

    /// Used on plugin stop after `wait_until_idle`: stops deliveries and drops the callback if
    /// idle (leaves it alive if a callback hung past `STOP_TIMEOUT`).
    fn stop(&self) {
        let cb = {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            if state.1.is_none() {
                state.2.take()
            } else {
                None
            }
        };
        drop(cb);
    }
}

/// Leaves the gate even if the callback panics.
struct Leave<'a>(&'a Gate);

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        self.0.leave();
    }
}

pub(crate) trait StateMirror: Send + Sync {
    fn on_value(&self, rev: u64, value: Option<&[u8]>, changed: bool);
    /// Whether the state is [pending](State::is_pending) may have changed.
    fn on_pending(&self);
}

/// Keeps a mirrored state pending while it exists, see [`State::is_pending`].
pub(crate) struct PendingMark(Arc<State>);

impl PendingMark {
    pub(crate) fn new(state: Arc<State>) -> Self {
        if let StateKind::Owned { pending, mirrors, mirror_count, .. } = &state.kind {
            pending.fetch_add(1, Ordering::AcqRel);
            for_each_mirror(mirrors, mirror_count, |m| m.on_pending());
        }
        Self(state)
    }
}

impl Drop for PendingMark {
    fn drop(&mut self) {
        if let StateKind::Owned { pending, mirrors, mirror_count, .. } = &self.0.kind {
            pending.fetch_sub(1, Ordering::AcqRel);
            for_each_mirror(mirrors, mirror_count, |m| m.on_pending());
        }
    }
}

/// A pulse that the core writes to `target` as `conn` whenever its source changes, see
/// [`State::forward`].
#[derive(Clone)]
struct ForwardEdge {
    id: u64,
    conn: Arc<Connection>,
    target: Arc<State>,
    payload: Arc<[u8]>,
}

/// How deep forwards may set off further forwards on one thread, against cycles.
const FORWARD_DEPTH: usize = 8;

thread_local! {
    static FORWARDING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A forward declared with [`State::forward`]. Removed when dropped or when its plugin stops.
pub struct Forward {
    source: Arc<State>,
    id: u64,
    plugin: Arc<Plugin>,
    token: Option<HandleToken>,
}

impl Drop for Forward {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            self.plugin.disown_handle(token);
        }
        self.source.remove_forward(self.id);
    }
}

enum StateKind {
    Owned {
        inner: Mutex<StateInner>,
        entry_count: AtomicUsize,
        sub_count: AtomicUsize,
        watch: OnceLock<Arc<ChangeWatch>>,
        mirrors: Mutex<Vec<Weak<dyn StateMirror>>>,
        mirror_count: AtomicUsize,
        /// Marks that keep this state pending, see [`State::is_pending`].
        pending: AtomicUsize,
        /// Copy-on-write, so that a forward may set off others without holding this lock.
        forwards: Mutex<Arc<[ForwardEdge]>>,
        /// Forwards, plus subscriptions that feed other states. Without either, a `set` has no
        /// pending marks to make.
        edges: AtomicUsize,
    },
    Ref {
        target: Arc<State>,
        transform: RefTransform,
    },
}

/// Multi-source state slot with core-executed merging and async subscriptions, or a reference onto another state.
pub struct State {
    location: OnceLock<(String, String)>,
    kind: StateKind,
}

impl Default for State {
    fn default() -> Self {
        Self::new(MergeMode::default())
    }
}

impl State {
    pub fn new(mode: MergeMode) -> Self {
        Self {
            location: OnceLock::new(),
            kind: StateKind::Owned {
                inner: Mutex::new(StateInner::new(mode)),
                entry_count: AtomicUsize::new(0),
                sub_count: AtomicUsize::new(0),
                watch: OnceLock::new(),
                mirrors: Mutex::default(),
                mirror_count: AtomicUsize::new(0),
                pending: AtomicUsize::new(0),
                forwards: Mutex::new(Arc::from([])),
                edges: AtomicUsize::new(0),
            },
        }
    }

    /// Creates a reference onto `target` with a declarative [`RefTransform`].
    /// Writes and releases act as the original caller's connection on the root state.
    pub fn reference(target: Arc<State>, transform: RefTransform) -> Self {
        Self { location: OnceLock::new(), kind: StateKind::Ref { target, transform } }
    }

    pub(crate) fn set_location(&self, service: &str, member: &str) {
        let _ = self.location.set((service.to_string(), member.to_string()));
    }

    pub fn location(&self) -> Option<(String, String)> {
        self.location.get().cloned()
    }

    pub(crate) fn attach_watch(&self, w: Arc<ChangeWatch>) {
        if let StateKind::Owned { watch, .. } = &self.kind {
            let _ = watch.set(w);
        }
    }

    pub fn merge_mode(&self) -> MergeMode {
        match &self.kind {
            StateKind::Owned { inner, .. } => inner.lock().unwrap().mode,
            StateKind::Ref { target, .. } => target.merge_mode(),
        }
    }

    pub fn ref_target(&self) -> Option<(String, String)> {
        match &self.kind {
            StateKind::Owned { .. } => None,
            StateKind::Ref { target, .. } => target.location(),
        }
    }

    pub fn transform(&self) -> Option<&RefTransform> {
        match &self.kind {
            StateKind::Owned { .. } => None,
            StateKind::Ref { transform, .. } => Some(transform),
        }
    }

    /// Resolves through any ref chain to the root owned state.
    pub fn root(self: &Arc<Self>) -> Arc<Self> {
        let mut cur = self.clone();
        while let StateKind::Ref { target, .. } = &cur.kind {
            cur = target.clone();
        }
        cur
    }

    /// Lock-free check: `true` if at least one plugin is currently subscribed.
    pub fn has_subscribers(&self) -> bool {
        match &self.kind {
            StateKind::Owned { sub_count, .. } => sub_count.load(Ordering::Relaxed) > 0,
            StateKind::Ref { target, .. } => target.has_subscribers(),
        }
    }

    /// Attaches a core mirror listener to this owned state and returns `(rev, current_value)`.
    pub(crate) fn attach_mirror(
        &self,
        mirror: Weak<dyn StateMirror>,
    ) -> Option<(u64, Option<Arc<[u8]>>)> {
        let StateKind::Owned { inner, mirrors, mirror_count, .. } = &self.kind else {
            return None;
        };
        {
            let mut list = mirrors.lock().unwrap();
            list.retain(|w| w.strong_count() > 0);
            list.push(mirror);
            mirror_count.store(list.len(), Ordering::Release);
        }
        let guard = inner.lock().unwrap();
        Some((guard.next_rev, guard.value.clone()))
    }

    /// Whether an answer mirrored from this state is being rebuilt: something it is made from has
    /// changed, and a subscription that [feeds](Subscription::feeds) it, directly or through
    /// [forwards](State::forward), has not finished with that change yet.
    pub fn is_pending(&self) -> bool {
        match &self.kind {
            StateKind::Owned { pending, .. } => pending.load(Ordering::Acquire) > 0,
            StateKind::Ref { target, .. } => target.is_pending(),
        }
    }

    /// Makes every change of this state (a `set` or a source going away) write `payload` to
    /// `target` as `conn`, synchronously and by the core, like a plugin that subscribes and sets
    /// but without a thread in between. For signals such as "rebuild your answers". Ends when the
    /// returned [`Forward`] is dropped or `conn`'s plugin stops.
    pub fn forward(
        self: &Arc<Self>,
        conn: Arc<Connection>,
        target: Arc<State>,
        payload: &[u8],
    ) -> Option<Forward> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let source = self.root();
        let StateKind::Owned { forwards, edges, .. } = &source.kind else {
            return None;
        };
        let plugin = conn.plugin.clone();
        if !plugin.alive() {
            return None;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let edge = ForwardEdge { id, conn, target, payload: payload.into() };
        {
            let mut list = forwards.lock().unwrap();
            *list = list.iter().cloned().chain([edge]).collect();
        }
        edges.fetch_add(1, Ordering::AcqRel);
        let owner = source.clone();
        let token = plugin.own_handle(move || owner.remove_forward(id));
        Some(Forward { source, id, plugin, token })
    }

    fn remove_forward(&self, id: u64) {
        let StateKind::Owned { forwards, edges, .. } = &self.kind else {
            return;
        };
        let mut list = forwards.lock().unwrap();
        if list.iter().any(|e| e.id == id) {
            *list = list.iter().filter(|e| e.id != id).cloned().collect();
            edges.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Writes the pulses of this state's forwards, after a change.
    fn run_forwards(&self) {
        let StateKind::Owned { forwards, edges, .. } = &self.kind else {
            return;
        };
        if edges.load(Ordering::Acquire) == 0 {
            return;
        }
        let list = forwards.lock().unwrap().clone();
        if list.is_empty() {
            return;
        }
        let depth = FORWARDING.with(|d| d.get());
        if depth >= FORWARD_DEPTH {
            static LAST: AtomicU64 = AtomicU64::new(0);
            if should_warn(&LAST) {
                dprintf!("Bus: forwards between states go round in circles\n");
            }
            return;
        }
        FORWARDING.with(|d| d.set(depth + 1));
        for edge in list.iter() {
            edge.target.set_with(&edge.conn, &edge.payload);
        }
        FORWARDING.with(|d| d.set(depth));
    }

    /// Marks the mirrored answers that a change of this state leads to as pending: for as long as
    /// the change is on its way through forwards (the first), and for each feeding subscriber
    /// until its callback has run (the second).
    fn plan_marks(&self) -> (Vec<PendingMark>, JobMarks) {
        let StateKind::Owned { inner, forwards, edges, .. } = &self.kind else {
            return (Vec::new(), Vec::new());
        };
        if edges.load(Ordering::Acquire) == 0 {
            return (Vec::new(), Vec::new());
        }
        let mut answers = Vec::new();
        let list = forwards.lock().unwrap().clone();
        for edge in list.iter() {
            collect_answers(&edge.target, &mut answers, 1);
        }
        let marks = answers.into_iter().map(PendingMark::new).collect();
        let fed: Vec<(u64, Vec<Arc<State>>)> = inner
            .lock()
            .unwrap()
            .subs
            .iter()
            .map(|s| (s.id, s.feeds.targets()))
            .filter(|(_, targets)| !targets.is_empty())
            .collect();
        let job_marks = fed
            .into_iter()
            .map(|(id, targets)| {
                let mut answers = Vec::new();
                for target in &targets {
                    collect_answers(target, &mut answers, 1);
                }
                (id, answers.into_iter().map(PendingMark::new).collect())
            })
            .collect();
        (marks, job_marks)
    }

    /// Stores `data` under `conn`, synchronously recomputes `value`, and queues notifications
    /// asynchronously if there are subscribers. Returns monotonic revision (> 0), or 0 if rejected.
    pub fn set_with(&self, conn: &Arc<Connection>, data: &[u8]) -> u64 {
        if !conn.is_alive() {
            return 0;
        }
        match &self.kind {
            StateKind::Owned {
                inner, entry_count, watch, mirrors, mirror_count, edges, ..
            } => {
                if edges.load(Ordering::Acquire) > 0 {
                    // Answers the game reads are made from this state, as its forwards and
                    // feeding subscriptions declare: this thread is on the game's input path, as
                    // the rebuild threads are, whether the game reads the answers yet or not.
                    crate::plugin::raise_for_game();
                }
                // Before the value changes, so that no answer built from it looks current.
                let (marks, mut job_marks) = self.plan_marks();
                let (rev, mirror_snap) = {
                    let mut guard = inner.lock().unwrap();
                    if !conn.is_alive() {
                        return 0;
                    }
                    guard.next_rev = guard.next_rev.wrapping_add(1).max(1);
                    let rev = guard.next_rev;
                    guard.entries_cache = None;
                    let (arc_data, needs_recompute) = if let Some(pos) =
                        guard.entries.iter().position(|e| e.conn.id == conn.id)
                    {
                        let entry = &mut guard.entries[pos];
                        entry.rev = rev;
                        let changed_data = &*entry.data != data;
                        if changed_data {
                            entry.changed_rev = rev;
                            entry.data = if data.is_empty() { empty_bytes() } else { data.into() };
                        }
                        (entry.data.clone(), changed_data)
                    } else {
                        let bytes: Arc<[u8]> =
                            if data.is_empty() { empty_bytes() } else { data.into() };
                        let inserted = bytes.clone();
                        guard.entries.push(Entry {
                            conn: conn.clone(),
                            rev,
                            changed_rev: rev,
                            data: bytes,
                        });
                        guard.entries.sort_by_key(|e| {
                            std::cmp::Reverse((e.conn.plugin.priority_key(), e.conn.id))
                        });
                        (inserted, true)
                    };
                    entry_count.store(guard.entries.len(), Ordering::Release);
                    if conn.is_ignored() {
                        // Kept for when it is heard again, and nobody is told.
                        return rev;
                    }
                    let changed = if needs_recompute { guard.recompute() } else { false };
                    let value = guard.value.clone();
                    guard.post_update(conn, Some(arc_data), value.clone(), changed, &mut job_marks);
                    let mirror_snap =
                        (mirror_count.load(Ordering::Acquire) > 0).then_some((rev, value, changed));
                    (rev, mirror_snap)
                };
                if let Some((rev, value, changed)) = mirror_snap {
                    for_each_mirror(mirrors, mirror_count, |m| {
                        m.on_value(rev, value.as_deref(), changed)
                    });
                }
                if let Some(w) = watch.get() {
                    w.notify();
                }
                self.run_forwards();
                drop(marks);
                rev
            }
            StateKind::Ref { target, transform } => {
                let mut scratch = [0u8; 8];
                match transform.encode(data, &mut scratch) {
                    Some(encoded) => target.set_with(conn, encoded),
                    None => 0,
                }
            }
        }
    }

    /// Withdraws the row of `conn_id` from the root state without closing the connection handle,
    /// synchronously recomputing `value` and notifying subscribers if a row was present.
    pub fn remove_connection(&self, conn_id: u64) {
        match &self.kind {
            StateKind::Owned { inner, entry_count, watch, mirrors, mirror_count, .. } => {
                // Under the lock, not by `entry_count`: another thread may be in the middle of
                // setting, and what it adds would stay for good once this has looked.
                if !inner.lock().unwrap().entries.iter().any(|e| e.conn.id == conn_id) {
                    return;
                }
                let (marks, mut job_marks) = self.plan_marks();
                let mirror_snap = {
                    let mut guard = inner.lock().unwrap();
                    let Some(pos) = guard.entries.iter().position(|e| e.conn.id == conn_id) else {
                        return;
                    };
                    guard.next_rev = guard.next_rev.wrapping_add(1).max(1);
                    let rev = guard.next_rev;
                    let removed_entry = guard.entries.remove(pos);
                    guard.entries_cache = None;
                    entry_count.store(guard.entries.len(), Ordering::Release);
                    if removed_entry.conn.is_ignored() {
                        return;
                    }
                    let changed = guard.recompute();
                    let value = guard.value.clone();
                    let conn = &removed_entry.conn;
                    guard.post_update(conn, None, value.clone(), changed, &mut job_marks);
                    (mirror_count.load(Ordering::Acquire) > 0).then_some((rev, value, changed))
                };
                if let Some((rev, value, changed)) = mirror_snap {
                    for_each_mirror(mirrors, mirror_count, |m| {
                        m.on_value(rev, value.as_deref(), changed)
                    });
                }
                if let Some(w) = watch.get() {
                    w.notify();
                }
                self.run_forwards();
                drop(marks);
            }
            StateKind::Ref { target, .. } => target.remove_connection(conn_id),
        }
    }

    /// Makes this state hear `conn` or not, see [`crate::Ignore`]: to subscribers and the merged
    /// value it is as if `conn` had released what it set, or set it just now. Returns whether that
    /// is new for `conn`.
    pub(crate) fn set_ignored(&self, conn: &Arc<Connection>, ignored: bool) -> bool {
        let StateKind::Owned { inner, watch, mirrors, mirror_count, .. } = &self.kind else {
            return false;
        };
        let (marks, mut job_marks) = self.plan_marks();
        let mirror_snap = {
            let mut guard = inner.lock().unwrap();
            if conn.ignored.swap(ignored, Ordering::AcqRel) == ignored {
                return false;
            }
            let set = guard.entries.iter().find(|e| e.conn.id == conn.id).map(|e| e.data.clone());
            let Some(data) = set else {
                return true;
            };
            guard.next_rev = guard.next_rev.wrapping_add(1).max(1);
            let rev = guard.next_rev;
            let changed = guard.recompute();
            let value = guard.value.clone();
            let data = (!ignored).then_some(data);
            guard.post_update(conn, data, value.clone(), changed, &mut job_marks);
            (mirror_count.load(Ordering::Acquire) > 0).then_some((rev, value, changed))
        };
        if let Some((rev, value, changed)) = mirror_snap {
            for_each_mirror(mirrors, mirror_count, |m| m.on_value(rev, value.as_deref(), changed));
        }
        if let Some(w) = watch.get() {
            w.notify();
        }
        self.run_forwards();
        drop(marks);
        true
    }

    /// Reads the synchronously merged value without allocating.
    pub fn with_value<R>(&self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        let mut f = Some(f);
        self.with_value_boxed(&mut |opt| f.take().unwrap()(opt))
    }

    fn with_value_boxed<R>(&self, f: &mut dyn FnMut(Option<&[u8]>) -> R) -> R {
        match &self.kind {
            StateKind::Owned { inner, entry_count, .. } => {
                if entry_count.load(Ordering::Acquire) == 0 {
                    return f(None);
                }
                let val = inner.lock().unwrap().value.clone();
                f(val.as_deref())
            }
            StateKind::Ref { target, transform } => target.with_value_boxed(&mut |val| {
                let mut scratch = [0u8; 8];
                let mapped = val.and_then(|bytes| transform.decode(bytes, &mut scratch));
                f(mapped)
            }),
        }
    }

    /// Reads the synchronously merged value as an owned `Vec<u8>`.
    pub fn value_bytes(&self) -> Option<Vec<u8>> {
        self.with_value(|v| v.map(<[u8]>::to_vec))
    }

    /// Visits each active source row (highest priority first) without allocating.
    pub fn for_each_source(&self, mut f: impl FnMut(StateSource<'_>)) {
        self.for_each_source_dyn(&mut f);
    }

    fn for_each_source_dyn(&self, f: &mut dyn FnMut(StateSource<'_>)) {
        match &self.kind {
            StateKind::Owned { inner, entry_count, .. } => {
                if entry_count.load(Ordering::Acquire) == 0 {
                    return;
                }
                let entries = inner.lock().unwrap().entries_snapshot();
                for entry in entries.iter() {
                    if entry.conn.is_alive() && !entry.conn.is_ignored() {
                        f(StateSource {
                            plugin_id: entry.conn.plugin.id as u32,
                            plugin_name: &entry.conn.plugin.c_name,
                            label: &entry.conn.c_label,
                            conn_id: entry.conn.id,
                            rev: entry.rev,
                            changed_rev: entry.changed_rev,
                            data: &entry.data,
                        });
                    }
                }
            }
            StateKind::Ref { target, transform } => match transform {
                RefTransform::Identity => target.for_each_source_dyn(f),
                _ => target.for_each_source_dyn(&mut |src| {
                    let mut scratch = [0u8; 8];
                    if let Some(decoded) = transform.decode(src.data, &mut scratch) {
                        f(StateSource { data: decoded, ..src });
                    }
                }),
            },
        }
    }

    /// Subscribes `plugin` to asynchronous updates on this state. Ends when the returned
    /// [`Subscription`] is dropped, or when `plugin` stops. Updates still queued for it then are
    /// not delivered.
    ///
    /// If `replay` is `true`, first delivers one update per existing source (with the current
    /// merged value snapshot). Every `set` is delivered even when `changed` is `false`.
    pub fn subscribe(
        self: &Arc<Self>,
        plugin: &Arc<Plugin>,
        replay: bool,
        callback: StateUpdateFn,
    ) -> Option<Subscription> {
        let gate = Arc::new(Gate::new(callback));
        let open = gate.clone();
        let callback: StateUpdateFn = Arc::new(move |u: StateUpdate<'_>| {
            if let Some(cb) = open.enter() {
                let _left = Leave(&open);
                {
                    let cb = cb;
                    cb(u);
                }
            }
        });
        let feeds = Arc::new(Feeds::default());
        let (state, id) = self.add_subscriber(plugin, replay, callback, &feeds)?;
        let (owner, closing) = (state.clone(), gate.clone());
        // Bookkeeping that the subscription takes back when it ends first, so that a plugin
        // subscribing and unsubscribing all the time does not pile it up.
        let token = plugin.own_handle(move || {
            closing.stop();
            owner.unsubscribe(id);
        });
        Some(Subscription { state, id, gate, plugin: plugin.clone(), token, feeds })
    }

    /// Adds a subscriber on the root state. Returns the root and the subscriber's id.
    fn add_subscriber(
        self: &Arc<Self>,
        plugin: &Arc<Plugin>,
        replay: bool,
        callback: StateUpdateFn,
        feeds: &Arc<Feeds>,
    ) -> Option<(Arc<State>, u64)> {
        if !plugin.alive() {
            return None;
        }
        let mut transforms = Vec::new();
        let mut cur = self.clone();
        while let StateKind::Ref { target, transform } = &cur.kind {
            if *transform != RefTransform::Identity {
                transforms.push(transform.clone());
            }
            cur = target.clone();
        }
        transforms.reverse();

        let StateKind::Owned { inner, sub_count, watch, .. } = &cur.kind else {
            return None;
        };

        let sub_id = {
            let mut guard = inner.lock().unwrap();
            if !plugin.alive() {
                return None;
            }
            guard.next_sub_id += 1;
            let sub_id = guard.next_sub_id;

            let wrapped: StateUpdateFn = if transforms.is_empty() {
                callback
            } else {
                let initial = if replay {
                    None
                } else {
                    guard.value.as_deref().and_then(|v| decode_chain(&transforms, v))
                };
                let prev_value = Mutex::new(initial);
                Arc::new(move |u: StateUpdate<'_>| {
                    let decoded_data = match u.data {
                        Some(d) => match decode_chain(&transforms, d) {
                            Some(dec) => Some(dec),
                            None => return,
                        },
                        None => None,
                    };
                    let decoded_value = u.value.and_then(|v| decode_chain(&transforms, v));
                    let changed = {
                        let mut prev = prev_value.lock().unwrap();
                        let changed = *prev != decoded_value;
                        *prev = decoded_value.clone();
                        changed
                    };
                    callback(StateUpdate {
                        plugin_id: u.plugin_id,
                        plugin_name: u.plugin_name,
                        conn_id: u.conn_id,
                        label: u.label,
                        data: decoded_data.as_deref(),
                        value: decoded_value.as_deref(),
                        changed,
                    });
                })
            };

            guard.subs.push(Subscriber {
                id: sub_id,
                plugin: plugin.clone(),
                callback: wrapped.clone(),
                feeds: feeds.clone(),
            });
            sub_count.store(guard.subs.len(), Ordering::Release);

            if replay {
                let snapshot_value = guard.value.clone();
                for (idx, entry) in guard.entries.iter().enumerate() {
                    if !entry.conn.is_alive() || entry.conn.is_ignored() {
                        continue;
                    }
                    let plugin_id = entry.conn.plugin.id as u32;
                    let conn_id = entry.conn.id;
                    let plugin_name = entry.conn.plugin.c_name.clone();
                    let label = entry.conn.c_label.clone();
                    let data = Some(entry.data.clone());
                    let value = snapshot_value.clone();
                    let changed = idx == 0;
                    let cb = wrapped.clone();
                    plugin.post(move || {
                        cb(StateUpdate {
                            plugin_id,
                            plugin_name: &plugin_name,
                            conn_id,
                            label: &label,
                            data: data.as_deref(),
                            value: value.as_deref(),
                            changed,
                        });
                    });
                }
            }
            sub_id
        };

        plugin.start_delivery();
        if let Some(w) = watch.get() {
            w.notify();
        }
        Some((cur, sub_id))
    }

    /// Forwards, plus subscriptions that feed other states, see [`Self::forward`] and
    /// [`Subscription::feeds`].
    #[cfg(test)]
    pub(crate) fn edges(&self) -> usize {
        match &self.kind {
            StateKind::Owned { edges, .. } => edges.load(Ordering::Acquire),
            StateKind::Ref { target, .. } => target.edges(),
        }
    }

    fn unsubscribe(&self, sub_id: u64) {
        let StateKind::Owned { inner, sub_count, watch, edges, .. } = &self.kind else {
            return;
        };
        let removed = {
            let mut guard = inner.lock().unwrap();
            let Some(pos) = guard.subs.iter().position(|s| s.id == sub_id) else {
                return;
            };
            let sub = guard.subs.remove(pos);
            sub_count.store(guard.subs.len(), Ordering::Release);
            // Only this removal takes back what `Subscription::feeds` added.
            let mut fed = sub.feeds.0.lock().unwrap();
            if !fed.is_empty() {
                fed.clear();
                edges.fetch_sub(1, Ordering::AcqRel);
            }
            true
        };
        if removed {
            if let Some(w) = watch.get() {
                w.notify();
            }
        }
    }

    /// Current owned-state rows for diagnostics: what each connection has set.
    pub(crate) fn describe_rows(&self) -> Vec<(ConnectionInfo, Arc<[u8]>)> {
        let StateKind::Owned { inner, entry_count, .. } = &self.kind else {
            return Vec::new();
        };
        if entry_count.load(Ordering::Acquire) == 0 {
            return Vec::new();
        }
        let entries = inner.lock().unwrap().entries_snapshot();
        entries
            .iter()
            .filter(|e| e.conn.is_alive())
            .map(|e| (e.conn.info(), e.data.clone()))
            .collect()
    }

    pub(crate) fn owners(&self) -> Vec<Arc<Plugin>> {
        match &self.kind {
            StateKind::Owned { inner, .. } => {
                let guard = inner.lock().unwrap();
                let writers = guard.entries.iter().map(|e| e.conn.plugin.clone());
                let subs = guard.subs.iter().map(|s| s.plugin.clone());
                writers.chain(subs).collect()
            }
            StateKind::Ref { .. } => Vec::new(),
        }
    }

    /// Those that hear what it is set to. None for a ref: they are with what it leads to.
    pub(crate) fn subscribers(&self) -> Vec<Arc<Plugin>> {
        match &self.kind {
            StateKind::Owned { inner, .. } => {
                inner.lock().unwrap().subs.iter().map(|s| s.plugin.clone()).collect()
            }
            StateKind::Ref { .. } => Vec::new(),
        }
    }
}

/// Calls `f` for every live mirror, outside of the lock, without allocating for up to four.
fn for_each_mirror(
    mirrors: &Mutex<Vec<Weak<dyn StateMirror>>>,
    mirror_count: &AtomicUsize,
    f: impl Fn(&dyn StateMirror),
) {
    if mirror_count.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut stack: [Option<Arc<dyn StateMirror>>; 4] = [None, None, None, None];
    let mut stack_len = 0usize;
    let mut overflow: Option<Vec<Arc<dyn StateMirror>>> = None;
    {
        let mut list = mirrors.lock().unwrap();
        let mut i = 0;
        while i < list.len() {
            if let Some(m) = list[i].upgrade() {
                if let Some(vec) = &mut overflow {
                    vec.push(m);
                } else if stack_len < stack.len() {
                    stack[stack_len] = Some(m);
                    stack_len += 1;
                } else {
                    let mut vec = Vec::with_capacity(list.len());
                    for item in &mut stack {
                        if let Some(x) = item.take() {
                            vec.push(x);
                        }
                    }
                    vec.push(m);
                    overflow = Some(vec);
                }
                i += 1;
            } else {
                list.swap_remove(i);
            }
        }
        mirror_count.store(list.len(), Ordering::Release);
    }
    if let Some(vec) = overflow {
        for m in vec {
            f(&*m);
        }
    } else {
        for m in stack[..stack_len].iter().flatten() {
            f(&**m);
        }
    }
}

/// Adds the mirrored states that a change of `state` leads to, through forwards and feeding
/// subscriptions, to `out`.
fn collect_answers(state: &Arc<State>, out: &mut Vec<Arc<State>>, depth: usize) {
    let root = state.root();
    let StateKind::Owned { inner, mirror_count, forwards, edges, .. } = &root.kind else {
        return;
    };
    if depth > FORWARD_DEPTH || out.iter().any(|s| Arc::ptr_eq(s, &root)) {
        return;
    }
    if mirror_count.load(Ordering::Acquire) > 0 {
        out.push(root.clone());
    }
    if edges.load(Ordering::Acquire) == 0 {
        return;
    }
    let forwards = forwards.lock().unwrap().clone();
    for edge in forwards.iter() {
        collect_answers(&edge.target, out, depth + 1);
    }
    let fed: Vec<Arc<State>> =
        inner.lock().unwrap().subs.iter().flat_map(|s| s.feeds.targets()).collect();
    for target in &fed {
        collect_answers(target, out, depth + 1);
    }
}

fn decode_chain(transforms: &[RefTransform], data: &[u8]) -> Option<Vec<u8>> {
    let mut buf = data.to_vec();
    let mut scratch = [0u8; 8];
    for t in transforms {
        if matches!(t, RefTransform::Identity) {
            continue;
        }
        let next = t.decode(&buf, &mut scratch)?.to_vec();
        buf = next;
    }
    Some(buf)
}

/// Control flow returned by a single-chain hook handler.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookFlow {
    /// Continue passing the (possibly modified) buffer to the next handler.
    Continue = 0,
    /// Short-circuit the chain and return immediately.
    Stop = 1,
}

/// Mutable byte buffer flowing through a [`Hook`] chain.
///
/// Uses an inline 128-byte stack buffer (zero heap allocations for hot paths like 64-byte `io4`
/// polls and `nfc` detect results) and transparently spills to `Vec<u8>` only if a handler
/// writes more than 128 bytes.
pub struct HookBuf<'a> {
    inner: HookBufInner<'a>,
    modified: bool,
}

enum HookBufInner<'a> {
    Fixed { buf: &'a mut [u8], len: &'a mut usize },
    Small { stack: [u8; 128], len: usize, heap: Option<Vec<u8>> },
    Dynamic(&'a mut Vec<u8>),
}

impl<'a> HookBuf<'a> {
    pub fn fixed(buf: &'a mut [u8], len: &'a mut usize) -> Self {
        Self { inner: HookBufInner::Fixed { buf, len }, modified: false }
    }

    pub fn small(initial: &[u8]) -> Self {
        if initial.len() <= 128 {
            let mut stack = [0u8; 128];
            stack[..initial.len()].copy_from_slice(initial);
            Self {
                inner: HookBufInner::Small { stack, len: initial.len(), heap: None },
                modified: false,
            }
        } else {
            Self {
                inner: HookBufInner::Small {
                    stack: [0u8; 128],
                    len: 0,
                    heap: Some(initial.to_vec()),
                },
                modified: false,
            }
        }
    }

    pub fn dynamic(buf: &'a mut Vec<u8>) -> Self {
        Self { inner: HookBufInner::Dynamic(buf), modified: false }
    }

    pub fn as_slice(&self) -> &[u8] {
        match &self.inner {
            HookBufInner::Fixed { buf, len } => &buf[..(**len).min(buf.len())],
            HookBufInner::Small { stack, len, heap } => match heap {
                Some(v) => v.as_slice(),
                None => &stack[..*len],
            },
            HookBufInner::Dynamic(v) => v.as_slice(),
        }
    }

    /// Replaces the buffer contents and marks it as modified.
    pub fn set(&mut self, data: &[u8]) {
        self.modified = true;
        match &mut self.inner {
            HookBufInner::Fixed { buf, len } => {
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                **len = n;
            }
            HookBufInner::Small { stack, len, heap } => {
                if data.len() <= stack.len() {
                    stack[..data.len()].copy_from_slice(data);
                    *len = data.len();
                    *heap = None;
                } else {
                    match heap {
                        Some(v) => {
                            v.clear();
                            v.extend_from_slice(data);
                        }
                        None => *heap = Some(data.to_vec()),
                    }
                }
            }
            HookBufInner::Dynamic(v) => {
                v.clear();
                v.extend_from_slice(data);
            }
        }
    }

    pub fn is_modified(&self) -> bool {
        self.modified
    }
}

/// Result of running a [`Hook`] chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookOutcome {
    /// Plugin ID that returned [`HookFlow::Stop`], or `None` if all handlers returned `Continue`.
    pub stopped_by: Option<u32>,
    /// `true` if any handler wrote to the buffer.
    pub modified: bool,
}

#[derive(Clone)]
struct HookEntry {
    plugin: Arc<Plugin>,
    handler: HookFn,
    slow_warned_ms: Arc<AtomicU64>,
}

struct InFlight {
    token: u64,
    plugin: Arc<Plugin>,
    started: Instant,
}

struct InFlightGuard<'a> {
    hook: &'a Hook,
    token: u64,
    plugin: &'a Arc<Plugin>,
    warned_ms: &'a AtomicU64,
    started: Instant,
}

impl<'a> InFlightGuard<'a> {
    fn new(hook: &'a Hook, entry: &'a HookEntry) -> Self {
        let token = hook.next_token.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        hook.in_flight.lock().unwrap().push(InFlight {
            token,
            plugin: entry.plugin.clone(),
            started,
        });
        Self { hook, token, plugin: &entry.plugin, warned_ms: &entry.slow_warned_ms, started }
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        {
            let mut in_flight = self.hook.in_flight.lock().unwrap();
            if let Some(pos) = in_flight.iter().position(|f| f.token == self.token) {
                in_flight.swap_remove(pos);
            }
        }
        let took = self.started.elapsed();
        if !self.hook.exclusive && took >= SLOW_HANDLER && should_warn(self.warned_ms) {
            dprintf!(
                "Plugins: '{}' took {} ms in hook {} (keep hook handlers fast; use State for slow work)\n",
                self.plugin.name,
                took.as_millis(),
                self.hook.label()
            );
        }
    }
}

/// Single ordered hook chain: last-loaded / highest priority runs first.
pub struct Hook {
    label: OnceLock<String>,
    watch: OnceLock<Arc<ChangeWatch>>,
    /// Told when a hook that only one plugin can have changes hands, see [`crate::Bus::claims`].
    claims: OnceLock<Arc<ChangeWatch>>,
    entries: Mutex<Arc<[HookEntry]>>,
    count: AtomicUsize,
    rev: AtomicU64,
    exclusive: bool,
    next_token: AtomicU64,
    in_flight: Mutex<Vec<InFlight>>,
    /// Run when its handlers have changed, see [`Self::on_changed`].
    on_change: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

/// The handler that a hook goes to first, with its plugin held: the plugin does not stop while
/// this exists. For a hook that the core runs by itself, such as that of a device.
pub struct HookCall {
    hook: Arc<Hook>,
    entry: HookEntry,
    _entered: Entered,
}

impl HookCall {
    /// Runs the handler on `buf`, as [`Hook::run_buf`] would.
    pub fn run(&self, buf: &mut HookBuf<'_>) -> HookFlow {
        let _guard = InFlightGuard::new(&self.hook, &self.entry);
        (self.entry.handler)(buf)
    }

    /// Tells one handler from another, also one that is gone.
    pub fn handler(&self) -> &HookFn {
        &self.entry.handler
    }
}

impl Default for Hook {
    fn default() -> Self {
        Self {
            label: OnceLock::new(),
            watch: OnceLock::new(),
            claims: OnceLock::new(),
            entries: Mutex::new(Arc::from(Vec::new())),
            count: AtomicUsize::new(0),
            rev: AtomicU64::new(0),
            exclusive: false,
            next_token: AtomicU64::new(0),
            in_flight: Mutex::default(),
            on_change: OnceLock::new(),
        }
    }
}

impl Hook {
    /// Belongs to the first handler alone. The plugins behind the others get nothing to do, see
    /// [`Bus::displaced`](crate::Bus::displaced).
    pub fn exclusive() -> Self {
        Self { exclusive: true, ..Self::default() }
    }

    pub fn is_exclusive(&self) -> bool {
        self.exclusive
    }

    pub(crate) fn set_label(&self, label: String) {
        let _ = self.label.set(label);
    }

    pub(crate) fn attach_watch(&self, w: Arc<ChangeWatch>) {
        let _ = self.watch.set(w);
    }

    pub(crate) fn attach_claims(&self, w: Arc<ChangeWatch>) {
        let _ = self.claims.set(w);
    }

    /// Whoever handles it may be another one now.
    fn changed(&self) {
        if let Some(w) = self.watch.get() {
            w.notify();
        }
        if let Some(w) = self.claims.get().filter(|_| self.exclusive) {
            w.notify();
        }
        if let Some(f) = self.on_change.get() {
            f();
        }
    }

    /// Runs `f` whenever the handlers of the hook have changed, after they have. Only the first
    /// `f` counts.
    pub(crate) fn on_changed(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.on_change.set(Box::new(f));
    }

    pub fn label(&self) -> &str {
        self.label.get().map(String::as_str).unwrap_or("hook")
    }

    pub fn attach(self: &Arc<Self>, plugin: &Arc<Plugin>, handler: HookFn) {
        let mut guard = self.entries.lock().unwrap();
        let mut entries: Vec<HookEntry> = guard.iter().cloned().collect();
        entries.push(HookEntry { plugin: plugin.clone(), handler, slow_warned_ms: Arc::default() });
        entries.sort_by_key(|e| std::cmp::Reverse(e.plugin.priority_key()));
        self.count.store(entries.len(), Ordering::Relaxed);
        self.rev.fetch_add(1, Ordering::Release);
        *guard = entries.into();
        drop(guard);
        self.changed();
        let (hook, owner) = (self.clone(), plugin.clone());
        plugin.own(move || hook.detach(&owner));
    }

    /// Takes the handlers of `plugin` off again, while the plugin goes on.
    pub fn detach(&self, plugin: &Arc<Plugin>) {
        let mut entries = self.entries.lock().unwrap();
        let before = entries.len();
        *entries = without(&entries, plugin, |e| &e.plugin);
        self.count.store(entries.len(), Ordering::Relaxed);
        if entries.len() != before {
            self.rev.fetch_add(1, Ordering::Release);
        }
        drop(entries);
        self.changed();
    }

    /// If a handler on this hook has been running for at least `min_age`, detaches its plugin
    /// from this hook and returns `(plugin, elapsed)`.
    pub fn detach_stuck(&self, min_age: Duration) -> Option<(Arc<Plugin>, Duration)> {
        let mut candidates: Vec<(Arc<Plugin>, Duration)> = {
            let in_flight = self.in_flight.lock().unwrap();
            in_flight
                .iter()
                .filter_map(|f| {
                    let elapsed = f.started.elapsed();
                    (f.plugin.alive() && elapsed >= min_age).then(|| (f.plugin.clone(), elapsed))
                })
                .collect()
        };
        candidates.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (plugin, elapsed) in candidates {
            let mut entries = self.entries.lock().unwrap();
            if entries.iter().any(|e| Arc::ptr_eq(&e.plugin, &plugin)) {
                *entries = without(&entries, &plugin, |e| &e.plugin);
                self.count.store(entries.len(), Ordering::Relaxed);
                self.rev.fetch_add(1, Ordering::Release);
                drop(entries);
                if let Some(w) = self.watch.get() {
                    w.notify();
                }
                if let Some(f) = self.on_change.get() {
                    f();
                }
                return Some((plugin, elapsed));
            }
        }
        None
    }

    /// In the order in which they are called
    pub(crate) fn owners(&self) -> Vec<Arc<Plugin>> {
        self.entries.lock().unwrap().iter().map(|e| e.plugin.clone()).collect()
    }

    /// The plugin that the hook goes to first now, with its handler.
    pub(crate) fn winner(&self) -> Option<(Arc<Plugin>, HookFn)> {
        let entries = self.entries.lock().unwrap();
        entries.iter().find(|e| e.plugin.alive()).map(|e| (e.plugin.clone(), e.handler.clone()))
    }

    /// The handler that the hook goes to first now, held so that it can be run.
    pub fn first(self: &Arc<Self>) -> Option<HookCall> {
        let entries = self.entries.lock().unwrap().clone();
        entries.iter().find_map(|entry| {
            let entered = entry.plugin.enter()?;
            Some(HookCall { hook: self.clone(), entry: entry.clone(), _entered: entered })
        })
    }

    /// Lock-free count of handlers currently attached to this hook chain.
    pub fn len(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// Monotonic revision bumped whenever handlers attach or detach.
    pub fn rev(&self) -> u64 {
        self.rev.load(Ordering::Acquire)
    }

    /// Lock-free check to skip encoding input when no handlers are attached.
    pub fn is_empty(&self) -> bool {
        self.count.load(Ordering::Relaxed) == 0
    }

    /// Runs the chain in-place on `buf`. Zero heap allocations when `buf` is `HookBuf::fixed`.
    pub fn run_buf(&self, buf: &mut HookBuf<'_>) -> HookOutcome {
        self.run_from(None, buf)
    }

    /// Same, but the handlers of the plugin with the ID `first`, if there are any, come before all
    /// others.
    pub fn run_from(&self, first: Option<u32>, buf: &mut HookBuf<'_>) -> HookOutcome {
        if self.is_empty() {
            return HookOutcome { stopped_by: None, modified: false };
        }
        let entries = self.entries.lock().unwrap().clone();
        let is_first = |entry: &&HookEntry| first == Some(entry.plugin.id as u32);
        let ordered =
            entries.iter().filter(is_first).chain(entries.iter().filter(|e| !is_first(e)));
        let mut stopped_by = None;
        for entry in ordered {
            let Some(_entered) = entry.plugin.enter() else {
                continue;
            };
            let flow = {
                let _guard = InFlightGuard::new(self, entry);
                (entry.handler)(buf)
            };
            if flow == HookFlow::Stop {
                stopped_by = Some(entry.plugin.id as u32);
                break;
            }
            if self.exclusive {
                break;
            }
        }
        HookOutcome { stopped_by, modified: buf.is_modified() }
    }

    /// Convenience wrapper that allocates a `Vec<u8>` seeded with `input`.
    pub fn run(&self, input: &[u8]) -> (HookOutcome, Vec<u8>) {
        let mut data = input.to_vec();
        let mut buf = HookBuf::dynamic(&mut data);
        let outcome = self.run_buf(&mut buf);
        (outcome, data)
    }

    pub fn handlers_info(&self) -> Vec<String> {
        let entries = self.entries.lock().unwrap().clone();
        entries.iter().filter(|e| e.plugin.alive()).map(|e| e.plugin.file.clone()).collect()
    }
}

#[derive(Clone)]
pub enum Member {
    State(Arc<State>),
    Hook(Arc<Hook>),
}

impl Member {
    pub fn kind(&self) -> MemberKind {
        match self {
            Self::State(_) => MemberKind::State,
            Self::Hook(_) => MemberKind::Hook,
        }
    }
}

#[derive(Clone)]
struct MemberEntry {
    member: Member,
    descriptor: Arc<[u8]>,
}

impl MemberEntry {
    fn info(&self, service: &str, name: &str) -> MemberInfo {
        let (merge_mode, ref_target, transform) = match &self.member {
            Member::State(s) => (Some(s.merge_mode()), s.ref_target(), s.transform().cloned()),
            Member::Hook(_) => (None, None, None),
        };
        MemberInfo {
            service: service.to_string(),
            name: name.to_string(),
            kind: self.member.kind(),
            merge_mode,
            ref_target,
            transform,
            descriptor: self.descriptor.clone(),
        }
    }
}

pub struct Interface {
    pub owner: Arc<Plugin>,
    pub name: String,
    members: Mutex<BTreeMap<String, MemberEntry>>,
    changes: Arc<ChangeWatch>,
    topology: Option<Arc<ChangeWatch>>,
    /// For the hooks that only one plugin can have, see [`crate::Bus::claims`].
    claims: OnceLock<Arc<ChangeWatch>>,
    /// Run after a state is added, see [`Self::on_state_added`].
    state_added: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Interface {
    pub(crate) fn new(owner: &Arc<Plugin>, name: &str, topology: Option<Arc<ChangeWatch>>) -> Self {
        Self {
            owner: owner.clone(),
            name: name.to_string(),
            members: Mutex::default(),
            changes: Arc::default(),
            topology,
            claims: OnceLock::new(),
            state_added: OnceLock::new(),
        }
    }

    /// Before anything is added.
    pub(crate) fn tell_claims(&self, w: Arc<ChangeWatch>) {
        let _ = self.claims.set(w);
    }

    /// What the bus does once a state has been added, with no lock of the interface held.
    pub(crate) fn on_state_added(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.state_added.set(Box::new(f));
    }

    pub fn watch(&self) -> Arc<ChangeWatch> {
        self.changes.clone()
    }

    fn notify_topology(&self) {
        if let Some(topo) = &self.topology {
            topo.notify();
        }
    }

    /// False if there already is a member of that name.
    pub fn add(&self, name: &str, member: Member) -> bool {
        self.add_described(name, member, None)
    }

    /// Adds a member with an optional opaque descriptor. False if the name already exists.
    pub fn add_described(&self, name: &str, member: Member, descriptor: Option<&[u8]>) -> bool {
        let mut members = self.members.lock().unwrap();
        if members.contains_key(name) {
            return false;
        }
        match &member {
            Member::State(state) => {
                state.set_location(&self.name, name);
                state.attach_watch(self.changes.clone());
            }
            Member::Hook(hook) => {
                hook.set_label(format!("{}.{name}", self.name));
                // Who handles a hook is part of the topology, as who listens to a state is.
                hook.attach_watch(self.topology.clone().unwrap_or_else(|| self.changes.clone()));
                if let Some(claims) = self.claims.get() {
                    hook.attach_claims(claims.clone());
                }
            }
        }
        let is_state = matches!(member, Member::State(_));
        let descriptor: Arc<[u8]> = descriptor.unwrap_or(&[]).into();
        members.insert(name.to_string(), MemberEntry { member, descriptor });
        drop(members);
        if let (true, Some(added)) = (is_state, self.state_added.get()) {
            added();
        }
        self.changes.notify();
        self.notify_topology();
        true
    }

    /// Sets or replaces the opaque descriptor on an existing member.
    pub fn set_descriptor(&self, name: &str, descriptor: &[u8]) -> bool {
        let mut members = self.members.lock().unwrap();
        let Some(entry) = members.get_mut(name) else {
            return false;
        };
        entry.descriptor = descriptor.into();
        drop(members);
        self.notify_topology();
        true
    }

    pub fn descriptor(&self, name: &str) -> Option<Arc<[u8]>> {
        self.members.lock().unwrap().get(name).map(|e| e.descriptor.clone())
    }

    pub fn member(&self, name: &str) -> Option<Member> {
        self.members.lock().unwrap().get(name).map(|e| e.member.clone())
    }

    pub fn member_info(&self, name: &str) -> Option<MemberInfo> {
        self.members.lock().unwrap().get(name).map(|e| e.info(&self.name, name))
    }

    pub fn members(&self) -> Vec<MemberInfo> {
        self.members
            .lock()
            .unwrap()
            .iter()
            .map(|(name, entry)| entry.info(&self.name, name))
            .collect()
    }

    /// Who has something registered on this service, and where.
    pub(crate) fn registrations(&self) -> Vec<(String, Arc<Plugin>)> {
        let members = self.members.lock().unwrap().clone();
        let mut all = Vec::new();
        for (name, entry) in members {
            let owners = match entry.member {
                Member::State(state) => state.owners(),
                Member::Hook(hook) => hook.owners(),
            };
            all.extend(owners.into_iter().map(|p| (format!("{}.{name}", self.name), p)));
        }
        all
    }

    /// Who hears which member of this service, each once.
    pub(crate) fn listeners(&self) -> Vec<ListenerInfo> {
        let members = self.members.lock().unwrap().clone();
        let mut all: Vec<ListenerInfo> = Vec::new();
        for (name, entry) in members {
            let plugins = match entry.member {
                Member::State(state) => state.subscribers(),
                Member::Hook(hook) => hook.owners(),
            };
            for plugin in plugins.iter().filter(|p| p.alive()) {
                let one = ListenerInfo {
                    plugin_id: plugin.id as u32,
                    plugin_name: plugin.name.clone(),
                    service: self.name.clone(),
                    member: name.clone(),
                };
                if !all.contains(&one) {
                    all.push(one);
                }
            }
        }
        all
    }

    pub fn states(&self) -> Vec<(String, Arc<State>)> {
        self.members
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(name, entry)| match &entry.member {
                Member::State(s) => Some((name.clone(), s.clone())),
                _ => None,
            })
            .collect()
    }

    pub fn hooks(&self) -> Vec<(String, Arc<Hook>)> {
        self.members
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(name, entry)| match &entry.member {
                Member::Hook(h) => Some((name.clone(), h.clone())),
                _ => None,
            })
            .collect()
    }
}
