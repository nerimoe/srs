//! Starts and stops plugins once it is settled which ones to run.

use std::sync::{Arc, Mutex};

use bus::{Plugin, PluginOrder};
use srs_plugin::abi::InitFn;
use windows_sys::Win32::Foundation::S_FALSE;
use winhook::dprintf;

use crate::host::{make_host, Context, Ctx};

/// How to start a plugin, as often as needed.
pub struct Spec {
    pub order: PluginOrder,
    pub file: String,
    pub name: String,
    pub provides: Vec<String>,
    /// Services it uses, by token.
    pub imports: Vec<String>,
    /// The plugin whose loader has made this one.
    pub parent: Option<String>,
    pub init: InitFn,
    pub init_ctx: Ctx,
}

struct Instance {
    plugin: Arc<Plugin>,
    spec: Arc<Spec>,
}

/// The running plugins, in the order they were started.
#[derive(Default)]
pub struct Instances {
    running: Mutex<Vec<Instance>>,
    /// Held while something starts or stops, as that happens one at a time.
    busy: Mutex<()>,
}

impl Instances {
    /// Registers a plugin and runs its init. Undoes everything if that fails.
    pub fn start(&self, context: &'static Context, spec: Arc<Spec>) -> bool {
        let _busy = self.busy.lock().unwrap();
        let file = &spec.file;
        let Some(plugin) = context.bus.add_plugin_ordered(&spec.name, file, spec.order) else {
            return false;
        };
        let host = make_host(&plugin, context, spec.provides.clone(), spec.imports.clone());
        let hr = unsafe { (spec.init)(spec.init_ctx.get(), host) };
        let ok = if hr < 0 || hr == S_FALSE {
            dprintf!("Plugins: {file} is not used, it returned 0x{:08x}\n", hr as u32);
            false
        } else {
            let broken = spec.provides.iter().find(|svc| {
                context.bus.service_provider(svc).as_deref() != Some(spec.name.as_str())
            });
            if let Some(svc) = broken {
                dprintf!(
                    "Plugins: {file} declared provides '{svc}' but never opened it during init\n"
                );
            }
            broken.is_none()
        };
        if ok {
            self.running.lock().unwrap().push(Instance { plugin, spec });
        } else {
            context.bus.remove_plugin(&plugin);
        }
        ok
    }

    /// Stops a plugin, and before that everything that depends on it. Returns what has been
    /// stopped, the plugin itself last. Must not be called from within a plugin.
    pub fn stop(&self, context: &'static Context, name: &str) -> Vec<Arc<Spec>> {
        let _busy = self.busy.lock().unwrap();
        let mut stopped = Vec::new();
        self.stop_tree(context, name, &mut stopped);
        stopped
    }

    pub fn stop_all(&self, context: &'static Context) {
        let _busy = self.busy.lock().unwrap();
        loop {
            let last = self.running.lock().unwrap().last().map(|i| i.spec.name.clone());
            let Some(name) = last else { return };
            self.stop_tree(context, &name, &mut Vec::new());
        }
    }

    fn stop_tree(&self, context: &'static Context, name: &str, stopped: &mut Vec<Arc<Spec>>) {
        let instance = {
            let mut running = self.running.lock().unwrap();
            let Some(index) = running.iter().position(|i| i.spec.name == name) else { return };
            running.remove(index)
        };
        // Dependents still need our services while they stop, so they go first.
        loop {
            let dependent = {
                let running = self.running.lock().unwrap();
                let ours = |service: &String| {
                    context.bus.service_provider(service).as_deref() == Some(name)
                };
                let depends = |spec: &Spec| {
                    spec.parent.as_deref() == Some(name) || spec.imports.iter().any(ours)
                };
                running.iter().rev().find(|i| depends(&i.spec)).map(|i| i.spec.name.clone())
            };
            let Some(dependent) = dependent else { break };
            self.stop_tree(context, &dependent, stopped);
        }
        if !context.bus.remove_plugin(&instance.plugin) {
            dprintf!("Plugins: WARNING: {} did not stop cleanly\n", instance.spec.file);
        }
        stopped.push(instance.spec);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use srs_plugin::{Flow, Registrar, ServiceHandle, Transport};

    use super::*;
    use crate::host::test::TestBus;
    use crate::loader::{builtin_spec, load_plugins};

    fn start(t: &TestBus, register: impl FnOnce(&mut Registrar<'_>)) -> Arc<Spec> {
        let spec = Arc::new(builtin_spec(register));
        assert!(t.context.instances.start(t.context, spec.clone()), "{}", spec.name);
        spec
    }

    /// What is registered, and by whom.
    fn registrations(context: &Context) -> Vec<(String, String)> {
        let mut all: Vec<_> =
            context.bus.registrations().into_iter().map(|(what, p)| (what, p.name.clone())).collect();
        all.sort();
        all
    }

    #[test]
    fn built_in_plugins_leave_nothing_behind_and_come_back() {
        let dir = std::env::temp_dir().join(format!("srs_instances_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::env::set_var("SRS_PLUGINS", dir.join("plugins"));
        for game_id in ["SDEZ", "SDDT", "SDHD", "SDBT"] {
            let config = dir.join("srs.toml");
            let example = include_str!("../../../config/mai2.example.toml");
            std::fs::write(&config, example.replace("SDEZ", game_id)).unwrap();
            let bus: &'static bus::Bus = Box::leak(Box::default());
            let context = load_plugins(bus, &config).context;
            let before = registrations(context);
            let names: Vec<String> =
                context.instances.running.lock().unwrap().iter().map(|i| i.spec.name.clone()).collect();
            assert!(names.len() >= 12 && before.iter().any(|(what, _)| what == "dev.nfc"), "{names:?}");
            for name in &names {
                let stopped = context.instances.stop(context, name);
                assert_eq!(&stopped.last().unwrap().name, name);
                let left = registrations(context);
                for spec in &stopped {
                    assert!(left.iter().all(|(_, owner)| *owner != spec.name), "{name}: {left:?}");
                }
                for spec in stopped.into_iter().rev() {
                    assert!(context.instances.start(context, spec.clone()), "{}", spec.name);
                }
                assert_eq!(registrations(context), before, "{name}");
            }
            context.instances.stop_all(context);
            assert_eq!(registrations(context), []);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dependents_stop_first_and_can_still_use_the_service() {
        let t = TestBus::new("", "");
        let log = Arc::new(Mutex::new(Vec::new()));
        start(&t, |reg| {
            reg.name("base");
            let (svc, log) = (reg.provides("svc"), log.clone());
            reg.on_init(move |host| {
                let log = log.clone();
                svc.open(&host)?.hook("bye")?.attach(move |h| {
                    log.lock().unwrap().push(String::from_utf8_lossy(h.data()).into_owned());
                    Flow::Stop
                })
            });
        });
        for (name, uses) in [("middle", "svc"), ("top", "middle"), ("other", "config")] {
            start(&t, |reg| {
                reg.name(name);
                let (own, base) = (reg.provides(name), reg.uses("svc"));
                reg.uses(uses);
                reg.on_init(move |host| {
                    own.open(&host)?;
                    let bye = base.get(&host)?.hook("bye")?;
                    host.on_stop(move || _ = bye.run(name.as_bytes()));
                    Ok(())
                });
            });
        }
        let names = |specs: Vec<Arc<Spec>>| specs.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(t.context.instances.stop(t.context, "middle")), ["top", "middle"]);
        assert_eq!(names(t.context.instances.stop(t.context, "base")), ["other", "base"]);
        assert_eq!(*log.lock().unwrap(), ["top", "middle", "other"]);
        assert!(t.context.instances.stop(t.context, "base").is_empty());
    }

    #[test]
    fn plugins_start_and_stop_a_thousand_times_under_load() {
        let t = TestBus::new("", "");
        let (_, base) = t.plugin_with("base", &["svc"], &[]);
        let svc = base.open(srs_plugin::ProvideHandle(1)).unwrap();
        let (hook, event) = (svc.hook("hook").unwrap(), svc.event("event").unwrap());
        let (state, channel) = (svc.state("state").unwrap(), svc.command_channel("commands").unwrap());
        t.bus.register_device("dev", bus::Transport::Net);

        struct Echo(Arc<()>);
        impl srs_plugin::RawDevice for Echo {
            fn on_write(&self, _: &[u8]) -> i32 {
                0
            }
            fn on_read(&self, out: &mut [u8]) -> Result<usize, i32> {
                out[0] = Arc::strong_count(&self.0).min(1) as u8;
                Ok(1)
            }
        }

        let sentinel = Arc::new(());
        let calls = Arc::new([const { AtomicUsize::new(0) }; 5]);
        let spec = Arc::new(builtin_spec(|reg| {
            reg.name("restless");
            let svc = reg.uses("svc");
            let (sentinel, calls) = (sentinel.clone(), calls.clone());
            reg.on_init(move |host| {
                let count = |i: usize| {
                    let (held, calls) = (sentinel.clone(), calls.clone());
                    move || {
                        assert!(Arc::strong_count(&held) > 1);
                        calls[i].fetch_add(1, Ordering::Relaxed);
                    }
                };
                let svc = svc.get(&host)?;
                let (called, seen, answered, ran) = (count(0), count(1), count(2), count(3));
                let state = svc.state("state")?;
                svc.on_hook("hook", move |h| {
                    called();
                    h.set(&[2]);
                    state.set(&[3]);
                    Flow::Stop
                })?;
                svc.subscribe("event", move |_| seen())?;
                svc.command_channel("commands")?.on_command(move |cmd| {
                    answered();
                    cmd.reply(&[4]);
                    Flow::Stop
                })?;
                host.register_transport("dev", &Transport::Net)?.claim(Echo(sentinel.clone()))?;
                host.spawn("busy", move |stop| {
                    while !stop.is_set() {
                        ran();
                        state.set(&[5]);
                        state.release();
                        std::thread::yield_now();
                    }
                })
            });
        }));

        let done = Arc::new(AtomicBool::new(false));
        let load = |f: Box<dyn Fn() + Send>| {
            let done = done.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    f();
                }
            })
        };
        let (dev, reads) = (t.bus.find_device("dev").unwrap(), calls.clone());
        let threads = [
            load(Box::new(move || {
                let (outcome, data) = hook.run(&[1]);
                assert_eq!(data, if outcome.stopped_by.is_some() { vec![2] } else { vec![] });
            })),
            load(Box::new(move || {
                event.publish(&[1]);
                std::thread::sleep(Duration::from_micros(50));
            })),
            load(Box::new(move || {
                let mut out = [0];
                let result = channel.dispatch_into(0, 1, &[], &mut out, 0, true);
                assert_eq!(out[0], if result.handled { 4 } else { 0 });
            })),
            load(Box::new(move || {
                if let Some(raw) = dev.raw() {
                    let mut out = [0];
                    assert_eq!((raw.on_read(&mut out), out), (Ok(1), [1]));
                    reads[4].fetch_add(1, Ordering::Relaxed);
                }
            })),
        ];
        for i in 0..1000 {
            assert!(t.context.instances.start(t.context, spec.clone()));
            // Mostly stop it while it is hardly running, but let events arrive now and then.
            match i % 10 {
                0 => std::thread::sleep(Duration::from_millis(2)),
                _ => std::thread::yield_now(),
            }
            assert_eq!(t.context.instances.stop(t.context, "restless").len(), 1);
            let mut values = 0;
            state.for_each(|_| values += 1);
            assert_eq!(values, 0);
            assert!(t.bus.registrations().iter().all(|(_, p)| p.name != "restless"));
        }
        done.store(true, Ordering::Relaxed);
        for thread in threads {
            thread.join().unwrap();
        }
        // Only ours and that of the plugin's init are left: every closure was freed.
        assert_eq!(Arc::strong_count(&sentinel), 2);
        assert!(calls.iter().all(|n| n.load(Ordering::Relaxed) > 0), "{calls:?}");
    }

    #[test]
    fn handles_are_harmless_after_the_end() {
        let t = TestBus::new("", "a = 1");
        let (_, base) = t.plugin_with("base", &["svc"], &[]);
        let svc = base.open(srs_plugin::ProvideHandle(1)).unwrap();
        let own = (svc.state("state").unwrap(), svc.hook("hook").unwrap());
        let (plugin, host) = t.plugin_with("gone", &["own"], &["svc"]);
        let svc = host.resolve(ServiceHandle(1)).unwrap();
        let (state, hook) = (svc.state("state").unwrap(), svc.hook("hook").unwrap());
        assert!(state.set(&[1]) > 0);
        assert!(t.bus.remove_plugin(&plugin));

        own.0.for_each(|_| panic!("the value should be gone"));
        assert_eq!(state.set(&[1]), 0);
        state.release();
        state.for_each(|_| panic!("nothing to see"));
        assert!(hook.attach(|_| Flow::Stop).is_err() && own.1.is_empty());
        assert_eq!(hook.run(&[1]).0.stopped_by, None);
        assert!(svc.state("state").is_err() && svc.send("x", &[]).is_err() && !svc.has("state"));
        assert!(host.resolve(ServiceHandle(1)).is_err());
        assert!(host.open(srs_plugin::ProvideHandle(1)).is_err());
        assert_eq!((host.name(), host.game_id()), ("gone", ""));
        let (tx, rx) = std::sync::mpsc::channel();
        host.on_stop(move || tx.send(()).unwrap());
        assert!(rx.try_recv().is_ok(), "there is nothing to wait for any more");
        host.spawn("late", |stop| while stop.sleep(Duration::from_secs(1)) {}).unwrap();
    }
}
