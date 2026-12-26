//! The C interface between srs and plugins. Keep in sync with `include/srs_plugin.h`.
//!
//! What is declared in here is what a plugin DLL says it was made for, and what srs compares with
//! its own before it loads the DLL: see [`crate::interface`]. A plugin built before goes on
//! working when [`Api`] or [`CRegistrar`] get entries at their end, and with nothing else: an
//! entry that goes, moves or changes, and any change to another struct or to a function type,
//! means that plugins built before are not loaded until they are built again. Comments do not
//! count. [`ABI_VERSION`] only changes when something means another thing while it looks the same.
//!
//! So there is little in here: services, states and hooks, and what starts and stops a plugin.
//! Whatever describes something goes as text, where a thing more to say is a word more: what a
//! plugin is ([`crate::manifest`]), what its settings are, how the game reaches a device and what
//! srs answers for it, how a reference turns values, and who has to do with whom on the bus.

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

/// State merge modes passed to `add_state`, and what `graph` says of a state.
pub const MERGE_HIGHEST: u32 = 0;
pub const MERGE_OR: u32 = 1;
pub const MERGE_MAX: u32 = 2;
pub const MERGE_LATEST: u32 = 3;
pub const MERGE_KEYED: u32 = 4;

/// Which kind of mirror answered, in a `DEVICE_MIRROR_EVENT`.
pub const MIRROR_NONE: u32 = 0;
pub const MIRROR_HID_READ: u32 = 1;
pub const MIRROR_IOCTL: u32 = 2;
pub const MIRROR_SERIAL_REQ_REPLY: u32 = 3;
pub const MIRROR_SERIAL_STREAM: u32 = 4;
pub const MIRROR_WRITE_BEHIND: u32 = 5;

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

    /// Makes `name` a state of the service whose storage and subscribers are those of
    /// `target_member` of `target_service`. `transform` says how srs turns its values into those
    /// of the target, and back, in a line: nothing or `identity` for as they are;
    /// `bits <src_len> <dst_len> <src>:<dst> ...` to move single bits between masks of so many
    /// bytes; `int <offset>`, with `invert` after it, for a signed 16-bit number turned into an
    /// unsigned one.
    pub add_ref: unsafe extern "C" fn(
        export: H,
        name: Str,
        target_service: H,
        target_member: Str,
        transform: Str,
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
    /// and through which the game reaches whoever has it. `spec` says how the game reaches it, as
    /// TOML: `kind = "virtual"`; `kind = "serial"` with `port` and `baud`; `kind = "hid"` with
    /// `path`, `report_len` and `period_us`; `kind = "ioctl"` with `path`. Again for a device that
    /// the service has already, it changes how the game reaches it.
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
    pub add_device: unsafe extern "C" fn(export: H, id: Str, spec: Str) -> H,
    /// Mirrors (`state != null`) or clears (`state == null`) a response state on the device that
    /// `hook` is the hook of: the game side answers requests that match `spec` from it by itself,
    /// while the plugin is the one that has the device. `spec` is TOML:
    ///
    /// ```toml
    /// kind = "serial_req_reply"   # hid_read, ioctl, serial_req_reply, serial_stream, write_behind
    /// code = 0                    # of an IOCTL
    /// exact_len = 0               # how long a request is, 0 for any
    /// key = [0x30]                # what a request starts with after its frame
    /// mask = [0xff]               # which bits of `key` count, all without it
    /// patches = [1, 2, 1]         # bytes copied from the request into the answer: from, to, how many
    ///
    /// [framing]                   # how requests and answers are wrapped, raw without it
    /// mode = "delimited"
    /// sync = 0xe0
    /// escape = "add"              # none, add, sub, xor
    /// esc = 0xd0
    /// esc_arg = 1
    /// include_sync = true
    /// len_offset = 0
    /// len_bias = 0
    /// min_body_len = 0
    /// checksum = "sum"            # none, sum, neg_sum, xor
    /// checksum_start = 0
    /// ```
    pub hook_mirror: unsafe extern "C" fn(hook: H, name: Str, spec: Str, state: H) -> HResult,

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

    /// Writes who has to do with whom on the bus, as lines of fields that tabs separate. `what`
    /// says which lines:
    ///
    /// | `what` | a line |
    /// |---|---|
    /// | `services` | name, ID of the provider, its name |
    /// | `members`, or `members <service>` for those of one | service, name, `state` or `hook`, merge mode of a state (`MERGE_*`), then for a reference the service and the member that it is of and its transform as `add_ref` takes it, then the descriptor in hex |
    /// | `connections` | ID, ID of the plugin, its name, the service and the member through which it is connected, its label |
    /// | `listeners` | ID of the plugin, its name, service, member: the subscribers of states and the handlers of hooks |
    ///
    /// In a field `\\`, `\t` and `\n` stand for a backslash, a tab and a line break. Later
    /// versions may add fields at the end of a line.
    pub graph:
        unsafe extern "C" fn(ctx: H, what: Str, write_out: WriteBytesFn, write_data: *mut c_void),
    /// Calls `cb` whenever what `graph` gives has changed, with a sequence number that grows.
    /// Several changes at once may be told as one. Nothing has to wait for a change.
    pub on_topology:
        unsafe extern "C" fn(ctx: H, cb: Option<TopologyFn>, user_data: *mut c_void) -> HResult,

    /// Describes settings that the plugin only knows of while it runs, such as one for each thing
    /// that it finds. Users read of them in the config as of those of the manifest, with their
    /// defaults. They take the place of those that the plugin has described this way before, and
    /// are forgotten when it stops. `about` has them as the manifest has settings, in tables
    /// `[about.<key>]`. What is checked and what `get_setting` gives stay as the manifest says, so
    /// `*` goes with them, and the plugin fills in their defaults itself.
    pub describe_settings: unsafe extern "C" fn(ctx: H, about: Str) -> HResult,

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
}

/// Runs once all declared dependencies are ready. May run again after the plugin was stopped.
pub type InitFn = unsafe extern "C" fn(user_data: *mut c_void, ctx: H) -> HResult;

/// What `srs_plugin_register` and `LoaderFn` get to register a plugin with.
#[repr(C)]
pub struct CRegistrar {
    pub struct_size: u32,
    pub abi_version: u32,
    pub opaque: *mut c_void,
    /// Registers a plugin: `manifest` says what it is, as TOML ([`crate::manifest`]), and `init`
    /// runs once all the services that it uses are there. A DLL of its own registers one, and
    /// says its name, its version and where its updates are in what it exports
    /// ([`crate::interface`]), not in the manifest.
    pub add_plugin: unsafe extern "C" fn(
        opaque: *mut c_void,
        manifest: Str,
        init: Option<InitFn>,
        init_data: *mut c_void,
    ) -> HResult,
}

/// Entrypoint exported by native plugin DLLs (`srs_plugin_register`).
pub type RegisterFn = unsafe extern "C" fn(reg: *mut CRegistrar) -> HResult;

/// `S_OK` if it registered a plugin in `reg`, `S_FALSE` if it does not know this kind of file.
/// `file` is a file in the plugins folder, as lines: its path, absolute and in UTF-8, and then
/// what it exports, if it is a DLL.
pub type LoaderFn =
    unsafe extern "C" fn(user_data: *mut c_void, file: Str, reg: *mut CRegistrar) -> HResult;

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
        let sizes =
            [size_of::<super::Api>(), size_of::<super::CCommand>(), size_of::<super::CRegistrar>()];
        assert_eq!((super::ABI_VERSION, sizes), (1, [400, 88, 24]));
    }
}
