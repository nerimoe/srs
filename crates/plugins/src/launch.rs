//! Independent built-in `launch` plugin (`provides = ["launch"]`).
//!
//! Pure read-only lifecycle event broadcasts:
//! - `Event("launch.config.resolved")`
//! - `Event("launch.process.started")`
//! - `Event("launch.process.exited")`

use bus::Bus;
use srs_plugin::Registrar;

/// Independent built-in plugin registration (`name = "launch"`, `provides = ["launch"]`).
pub fn register(reg: &mut Registrar<'_>) {
    reg.name("launch");
    let svc = reg.provides("launch");
    let _cfg = reg.uses("config");
    reg.on_init(move |host| {
        let svc = svc.open(&host)?;
        let _ = svc.event("launch.config.resolved")?;
        let _ = svc.event("launch.process.started")?;
        let _ = svc.event("launch.process.exited")?;
        Ok(())
    });
}

fn get_event(bus: &Bus, name: &str) -> Option<std::sync::Arc<bus::Event>> {
    match bus.service("launch")?.member(name)? {
        bus::Member::Event(ev) => Some(ev),
        _ => None,
    }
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

/// Publishes `launch.process.started` with `"<role>\t<cmdline>"`.
pub fn emit_process_started(bus: &Bus, role: &str, cmdline: &str) {
    let Some(ev) = get_event(bus, "launch.process.started") else {
        return;
    };
    if ev.has_subscribers() {
        let msg = format!("{role}\t{cmdline}");
        ev.publish(msg.as_bytes());
    }
}

/// Publishes `launch.process.exited` with `"<role>\t<exit_code>"`.
pub fn emit_process_exited(bus: &Bus, role: &str, code: u32) {
    let Some(ev) = get_event(bus, "launch.process.exited") else {
        return;
    };
    if ev.has_subscribers() {
        let msg = format!("{role}\t{code}");
        ev.publish(msg.as_bytes());
    }
}
