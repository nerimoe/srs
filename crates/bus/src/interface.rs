//! What plugins offer each other. An interface has four kinds of members:
//!
//! - state: others set it, the owner reads the latest values whenever it likes
//! - input: others send one-off async messages to the owner
//! - event: any plugin with the handle can publish, anyone can subscribe
//! - hook: single ordered chain (`Flow::Continue` / `Flow::Stop`), ordered by plugin priority. Of an
//!   exclusive one, only the first handler is ever called

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::plugin::Plugin;

/// Removes everything of `plugin` from a copy-on-write list.
pub(crate) fn without<T: Clone>(
    list: &[T],
    plugin: &Plugin,
    owner: fn(&T) -> &Arc<Plugin>,
) -> Arc<[T]> {
    list.iter().filter(|e| !std::ptr::eq(Arc::as_ptr(owner(e)), plugin)).cloned().collect()
}

pub type DataFn = Arc<dyn Fn(&[u8]) + Send + Sync>;
pub type SourcedDataFn = Arc<dyn Fn(u32, &[u8]) + Send + Sync>;
pub type MapFn = Arc<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;
pub type HookFn = Arc<dyn Fn(&mut HookBuf<'_>) -> HookFlow + Send + Sync>;

type Entry = (Arc<Plugin>, u64, Arc<[u8]>);

struct StateStore {
    next_rev: u64,
    /// The plugin loaded last first. Replaced as a whole on every change, so readers only clone
    /// an `Arc` and never allocate.
    entries: Arc<[Entry]>,
}

impl Default for StateStore {
    fn default() -> Self {
        Self { next_rev: 0, entries: Arc::from(Vec::new()) }
    }
}

impl StateStore {
    /// Replaces the entry of `plugin`, or removes it.
    fn replace(&mut self, plugin: &Arc<Plugin>, entry: Option<Entry>) {
        let mut entries: Vec<Entry> =
            self.entries.iter().filter(|(p, _, _)| !Arc::ptr_eq(p, plugin)).cloned().collect();
        entries.extend(entry);
        entries.sort_by_key(|(p, _, _)| std::cmp::Reverse(p.priority_key()));
        self.entries = entries.into();
    }
}

enum StateKind {
    Owned(Mutex<StateStore>),
    Mapped {
        target: Arc<State>,
        /// Along with whose function it is.
        map: Option<(Arc<Plugin>, MapFn)>,
    },
}

/// One value per plugin that set it, or a mapped view onto another state.
pub struct State(StateKind);

impl Default for State {
    fn default() -> Self {
        Self(StateKind::Owned(Mutex::default()))
    }
}

impl State {
    /// Creates a view onto `target`. Writes and releases act as the calling plugin on `target`,
    /// preserving load-order priority without an intermediate hop.
    pub fn mapped(target: Arc<State>, map: Option<(Arc<Plugin>, MapFn)>) -> Self {
        Self(StateKind::Mapped { target, map })
    }

    /// Stores `data` under `plugin` and returns a monotonic revision (> 0), or 0 if rejected by a
    /// mapping function.
    pub fn set(&self, plugin: &Arc<Plugin>, data: &[u8]) -> u64 {
        match &self.0 {
            StateKind::Owned(store) => {
                let mut store = store.lock().unwrap();
                // Checked under the lock: a stopping plugin releases its values afterwards.
                if !plugin.alive() {
                    return 0;
                }
                store.next_rev = store.next_rev.wrapping_add(1).max(1);
                let rev = store.next_rev;
                store.replace(plugin, Some((plugin.clone(), rev, data.into())));
                rev
            }
            StateKind::Mapped { target, map } => match map {
                Some((owner, map)) => {
                    let mapped = owner.enter().and_then(|_entered| map(data));
                    mapped.map_or(0, |mapped| target.set(plugin, &mapped))
                }
                None => target.set(plugin, data),
            },
        }
    }

    pub fn release(&self, plugin: &Arc<Plugin>) {
        match &self.0 {
            StateKind::Owned(store) => store.lock().unwrap().replace(plugin, None),
            StateKind::Mapped { target, .. } => target.release(plugin),
        }
    }

    /// Calls `f(plugin_id, rev, data)` for each current value, the plugin loaded last first.
    /// Allocates nothing and holds no lock while `f` runs, so `f` may set this state.
    pub fn for_each(&self, mut f: impl FnMut(u32, u64, &[u8])) {
        let entries = match &self.0 {
            StateKind::Owned(store) => store.lock().unwrap().entries.clone(),
            StateKind::Mapped { target, .. } => return target.for_each(f),
        };
        for (plugin, rev, data) in entries.iter() {
            if plugin.alive() {
                f(plugin.id as u32, *rev, data);
            }
        }
    }

    /// Current entries as `(plugin_id, rev, data)`, the plugin loaded last first.
    pub fn entries(&self) -> Vec<(u32, u64, Arc<[u8]>)> {
        let mut entries = Vec::new();
        self.for_each(|id, rev, data| entries.push((id, rev, data.into())));
        entries
    }

    /// Current values with the names of the plugins that set them, the plugin loaded last first.
    pub fn sources(&self) -> Vec<(String, Arc<[u8]>)> {
        let entries = match &self.0 {
            StateKind::Owned(store) => store.lock().unwrap().entries.clone(),
            StateKind::Mapped { target, .. } => return target.sources(),
        };
        entries
            .iter()
            .filter(|(p, ..)| p.alive())
            .map(|(p, _, d)| (p.name.clone(), d.clone()))
            .collect()
    }

    pub(crate) fn owners(&self) -> Vec<Arc<Plugin>> {
        match &self.0 {
            StateKind::Owned(store) => {
                store.lock().unwrap().entries.iter().map(|(p, ..)| p.clone()).collect()
            }
            StateKind::Mapped { .. } => Vec::new(),
        }
    }

    /// Current values, the one of the plugin loaded last first.
    pub fn values(&self) -> Vec<Arc<[u8]>> {
        self.entries().into_iter().map(|(_, _, data)| data).collect()
    }
}

#[derive(Default)]
pub struct Event {
    subs: RwLock<Vec<(Arc<Plugin>, SourcedDataFn)>>,
    sub_count: AtomicUsize,
}

impl Event {
    /// Lock-free check so producers can skip encoding payloads when nobody is listening.
    pub fn has_subscribers(&self) -> bool {
        self.sub_count.load(Ordering::Relaxed) > 0
    }

    pub fn publish(&self, data: &[u8]) {
        self.publish_from(0, data);
    }

    pub fn publish_from(&self, sender: u32, data: &[u8]) {
        if !self.has_subscribers() {
            return;
        }
        let subscribers = self.subs.read().unwrap();
        if subscribers.is_empty() {
            return;
        }
        let data: Arc<[u8]> = data.into();
        for (plugin, callback) in subscribers.iter() {
            let (data, callback) = (data.clone(), callback.clone());
            plugin.post(move || callback(sender, &data));
        }
    }

    pub fn subscribe(self: &Arc<Self>, plugin: &Arc<Plugin>, callback: DataFn) {
        self.subscribe_sourced(plugin, Arc::new(move |_sender, data| callback(data)));
    }

    pub fn subscribe_sourced(self: &Arc<Self>, plugin: &Arc<Plugin>, callback: SourcedDataFn) {
        let mut subs = self.subs.write().unwrap();
        subs.push((plugin.clone(), callback));
        self.sub_count.store(subs.len(), Ordering::Relaxed);
        drop(subs);
        let (event, owner) = (self.clone(), plugin.clone());
        plugin.own(move || event.unsubscribe(&owner));
    }

    fn unsubscribe(&self, plugin: &Arc<Plugin>) {
        let mut subs = self.subs.write().unwrap();
        subs.retain(|(p, _)| !Arc::ptr_eq(p, plugin));
        self.sub_count.store(subs.len(), Ordering::Relaxed);
    }

    pub(crate) fn owners(&self) -> Vec<Arc<Plugin>> {
        self.subs.read().unwrap().iter().map(|(p, _)| p.clone()).collect()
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

type HookEntry = (Arc<Plugin>, HookFn);

/// Single ordered hook chain: last-loaded / highest priority runs first.
pub struct Hook {
    entries: Mutex<Arc<[HookEntry]>>,
    count: AtomicUsize,
    exclusive: bool,
}

impl Default for Hook {
    fn default() -> Self {
        Self {
            entries: Mutex::new(Arc::from(Vec::new())),
            count: AtomicUsize::new(0),
            exclusive: false,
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

    pub fn attach(self: &Arc<Self>, plugin: &Arc<Plugin>, handler: HookFn) {
        let mut guard = self.entries.lock().unwrap();
        let mut entries: Vec<HookEntry> = guard.iter().cloned().collect();
        entries.push((plugin.clone(), handler));
        entries.sort_by_key(|(p, _)| std::cmp::Reverse(p.priority_key()));
        self.count.store(entries.len(), Ordering::Relaxed);
        *guard = entries.into();
        drop(guard);
        let (hook, owner) = (self.clone(), plugin.clone());
        plugin.own(move || hook.detach(&owner));
    }

    fn detach(&self, plugin: &Arc<Plugin>) {
        let mut entries = self.entries.lock().unwrap();
        *entries = without(&entries, plugin, |(p, _)| p);
        self.count.store(entries.len(), Ordering::Relaxed);
    }

    /// In the order in which they are called
    pub(crate) fn owners(&self) -> Vec<Arc<Plugin>> {
        self.entries.lock().unwrap().iter().map(|(p, _)| p.clone()).collect()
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
        let is_first = |entry: &&HookEntry| first == Some(entry.0.id as u32);
        let ordered =
            entries.iter().filter(is_first).chain(entries.iter().filter(|e| !is_first(e)));
        let mut stopped_by = None;
        for (plugin, handler) in ordered {
            let Some(_entered) = plugin.enter() else {
                continue;
            };
            if handler(buf) == HookFlow::Stop {
                stopped_by = Some(plugin.id as u32);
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
        entries.iter().filter(|(p, _)| p.alive()).map(|(p, _)| p.file.clone()).collect()
    }
}

#[derive(Clone)]
pub enum Member {
    State(Arc<State>),
    Input(DataFn),
    Event(Arc<Event>),
    Hook(Arc<Hook>),
}

pub struct Interface {
    pub owner: Arc<Plugin>,
    pub name: String,
    members: Mutex<BTreeMap<String, Member>>,
}

impl Interface {
    pub(crate) fn new(owner: &Arc<Plugin>, name: &str) -> Self {
        Self { owner: owner.clone(), name: name.to_string(), members: Mutex::default() }
    }

    /// False if there already is a member of that name.
    pub fn add(&self, name: &str, member: Member) -> bool {
        let mut members = self.members.lock().unwrap();
        if members.contains_key(name) {
            return false;
        }
        members.insert(name.to_string(), member);
        true
    }

    pub fn member(&self, name: &str) -> Option<Member> {
        self.members.lock().unwrap().get(name).cloned()
    }

    pub fn send(&self, name: &str, data: &[u8]) -> bool {
        let Some(Member::Input(handler)) = self.member(name) else {
            return false;
        };
        let data: Arc<[u8]> = data.into();
        self.owner.post(move || handler(&data));
        true
    }

    /// Who has something registered on this service, and where.
    pub(crate) fn registrations(&self) -> Vec<(String, Arc<Plugin>)> {
        let members = self.members.lock().unwrap().clone();
        let mut all = Vec::new();
        for (name, member) in members {
            let owners = match member {
                Member::State(state) => state.owners(),
                Member::Input(_) => Vec::new(),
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
            .filter_map(|(name, member)| match member {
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
            .filter_map(|(name, member)| match member {
                Member::Hook(h) => Some((name.clone(), h.clone())),
                _ => None,
            })
            .collect()
    }
}
