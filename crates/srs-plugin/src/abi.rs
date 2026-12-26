//! The C interface between srs and plugins. Keep in sync with `include/srs_plugin.h`.
//!
//! What is declared in here is what a plugin DLL says it was made for, and what srs compares with
//! its own before it loads the DLL: see [`crate::interface`]. A plugin built before goes on
//! working when [`Api`] or [`CRegistrar`] get entries at their end, and with nothing else: an
//! entry that goes, moves or changes, and any change to another struct or to a function type,
//! means that plugins built before are not loaded until they are built again. Comments do not
//! count. [`ABI_VERSION`] only changes when something means another thing while it looks the same.

use std::ffi::{c_char, c_void};

pub type HResult = i32;

pub const ABI_VERSION: u32 = 1;

pub const S_OK: HResult = 0;
pub const S_FALSE: HResult = 1;
pub const E_FAIL: HResult = 0x8000_4005_u32 as i32;
pub const E_NOTIMPL: HResult = 0x8000_4001_u32 as i32;

/// Hook handler return codes (`Flow::Continue` / `Flow::Stop`).
pub const HOOK_CONTINUE: i32 = 0;
pub const HOOK_STOP: i32 = 1;

/// Bitflags returned by `hook_run`.
pub const HOOK_OUT_STOPPED: i32 = 1;
pub const HOOK_OUT_MODIFIED: i32 = 2;

/// No plugin has this ID.
pub const NOBODY: u32 = u32::MAX;

/// Member kinds returned by `enum_members`.
pub const MEMBER_STATE: u32 = 0;
pub const MEMBER_HOOK: u32 = 1;

/// State merge modes passed to `add_state` and returned by `enum_members`.
pub const MERGE_HIGHEST: u32 = 0;
pub const MERGE_OR: u32 = 1;
pub const MERGE_MAX: u32 = 2;
pub const MERGE_LATEST: u32 = 3;
pub const MERGE_KEYED: u32 = 4;

/// Declarative ref transform kinds (`CTransform::kind`).
pub const TRANSFORM_IDENTITY: u32 = 0;
pub const TRANSFORM_BIT_REMAP: u32 = 1;
pub const TRANSFORM_INT_CONVERT: u32 = 2;

/// Transport kinds for `add_device`.
pub const TRANSPORT_VIRTUAL: u32 = 0;
pub const TRANSPORT_SERIAL: u32 = 1;
pub const TRANSPORT_HID: u32 = 2;
pub const TRANSPORT_IOCTL: u32 = 3;

/// Mirror request/response modes (`CMirrorSpec::kind`).
pub const MIRROR_NONE: u32 = 0;
pub const MIRROR_HID_READ: u32 = 1;
pub const MIRROR_IOCTL: u32 = 2;
pub const MIRROR_SERIAL_REQ_REPLY: u32 = 3;
pub const MIRROR_SERIAL_STREAM: u32 = 4;
pub const MIRROR_WRITE_BEHIND: u32 = 5;

/// Generic wire framing modes (`CWireFraming::mode`).
pub const FRAMING_RAW: u8 = 0;
pub const FRAMING_DELIMITED: u8 = 1;

/// Byte-stuffing transforms (`CWireFraming::escape`).
pub const ESCAPE_NONE: u8 = 0;
pub const ESCAPE_ADD: u8 = 1;
pub const ESCAPE_SUB: u8 = 2;
pub const ESCAPE_XOR: u8 = 3;

/// Checksum algorithms (`CWireFraming::checksum`).
pub const CHECKSUM_NONE: u8 = 0;
pub const CHECKSUM_SUM: u8 = 1;
pub const CHECKSUM_NEG_SUM: u8 = 2;
pub const CHECKSUM_XOR: u8 = 3;

/// What the hook of a device is run with, see `Api::add_device`: the first byte of the message.
pub const DEVICE_OPEN: u8 = 11;
pub const DEVICE_CLOSE: u8 = 12;
pub const DEVICE_WRITE: u8 = 13;
pub const DEVICE_READ: u8 = 14;
pub const DEVICE_IOCTL: u8 = 15;
pub const DEVICE_WRITE_BEHIND: u8 = 16;
pub const DEVICE_MIRROR_EVENT: u8 = 17;
pub const DEVICE_MIRROR_OVERFLOW: u8 = 18;

/// First byte of a setting's value, and what kind of setting it is. Followed by 1 byte (0 or 1), 8
/// bytes LE, UTF-8, and for lists by each item as `u32` LE length and value.
pub const VALUE_BOOL: u8 = 1;
pub const VALUE_INT: u8 = 2;
pub const VALUE_STR: u8 = 3;
pub const VALUE_LIST: u8 = 4;
/// Only for describing settings: any of these.
pub const VALUE_ANY: u8 = 0;

/// Flags for `CSetting`: don't write the default to the config.
pub const SETTING_HIDDEN: u32 = 1 << 0;
/// Flags for `CSetting`: written to the config with a warning not to change it without knowing why.
pub const SETTING_ADVANCED: u32 = 1 << 1;
/// Flags for `CSetting`: a token, a password or the like. It is in the config as others are, but
/// nobody is told what it is set to.
pub const SETTING_SECRET: u32 = 1 << 2;

/// Everything srs hands out (ctx, interface, export, state, hook) starts
/// like this. They stay valid for the life of the process and may be used from any thread.
#[repr(C)]
pub struct Handle {
    pub api: *const Api,
}

/// A command on its way through plugins. Not used by srs itself, see [`crate::command`].
#[repr(C)]
pub struct CCommand {
    pub struct_size: u32,
    pub opcode: u32,
    pub unit: u32,
    /// Where on the line the board is that it is for, as the protocol says: 0x08 for the LED board
    /// of the card reader, 0 for most.
    pub addr: u32,
    pub status: u32,
    pub reply: u32,
    /// Whether somebody has answered it
    pub handled: u32,
    /// ID of the plugin that is asked first, or `NOBODY`. Handlers may change it.
    pub holder: u32,
    /// What `status` and `reply` are unless somebody says otherwise
    pub default_status: u32,
    pub default_reply: u32,
    /// Whether the answer may be repeated while nobody is there to give one
    pub keep: u32,
    /// Nonzero when this command is a speculative mirror prebuild rather than a live game request
    pub prebuild: u32,
    pub data: *const u8,
    pub len: usize,
    pub out: *mut u8,
    pub out_cap: usize,
    pub out_len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CBitMap {
    pub src_bit: u8,
    pub dst_bit: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CTransform {
    pub struct_size: u32,
    pub kind: u32,
    pub src_len: u32,
    pub dst_len: u32,
    pub invert: u32,
    pub offset: i32,
    pub pairs: *const CBitMap,
    pub pair_count: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CMirrorPatch {
    pub src_offset: u8,
    pub dst_offset: u8,
    pub len: u8,
    pub _pad: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CWireFraming {
    pub struct_size: u32,
    pub mode: u8,
    pub sync: u8,
    pub escape: u8,
    pub esc: u8,
    pub esc_arg: u8,
    pub include_sync: u8,
    pub len_offset: u8,
    pub len_bias: u8,
    pub min_body_len: u8,
    pub checksum: u8,
    pub checksum_start: u8,
    pub _pad: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CMirrorSpec {
    pub struct_size: u32,
    pub kind: u32,
    pub code: u32,
    pub exact_len: u32,
    pub framing: CWireFraming,
    pub key_bytes: *const u8,
    pub key_mask: *const u8,
    pub key_len: usize,
    pub patches: *const CMirrorPatch,
    pub patch_count: usize,
}

pub type Str = *const c_char;

/// Caller-owned sink callback for returning arbitrary-length byte buffers across DLL boundaries
/// without sharing allocators or truncating at a fixed stack size.
pub type WriteBytesFn = unsafe extern "C" fn(user_data: *mut c_void, data: *const u8, len: usize);

/// Receives the current merged state value (`data == null` if absent; non-null with `len == 0` for empty).
pub type ValueFn = unsafe extern "C" fn(user_data: *mut c_void, data: *const u8, len: usize);

#[allow(clippy::too_many_arguments)]
pub type SourceFn = unsafe extern "C" fn(
    user_data: *mut c_void,
    plugin_id: u32,
    plugin_name: Str,
    conn: u64,
    label: Str,
    rev: u64,
    changed_rev: u64,
    data: *const u8,
    len: usize,
);

#[allow(clippy::too_many_arguments)]
pub type StateUpdateFn = unsafe extern "C" fn(
    user_data: *mut c_void,
    source_id: u32,
    source_name: Str,
    conn: u64,
    label: Str,
    data: *const u8,
    data_len: usize,
    value: *const u8,
    value_len: usize,
    changed: i32,
);

pub type ServiceEnumFn =
    unsafe extern "C" fn(user_data: *mut c_void, name: Str, provider_id: u32, provider_name: Str);
#[allow(clippy::too_many_arguments)]
pub type MemberEnumFn = unsafe extern "C" fn(
    user_data: *mut c_void,
    service: Str,
    name: Str,
    kind: u32,
    merge_mode: u32,
    ref_service: Str,
    ref_member: Str,
    transform: *const CTransform,
    descriptor: *const u8,
    descriptor_len: usize,
);
pub type ConnectionEnumFn = unsafe extern "C" fn(
    user_data: *mut c_void,
    id: u64,
    plugin_id: u32,
    plugin_name: Str,
    via_service: Str,
    via_member: Str,
    label: Str,
);
/// A plugin that hears a member: a subscriber of a state, or a handler of a hook.
pub type ListenerEnumFn = unsafe extern "C" fn(
    user_data: *mut c_void,
    plugin_id: u32,
    plugin_name: Str,
    service: Str,
    member: Str,
);

/// Cleans up. Returns a failure if parts of the plugin are still running.
pub type StopFn = unsafe extern "C" fn(user_data: *mut c_void) -> HResult;

/// The settings have changed. `S_OK` if the plugin has applied them, `S_FALSE` to start it again.
pub type UpdateFn = unsafe extern "C" fn(user_data: *mut c_void) -> HResult;

/// The topology has changed, see `Api::on_topology`.
pub type TopologyFn = unsafe extern "C" fn(user_data: *mut c_void, seq: u64);

/// Optional destructor called once when a subscription ends (`state_unsubscribe` or plugin stop).
pub type DropFn = unsafe extern "C" fn(user_data: *mut c_void);

/// Hook handler callback. Returns `HOOK_CONTINUE` or `HOOK_STOP`.
/// To replace the flowing payload, call `write_out(write_ctx, ptr, len)` before returning.
pub type HookFn = unsafe extern "C" fn(
    user_data: *mut c_void,
    input: *const u8,
    input_len: usize,
    write_out: WriteBytesFn,
    write_data: *mut c_void,
) -> i32;

type H = *mut Handle;

#[repr(C)]
pub struct Api {
    pub struct_size: u32,
    pub abi_version: u32,
    /// Version of srs: major << 24 | minor << 16 | patch.
    pub srs_version: u32,

    /// Takes any handle the plugin got, and logs under the plugin's name.
    pub log: unsafe extern "C" fn(handle: H, message: Str),
    pub game_id: unsafe extern "C" fn(ctx: H) -> Str,
    pub plugin_name: unsafe extern "C" fn(ctx: H) -> Str,
    pub plugin_id: unsafe extern "C" fn(ctx: H) -> u32,

    /// Opens a service declared via `CRegistrar::provide_service`. One that was declared with a
    /// name that ends in `.*`, such as `raw.*`, stands for any service of that beginning: the
    /// plugin opens those that it has while it runs, at any time, and others count them as
    /// provided from then on.
    pub open_service: unsafe extern "C" fn(ctx: H, name: Str) -> H,
    /// Takes back a service that was opened under a name declared with `.*`, while the plugin
    /// goes on. Whoever uses it stops, as when the plugin that provides a service stops.
    pub close_service: unsafe extern "C" fn(export: H) -> HResult,
    /// Resolves a service declared via `CRegistrar::use_service` or given to `when`.
    pub resolve_service: unsafe extern "C" fn(ctx: H, name: Str) -> H,
    pub service_provider:
        unsafe extern "C" fn(ctx: H, name: Str, out: *mut c_char, cap: usize) -> usize,
    /// Whether a service has a state or hook of that name.
    pub has_member: unsafe extern "C" fn(interface: H, name: Str) -> i32,

    pub add_state: unsafe extern "C" fn(export: H, name: Str, merge_mode: u32) -> H,
    pub open_state: unsafe extern "C" fn(interface: H, name: Str, label: Str) -> H,
    pub state_close: unsafe extern "C" fn(state: H),
    pub state_set: unsafe extern "C" fn(state: H, data: *const u8, len: usize) -> u64,
    pub state_release: unsafe extern "C" fn(state: H),
    pub state_value:
        unsafe extern "C" fn(state: H, cb: Option<ValueFn>, user_data: *mut c_void) -> i32,
    pub state_sources: unsafe extern "C" fn(state: H, cb: Option<SourceFn>, user_data: *mut c_void),
    pub state_subscribe: unsafe extern "C" fn(
        state: H,
        replay: i32,
        cb: Option<StateUpdateFn>,
        user_data: *mut c_void,
        drop_user_data: Option<DropFn>,
    ) -> H,
    pub state_has_subscribers: unsafe extern "C" fn(state: H) -> i32,
    pub state_unsubscribe: unsafe extern "C" fn(sub: H),
    /// Declares that the callback of `sub` may set `target` (one of the plugin's own state
    /// handles): answers mirrored from `target` count as pending until the callback has run.
    pub subscription_feeds: unsafe extern "C" fn(sub: H, target: H) -> HResult,
    /// Every change of `state` writes `payload` to `target` (one of the plugin's own state
    /// handles), synchronously and by the core. Returns the forward, NULL on failure.
    pub state_forward:
        unsafe extern "C" fn(state: H, target: H, payload: *const u8, len: usize) -> H,
    pub state_unforward: unsafe extern "C" fn(forward: H),

    pub add_ref: unsafe extern "C" fn(
        export: H,
        name: Str,
        target_service: H,
        target_member: Str,
        transform: *const CTransform,
        descriptor: *const u8,
        descriptor_len: usize,
    ) -> HResult,
    pub set_descriptor: unsafe extern "C" fn(
        export: H,
        name: Str,
        descriptor: *const u8,
        descriptor_len: usize,
    ) -> HResult,

    pub add_hook: unsafe extern "C" fn(export: H, name: Str) -> H,
    /// Only its first handler is ever called.
    pub add_exclusive_hook: unsafe extern "C" fn(export: H, name: Str) -> H,
    pub get_hook: unsafe extern "C" fn(interface: H, name: Str) -> H,
    pub hook_attach:
        unsafe extern "C" fn(hook: H, cb: Option<HookFn>, user_data: *mut c_void) -> HResult,
    pub hook_is_empty: unsafe extern "C" fn(hook: H) -> i32,
    /// Returns the number of handlers currently attached to `hook`.
    pub hook_count: unsafe extern "C" fn(hook: H) -> usize,
    /// Monotonic revision bumped whenever handlers attach or detach on `hook`.
    pub hook_rev: unsafe extern "C" fn(hook: H) -> u64,
    /// `first` is the ID of the plugin whose handlers come before all others, or `NOBODY`.
    pub hook_run: unsafe extern "C" fn(
        hook: H,
        first: u32,
        input: *const u8,
        input_len: usize,
        out_provider: *mut u32,
        write_out: WriteBytesFn,
        write_data: *mut c_void,
    ) -> i32,
    /// If a handler on `hook` has been running for at least `min_age_ms`, detaches and quarantines
    /// its plugin and returns its ID (`NOBODY` if none).
    pub hook_detach_stuck: unsafe extern "C" fn(hook: H, min_age_ms: u32) -> u32,

    /// Takes the handlers of the plugin off `hook` again, while the plugin goes on.
    pub hook_detach: unsafe extern "C" fn(hook: H),

    /// Makes `id` a device of the service: a hook of that name that only one plugin can have,
    /// and through which the game reaches whoever has it. `Serial`: `param0 = port`, `param1 =
    /// baud`; `Hid`: `param0 = report_len`, `param1 = period_us`. Again for a device that the
    /// service has already, it changes how the game reaches it.
    ///
    /// srs runs the hook with each message of the game, and gives the game what the handler
    /// writes back. The first byte of a message says what it is:
    ///
    /// | message | answer |
    /// |---|---|
    /// | `DEVICE_OPEN` | `HRESULT` (4 bytes LE) |
    /// | `DEVICE_CLOSE` | one byte, 0 |
    /// | `DEVICE_WRITE`, `DEVICE_WRITE_BEHIND`, then the bytes | `HRESULT` |
    /// | `DEVICE_READ`, then how many bytes at most (`u32` LE) | `HRESULT`, then the bytes. Must not block: none if there are none yet |
    /// | `DEVICE_IOCTL`, then code and room for the answer (`u32` LE each), then the input | `HRESULT`, then the output; `S_FALSE` for the usual handling |
    /// | `DEVICE_MIRROR_EVENT`, then the kind of the mirror, whether it was a write behind and the slot (a byte each), the code (`u32` LE), the name of the mirror after its length (a byte), the request and its answer, each after its length (`u16` LE) | none |
    /// | `DEVICE_MIRROR_OVERFLOW`, then how many more events were dropped and how many in all (`u64` LE each) | none |
    ///
    /// The game waits for all but the last two, which tell afterwards what the game side
    /// answered from a mirror by itself, on the thread of the plugin. A handler that writes
    /// nothing back has nothing to say: the game gets `S_OK` and no bytes, and the usual
    /// handling for an IOCTL.
    pub add_device: unsafe extern "C" fn(
        export: H,
        id: Str,
        kind: u32,
        path: Str,
        param0: u32,
        param1: u32,
    ) -> H,
    /// Mirrors (`state != null`) or clears (`state == null`) a response state on the device that
    /// `hook` is the hook of: the game side answers requests that match `spec` from it by itself,
    /// while the plugin is the one that has the device.
    pub hook_mirror:
        unsafe extern "C" fn(hook: H, name: Str, spec: *const CMirrorSpec, state: H) -> HResult,

    pub add_loader:
        unsafe extern "C" fn(ctx: H, cb: Option<LoaderFn>, user_data: *mut c_void) -> HResult,
    /// Takes any handle. Runs `cb` when the plugin stops, once nothing calls into it any more. The
    /// last one added runs first.
    pub on_stop:
        unsafe extern "C" fn(handle: H, cb: Option<StopFn>, user_data: *mut c_void) -> HResult,
    /// Takes any handle. Nonzero once the plugin has to stop.
    pub is_stopping: unsafe extern "C" fn(handle: H) -> i32,
    /// Runs `init` whenever all `services` are there. It gets a ctx of its own, and what it
    /// registers through that is undone when one of the services goes away.
    pub when: unsafe extern "C" fn(
        ctx: H,
        services: *const Str,
        count: usize,
        init: Option<InitFn>,
        user_data: *mut c_void,
    ) -> HResult,

    /// Calls `write_out` with the value of a setting of this plugin, or else its default. Returns 0
    /// if there is neither.
    pub get_setting: unsafe extern "C" fn(
        ctx: H,
        key: Str,
        write_out: WriteBytesFn,
        write_data: *mut c_void,
    ) -> i32,
    /// Calls `write_out` with all that are set, one per line.
    pub setting_keys:
        unsafe extern "C" fn(ctx: H, write_out: WriteBytesFn, write_data: *mut c_void),
    /// Calls `cb` when the plugin's settings have changed.
    pub on_update:
        unsafe extern "C" fn(ctx: H, cb: Option<UpdateFn>, user_data: *mut c_void) -> HResult,
    /// If plugins are starting or stopping, waits until that is done and returns 1.
    pub wait_for_changes: unsafe extern "C" fn(ctx: H, timeout_ms: u32) -> i32,

    pub enum_services:
        unsafe extern "C" fn(ctx: H, cb: Option<ServiceEnumFn>, user_data: *mut c_void),
    pub enum_members: unsafe extern "C" fn(
        ctx: H,
        service: Str,
        cb: Option<MemberEnumFn>,
        user_data: *mut c_void,
    ),
    pub enum_connections:
        unsafe extern "C" fn(ctx: H, cb: Option<ConnectionEnumFn>, user_data: *mut c_void),
    /// Calls `cb` whenever what `enum_services`, `enum_members`, `enum_connections` and
    /// `enum_listeners` give has changed, with a sequence number that grows. Several changes at
    /// once may be told as one. Nothing has to wait for a change.
    pub on_topology:
        unsafe extern "C" fn(ctx: H, cb: Option<TopologyFn>, user_data: *mut c_void) -> HResult,

    /// Describes settings that the plugin only knows of while it runs, such as one for each thing
    /// that it finds. Users read of them in the config as of those of `add_setting`, with their
    /// defaults. They take the place of those that the plugin has described this way before, and
    /// are forgotten when it stops. What is checked and what `get_setting` gives stay as
    /// `add_setting` says, so `*` goes with them, and the plugin fills in their defaults itself.
    pub describe_settings: unsafe extern "C" fn(
        ctx: H,
        settings: *const CSetting,
        count: usize,
        texts: *const CSettingText,
        text_count: usize,
    ) -> HResult,

    /// Says which settings of the plugin's section, of those that are set, are nothing to it: a
    /// plugin with `*` sees to what its keys are itself. Those of `aside` are turned off in the
    /// config, where they stay until the plugin describes them by name (`describe_settings`), and
    /// those of `dropped` are removed from it. They take the place of those that the plugin has
    /// said this of before, and are forgotten when it stops.
    pub unused_settings: unsafe extern "C" fn(
        ctx: H,
        aside: *const Str,
        aside_count: usize,
        dropped: *const Str,
        dropped_count: usize,
    ) -> HResult,

    /// Who hears what: the subscribers of states and the handlers of hooks. Those that set states
    /// are in `enum_connections`.
    pub enum_listeners:
        unsafe extern "C" fn(ctx: H, cb: Option<ListenerEnumFn>, user_data: *mut c_void),
}

/// A file in the plugins folder. Only valid during the call.
#[repr(C)]
pub struct CFile {
    pub struct_size: u32,
    /// Absolute, UTF-8.
    pub path: Str,
    /// Functions it exports, if it is a DLL.
    pub exports: *const Str,
    pub export_count: usize,
}

/// Describes a setting in `[<name>]`. Only has to be valid during the call.
#[repr(C)]
pub struct CSetting {
    pub struct_size: u32,
    /// `VALUE_*`
    pub kind: u32,
    /// `SETTING_*`
    pub flags: u32,
    /// Relative to the section. `*` stands for any: the plugin sees to those itself.
    pub key: Str,
    /// Encoded value, or null for none.
    pub default_value: *const u8,
    pub default_len: usize,
    /// For numbers
    pub min: i64,
    pub max: i64,
}

/// What a setting or a section is called and what it does in a language, see `add_text`. Only has
/// to be valid during the call.
#[repr(C)]
pub struct CSettingText {
    pub struct_size: u32,
    /// Of the setting, or of the section.
    pub key: Str,
    pub lang: Str,
    pub name: Str,
    pub doc: Str,
}

/// Runs once all declared dependencies are ready. May run again after the plugin was stopped.
pub type InitFn = unsafe extern "C" fn(user_data: *mut c_void, ctx: H) -> HResult;

/// Registration-phase vtable passed to `srs_plugin_register` and `LoaderFn`.
///
/// Plugins declare their metadata, settings and services here. Inside `init` they can only open or
/// resolve services that they have declared.
#[repr(C)]
pub struct CRegistrar {
    pub struct_size: u32,
    pub abi_version: u32,
    pub opaque: *mut c_void,
    pub set_name: unsafe extern "C" fn(opaque: *mut c_void, name: Str),
    pub set_version: unsafe extern "C" fn(opaque: *mut c_void, version: Str),
    pub add_game: unsafe extern "C" fn(opaque: *mut c_void, game_id: Str),
    pub set_min_srs: unsafe extern "C" fn(opaque: *mut c_void, min_srs: Str),
    /// Declares a service this plugin provides.
    pub provide_service: unsafe extern "C" fn(opaque: *mut c_void, name: Str),
    /// Declares a service it needs.
    pub use_service: unsafe extern "C" fn(opaque: *mut c_void, name: Str),
    /// Describes a setting. Those that are not described are reported to the user as mistakes.
    pub add_setting: unsafe extern "C" fn(opaque: *mut c_void, setting: *const CSetting),
    /// What a setting, or a section such as `keyboard` (`""` for the plugin's own), is called and
    /// what it does, in the language `lang` (`en`, `zh`, `ja`, ...). Users see it in the config.
    pub add_text:
        unsafe extern "C" fn(opaque: *mut c_void, key: Str, lang: Str, name: Str, doc: Str),
    /// The plugin cannot be stopped before srs ends. It cannot use services except in `when`.
    pub set_resident: unsafe extern "C" fn(opaque: *mut c_void),
    /// Sets the `init` callback to run once dependencies are ready.
    pub set_init:
        unsafe extern "C" fn(opaque: *mut c_void, init: Option<InitFn>, init_data: *mut c_void),
    /// Where srs looks for new versions of the plugin's DLL: the URL of an update manifest. Only
    /// for plugins that are a DLL of their own.
    pub set_update_url: unsafe extern "C" fn(opaque: *mut c_void, url: Str),
    /// Text that says what the game of the plugin looks like on disk, for srs to recognize it, see
    /// "Games" in `docs/plugins.md`.
    pub add_game_files: unsafe extern "C" fn(opaque: *mut c_void, text: Str),
    /// What the plugin is for, as a word in the language `lang`: lists of plugins show those of a
    /// category together, the categories by their `order`. Once for each language.
    pub add_category: unsafe extern "C" fn(opaque: *mut c_void, order: u32, lang: Str, name: Str),
}

/// Entrypoint exported by native plugin DLLs (`srs_plugin_register`).
pub type RegisterFn = unsafe extern "C" fn(reg: *mut CRegistrar) -> HResult;

/// `S_OK` if it registered a plugin in `reg`, `S_FALSE` if it does not know this kind of file.
pub type LoaderFn = unsafe extern "C" fn(
    user_data: *mut c_void,
    file: *const CFile,
    reg: *mut CRegistrar,
) -> HResult;

#[cfg(test)]
mod tests {
    /// Names of the fields of a struct, in order.
    fn fields(source: &str, start: &str, name: fn(&str) -> Option<&str>) -> Vec<String> {
        let (_, body) = source.split_once(start).unwrap_or_else(|| panic!("no {start}"));
        let body = body.split_once("\n}").unwrap().0;
        body.lines().filter_map(|line| name(line.trim())).map(String::from).collect()
    }

    fn rust_name(line: &str) -> Option<&str> {
        Some(line.strip_prefix("pub ")?.split_once(':')?.0)
    }

    fn c_name(line: &str) -> Option<&str> {
        if let Some((_, rest)) = line.split_once("(*") {
            return Some(rest.split_once(')')?.0);
        }
        let declaration = line.split_once(';')?.0;
        if declaration.contains(['(', ')']) {
            return None; // Last line of a longer function pointer
        }
        declaration.rsplit([' ', '*']).next()
    }

    #[test]
    fn the_c_header_matches() {
        let rust = &include_str!("abi.rs").replace("\r\n", "\n");
        let header = &include_str!("../../../include/srs_plugin.h").replace("\r\n", "\n");
        assert!(header.contains(&format!("#define SRS_ABI_VERSION {}\n", super::ABI_VERSION)));
        for (rust_start, c_start) in [
            ("pub struct Api {", "\nstruct srs_api {"),
            ("pub struct CCommand {", "\nstruct srs_command {"),
            ("pub struct CRegistrar {", "typedef struct srs_registrar {"),
            ("pub struct CFile {", "typedef struct srs_file {"),
            ("pub struct CSetting {", "typedef struct srs_setting {"),
            ("pub struct CBitMap {", "typedef struct srs_bit_map {"),
            ("pub struct CTransform {", "typedef struct srs_transform {"),
            ("pub struct CMirrorPatch {", "typedef struct srs_mirror_patch {"),
            ("pub struct CWireFraming {", "typedef struct srs_wire_framing {"),
            ("pub struct CMirrorSpec {", "typedef struct srs_mirror_spec {"),
        ] {
            let names = fields(rust, rust_start, rust_name);
            assert!(names.len() > 1, "{rust_start}");
            assert_eq!(names, fields(header, c_start, c_name), "{rust_start}");
        }
    }

    /// If this fails, the layout has changed: update the numbers. Which plugins built before
    /// still fit is for `crate::interface` to say.
    #[test]
    fn the_layout_is_as_known() {
        use std::mem::size_of;
        let sizes = [
            size_of::<super::Api>(),
            size_of::<super::CCommand>(),
            size_of::<super::CRegistrar>(),
            size_of::<super::CFile>(),
            size_of::<super::CSetting>(),
            size_of::<super::CSettingText>(),
        ];
        assert_eq!((super::ABI_VERSION, sizes), (1, [424, 88, 120, 32, 56, 40]));
    }
}
