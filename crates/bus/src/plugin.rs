use std::collections::{BTreeMap, VecDeque};
use std::ffi::CString;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    THREAD_PRIORITY_NORMAL,
};
use winhook::dprintf;

thread_local! {
    static RAISED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Raises the priority of the calling thread for good: it is on a path the game waits for. That
/// is a thread that carries the game's I/O (the hook's and srs's ends of a device connection), or
/// one on the way of an input to a mirrored answer that the game reads: it sets a state that
/// answers are made from (one with forwards or feeding subscriptions, see [`crate::State::forward`]
/// and [`crate::Subscription::feeds`]), or rebuilds answers (see [`crate::State::is_pending`]). At
/// normal priority, the game's own busy threads (normal and above normal) keep such a thread from
/// running for milliseconds.
pub(crate) fn raise_for_game() {
    if !RAISED.with(|r| r.replace(true)) {
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    }
}

/// Whether the calling thread runs raised, however it got there: by [`raise_for_game`], as a
/// delivery thread running what such a thread posted, or as a plugin's own thread on the game's
/// path (the multiplexer's worker, for one).
fn runs_raised() -> bool {
    /// What `GetThreadPriority` returns on failure.
    const ERROR_RETURN: i32 = i32::MAX;
    let priority = unsafe { GetThreadPriority(GetCurrentThread()) };
    priority != ERROR_RETURN && priority >= THREAD_PRIORITY_HIGHEST
}

fn set_priority(thread: HANDLE, priority: i32) {
    unsafe { SetThreadPriority(thread, priority) };
}

/// Messages waiting for one plugin. Beyond that the oldest are dropped.
const QUEUE_LIMIT: usize = 1024;

/// How long a stopping plugin may take to return from its callbacks.
const STOP_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 5000 });

type Job = Box<dyn FnOnce() + Send>;
type StopFn = Box<dyn FnOnce() -> bool + Send>;

struct Queued {
    job: Job,
    /// It keeps a mirrored answer pending, see `State::is_pending`.
    marked: bool,
    /// The thread that posted it ran raised, see [`Lane`].
    raised: bool,
}

/// How the delivery thread runs. What a raised thread posts is on the game's path as much as that
/// thread is: an output of the game on its way to the plugin that shows it, or an input on its way
/// to an answer. The delivery thread takes over the raised priority until it next runs a job that
/// is not raised; it is raised before it is woken, as at normal priority the game's busy threads
/// keep it from even getting to raise itself. Waiting costs nothing at either priority, so a thread
/// that only gets raised jobs never changes its priority again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Lane {
    #[default]
    Normal,
    /// For the raised jobs in the queue.
    Carried,
    /// For good, see [`raise_for_game`].
    Raised,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Queued>,
    /// The delivery thread, once started.
    thread: Option<JoinHandle<()>>,
    lane: Lane,
    overflowing: bool,
    closed: bool,
}

impl Queue {
    /// Raises the delivery thread for a raised job, before it is woken.
    fn carry(&mut self) {
        if self.lane != Lane::Normal {
            return;
        }
        if let Some(thread) = &self.thread {
            set_priority(thread.as_raw_handle() as HANDLE, THREAD_PRIORITY_HIGHEST);
            self.lane = Lane::Carried;
        }
    }

    /// On the delivery thread: back to normal priority before a job that is not raised. Under the
    /// lock, so that a raise for a job posted meanwhile is not undone.
    fn drop_carried(&mut self) {
        if self.lane != Lane::Carried {
            return;
        }
        if RAISED.with(|r| r.get()) {
            self.lane = Lane::Raised;
            return;
        }
        set_priority(unsafe { GetCurrentThread() }, THREAD_PRIORITY_NORMAL);
        self.lane = Lane::Normal;
    }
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
    idle: (Mutex<()>, Condvar),
    owned: Mutex<Owned>,
    queue: Mutex<Queue>,
    ready: Condvar,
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
            idle: Default::default(),
            owned: Mutex::default(),
            queue: Mutex::default(),
            ready: Condvar::new(),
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
    /// priority from then on.
    ///
    /// Either way, a job posted by a thread that runs raised is run raised, see [`Lane`].
    pub(crate) fn post_marked(
        self: &Arc<Self>,
        job: impl FnOnce() + Send + 'static,
        marked: bool,
    ) -> bool {
        let raised = marked || runs_raised();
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
        queue.jobs.push_back(Queued { job: Box::new(job), marked, raised });
        self.start_delivery_locked(&mut queue);
        if raised {
            queue.carry();
        }
        drop(queue);
        // Woken with the lock free: woken under it, a raised delivery thread takes the CPU from a
        // poster at normal priority that still holds the lock, and then waits for it, for as long
        // as the game's busy threads keep the poster from running (tens of ms under load).
        self.ready.notify_one();
        true
    }

    /// Starts the thread that delivers messages to the plugin, if it has none yet. For a
    /// subscriber, before the first update: a thread started under load takes tens of ms to run
    /// its first instruction, and the update would wait for that.
    pub(crate) fn start_delivery(self: &Arc<Self>) {
        let mut queue = self.queue.lock().unwrap();
        if !queue.closed {
            self.start_delivery_locked(&mut queue);
        }
    }

    fn start_delivery_locked(self: &Arc<Self>, queue: &mut Queue) {
        if queue.thread.is_none() {
            let plugin = self.clone();
            queue.thread = Some(std::thread::spawn(move || plugin.work()));
        }
    }

    fn work(self: Arc<Self>) {
        loop {
            let Queued { job, marked, .. } = {
                let mut queue = self.queue.lock().unwrap();
                loop {
                    if queue.closed {
                        return;
                    }
                    match queue.jobs.front().map(|next| next.raised) {
                        Some(raised) => {
                            // A raised job posted while the lane was carried for an earlier one
                            // did not raise it again: a job in between may have dropped it since.
                            match raised {
                                true => queue.carry(),
                                false => queue.drop_carried(),
                            }
                            break queue.jobs.pop_front().unwrap();
                        }
                        None => {
                            queue.overflowing = false;
                            queue = self.ready.wait(queue).unwrap();
                        }
                    }
                }
            };
            if marked {
                raise_for_game();
            }
            if let Some(_entered) = self.enter() {
                job();
            }
        }
    }

    /// [`Self::flush`], but for no longer than `limit`. False if that was not enough.
    pub fn flush_within(self: &Arc<Self>, limit: std::time::Duration) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        self.post(move || _ = tx.send(())) && rx.recv_timeout(limit).is_ok()
    }

    /// Waits until everything posted so far was delivered.
    pub fn flush(self: &Arc<Self>) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.post(move || _ = tx.send(()));
        let _ = rx.recv();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn priority() -> i32 {
        unsafe { GetThreadPriority(GetCurrentThread()) }
    }

    #[test]
    fn a_raised_job_after_a_normal_one_still_runs_raised() {
        let bus = crate::Bus::default();
        let plugin = bus.add_plugin("p", "p").unwrap();
        let post_raised = |job: Box<dyn FnOnce() + Send>| {
            let plugin = plugin.clone();
            std::thread::spawn(move || {
                set_priority(unsafe { GetCurrentThread() }, THREAD_PRIORITY_HIGHEST);
                assert!(plugin.post(job));
            })
            .join()
            .unwrap();
        };
        let (gate, wait) = mpsc::channel::<()>();
        let (seen, saw) = mpsc::channel::<(&str, i32)>();
        // Queued at once, behind the first: raised, normal, raised.
        let a = seen.clone();
        post_raised(Box::new(move || {
            wait.recv().unwrap();
            a.send(("a", priority())).unwrap();
        }));
        let b = seen.clone();
        assert!(plugin.post(move || b.send(("b", priority())).unwrap()));
        post_raised(Box::new(move || seen.send(("c", priority())).unwrap()));
        gate.send(()).unwrap();

        let seen: Vec<_> = (0..3).map(|_| saw.recv().unwrap()).collect();
        assert_eq!(
            seen,
            [
                ("a", THREAD_PRIORITY_HIGHEST),
                ("b", THREAD_PRIORITY_NORMAL),
                ("c", THREAD_PRIORITY_HIGHEST)
            ]
        );
    }
}
