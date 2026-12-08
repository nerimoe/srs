//! What plugins offer each other. An interface has three kinds of members, and none of them
//! makes one plugin wait for another:
//!
//! - state: others set it, the owner reads the latest values whenever it likes
//! - input: others send messages to the owner
//! - event: the owner sends messages to everyone who subscribed

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use crate::plugin::Plugin;

pub type DataFn = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// One value per plugin that set it.
#[derive(Default)]
pub struct State(Mutex<BTreeMap<usize, (Arc<Plugin>, Arc<[u8]>)>>);

impl State {
    pub fn set(&self, plugin: &Arc<Plugin>, data: &[u8]) {
        self.0.lock().unwrap().insert(plugin.id, (plugin.clone(), data.into()));
    }

    pub fn clear(&self, plugin: &Plugin) {
        self.0.lock().unwrap().remove(&plugin.id);
    }

    /// Current values, the one of the plugin loaded last first.
    pub fn values(&self) -> Vec<Arc<[u8]>> {
        let values = self.0.lock().unwrap();
        let alive = values.values().rev().filter(|(plugin, _)| plugin.alive());
        alive.map(|(_, data)| data.clone()).collect()
    }
}

#[derive(Default)]
pub struct Event(RwLock<Vec<(Arc<Plugin>, DataFn)>>);

impl Event {
    pub fn publish(&self, data: &[u8]) {
        let subscribers = self.0.read().unwrap();
        if subscribers.is_empty() {
            return;
        }
        let data: Arc<[u8]> = data.into();
        for (plugin, callback) in subscribers.iter() {
            let (data, callback) = (data.clone(), callback.clone());
            plugin.post(move || callback(&data));
        }
    }

    pub fn subscribe(&self, plugin: &Arc<Plugin>, callback: DataFn) {
        self.0.write().unwrap().push((plugin.clone(), callback));
    }
}

#[derive(Clone)]
pub enum Member {
    State(Arc<State>),
    Input(DataFn),
    Event(Arc<Event>),
}

pub struct Interface {
    pub owner: Arc<Plugin>,
    pub name: String,
    members: Mutex<BTreeMap<String, Member>>,
}

impl Interface {
    pub(crate) fn new(owner: &Arc<Plugin>, name: &str) -> Self {
        Self {
            owner: owner.clone(),
            name: name.to_string(),
            members: Mutex::default(),
        }
    }

    /// False if there already is a member of that name.
    pub fn add(&self, name: &str, member: Member) -> bool {
        let mut members = self.members.lock().unwrap();
        let free = !members.contains_key(name);
        if free {
            members.insert(name.to_string(), member);
        }
        free
    }

    pub fn member(&self, name: &str) -> Option<Member> {
        self.members.lock().unwrap().get(name).cloned()
    }

    /// Sends a message to input `name`. False if there is none.
    pub fn send(&self, name: &str, data: &[u8]) -> bool {
        let Some(Member::Input(callback)) = self.member(name) else {
            return false;
        };
        let data = data.to_vec();
        self.owner.post(move || callback(&data));
        true
    }
}
