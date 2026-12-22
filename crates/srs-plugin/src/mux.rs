//! The multiplexer, see [`crate::command`].

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::abi::{CCommand, NOBODY};
use crate::command::{raw_command, run, CommandRecord, Commands, Wait, OP_CLOSE, OP_OPEN};
use crate::{
    panic_message, raise_thread_priority, slice, Ctx, Export, Flow, Forward, Hook, MergeMode,
    Result, State, THREAD_TIMEOUT,
};

/// How long a command may take. Games give up on a device that does not answer for 2 seconds, often for
/// good, no matter whether it works again later. The same as `HANDOVER_TIMEOUT` in `bus::ipc`, which is
/// about the device itself.
pub(crate) const TIMEOUT: Duration = Duration::from_millis(1500);

/// How often a [`Wait`] is asked again.
const AGAIN_EVERY: Duration = Duration::from_millis(10);

/// Offers `service`, which sends every command of `commands` to any number of plugins, see
/// [`Handlers`](crate::command::Handlers).
///
/// The game does not get to know when they come and go: while somebody is starting, commands wait. If
/// there is nobody, or if they are stuck, they get the last answer that was meant for that, see
/// [`Request::keep`](crate::command::Request::keep).
pub fn serve_mux(ctx: Ctx, service: &str, commands: Commands) -> Result<()> {
    serve_mux_waiting(ctx, service, commands, None)
}

/// [`serve_mux`], and while the answer to `wait` says that nothing has happened yet, everybody is
/// asked again every 10 ms until [`Wait::within`] after the game asked: whoever has something by
/// then answers at once. As handlers only say what they have, nobody keeps the others waiting.
pub fn serve_mux_waiting(
    ctx: Ctx,
    service: &str,
    commands: Commands,
    wait: Option<Wait>,
) -> Result<()> {
    let svc = ctx.provide(service)?;
    let worker = Arc::new(Worker::default());
    let dropped = svc.state("commands.dropped", MergeMode::Latest)?;
    dropped.set(&0u64.to_le_bytes());
    let per_read = svc.state("mirror.per_read", MergeMode::Keyed)?;
    let refresh = svc.state("refresh", MergeMode::Latest)?;
    let mux = Arc::new(Multiplexer {
        ctx,
        svc,
        commands,
        wait,
        command: svc.hook("command")?,
        reply: svc.hook("reply")?,
        log: svc.state("commands", MergeMode::Latest)?,
        dropped,
        per_read: per_read.clone(),
        refresh,
        refreshing: Mutex::new(None),
        holders: Mutex::default(),
        holders_rev: AtomicU64::new(0),
        kept: Mutex::default(),
        snapshot_requested: AtomicBool::new(false),
        snapshot_sent: Mutex::new(None),
        active: Mutex::new(ActiveWorker {
            closed: false,
            worker: worker.clone(),
            handle: None,
            snapshot_watcher: None,
        }),
    });
    let snap_mux = mux.clone();
    svc.state("snapshot", MergeMode::Latest)?.subscribe(true, move |u| {
        let Some(data) = u.data else { return };
        let want = data.first().copied().unwrap_or(0) != 0;
        snap_mux.snapshot_requested.store(want, Ordering::Release);
        if want {
            snap_mux.ensure_snapshot_watcher();
        }
        snap_mux.sync_snapshot(want);
    })?;
    let per_read_mux = mux.clone();
    per_read.subscribe(true, move |_| {
        per_read_mux.sync_snapshot(true);
    })?;
    let mirror_cmds = mux.clone();
    commands.iface().state("mirror.commands")?.subscribe(false, move |u| {
        if let Some(bytes) = u.data {
            mirror_cmds.log.set(bytes);
        }
    })?;
    let mirror_dropped = mux.clone();
    commands.iface().state("mirror.dropped")?.subscribe(true, move |u| {
        if let Some(bytes) = u.data {
            mirror_dropped.dropped.set(bytes);
        }
    })?;
    // Plugins run on a thread of their own, so that the game does not have to wait for them forever.
    let handle = mux.spawn_worker(worker)?;
    {
        let mut active = mux.active.lock().unwrap();
        if !active.closed {
            active.handle = Some(handle);
        }
    }
    let stopped = mux.clone();
    ctx.on_stop_checked(move || {
        let (worker, handle, snap_handle) = {
            let mut active = stopped.active.lock().unwrap();
            active.closed = true;
            (active.worker.clone(), active.handle.take(), active.snapshot_watcher.take())
        };
        worker.close();
        let deadline = Instant::now() + THREAD_TIMEOUT;
        let join_before = |label: &str, h: JoinHandle<()>| -> bool {
            while !h.is_finished() {
                if Instant::now() > deadline {
                    stopped.ctx.log(format!("thread '{label}' does not stop"));
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            h.join().is_ok()
        };
        let mut clean = true;
        if let Some(handle) = handle {
            clean &= join_before("commands", handle);
        }
        if let Some(snap_handle) = snap_handle {
            clean &= join_before("snapshot", snap_handle);
        }
        clean
    });
    commands.claim(move |cmd| {
        mux.answer(cmd.raw);
        Flow::Continue
    })
}

struct Multiplexer {
    ctx: Ctx,
    svc: Export,
    commands: Commands,
    wait: Option<Wait>,
    command: Hook,
    reply: Hook,
    log: State,
    dropped: State,
    per_read: State,
    /// Asks for the answers to be rebuilt, see [`Handlers::refresh`](crate::command::Handlers).
    refresh: State,
    /// While snapshots are on, every `refresh` asks the frame parser to rebuild them.
    refreshing: Mutex<Option<Forward>>,
    /// By unit and address: holding the card reader does not hold its LED board.
    holders: Mutex<BTreeMap<(u32, u32), u32>>,
    holders_rev: AtomicU64,
    /// By unit, address and opcode
    kept: Mutex<BTreeMap<(u32, u32, u32), Kept>>,
    snapshot_requested: AtomicBool,
    snapshot_sent: Mutex<Option<bool>>,
    active: Mutex<ActiveWorker>,
}

struct ActiveWorker {
    closed: bool,
    worker: Arc<Worker>,
    handle: Option<JoinHandle<()>>,
    snapshot_watcher: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Worker {
    job: Mutex<Job>,
    changed: Condvar,
}

impl Worker {
    fn close(&self) {
        self.job.lock().unwrap().closed = true;
        self.changed.notify_all();
    }
}

#[derive(Default)]
struct Kept {
    status: u32,
    reply: u32,
    out: Vec<u8>,
    /// Whether it is in use, so the user has been told
    used: bool,
}

/// The command that is being answered. Everything is copied, as the game may not wait for it.
#[derive(Default)]
struct Job {
    phase: Phase,
    closed: bool,
    opcode: u32,
    unit: u32,
    addr: u32,
    status: u32,
    reply: u32,
    handled: bool,
    prebuild: bool,
    keep: bool,
    /// When the game asked.
    asked: Option<Instant>,
    data: Vec<u8>,
    out: Vec<u8>,
    out_len: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Waiting,
    Running,
    /// Nobody waits for it any more.
    Abandoned,
    Done,
}

impl Multiplexer {
    fn spawn_worker(self: &Arc<Self>, worker: Arc<Worker>) -> Result<JoinHandle<()>> {
        let mux = self.clone();
        let label = format!("{}-commands", self.ctx.name());
        let handle = std::thread::Builder::new().name(label).spawn(move || {
            let ctx = mux.ctx;
            // The game, or a rebuild of the answers it reads, waits for this thread.
            raise_thread_priority();
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| mux.work(worker))) {
                ctx.log(format!("a thread panicked: {}", panic_message(&*panic)));
            }
        })?;
        Ok(handle)
    }

    /// Whether somebody has to be asked every time the game reads, see `require_per_read`.
    fn every_read(&self) -> bool {
        self.per_read.value(|v| v.is_some_and(|b| !b.is_empty()))
    }

    fn can_snapshot(&self) -> bool {
        self.snapshot_requested.load(Ordering::Acquire) && !self.every_read()
    }

    fn sync_snapshot(&self, force_refresh: bool) {
        let mut last = self.snapshot_sent.lock().unwrap();
        let mut refreshing = self.refreshing.lock().unwrap();
        // Under the locks: of two threads, the one that looks later also says so later.
        let can = self.can_snapshot();
        if !can {
            if let Some(forward) = refreshing.take() {
                forward.cancel();
            }
            if *last != Some(false) {
                *last = Some(false);
                self.commands.notify_snapshot(false);
            }
            return;
        }
        // Before the rebuild below, so that no change falls in between.
        if refreshing.is_none() {
            // Not to the state that says whether: a forward that is late would say yes again.
            let again = self.commands.snapshot_refresh_state();
            *refreshing = again.and_then(|s| self.refresh.forward_to(&s, &[1]).ok());
        }
        if force_refresh || *last != Some(true) {
            *last = Some(true);
            self.commands.notify_snapshot(true);
        }
    }

    fn ensure_snapshot_watcher(self: &Arc<Self>) {
        let mut active = self.active.lock().unwrap();
        if active.closed || active.snapshot_watcher.is_some() {
            return;
        }
        let mux = self.clone();
        // Before the thread is there: a handler that comes until it runs would go unseen.
        let seen = self.handlers_rev();
        let label = format!("{}-snapshot", self.ctx.name());
        match std::thread::Builder::new().name(label).spawn(move || {
            let ctx = mux.ctx;
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| mux.watch_snapshots(seen))) {
                ctx.log(format!("a thread panicked: {}", panic_message(&*panic)));
            }
        }) {
            Ok(handle) => active.snapshot_watcher = Some(handle),
            Err(err) => self.ctx.log(format!("cannot start snapshot watcher: {err}")),
        }
    }

    fn is_closed(&self) -> bool {
        self.active.lock().unwrap().closed
    }

    /// Changes with whoever has a say in the answers.
    fn handlers_rev(&self) -> (u64, u64, u64) {
        (self.command.rev(), self.reply.rev(), self.holders_rev.load(Ordering::Acquire))
    }

    /// Rebuilds the answers when [`Self::handlers_rev`] is not what was `seen` any more.
    fn watch_snapshots(&self, mut seen: (u64, u64, u64)) {
        while !self.is_closed() && !self.svc.is_stopping() {
            let seq = self.svc.change_seq();
            let now = self.handlers_rev();
            if std::mem::replace(&mut seen, now) != now {
                self.sync_snapshot(true);
            }
            if self.is_closed() || self.svc.is_stopping() {
                break;
            }
            let _ = self.svc.wait_changed(seq, Duration::from_secs(60));
        }
    }

    /// Runs on the thread of the game (or mirror prebuilder).
    fn answer(self: &Arc<Self>, raw: &mut CCommand) {
        let prebuild = raw.prebuild != 0;
        raw.handled = 0;
        let deadline = Instant::now() + TIMEOUT;
        if self.ask(raw, deadline, prebuild) {
            // Whoever made this answer may want to be asked every time, and have said so only
            // now: the frame parser hears of it before it gets the answer, so that it does not
            // take it for one that the game side may use again. An answer made ahead is none then.
            if self.every_read() {
                self.sync_snapshot(false);
                if prebuild {
                    raw.handled = 0;
                    return;
                }
            }
            self.remember(raw);
            return;
        }
        if matches!(raw.opcode, OP_OPEN | OP_CLOSE) || prebuild {
            return;
        }
        let mut kept = self.kept.lock().unwrap();
        let Some(kept) = kept.get_mut(&(raw.unit, raw.addr, raw.opcode)) else { return };
        if !std::mem::replace(&mut kept.used, true) {
            self.ctx.log(format!("nobody answers 0x{:02x}, so the last answer stays", raw.opcode));
        }
        (raw.status, raw.reply, raw.handled) = (kept.status, kept.reply, 1);
        raw.out_len = kept.out.len().min(raw.out_cap);
        unsafe { std::ptr::copy_nonoverlapping(kept.out.as_ptr(), raw.out, raw.out_len) };
    }

    fn remember(&self, raw: &CCommand) {
        let key = (raw.unit, raw.addr, raw.opcode);
        let mut all = self.kept.lock().unwrap();
        if raw.keep != 0 {
            let kept = all.entry(key).or_default();
            (kept.status, kept.reply) = (raw.status, raw.reply);
            kept.out.clear();
            kept.out.extend_from_slice(unsafe { slice(raw.out, raw.out_len) });
        }
        if let Some(kept) = all.get_mut(&key) {
            kept.used = false;
        }
    }

    /// Hands the command to the worker. False if there is no answer in time.
    fn ask(self: &Arc<Self>, raw: &mut CCommand, deadline: Instant, prebuild: bool) -> bool {
        loop {
            let worker = {
                let active = self.active.lock().unwrap();
                if active.closed {
                    return false;
                }
                active.worker.clone()
            };
            if let Some(handled) = self.ask_worker(&worker, raw, deadline, prebuild) {
                return handled;
            }
        }
    }

    fn ask_worker(
        self: &Arc<Self>,
        worker: &Arc<Worker>,
        raw: &mut CCommand,
        deadline: Instant,
        prebuild: bool,
    ) -> Option<bool> {
        let mut job = worker.job.lock().unwrap();
        // Another process may use the device, too.
        while job.phase != Phase::Idle {
            let left = deadline.saturating_duration_since(Instant::now());
            if job.closed || job.phase == Phase::Abandoned || left.is_zero() {
                break;
            }
            job = worker.changed.wait_timeout(job, left).unwrap().0;
        }
        if job.closed {
            let left = deadline.saturating_duration_since(Instant::now());
            drop(job);
            if !left.is_zero() {
                let active = self.active.lock().unwrap();
                if !active.closed && !Arc::ptr_eq(&active.worker, worker) {
                    return None;
                }
            }
            return Some(false);
        }
        if job.phase != Phase::Idle {
            return Some(false);
        }
        job.phase = Phase::Waiting;
        job.asked = Some(Instant::now());
        job.prebuild = prebuild;
        (job.opcode, job.unit, job.addr) = (raw.opcode, raw.unit, raw.addr);
        (job.status, job.reply) = (raw.default_status, raw.default_reply);
        job.data.clear();
        job.data.extend_from_slice(unsafe { slice(raw.data, raw.len) });
        job.out.resize(raw.out_cap, 0);
        worker.changed.notify_all();
        while job.phase != Phase::Done {
            if job.closed {
                return Some(false);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if job.phase == Phase::Waiting {
                    self.ctx.log(format!("no answer to 0x{:02x} in time", raw.opcode));
                    job.phase = Phase::Idle;
                    worker.changed.notify_all();
                    return Some(false);
                }
                // It goes on without us.
                job.phase = Phase::Abandoned;
                worker.changed.notify_all();
                drop(job);
                self.recover(worker, raw.opcode);
                return Some(false);
            }
            job = worker.changed.wait_timeout(job, left).unwrap().0;
        }
        (raw.status, raw.reply, raw.handled) = (job.status, job.reply, job.handled as u32);
        raw.keep = job.keep as u32;
        raw.out_len = job.out_len;
        unsafe { std::ptr::copy_nonoverlapping(job.out.as_ptr(), raw.out, job.out_len) };
        job.phase = Phase::Idle;
        worker.changed.notify_all();
        Some(job.handled)
    }

    fn recover(self: &Arc<Self>, abandoned: &Arc<Worker>, opcode: u32) {
        let min_age = self
            .wait
            .map(|w| TIMEOUT.saturating_sub(w.within) / 2)
            .unwrap_or(TIMEOUT / 3)
            .clamp(Duration::from_millis(100), Duration::from_millis(500));
        let culprit =
            self.command.detach_stuck(min_age).or_else(|| self.reply.detach_stuck(min_age));
        if let Some(culprit) = culprit {
            let changed = {
                let mut holders = self.holders.lock().unwrap();
                let before = holders.len();
                holders.retain(|_, holder| *holder != culprit);
                holders.len() != before
            };
            if changed {
                self.holders_rev.fetch_add(1, Ordering::Release);
                self.sync_snapshot(true);
            }
            {
                let mut active = self.active.lock().unwrap();
                if !active.closed && Arc::ptr_eq(&active.worker, abandoned) {
                    let fresh = Arc::new(Worker::default());
                    let handle = match self.spawn_worker(fresh.clone()) {
                        Ok(handle) => Some(handle),
                        Err(err) => {
                            self.ctx.log(format!("cannot start replacement worker: {err}"));
                            None
                        }
                    };
                    active.worker = fresh;
                    active.handle = handle;
                }
            }
            abandoned.close();
        } else {
            self.ctx.log(format!("no answer to 0x{:02x} in time", opcode));
        }
    }

    fn work(&self, worker: Arc<Worker>) {
        let mut job = worker.job.lock().unwrap();
        while !job.closed {
            if job.phase != Phase::Waiting {
                job = worker.changed.wait(job).unwrap();
                continue;
            }
            job.phase = Phase::Running;
            let (data, mut out) = (std::mem::take(&mut job.data), std::mem::take(&mut job.out));
            let (unit, addr, opcode) = (job.unit, job.addr, job.opcode);
            let (status, reply, prebuild) = (job.status, job.reply != 0, job.prebuild);
            let asked = job.asked.unwrap_or_else(Instant::now);
            drop(job);
            let mut raw = raw_command(unit, addr, opcode, &data, &mut out, status, reply);
            raw.prebuild = u32::from(prebuild);
            self.run(&worker, &mut raw, prebuild);
            // Whoever is going to answer it may just be starting.
            let special = matches!(raw.opcode, OP_OPEN | OP_CLOSE);
            let still_wanted = || {
                let job = worker.job.lock().unwrap();
                job.phase != Phase::Abandoned && !job.closed
            };
            if raw.handled == 0 && !special && still_wanted() && self.ctx.wait_for_changes(TIMEOUT)
            {
                self.run(&worker, &mut raw, prebuild);
            }
            if !prebuild {
                if let Some(wait) = self.wait {
                    while wait.nothing_in(&raw) && asked.elapsed() + AGAIN_EVERY <= wait.within {
                        if !still_wanted() {
                            break;
                        }
                        std::thread::sleep(AGAIN_EVERY);
                        raw = raw_command(unit, addr, opcode, &data, &mut out, status, reply);
                        self.run(&worker, &mut raw, prebuild);
                    }
                }
            }
            if still_wanted() {
                self.answered(&mut raw, prebuild);
            }
            job = worker.job.lock().unwrap();
            if job.closed {
                return;
            }
            if job.phase != Phase::Abandoned {
                (job.status, job.reply, job.handled) = (raw.status, raw.reply, raw.handled != 0);
                (job.keep, job.out_len) = (raw.keep != 0, raw.out_len);
                (job.data, job.out) = (data, out);
                job.phase = Phase::Done;
            } else {
                (job.data, job.out) = (data, out);
                job.phase = Phase::Idle;
            }
            worker.changed.notify_all();
        }
    }

    /// Runs on the thread of the worker.
    fn run(&self, worker: &Worker, raw: &mut CCommand, prebuild: bool) {
        let key = (raw.unit, raw.addr);
        let holder = match raw.opcode {
            OP_OPEN | OP_CLOSE => NOBODY,
            _ => self.holders.lock().unwrap().get(&key).copied().unwrap_or(NOBODY),
        };
        raw.holder = holder;
        raw.prebuild = u32::from(prebuild);
        run(&self.command, holder, raw);
        {
            let job = worker.job.lock().unwrap();
            if job.phase == Phase::Abandoned || job.closed {
                return;
            }
        }
        if prebuild {
            return;
        }
        let changed = {
            let mut holders = self.holders.lock().unwrap();
            if matches!(raw.opcode, OP_OPEN | OP_CLOSE) {
                // The whole device, whatever is on its line.
                let before = holders.len();
                holders.retain(|&(unit, _), _| unit != raw.unit);
                holders.len() != before
            } else if raw.holder != holder {
                if raw.holder == NOBODY {
                    holders.remove(&key).is_some()
                } else {
                    holders.insert(key, raw.holder) != Some(raw.holder)
                }
            } else {
                false
            }
        };
        if changed {
            self.holders_rev.fetch_add(1, Ordering::Release);
            self.sync_snapshot(true);
        }
    }

    /// Runs on the thread of the worker, once a command has its answer.
    fn answered(&self, raw: &mut CCommand, prebuild: bool) {
        if raw.handled != 0 && !self.reply.is_empty() {
            run(&self.reply, NOBODY, raw);
        }
        if !prebuild {
            let record = CommandRecord {
                opcode: raw.opcode,
                unit: raw.unit,
                addr: raw.addr,
                status: raw.status,
                answered: raw.handled != 0,
                mirrored: false,
                request: unsafe { slice(raw.data, raw.len) },
                reply: unsafe { slice(raw.out, raw.out_len) },
            };
            self.log.set(&record.to_bytes());
        }
    }
}
