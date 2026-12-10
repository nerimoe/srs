use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use winhook::dprintf;

/// Messages waiting for one plugin. Beyond that the oldest are dropped.
const QUEUE_LIMIT: usize = 1024;

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    started: bool,
    overflowing: bool,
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

/// A loaded plugin. Messages for it are delivered on a thread of its own, so a plugin that
/// blocks only holds up itself.
pub struct Plugin {
    /// Unique identifier assigned in startup order.
    pub id: usize,
    /// Runtime priority order, independent of topological startup sequence.
    pub order: PluginOrder,
    /// Name it chose: `[plugin.<name>]` in the config, and how others import its interfaces.
    pub name: String,
    /// Null-terminated name for C ABI `plugin_name`.
    pub c_name: CString,
    /// What the user knows it as: the DLL.
    pub file: String,
    alive: AtomicBool,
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
            alive: AtomicBool::new(true),
            queue: Mutex::default(),
            ready: Condvar::new(),
        }
    }

    /// Strict total ordering key for hooks, device claims, and state priority.
    pub fn priority_key(&self) -> (PluginOrder, usize) {
        (self.order, self.id)
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Makes everything the plugin registered ineffective.
    pub(crate) fn kill(&self) {
        self.alive.store(false, Ordering::Release);
    }

    /// Runs `job` on the plugin's thread. Never blocks.
    pub(crate) fn post(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) {
        let mut queue = self.queue.lock().unwrap();
        if queue.jobs.len() >= QUEUE_LIMIT {
            queue.jobs.pop_front();
            if !queue.overflowing {
                queue.overflowing = true;
                dprintf!("Plugins: {} does not keep up, dropping messages for it\n", self.file);
            }
        }
        queue.jobs.push_back(Box::new(job));
        if !queue.started {
            queue.started = true;
            let plugin = self.clone();
            std::thread::spawn(move || plugin.work());
        }
        self.ready.notify_one();
    }

    fn work(&self) {
        loop {
            let job = {
                let mut queue = self.queue.lock().unwrap();
                loop {
                    if let Some(job) = queue.jobs.pop_front() {
                        break job;
                    }
                    queue.overflowing = false;
                    queue = self.ready.wait(queue).unwrap();
                }
            };
            if self.alive() {
                job();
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
