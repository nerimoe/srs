//! Independent built-in `launch` plugin (`provides = ["launch"]`).
//!
//! Pure lifecycle pipeline with zero config-generation heuristics and no hidden runtime
//! launch-argument mutation (`srs.toml` / CLI args remain the single source of truth):
//! - `Hook("pre_launch")`: invoked unconditionally before `srs.toml` is read, with an empty
//!   buffer. Plugins (such as `auto`) inspect the environment themselves; returning `Flow::Stop`
//!   with a non-empty UTF-8 reason aborts launch (an empty `Flow::Stop` simply ends the chain).
//! - `Event("launch.config.resolved")`, `Event("launch.process.started")`,
//!   `Event("launch.process.exited")`: read-only lifecycle broadcasts.

use bus::Bus;
use srs_plugin::{Host, Result};

/// Independent built-in plugin entry point (`name = "launch"`, `provides = ["launch"]`).
pub fn init(host: Host) -> Result<()> {
    let svc = host.provide("launch")?;
    let _ = svc.hook("pre_launch")?;
    let _ = svc.event("launch.config.resolved")?;
    let _ = svc.event("launch.process.started")?;
    let _ = svc.event("launch.process.exited")?;
    Ok(())
}

fn get_hook(bus: &Bus, name: &str) -> Option<std::sync::Arc<bus::Hook>> {
    match bus.service("launch")?.member(name)? {
        bus::Member::Hook(h) => Some(h),
        _ => None,
    }
}

fn get_event(bus: &Bus, name: &str) -> Option<std::sync::Arc<bus::Event>> {
    match bus.service("launch")?.member(name)? {
        bus::Member::Event(ev) => Some(ev),
        _ => None,
    }
}

/// Runs `Service("launch")`'s `pre_launch` hook unconditionally before config loading, with an
/// empty payload. Returning `Flow::Stop` with non-empty UTF-8 text aborts launch with that reason.
pub fn run_pre_launch(bus: &Bus) -> std::result::Result<(), String> {
    let Some(hook) = get_hook(bus, "pre_launch") else {
        return Ok(());
    };
    let (outcome, data) = hook.run(&[]);
    if outcome.stopped_by.is_some() && !data.is_empty() {
        if let Ok(reason) = std::str::from_utf8(&data) {
            let reason = reason.trim();
            if !reason.is_empty() {
                return Err(reason.to_string());
            }
        }
    }
    Ok(())
}

/// Publishes `launch.config.resolved` with the resolved config path (if anyone is subscribed).
pub fn emit_config_resolved(bus: &Bus, path: &str) {
    let Some(ev) = get_event(bus, "launch.config.resolved") else {
        return;
    };
    if ev.has_subscribers() {
        ev.publish(path.as_bytes());
    }
}

/// Publishes `launch.process.started` (`"<role>\0<cmdline>"`) if anyone is subscribed.
pub fn emit_process_started(bus: &Bus, role: &str, cmdline: &str) {
    let Some(ev) = get_event(bus, "launch.process.started") else {
        return;
    };
    if !ev.has_subscribers() {
        return;
    }
    let mut payload = Vec::with_capacity(role.len() + 1 + cmdline.len());
    payload.extend_from_slice(role.as_bytes());
    payload.push(0);
    payload.extend_from_slice(cmdline.as_bytes());
    ev.publish(&payload);
}

/// Publishes `launch.process.exited` (`"<role>\0<exit_code>"`) if anyone is subscribed.
pub fn emit_process_exited(bus: &Bus, role: &str, exit_code: u32) {
    let Some(ev) = get_event(bus, "launch.process.exited") else {
        return;
    };
    if !ev.has_subscribers() {
        return;
    }
    let payload = format!("{role}\0{exit_code}");
    ev.publish(payload.as_bytes());
}
