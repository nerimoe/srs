use std::collections::{BTreeMap, VecDeque};
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use winhook::dprintf;

/// Messages waiting for one plugin. Beyond that the oldest are dropped.
const QUEUE_LIMIT: usize = 1024;

/// How long a stopping plugin may take to return from its callbacks.
const STOP_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 5000 });

type Job = Box<dyn FnOnce() + Send>;
type StopFn = Box<dyn FnOnce() -> bool + Send>;

/// How long a thread that has just rebuilt a mirrored answer looks out for the next change before
/// it sleeps: changes come in bursts, and waking a sleeping thread takes tens of microseconds.
const SPIN_AFTER_MARKED: Duration = Duration::from_micros(50);

#[derive(Default)]
struct Queue {
    /// With whether the job keeps a mirrored answer pending, see `State::is_pending`.
    jobs: VecDeque<(Job, bool)>,
    started: bool,
    overflowing: bool,
    closed: bool,
}

/// Set in `Plugin::gate` once the plugin is stopping. The rest counts calls into it.
const CLOSED: usize = 1 << (usize::BITS - 1);

/// Token identifying a handle invalidation callback registered with [`Plugin::own_handle`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandleToken(u64);

/// What has to be undone when the plugin stops. `None` once that has happened.
struct Owned {
    /// Registrations, which lead to new calls into the plugin.
    registrations: Option<Vec<Job>>,
    /// The plugin's own cleanup. `false` if it did not succeed.
    stop: Option<Vec<StopFn>>,
    handles: Option<BTreeMap<u64, Job>>,
    next_handle: u64,
}

impl Default for Owned {
    fn default() -> Self {
        Self {
            registrations: Some(Vec::new()),
            stop: Some(Vec::new()),
            handles: Some(BTreeMap::new()),
            next_handle: 0,
        }
    }
}

/// A call into a plugin. The plugin does not finish stopping while one of these exists.
pub struct Entered(Arc<Plugin>);

impl Drop for Entered {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// Runtime precedence of a plugin, decoupled from topological startup order (`Plugin::id`).
///
/// Built-in plugins (`external: false`) always sort below external plugins (`external: true`),
/// regardless of user-configured priorities or startup sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PluginOrder {
    pub external: bool,
    pub priority: i64,
    pub position: usize,
}

impl PluginOrder {
    pub const fn builtin(tier: i64, position: usize) -> Self {
        Self { external: false, priority: tier, position }
    }

    pub const fn external(priority: i64, position: usize) -> Self {
        Self { external: true, priority, position }
    }
}

/// One run of a plugin, from `init` until it is stopped. Everything it registers belongs to it and
/// goes away with it. Messages for it are delivered on a thread of its own, so a plugin that blocks
/// only holds up itself.
pub struct Plugin {
    /// Unique identifier assigned in startup order.
    pub id: usize,
    /// Runtime priority order, independent of topological startup sequence.
    pub order: PluginOrder,
    /// Name it chose: `[<name>]` in the config, and how others import its interfaces.
    pub name: String,
    /// Null-terminated name for C ABI `plugin_name`.
    pub c_name: CString,
    /// What the user knows it as: the DLL.
    pub file: String,
    gate: AtomicUsize,
    hung: AtomicBool,
    pub(crate) conn_cleanup: AtomicBool,
    pub(crate) topo_wakeup: AtomicBool,
    idle: (Mutex<()>, Condvar),
    owned: Mutex<Owned>,
    queue: Mutex<Queue>,
    ready: Condvar,
    /// Jobs posted so far, for a thread that waits for the next without the lock.
    posted: AtomicU64,
}

impl Plugin {
    pub(crate) fn new(id: usize, order: PluginOrder, name: &str, file: &str) -> Self {
        Self {
            id,
            order,
            name: name.to_string(),
            c_name: CString::new(name).unwrap_or_default(),
            file: file.to_string(),
            gate: AtomicUsize::new(0),
            hung: AtomicBool::new(false),
            conn_cleanup: AtomicBool::new(false),
            topo_wakeup: AtomicBool::new(false),
            idle: Default::default(),
            owned: Mutex::default(),
            queue: Mutex::default(),
            ready: Condvar::new(),
            posted: AtomicU64::new(0),
        }
    }

    /// Strict total ordering key for hooks, device claims, and state priority.
    pub fn priority_key(&self) -> (PluginOrder, usize) {
        (self.order, self.id)
    }

    /// False as soon as it begins to stop.
    pub fn alive(&self) -> bool {
        self.gate.load(Ordering::Acquire) & CLOSED == 0
    }

    /// True if `stop` timed out waiting for a hanging callback.
    pub(crate) fn is_hung(&self) -> bool {
        self.hung.load(Ordering::Acquire)
    }

    /// Has to be held during every call into the plugin. `None` if it is stopping, so that there
    /// must be no call.
    pub fn enter(self: &Arc<Self>) -> Option<Entered> {
        if self.gate.fetch_add(1, Ordering::AcqRel) & CLOSED != 0 {
            self.leave();
            return None;
        }
        Some(Entered(self.clone()))
    }

    fn leave(&self) {
        if self.gate.fetch_sub(1, Ordering::AcqRel) == CLOSED | 1 {
            let _guard = self.idle.0.lock().unwrap();
            self.idle.1.notify_all();
        }
    }

    /// Undoes a registration when the plugin stops. If it already has, that is right now.
    pub fn own(&self, undo: impl FnOnce() + Send + 'static) {
        if let Some(list) = &mut self.owned.lock().unwrap().registrations {
            return list.push(Box::new(undo));
        }
        undo();
    }

    /// Runs `f` once nothing calls into the plugin any more, the last one first. False if the
    /// plugin has already got past that point, in which case `f` is dropped.
    pub fn on_stop(&self, f: impl FnOnce() -> bool + Send + 'static) -> bool {
        match &mut self.owned.lock().unwrap().stop {
            Some(list) => {
                list.push(Box::new(f));
                true
            }
            None => false,
        }
    }

    /// Invalidates a handle at the very end, returning a token that can remove it early.
    pub fn own_handle(&self, invalidate: impl FnOnce() + Send + 'static) -> Option<HandleToken> {
        {
            let mut guard = self.owned.lock().unwrap();
            let owned = &mut *guard;
            if let Some(handles) = &mut owned.handles {
                let id = owned.next_handle;
                owned.next_handle += 1;
                handles.insert(id, Box::new(invalidate));
                return Some(HandleToken(id));
            }
        }
        invalidate();
        None
    }

    /// Removes a handle invalidation callback before the plugin stops, without running it.
    pub fn disown_handle(&self, token: HandleToken) {
        if let Some(handles) = &mut self.owned.lock().unwrap().handles {
            handles.remove(&token.0);
        }
    }

    /// Number of handle invalidation callbacks currently held for this plugin.
    pub fn owned_handle_count(&self) -> usize {
        self.owned.lock().unwrap().handles.as_ref().map_or(0, BTreeMap::len)
    }

    /// Stops the plugin and undoes everything it did. False if it does not cooperate; then parts
    /// of it may still be running, and its memory must stay.
    ///
    /// Must not be called from within the plugin, as this waits for it.
    pub fn stop(&self) -> bool {
        if self.gate.fetch_or(CLOSED, Ordering::AcqRel) & CLOSED != 0 {
            return false; // Somebody else is on it, or was
        }
        let registrations = self.owned.lock().unwrap().registrations.take();
        for undo in registrations.into_iter().flatten().rev() {
            undo();
        }
        let jobs = {
            let mut queue = self.queue.lock().unwrap();
            queue.closed = true;
            self.ready.notify_all();
            std::mem::take(&mut queue.jobs)
        };
        drop(jobs);

        let mut clean = self.wait_until_idle(STOP_TIMEOUT);
        if clean {
            // More may be added while these run.
            loop {
                let next = {
                    let mut owned = self.owned.lock().unwrap();
                    let next = owned.stop.as_mut().and_then(Vec::pop);
                    if next.is_none() {
                        owned.stop = None;
                    }
                    next
                };
                let Some(f) = next else { break };
                clean &= f();
            }
        } else {
            dprintf!("Plugins: WARNING: {} does not stop, one of its callbacks hangs\n", self.file);
            self.hung.store(true, Ordering::Release);
            self.owned.lock().unwrap().stop = None;
        }
        let handles = self.owned.lock().unwrap().handles.take();
        for invalidate in handles.into_iter().flat_map(|map| map.into_values()) {
            invalidate();
        }
        clean
    }

    fn wait_until_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.idle.0.lock().unwrap();
        while self.gate.load(Ordering::Acquire) != CLOSED {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            guard = self.idle.1.wait_timeout(guard, left).unwrap().0;
        }
        true
    }

    /// Runs `job` on the plugin's thread. Never blocks. Returns `false` if already closed.
    pub(crate) fn post(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) -> bool {
        self.post_marked(job, false)
    }

    /// [`Self::post`], for a job that keeps a mirrored answer pending until it has run. The thread
    /// that runs such jobs rebuilds answers that the game waits for, so it runs at a raised
    /// priority and looks out for the next change a moment before it sleeps.
    pub(crate) fn post_marked(
        self: &Arc<Self>,
        job: impl FnOnce() + Send + 'static,
        marked: bool,
    ) -> bool {
        let mut queue = self.queue.lock().unwrap();
        if queue.closed {
            return false;
        }
        if queue.jobs.len() >= QUEUE_LIMIT {
            queue.jobs.pop_front();
            if !queue.overflowing {
                queue.overflowing = true;
                dprintf!("Plugins: {} does not keep up, dropping messages for it\n", self.file);
            }
        }
        queue.jobs.push_back((Box::new(job), marked));
        self.posted.fetch_add(1, Ordering::Release);
        if !queue.started {
            queue.started = true;
            let plugin = self.clone();
            std::thread::spawn(move || plugin.work());
        }
        self.ready.notify_one();
        true
    }

    fn work(self: Arc<Self>) {
        let mut raised = false;
        let mut spin_until: Option<Instant> = None;
        loop {
            if let Some(until) = spin_until.take() {
                let seen = self.posted.load(Ordering::Acquire);
                while self.posted.load(Ordering::Acquire) == seen && Instant::now() < until {
                    std::hint::spin_loop();
                }
            }
            let (job, marked) = {
                let mut queue = self.queue.lock().unwrap();
                loop {
                    if queue.closed {
                        return;
                    }
                    if let Some(job) = queue.jobs.pop_front() {
                        break job;
                    }
                    queue.overflowing = false;
                    queue = self.ready.wait(queue).unwrap();
                }
            };
            if marked && !raised {
                raised = true;
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
            }
            if let Some(_entered) = self.enter() {
                job();
            }
            if marked {
                spin_until = Some(Instant::now() + SPIN_AFTER_MARKED);
            }
        }
    }

    /// Waits until everything posted so far was delivered.
    pub fn flush(self: &Arc<Self>) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.post(move || _ = tx.send(()));
        let _ = rx.recv();
    }
}
