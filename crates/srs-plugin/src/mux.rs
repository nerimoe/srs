//! The multiplexer, see [`crate::command`].

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::abi::{CCommand, NOBODY};
use crate::command::{raw_command, run, CommandRecord, Commands, Wait, OP_CLOSE, OP_OPEN};
use crate::{slice, Ctx, Event, Flow, Hook, Result};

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
/// [`Request::keep`](crate::Request::keep).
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
    let mux = Arc::new(Multiplexer {
        ctx,
        wait,
        command: svc.hook("command")?,
        reply: svc.hook("reply")?,
        log: svc.event("commands")?,
        holders: Mutex::default(),
        kept: Mutex::default(),
        job: Mutex::default(),
        changed: Condvar::new(),
    });
    // Plugins run on a thread of its own, so that the game does not have to wait for them forever.
    let worker = mux.clone();
    ctx.spawn("commands", move |_| worker.work())?;
    let stopped = mux.clone();
    ctx.on_stop(move || {
        stopped.job.lock().unwrap().closed = true;
        stopped.changed.notify_all();
    });
    commands.claim(move |cmd| {
        mux.answer(cmd.raw);
        Flow::Continue
    })
}

struct Multiplexer {
    ctx: Ctx,
    wait: Option<Wait>,
    command: Hook,
    reply: Hook,
    log: Event,
    /// By unit and address: holding the card reader does not hold its LED board.
    holders: Mutex<BTreeMap<(u32, u32), u32>>,
    /// By unit, address and opcode
    kept: Mutex<BTreeMap<(u32, u32, u32), Kept>>,
    job: Mutex<Job>,
    changed: Condvar,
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
    /// Runs on the thread of the game.
    fn answer(&self, raw: &mut CCommand) {
        let deadline = Instant::now() + TIMEOUT;
        if self.ask(raw, deadline) {
            self.remember(raw);
            return;
        }
        if matches!(raw.opcode, OP_OPEN | OP_CLOSE) {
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
    fn ask(&self, raw: &mut CCommand, deadline: Instant) -> bool {
        let mut job = self.job.lock().unwrap();
        // Another process may use the device, too.
        while job.phase != Phase::Idle {
            let left = deadline.saturating_duration_since(Instant::now());
            if job.phase == Phase::Abandoned || left.is_zero() || job.closed {
                return false;
            }
            job = self.changed.wait_timeout(job, left).unwrap().0;
        }
        job.phase = Phase::Waiting;
        job.asked = Some(Instant::now());
        (job.opcode, job.unit, job.addr) = (raw.opcode, raw.unit, raw.addr);
        (job.status, job.reply) = (raw.default_status, raw.default_reply);
        job.data.clear();
        job.data.extend_from_slice(unsafe { slice(raw.data, raw.len) });
        job.out.resize(raw.out_cap, 0);
        self.changed.notify_all();
        while job.phase != Phase::Done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || job.closed {
                self.ctx.log(format!("no answer to 0x{:02x} in time", raw.opcode));
                // It has not begun yet, or it goes on without us.
                job.phase = match job.phase {
                    Phase::Waiting => Phase::Idle,
                    _ => Phase::Abandoned,
                };
                return false;
            }
            job = self.changed.wait_timeout(job, left).unwrap().0;
        }
        (raw.status, raw.reply, raw.handled) = (job.status, job.reply, job.handled as u32);
        raw.keep = job.keep as u32;
        raw.out_len = job.out_len;
        unsafe { std::ptr::copy_nonoverlapping(job.out.as_ptr(), raw.out, job.out_len) };
        job.phase = Phase::Idle;
        self.changed.notify_all();
        job.handled
    }

    fn work(&self) {
        let mut job = self.job.lock().unwrap();
        while !job.closed {
            if job.phase != Phase::Waiting {
                job = self.changed.wait(job).unwrap();
                continue;
            }
            job.phase = Phase::Running;
            let (data, mut out) = (std::mem::take(&mut job.data), std::mem::take(&mut job.out));
            let (unit, addr, opcode) = (job.unit, job.addr, job.opcode);
            let (status, reply) = (job.status, job.reply != 0);
            let asked = job.asked.unwrap_or_else(Instant::now);
            drop(job);
            let mut raw = raw_command(unit, addr, opcode, &data, &mut out, status, reply);
            self.run(&mut raw);
            // Whoever is going to answer it may just be starting.
            let special = matches!(raw.opcode, OP_OPEN | OP_CLOSE);
            if raw.handled == 0 && !special && self.ctx.wait_for_changes(TIMEOUT) {
                self.run(&mut raw);
            }
            if let Some(wait) = self.wait {
                while wait.nothing_in(&raw) && asked.elapsed() + AGAIN_EVERY <= wait.within {
                    if self.job.lock().unwrap().phase == Phase::Abandoned {
                        break;
                    }
                    std::thread::sleep(AGAIN_EVERY);
                    raw = raw_command(unit, addr, opcode, &data, &mut out, status, reply);
                    self.run(&mut raw);
                }
            }
            self.answered(&mut raw);
            job = self.job.lock().unwrap();
            (job.status, job.reply, job.handled) = (raw.status, raw.reply, raw.handled != 0);
            (job.keep, job.out_len) = (raw.keep != 0, raw.out_len);
            (job.data, job.out) = (data, out);
            job.phase = match job.phase {
                Phase::Abandoned => Phase::Idle,
                _ => Phase::Done,
            };
            self.changed.notify_all();
        }
    }

    /// Runs on the thread of the worker.
    fn run(&self, raw: &mut CCommand) {
        let key = (raw.unit, raw.addr);
        let holder = match raw.opcode {
            OP_OPEN | OP_CLOSE => NOBODY,
            _ => self.holders.lock().unwrap().get(&key).copied().unwrap_or(NOBODY),
        };
        raw.holder = holder;
        run(&self.command, holder, raw);
        let mut holders = self.holders.lock().unwrap();
        if matches!(raw.opcode, OP_OPEN | OP_CLOSE) {
            // The whole device, whatever is on its line.
            holders.retain(|&(unit, _), _| unit != raw.unit);
        } else if raw.holder != holder {
            holders.insert(key, raw.holder);
        }
    }

    /// Runs on the thread of the worker, once a command has its answer.
    fn answered(&self, raw: &mut CCommand) {
        if raw.handled != 0 && !self.reply.is_empty() {
            run(&self.reply, NOBODY, raw);
        }
        if self.log.has_subscribers() {
            let record = CommandRecord {
                opcode: raw.opcode,
                unit: raw.unit,
                addr: raw.addr,
                status: raw.status,
                answered: raw.handled != 0,
                request: unsafe { slice(raw.data, raw.len) },
                reply: unsafe { slice(raw.out, raw.out_len) },
            };
            self.log.publish(&record.to_bytes());
        }
    }
}
