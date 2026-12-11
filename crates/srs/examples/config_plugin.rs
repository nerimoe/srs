//! Plugin DLL for the `srs` integration tests: adds settings from `settings.txt`, where each line is
//! a full key and a value as in TOML, and follows changes of that file.

use std::time::Duration;

use srs_plugin::{config, export, Host, Plugin, Result};

config! {
    struct Settings {
        file: String = "settings.txt",
    }
}

struct ConfigPlugin;
export!(ConfigPlugin);

impl Plugin for ConfigPlugin {
    const NAME: &'static str = "config_plugin";
    const PROVIDES: &'static [&'static str] = &["config_source"];
    type Config = Settings;
    type Uses = ();

    fn start(host: &Host, config: Settings, (): ()) -> Result<Self> {
        let document = host.provide("config_source")?.state("document")?;
        let read = move || std::fs::read_to_string(&config.file);
        let to_toml = |text: &str| -> String {
            let settings = text.lines().filter_map(|line| line.split_once(' '));
            settings.map(|(key, value)| format!("{key} = {value}\n")).collect()
        };
        let mut last = read()?;
        document.set(to_toml(&last).as_bytes());
        host.spawn("follow", move |stop| {
            while stop.sleep(Duration::from_millis(100)) {
                if let Some(now) = read().ok().filter(|now| *now != last) {
                    document.set(to_toml(&now).as_bytes());
                    last = now;
                }
            }
        })?;
        Ok(Self)
    }
}
