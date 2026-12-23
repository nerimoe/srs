//! Read-only view of the services, members, refs, connections, and topology on the bus.

use std::ffi::{c_void, CStr};
use std::time::Duration;

use crate::control::Control;
use crate::{abi, c_str, slice, Ctx, MergeMode, RefTransform, H};

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberKind {
    State = abi::MEMBER_STATE,
    Hook = abi::MEMBER_HOOK,
}

impl MemberKind {
    fn from_u32(v: u32) -> Self {
        match v {
            abi::MEMBER_HOOK => Self::Hook,
            _ => Self::State,
        }
    }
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

impl Graph {
    pub fn services(&self) -> Vec<ServiceInfo> {
        unsafe extern "C" fn collect(
            user_data: *mut c_void,
            name: abi::Str,
            provider_id: u32,
            provider_name: abi::Str,
        ) {
            let out = &mut *(user_data as *mut Vec<ServiceInfo>);
            out.push(ServiceInfo {
                name: CStr::from_ptr(name).to_string_lossy().into_owned(),
                provider_id,
                provider_name: CStr::from_ptr(provider_name).to_string_lossy().into_owned(),
            });
        }
        let mut out = Vec::new();
        unsafe {
            (self.0.api().enum_services)(
                self.0 .0,
                Some(collect),
                (&mut out as *mut Vec<ServiceInfo>).cast(),
            )
        };
        out
    }

    pub fn members(&self, service: Option<&str>) -> Vec<MemberInfo> {
        #[allow(clippy::too_many_arguments)]
        unsafe extern "C" fn collect(
            user_data: *mut c_void,
            service: abi::Str,
            name: abi::Str,
            kind: u32,
            merge_mode: u32,
            ref_service: abi::Str,
            ref_member: abi::Str,
            transform: *const abi::CTransform,
            descriptor: *const u8,
            descriptor_len: usize,
        ) {
            let out = &mut *(user_data as *mut Vec<MemberInfo>);
            let kind = MemberKind::from_u32(kind);
            let ref_target = (!ref_service.is_null() && !ref_member.is_null()).then(|| {
                (
                    CStr::from_ptr(ref_service).to_string_lossy().into_owned(),
                    CStr::from_ptr(ref_member).to_string_lossy().into_owned(),
                )
            });
            out.push(MemberInfo {
                service: CStr::from_ptr(service).to_string_lossy().into_owned(),
                name: CStr::from_ptr(name).to_string_lossy().into_owned(),
                kind,
                merge_mode: (kind == MemberKind::State).then(|| MergeMode::from_u32(merge_mode)),
                ref_target,
                transform: RefTransform::from_raw(transform),
                descriptor: slice(descriptor, descriptor_len).to_vec(),
            });
        }
        let c_svc = service.map(c_str);
        let svc_ptr = c_svc.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        let mut out = Vec::new();
        unsafe {
            (self.0.api().enum_members)(
                self.0 .0,
                svc_ptr,
                Some(collect),
                (&mut out as *mut Vec<MemberInfo>).cast(),
            )
        };
        out
    }

    pub fn connections(&self) -> Vec<ConnectionInfo> {
        unsafe extern "C" fn collect(
            user_data: *mut c_void,
            id: u64,
            plugin_id: u32,
            plugin_name: abi::Str,
            via_service: abi::Str,
            via_member: abi::Str,
            label: abi::Str,
        ) {
            let out = &mut *(user_data as *mut Vec<ConnectionInfo>);
            out.push(ConnectionInfo {
                id,
                plugin_id,
                plugin_name: CStr::from_ptr(plugin_name).to_string_lossy().into_owned(),
                via_service: CStr::from_ptr(via_service).to_string_lossy().into_owned(),
                via_member: CStr::from_ptr(via_member).to_string_lossy().into_owned(),
                label: CStr::from_ptr(label).to_string_lossy().into_owned(),
            });
        }
        let mut out = Vec::new();
        unsafe {
            (self.0.api().enum_connections)(
                self.0 .0,
                Some(collect),
                (&mut out as *mut Vec<ConnectionInfo>).cast(),
            )
        };
        out
    }

    /// Who hears what: the subscribers of states and the handlers of hooks. With
    /// [`Self::connections`], those that set states, that is all a plugin can have to do with a
    /// member.
    pub fn listeners(&self) -> Vec<ListenerInfo> {
        unsafe extern "C" fn collect(
            user_data: *mut c_void,
            plugin_id: u32,
            plugin_name: abi::Str,
            service: abi::Str,
            member: abi::Str,
        ) {
            let out = &mut *(user_data as *mut Vec<ListenerInfo>);
            out.push(ListenerInfo {
                plugin_id,
                plugin_name: CStr::from_ptr(plugin_name).to_string_lossy().into_owned(),
                service: CStr::from_ptr(service).to_string_lossy().into_owned(),
                member: CStr::from_ptr(member).to_string_lossy().into_owned(),
            });
        }
        let mut out = Vec::new();
        unsafe {
            (self.0.api().enum_listeners)(
                self.0 .0,
                Some(collect),
                (&mut out as *mut Vec<ListenerInfo>).cast(),
            )
        };
        out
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

    pub fn topology_seq(&self) -> u64 {
        unsafe { (self.0.api().topology_wait_changed)(self.0 .0, 0, 0) }
    }

    /// Waits up to `timeout` until the bus topology changes from `seen`, returning the current seq.
    pub fn wait_changed(&self, seen: u64, timeout: Duration) -> u64 {
        if timeout.is_zero() {
            return self.topology_seq();
        }
        let ms = timeout.as_millis().clamp(1, u32::MAX as u128) as u32;
        unsafe { (self.0.api().topology_wait_changed)(self.0 .0, seen, ms) }
    }
}

impl Ctx {
    /// Read-only view of the live bus graph (services, members, refs, connections, topology).
    pub fn graph(&self) -> Graph {
        Graph(self.0)
    }
}
