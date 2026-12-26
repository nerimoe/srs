//! Read-only view of the services, members, refs, connections, and topology on the bus.

use std::ffi::c_void;

use crate::control::Control;
use crate::{c_str, write_to_vec, Ctx, MergeMode, RefTransform, H};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberKind {
    State,
    Hook,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceInfo {
    pub name: String,
    pub provider_id: u32,
    pub provider_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberInfo {
    pub service: String,
    pub name: String,
    pub kind: MemberKind,
    pub merge_mode: Option<MergeMode>,
    pub ref_target: Option<(String, String)>,
    pub transform: Option<RefTransform>,
    pub descriptor: Vec<u8>,
}

impl MemberInfo {
    /// Full `service.member` ID used in configuration and diagnostics.
    pub fn id(&self) -> String {
        format!("{}.{}", self.service, self.name)
    }

    /// Decodes the member's standard [`Control`] descriptor, if one is attached.
    pub fn control(&self) -> Option<Control> {
        Control::decode(&self.descriptor)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionInfo {
    pub id: u64,
    pub plugin_id: u32,
    pub plugin_name: String,
    pub via_service: String,
    pub via_member: String,
    pub label: String,
}

/// A plugin that hears a member: a subscriber of a state, or a handler of a hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerInfo {
    pub plugin_id: u32,
    pub plugin_name: String,
    pub service: String,
    pub member: String,
}

/// Read-only view of the live bus graph obtained via [`Ctx::graph`].
#[derive(Clone, Copy)]
pub struct Graph(pub(crate) H);

/// A field of a line of `abi::Api::graph`, as it was before it was written there.
fn field(written: &str) -> String {
    let (mut out, mut chars) = (String::with_capacity(written.len()), written.chars());
    while let Some(c) = chars.next() {
        out.push(match (c, c == '\\') {
            (_, false) => c,
            (_, true) => match chars.next() {
                Some('t') => '\t',
                Some('n') => '\n',
                Some(other) => other,
                None => c,
            },
        });
    }
    out
}

fn hex(text: &str) -> Vec<u8> {
    let digits = |at: usize| u8::from_str_radix(text.get(at..at + 2)?, 16).ok();
    (0..text.len() / 2).filter_map(|n| digits(n * 2)).collect()
}

impl Graph {
    /// The lines that srs has for `what`, each as its fields. A field that a line does not have
    /// is empty.
    fn lines(&self, what: &str) -> Vec<Vec<String>> {
        let (what, mut out) = (c_str(what), Vec::new());
        let sink = &mut out as *mut Vec<u8> as *mut c_void;
        unsafe { (self.0.api().graph)(self.0 .0, what.as_ptr(), write_to_vec, sink) };
        let text = String::from_utf8_lossy(&out);
        let blank = || std::iter::repeat_n(String::new(), 9);
        text.lines().map(|l| l.split('\t').map(field).chain(blank()).take(9).collect()).collect()
    }

    pub fn services(&self) -> Vec<ServiceInfo> {
        let service = |line: Vec<String>| {
            let [name, id, provider_name, ..] = <[String; 9]>::try_from(line).ok()?;
            Some(ServiceInfo { name, provider_id: id.parse().ok()?, provider_name })
        };
        self.lines("services").into_iter().filter_map(service).collect()
    }

    pub fn members(&self, service: Option<&str>) -> Vec<MemberInfo> {
        let member = |line: Vec<String>| {
            let [service, name, kind, merge, ref_service, ref_member, transform, descriptor, ..] =
                <[String; 9]>::try_from(line).ok()?;
            let kind = if kind == "hook" { MemberKind::Hook } else { MemberKind::State };
            let mode = MergeMode::from_u32(merge.parse().unwrap_or_default());
            let is_ref = !ref_service.is_empty();
            Some(MemberInfo {
                service,
                name,
                kind,
                merge_mode: (kind == MemberKind::State).then_some(mode),
                transform: is_ref.then(|| RefTransform::parse(&transform).unwrap_or_default()),
                ref_target: is_ref.then_some((ref_service, ref_member)),
                descriptor: hex(&descriptor),
            })
        };
        let what = match service {
            Some(service) => format!("members {service}"),
            None => "members".into(),
        };
        self.lines(&what).into_iter().filter_map(member).collect()
    }

    pub fn connections(&self) -> Vec<ConnectionInfo> {
        let connection = |line: Vec<String>| {
            let [id, plugin_id, plugin_name, via_service, via_member, label, ..] =
                <[String; 9]>::try_from(line).ok()?;
            Some(ConnectionInfo {
                id: id.parse().ok()?,
                plugin_id: plugin_id.parse().ok()?,
                plugin_name,
                via_service,
                via_member,
                label,
            })
        };
        self.lines("connections").into_iter().filter_map(connection).collect()
    }

    /// Who hears what: the subscribers of states and the handlers of hooks. With
    /// [`Self::connections`], those that set states, that is all a plugin can have to do with a
    /// member.
    pub fn listeners(&self) -> Vec<ListenerInfo> {
        let listener = |line: Vec<String>| {
            let [plugin_id, plugin_name, service, member, ..] =
                <[String; 9]>::try_from(line).ok()?;
            Some(ListenerInfo { plugin_id: plugin_id.parse().ok()?, plugin_name, service, member })
        };
        self.lines("listeners").into_iter().filter_map(listener).collect()
    }

    /// Finds a member by full ID `<service>.<member>`, matching existing service names longest
    /// first so dotted member names (e.g. `io4.switch.0.2`) and dotted service names both resolve.
    pub fn find(&self, full_id: &str) -> Option<MemberInfo> {
        let mut services: Vec<String> = self
            .services()
            .into_iter()
            .map(|s| s.name)
            .filter(|name| {
                full_id.len() > name.len() + 1
                    && full_id.starts_with(name.as_str())
                    && full_id.as_bytes()[name.len()] == b'.'
            })
            .collect();
        services.sort_by_key(|s| std::cmp::Reverse(s.len()));
        for svc in services {
            let member_name = &full_id[svc.len() + 1..];
            if let Some(found) =
                self.members(Some(&svc)).into_iter().find(|m| m.name == member_name)
            {
                return Some(found);
            }
        }
        None
    }

    /// Follows reference edges starting at `(service, member)` to the root member.
    pub fn resolve_root(&self, service: &str, member: &str) -> Option<MemberInfo> {
        let all = self.members(None);
        let mut cur_svc = service.to_string();
        let mut cur_mem = member.to_string();
        for _ in 0..32 {
            let info = all.iter().find(|m| m.service == cur_svc && m.name == cur_mem)?.clone();
            match &info.ref_target {
                Some((next_svc, next_mem)) => {
                    cur_svc = next_svc.clone();
                    cur_mem = next_mem.clone();
                }
                None => return Some(info),
            }
        }
        None
    }
}

impl Ctx {
    /// Read-only view of the live bus graph (services, members, refs, connections, topology).
    pub fn graph(&self) -> Graph {
        Graph(self.0)
    }
}
