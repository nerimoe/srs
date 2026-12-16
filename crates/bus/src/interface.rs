//! What plugins offer each other. An interface has three kinds of members:
//!
//! - state: others set it, the owner reads the latest values whenever it likes
//! - event: any plugin with the handle can publish, anyone can subscribe
//! - hook: single ordered chain (`Flow::Continue` / `Flow::Stop`), ordered by plugin priority. Of an
//!   exclusive one, only the first handler is ever called

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use winhook::dprintf;

use crate::plugin::Plugin;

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

/// Removes everything of `plugin` from a copy-on-write list.
pub(crate) fn without<T: Clone>(
    list: &[T],
    plugin: &Plugin,
    owner: fn(&T) -> &Arc<Plugin>,
) -> Arc<[T]> {
    list.iter().filter(|e| !std::ptr::eq(Arc::as_ptr(owner(e)), plugin)).cloned().collect()
}

pub type DataFn = Arc<dyn Fn(&[u8]) + Send + Sync>;
pub type SourcedDataFn = Arc<dyn Fn(u32, &str, &[u8]) + Send + Sync>;
pub type CodecFn = Arc<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;
type RawConnectionFn<'a> = dyn FnMut(u32, u64, &CStr, u64, &[u8]) + 'a;
pub type HookFn = Arc<dyn Fn(&mut HookBuf<'_>) -> HookFlow + Send + Sync>;

/// Optional codec owned by the plugin creating a [`State`] or [`Event`] reference.
#[derive(Clone)]
pub struct RefCodec {
    pub owner: Arc<Plugin>,
    pub encode: Option<CodecFn>,
    pub decode: Option<CodecFn>,
}

/// Kind of a member offered on a service [`Interface`].
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberKind {
    State = 0,
    Event = 1,
    Hook = 2,
}

/// Metadata for a live service on the bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceInfo {
    pub name: String,
    pub provider_id: u32,
    pub provider_name: String,
}

/// Metadata for a member on a service, including ref edge, readability, and opaque descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberInfo {
    pub service: String,
    pub name: String,
    pub kind: MemberKind,
    pub ref_target: Option<(String, String)>,
    pub codec_owner: Option<(u32, String)>,
    pub readable: bool,
    pub descriptor: Arc<[u8]>,
}

/// Metadata for an active writer/publisher connection on the bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionInfo {
    pub id: u64,
    pub plugin_id: u32,
    pub plugin_name: String,
    pub via_service: String,
    pub via_member: String,
    pub label: String,
}

/// An active writer (for [`State`]) or publisher (for [`Event`]) handle registered on the bus.
pub struct Connection {
    pub id: u64,
    pub plugin: Arc<Plugin>,
    pub via_service: String,
    pub via_member: String,
    pub label: String,
    pub c_label: CString,
    state_root: Option<Arc<State>>,
    alive: AtomicBool,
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
        state_root: Option<Arc<State>>,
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
            bus_connections,
            topology,
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && self.plugin.alive()
    }

    /// Removes this connection and any state row it owns from the bus.
    pub fn close(&self) {
        if !self.alive.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(root) = &self.state_root {
            root.remove_connection(self.id);
        }
        if let Some(conns) = self.bus_connections.upgrade() {
            conns.write().unwrap().retain(|c| c.id != self.id);
        }
        if let Some(topo) = self.topology.upgrade() {
            topo.notify();
        }
    }

    pub fn info(&self) -> ConnectionInfo {
        ConnectionInfo {
            id: self.id,
            plugin_id: self.plugin.id as u32,
            plugin_name: self.plugin.name.clone(),
            via_service: self.via_service.clone(),
            via_member: self.via_member.clone(),
            label: self.label.clone(),
        }
    }
}

type Entry = (Arc<Connection>, u64, Arc<[u8]>);

struct StateStore {
    next_rev: u64,
    /// Highest-priority plugin first, breaking ties by newest connection. Replaced as a whole on
    /// every change, so readers only clone an `Arc` and never allocate.
    entries: Arc<[Entry]>,
}

impl Default for StateStore {
    fn default() -> Self {
        Self { next_rev: 0, entries: Arc::from(Vec::new()) }
    }
}

impl StateStore {
    /// Replaces the entry of `conn_id`, or removes it.
    fn replace(&mut self, conn_id: u64, entry: Option<Entry>) {
        let mut entries: Vec<Entry> =
            self.entries.iter().filter(|(c, _, _)| c.id != conn_id).cloned().collect();
        entries.extend(entry);
        entries.sort_by_key(|(c, _, _)| std::cmp::Reverse((c.plugin.priority_key(), c.id)));
        self.entries = entries.into();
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

enum StateKind {
    Owned { store: Mutex<StateStore>, entry_count: AtomicUsize, watch: OnceLock<Arc<ChangeWatch>> },
    Ref { target: Arc<State>, codec: Option<RefCodec> },
}

/// Per-connection state slot, or a transparent reference onto another state.
pub struct State {
    location: OnceLock<(String, String)>,
    kind: StateKind,
}

impl Default for State {
    fn default() -> Self {
        Self {
            location: OnceLock::new(),
            kind: StateKind::Owned {
                store: Mutex::default(),
                entry_count: AtomicUsize::new(0),
                watch: OnceLock::new(),
            },
        }
    }
}

impl State {
    /// Creates a reference onto `target`. Writes and releases act as the original caller's
    /// connection on the root state, preserving priority and connection identity.
    pub fn reference(target: Arc<State>, codec: Option<RefCodec>) -> Self {
        Self { location: OnceLock::new(), kind: StateKind::Ref { target, codec } }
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

    pub fn is_readable(&self) -> bool {
        match &self.kind {
            StateKind::Owned { .. } => true,
            StateKind::Ref { target, codec } => {
                let own_ok =
                    codec.as_ref().is_none_or(|c| c.decode.is_some() || c.encode.is_none());
                own_ok && target.is_readable()
            }
        }
    }

    pub fn ref_target(&self) -> Option<(String, String)> {
        match &self.kind {
            StateKind::Owned { .. } => None,
            StateKind::Ref { target, .. } => target.location(),
        }
    }

    pub fn codec_owner(&self) -> Option<(u32, String)> {
        match &self.kind {
            StateKind::Owned { .. } => None,
            StateKind::Ref { codec, .. } => {
                codec.as_ref().map(|c| (c.owner.id as u32, c.owner.name.clone()))
            }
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

    /// Stores `data` under `conn` and returns a monotonic revision (> 0), or 0 if rejected.
    pub fn set_with(&self, conn: &Arc<Connection>, data: &[u8]) -> u64 {
        if !conn.is_alive() {
            return 0;
        }
        match &self.kind {
            StateKind::Owned { store, entry_count, watch } => {
                let rev = {
                    let mut store = store.lock().unwrap();
                    // Checked under the lock: a stopping plugin/connection removes its row after.
                    if !conn.is_alive() {
                        return 0;
                    }
                    store.next_rev = store.next_rev.wrapping_add(1).max(1);
                    let rev = store.next_rev;
                    store.replace(conn.id, Some((conn.clone(), rev, data.into())));
                    entry_count.store(store.entries.len(), Ordering::Release);
                    rev
                };
                if let Some(w) = watch.get() {
                    w.notify();
                }
                rev
            }
            StateKind::Ref { target, codec } => match codec {
                Some(codec) if codec.encode.is_some() => {
                    let encode = codec.encode.as_ref().unwrap();
                    let encoded = codec.owner.enter().and_then(|_entered| encode(data));
                    encoded.map_or(0, |encoded| target.set_with(conn, &encoded))
                }
                _ => target.set_with(conn, data),
            },
        }
    }

    /// Withdraws the row of `conn_id` from the root state without closing the connection handle.
    pub fn remove_connection(&self, conn_id: u64) {
        match &self.kind {
            StateKind::Owned { store, entry_count, watch } => {
                {
                    let mut store = store.lock().unwrap();
                    store.replace(conn_id, None);
                    entry_count.store(store.entries.len(), Ordering::Release);
                }
                if let Some(w) = watch.get() {
                    w.notify();
                }
            }
            StateKind::Ref { target, .. } => target.remove_connection(conn_id),
        }
    }

    /// Calls `f(plugin_id, conn_id, c_label, rev, data)` without allocating for the label.
    pub fn for_each_connection_raw(&self, mut f: impl FnMut(u32, u64, &CStr, u64, &[u8])) {
        self.for_each_connection_dyn(&mut f);
    }

    /// Calls `f(plugin_id, conn_id, label, rev, data)` for each live row, highest priority first.
    /// Allocates nothing on owned states and direct refs, and holds no lock while `f` runs.
    pub fn for_each_connection(&self, mut f: impl FnMut(u32, u64, &str, u64, &[u8])) {
        self.for_each_connection_raw(|pid, cid, label, rev, data| {
            f(pid, cid, label.to_str().unwrap_or_default(), rev, data);
        });
    }

    fn for_each_connection_dyn(&self, f: &mut RawConnectionFn<'_>) {
        match &self.kind {
            StateKind::Owned { store, entry_count, .. } => {
                if entry_count.load(Ordering::Acquire) == 0 {
                    return;
                }
                let entries = store.lock().unwrap().entries.clone();
                for (conn, rev, data) in entries.iter() {
                    if conn.is_alive() {
                        f(conn.plugin.id as u32, conn.id, &conn.c_label, *rev, data);
                    }
                }
            }
            StateKind::Ref { target, codec } => {
                if !self.is_readable() {
                    return;
                }
                match codec.as_ref().and_then(|c| c.decode.as_ref().map(|d| (&c.owner, d))) {
                    Some((owner, decode)) => {
                        target.for_each_connection_dyn(
                            &mut |plugin_id, conn_id, label, rev, data| {
                                if let Some(decoded) =
                                    owner.enter().and_then(|_entered| decode(data))
                                {
                                    f(plugin_id, conn_id, label, rev, &decoded);
                                }
                            },
                        );
                    }
                    None => target.for_each_connection_dyn(f),
                }
            }
        }
    }

    /// Calls `f(plugin_id, rev, data)` for each current value, highest priority first.
    /// Allocates nothing on owned states and holds no lock while `f` runs.
    pub fn for_each(&self, mut f: impl FnMut(u32, u64, &[u8])) {
        self.for_each_connection(|plugin_id, _, _, rev, data| f(plugin_id, rev, data));
    }

    /// Current entries as `(plugin_id, rev, data)`, highest priority first.
    pub fn entries(&self) -> Vec<(u32, u64, Arc<[u8]>)> {
        let mut entries = Vec::new();
        self.for_each(|id, rev, data| entries.push((id, rev, data.into())));
        entries
    }

    /// Current values with the names of the plugins that set them, highest priority first.
    pub fn sources(&self) -> Vec<(String, Arc<[u8]>)> {
        self.describe_rows().into_iter().map(|(_, name, _, data)| (name, data)).collect()
    }

    /// Current owned-state rows for diagnostics: `(conn_id, plugin_name, label, data)`.
    pub(crate) fn describe_rows(&self) -> Vec<(u64, String, String, Arc<[u8]>)> {
        let StateKind::Owned { store, entry_count, .. } = &self.kind else {
            return Vec::new();
        };
        if entry_count.load(Ordering::Acquire) == 0 {
            return Vec::new();
        }
        let entries = store.lock().unwrap().entries.clone();
        entries
            .iter()
            .filter(|(c, ..)| c.is_alive())
            .map(|(c, _, d)| (c.id, c.plugin.name.clone(), c.label.clone(), d.clone()))
            .collect()
    }

    pub(crate) fn owners(&self) -> Vec<Arc<Plugin>> {
        match &self.kind {
            StateKind::Owned { store, .. } => {
                store.lock().unwrap().entries.iter().map(|(c, ..)| c.plugin.clone()).collect()
            }
            StateKind::Ref { .. } => Vec::new(),
        }
    }

    /// Current values, highest priority first.
    pub fn values(&self) -> Vec<Arc<[u8]>> {
        self.entries().into_iter().map(|(_, _, data)| data).collect()
    }
}

enum EventKind {
    Owned {
        subs: RwLock<Vec<(Arc<Plugin>, SourcedDataFn)>>,
        sub_count: AtomicUsize,
        watch: OnceLock<Arc<ChangeWatch>>,
    },
    Ref {
        target: Arc<Event>,
        codec: Option<RefCodec>,
    },
}

/// Async event channel, or a transparent reference onto another event.
pub struct Event {
    location: OnceLock<(String, String)>,
    kind: EventKind,
}

impl Default for Event {
    fn default() -> Self {
        Self {
            location: OnceLock::new(),
            kind: EventKind::Owned {
                subs: RwLock::default(),
                sub_count: AtomicUsize::new(0),
                watch: OnceLock::new(),
            },
        }
    }
}

impl Event {
    /// Creates a reference onto `target`. Publishes and subscriptions preserve the original
    /// caller's plugin ID and connection label.
    pub fn reference(target: Arc<Event>, codec: Option<RefCodec>) -> Self {
        Self { location: OnceLock::new(), kind: EventKind::Ref { target, codec } }
    }

    pub(crate) fn set_location(&self, service: &str, member: &str) {
        let _ = self.location.set((service.to_string(), member.to_string()));
    }

    pub fn location(&self) -> Option<(String, String)> {
        self.location.get().cloned()
    }

    pub(crate) fn attach_watch(&self, w: Arc<ChangeWatch>) {
        if let EventKind::Owned { watch, .. } = &self.kind {
            let _ = watch.set(w);
        }
    }

    pub fn is_readable(&self) -> bool {
        match &self.kind {
            EventKind::Owned { .. } => true,
            EventKind::Ref { target, codec } => {
                let own_ok =
                    codec.as_ref().is_none_or(|c| c.decode.is_some() || c.encode.is_none());
                own_ok && target.is_readable()
            }
        }
    }

    pub fn ref_target(&self) -> Option<(String, String)> {
        match &self.kind {
            EventKind::Owned { .. } => None,
            EventKind::Ref { target, .. } => target.location(),
        }
    }

    pub fn codec_owner(&self) -> Option<(u32, String)> {
        match &self.kind {
            EventKind::Owned { .. } => None,
            EventKind::Ref { codec, .. } => {
                codec.as_ref().map(|c| (c.owner.id as u32, c.owner.name.clone()))
            }
        }
    }

    /// Lock-free check so producers can skip encoding payloads when nobody is listening.
    pub fn has_subscribers(&self) -> bool {
        match &self.kind {
            EventKind::Owned { sub_count, .. } => sub_count.load(Ordering::Relaxed) > 0,
            EventKind::Ref { target, .. } => target.has_subscribers(),
        }
    }

    /// Publishes `data` with sender 0 and empty label. Returns how many subscribers received it.
    pub fn publish(&self, data: &[u8]) -> usize {
        self.publish_from(0, "", data)
    }

    /// Publishes `data` from `sender` with `label`. Returns how many subscribers received it.
    pub fn publish_from(&self, sender: u32, label: &str, data: &[u8]) -> usize {
        static EMPTY_LABEL: OnceLock<Arc<str>> = OnceLock::new();
        match &self.kind {
            EventKind::Owned { .. } if !self.has_subscribers() => 0,
            EventKind::Owned { subs, .. } => {
                let subscribers = subs.read().unwrap();
                if subscribers.is_empty() {
                    return 0;
                }
                let data: Arc<[u8]> = data.into();
                let label: Arc<str> = if label.is_empty() {
                    EMPTY_LABEL.get_or_init(|| Arc::from("")).clone()
                } else {
                    Arc::from(label)
                };
                let mut delivered = 0;
                for (plugin, callback) in subscribers.iter() {
                    if !plugin.alive() {
                        continue;
                    }
                    let (data, label, callback) = (data.clone(), label.clone(), callback.clone());
                    if plugin.post(move || callback(sender, &label, &data)) {
                        delivered += 1;
                    }
                }
                delivered
            }
            EventKind::Ref { target, codec } => {
                if !self.has_subscribers() {
                    return 0;
                }
                match codec {
                    Some(codec) if codec.encode.is_some() => {
                        let encode = codec.encode.as_ref().unwrap();
                        let encoded = codec.owner.enter().and_then(|_entered| encode(data));
                        encoded.map_or(0, |encoded| target.publish_from(sender, label, &encoded))
                    }
                    _ => target.publish_from(sender, label, data),
                }
            }
        }
    }

    /// Publishes `data` under `conn`, preserving `conn`'s plugin ID and label.
    pub fn publish_with(&self, conn: &Arc<Connection>, data: &[u8]) -> usize {
        if !conn.is_alive() {
            return 0;
        }
        self.publish_from(conn.plugin.id as u32, &conn.label, data)
    }

    pub fn subscribe(self: &Arc<Self>, plugin: &Arc<Plugin>, callback: DataFn) -> bool {
        self.subscribe_sourced(plugin, Arc::new(move |_sender, _label, data| callback(data)))
    }

    pub fn subscribe_sourced(
        self: &Arc<Self>,
        plugin: &Arc<Plugin>,
        callback: SourcedDataFn,
    ) -> bool {
        if !plugin.alive() || !self.is_readable() {
            return false;
        }
        match &self.kind {
            EventKind::Owned { subs, sub_count, watch } => {
                let mut guard = subs.write().unwrap();
                guard.push((plugin.clone(), callback));
                sub_count.store(guard.len(), Ordering::Relaxed);
                drop(guard);
                if let Some(w) = watch.get() {
                    w.notify();
                }
                let (event, owner) = (self.clone(), plugin.clone());
                plugin.own(move || event.unsubscribe(&owner));
                true
            }
            EventKind::Ref { target, codec } => {
                let callback = match codec.as_ref().and_then(|c| c.decode.as_ref()) {
                    Some(decode) => {
                        let owner = codec.as_ref().unwrap().owner.clone();
                        let decode = decode.clone();
                        Arc::new(move |sender, label: &str, data: &[u8]| {
                            if let Some(decoded) = owner.enter().and_then(|_entered| decode(data)) {
                                callback(sender, label, &decoded);
                            }
                        })
                    }
                    None => callback,
                };
                target.subscribe_sourced(plugin, callback)
            }
        }
    }

    fn unsubscribe(&self, plugin: &Arc<Plugin>) {
        let EventKind::Owned { subs, sub_count, watch } = &self.kind else {
            return;
        };
        let mut guard = subs.write().unwrap();
        guard.retain(|(p, _)| !Arc::ptr_eq(p, plugin));
        sub_count.store(guard.len(), Ordering::Relaxed);
        drop(guard);
        if let Some(w) = watch.get() {
            w.notify();
        }
    }

    pub(crate) fn owners(&self) -> Vec<Arc<Plugin>> {
        match &self.kind {
            EventKind::Owned { subs, .. } => {
                subs.read().unwrap().iter().map(|(p, _)| p.clone()).collect()
            }
            EventKind::Ref { .. } => Vec::new(),
        }
    }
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
                "Plugins: '{}' took {} ms in hook {} (keep hook handlers fast; use State/Event for slow work)\n",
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
    entries: Mutex<Arc<[HookEntry]>>,
    count: AtomicUsize,
    exclusive: bool,
    next_token: AtomicU64,
    in_flight: Mutex<Vec<InFlight>>,
}

impl Default for Hook {
    fn default() -> Self {
        Self {
            label: OnceLock::new(),
            watch: OnceLock::new(),
            entries: Mutex::new(Arc::from(Vec::new())),
            count: AtomicUsize::new(0),
            exclusive: false,
            next_token: AtomicU64::new(0),
            in_flight: Mutex::default(),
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

    pub fn label(&self) -> &str {
        self.label.get().map(String::as_str).unwrap_or("hook")
    }

    pub fn attach(self: &Arc<Self>, plugin: &Arc<Plugin>, handler: HookFn) {
        let mut guard = self.entries.lock().unwrap();
        let mut entries: Vec<HookEntry> = guard.iter().cloned().collect();
        entries.push(HookEntry { plugin: plugin.clone(), handler, slow_warned_ms: Arc::default() });
        entries.sort_by_key(|e| std::cmp::Reverse(e.plugin.priority_key()));
        self.count.store(entries.len(), Ordering::Relaxed);
        *guard = entries.into();
        drop(guard);
        if let Some(w) = self.watch.get() {
            w.notify();
        }
        let (hook, owner) = (self.clone(), plugin.clone());
        plugin.own(move || hook.detach(&owner));
    }

    fn detach(&self, plugin: &Arc<Plugin>) {
        let mut entries = self.entries.lock().unwrap();
        *entries = without(&entries, plugin, |e| &e.plugin);
        self.count.store(entries.len(), Ordering::Relaxed);
        drop(entries);
        if let Some(w) = self.watch.get() {
            w.notify();
        }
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
                drop(entries);
                if let Some(w) = self.watch.get() {
                    w.notify();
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

    /// Number of handlers currently attached to this hook chain.
    pub fn len(&self) -> usize {
        self.count.load(Ordering::Relaxed)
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
    Event(Arc<Event>),
    Hook(Arc<Hook>),
}

impl Member {
    pub fn kind(&self) -> MemberKind {
        match self {
            Self::State(_) => MemberKind::State,
            Self::Event(_) => MemberKind::Event,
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
        let (ref_target, codec_owner, readable) = match &self.member {
            Member::State(s) => (s.ref_target(), s.codec_owner(), s.is_readable()),
            Member::Event(e) => (e.ref_target(), e.codec_owner(), e.is_readable()),
            Member::Hook(_) => (None, None, false),
        };
        MemberInfo {
            service: service.to_string(),
            name: name.to_string(),
            kind: self.member.kind(),
            ref_target,
            codec_owner,
            readable,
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
}

impl Interface {
    pub(crate) fn new(owner: &Arc<Plugin>, name: &str, topology: Option<Arc<ChangeWatch>>) -> Self {
        Self {
            owner: owner.clone(),
            name: name.to_string(),
            members: Mutex::default(),
            changes: Arc::default(),
            topology,
        }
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
            Member::Event(event) => {
                event.set_location(&self.name, name);
                event.attach_watch(self.changes.clone());
            }
            Member::Hook(hook) => {
                hook.set_label(format!("{}.{name}", self.name));
                hook.attach_watch(self.changes.clone());
            }
        }
        let descriptor: Arc<[u8]> = descriptor.unwrap_or(&[]).into();
        members.insert(name.to_string(), MemberEntry { member, descriptor });
        drop(members);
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
                Member::Event(event) => event.owners(),
                Member::Hook(hook) => hook.owners(),
            };
            all.extend(owners.into_iter().map(|p| (format!("{}.{name}", self.name), p)));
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

    pub fn events(&self) -> Vec<(String, Arc<Event>)> {
        self.members
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(name, entry)| match &entry.member {
                Member::Event(e) => Some((name.clone(), e.clone())),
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
