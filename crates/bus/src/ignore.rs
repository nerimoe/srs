//! Sources that states do not hear: what a plugin sets on a state then counts as little as if it
//! had not set it, for the merged value, for subscribers and for [`State::for_each_source`]. The
//! bus knows neither what the states are nor why a source is not wanted.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use winhook::dprintf;

use crate::interface::{Connection, Interface, Member, State};

/// One source that a state does not hear.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ignore {
    /// The state as plugins and players know it, `<service>.<member>`. A reference stands for the
    /// state it leads to, so whichever name a source sets it by, it is not heard.
    pub state: String,
    /// The name of the plugin that sets it.
    pub plugin: String,
    /// Only its connections with this label, see [`Connection::label`]. `None` for all of them.
    pub label: Option<String>,
}

pub(crate) type Services = RwLock<BTreeMap<String, Arc<Interface>>>;
pub(crate) type Connections = RwLock<Vec<Arc<Connection>>>;

#[derive(Default)]
pub(crate) struct Ignores {
    rules: RwLock<Vec<Ignore>>,
    /// Held while connections are told whether they are heard, and while one is added: no
    /// connection misses rules that change as it is made.
    applying: Mutex<()>,
}

impl Ignores {
    pub(crate) fn rules(&self) -> Vec<Ignore> {
        self.rules.read().unwrap().clone()
    }

    /// Replaces the rules. They hold for the connections there are, and for those to come.
    pub(crate) fn set(&self, rules: Vec<Ignore>, services: &Services, connections: &Connections) {
        let applying = self.applying.lock().unwrap();
        *self.rules.write().unwrap() = rules;
        self.apply_locked(services, connections);
        drop(applying);
    }

    /// For when states have been added: a rule may name one of them.
    pub(crate) fn apply(&self, services: &Services, connections: &Connections) {
        if self.rules.read().unwrap().is_empty() {
            return;
        }
        let applying = self.applying.lock().unwrap();
        self.apply_locked(services, connections);
        drop(applying);
    }

    /// Adds `conn` to `connections`, heard or not as the rules have it, unless `alive` says no.
    pub(crate) fn add(
        &self,
        conn: &Arc<Connection>,
        services: &Services,
        connections: &Connections,
        alive: impl FnOnce() -> bool,
    ) -> bool {
        let applying = self.applying.lock().unwrap();
        let targets = self.targets(services);
        if let Some(rule) = matching(&targets, conn) {
            conn.root().set_ignored(conn, true);
            said(rule, conn);
        }
        let mut conns = connections.write().unwrap();
        if !alive() {
            return false;
        }
        conns.push(conn.clone());
        drop(conns);
        drop(applying);
        true
    }

    /// The rules, each with the states it names now. Names are split at every dot, as both
    /// services and members have dots in theirs.
    fn targets(&self, services: &Services) -> Vec<(Arc<State>, Ignore)> {
        let rules = self.rules.read().unwrap();
        if rules.is_empty() {
            return Vec::new();
        }
        let services = services.read().unwrap();
        let mut targets = Vec::new();
        for rule in rules.iter() {
            for (dot, _) in rule.state.match_indices('.') {
                let (service, member) = (&rule.state[..dot], &rule.state[dot + 1..]);
                let Some(interface) = services.get(service).filter(|i| i.owner.alive()) else {
                    continue;
                };
                if let Some(Member::State(state)) = interface.member(member) {
                    targets.push((state.root(), rule.clone()));
                }
            }
        }
        targets
    }

    fn apply_locked(&self, services: &Services, connections: &Connections) {
        let targets = self.targets(services);
        let conns: Vec<Arc<Connection>> = connections.read().unwrap().clone();
        // Outside of the locks: subscribers are told, and forwards run.
        for conn in conns.iter().filter(|c| c.is_alive()) {
            let rule = matching(&targets, conn);
            if conn.is_ignored() != rule.is_some() && conn.root().set_ignored(conn, rule.is_some())
            {
                match rule {
                    Some(rule) => said(rule, conn),
                    None => said_heard(conn),
                }
            }
        }
    }
}

fn matching<'a>(targets: &'a [(Arc<State>, Ignore)], conn: &Connection) -> Option<&'a Ignore> {
    targets
        .iter()
        .find(|(state, rule)| {
            Arc::ptr_eq(state, conn.root())
                && rule.plugin == conn.plugin.name
                && rule.label.as_ref().is_none_or(|label| *label == conn.label)
        })
        .map(|(_, rule)| rule)
}

fn who(conn: &Connection) -> String {
    match conn.label.as_str() {
        "" => conn.plugin.name.clone(),
        label => format!("{} [{label}]", conn.plugin.name),
    }
}

fn said(rule: &Ignore, conn: &Connection) {
    dprintf!(
        "Bus: {} does not hear {} ({}.{})\n",
        rule.state,
        who(conn),
        conn.via_service,
        conn.via_member
    );
}

fn said_heard(conn: &Connection) {
    dprintf!("Bus: {}.{} hears {} again\n", conn.via_service, conn.via_member, who(conn));
}
