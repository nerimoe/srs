/* srs plugin API, version 1.

   A plugin is a 64-bit DLL in the `srs_plugins` folder next to srs.exe. It says its name and its
   version before it includes this header, and exports one function, which registers it with
   what it says of itself, as TOML:

       #define SRS_PLUGIN_NAME "example"
       #define SRS_PLUGIN_VERSION "1.0.0"
       #include "srs_plugin.h"

       static const char manifest[] =
           "uses = ['nfc']\n"
           "[about.port]\n"
           "default = 5\n"
           "en = ['Port', 'The COM port of the reader.']\n"
           "ja = ['...', '...']\n"; // Any number of languages, in UTF-8

       SRS_EXPORT HRESULT srs_plugin_register(srs_registrar *reg)
       {
           return srs_register(reg, manifest, my_init, NULL);
       }

   The manifest says which services the plugin uses and provides, and what its settings are.
   `init` can only use those. If `init` returns anything but S_OK, what it registered is undone.

   There are several ways to take part, here for the card reader:

       srs_state_subscribe, srs_state_set, ...  use what the service `nfc` offers
       srs_on_command, srs_on_reply       answer commands of the game along with others: `mux.nfc`
       srs_claim_commands                 answer all of them alone: `frame.nfc`
       srs_claim_device                   be the hardware: the device `nfc` of the service `raw.nfc`

   Built-in plugins and external DLLs start in topological order (`provides -> uses`).
   At runtime, external plugins always outrank built-in plugins; among external plugins, later
   files in `srs_plugins` (alphabetical) take precedence.

   Threads: the game waits for `init`, command handlers and raw devices, so keep them short.
   Subscribers run on a thread of the plugin's own. All functions may be called from any thread.

   Stopping: plugins may be stopped, and `init` may run again later. What a plugin has registered is
   undone for it, but it has to end its threads and free its memory in srs_on_stop. Until these have
   run, everything srs handed out can be used. Afterwards it is harmless, but does nothing.

   srs only loads plugins made for the interface that it has. This header exports which one that
   is along with your plugin, so there is nothing to do but to rebuild it when srs says that it is
   for another.

   Names and payloads are listed in docs/plugins.md. */

#pragma once

#include <windows.h>

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define SRS_ABI_VERSION 1

/* State merge modes, for srs_add_state and in what srs_graph says of a state */
#define SRS_MERGE_HIGHEST 0
#define SRS_MERGE_OR      1
#define SRS_MERGE_MAX     2
#define SRS_MERGE_LATEST  3
#define SRS_MERGE_KEYED   4

/* Single-chain hook flow & outcome flags */
#define SRS_HOOK_CONTINUE 0
#define SRS_HOOK_STOP 1

#define SRS_HOOK_OUT_STOPPED 1
#define SRS_HOOK_OUT_MODIFIED 2

#define SRS_NOBODY UINT32_MAX /* No plugin has this ID */

/* Commands that every device has: the game has opened or closed it. There is nothing to answer. */
#define SRS_OP_OPEN  0xFFFFFF01u
#define SRS_OP_CLOSE 0xFFFFFF02u

/* Which kind of mirror answered, in a srs_mirror_event */
#define SRS_MIRROR_NONE             0
#define SRS_MIRROR_HID_READ         1
#define SRS_MIRROR_IOCTL            2
#define SRS_MIRROR_SERIAL_REQ_REPLY 3
#define SRS_MIRROR_SERIAL_STREAM    4
#define SRS_MIRROR_WRITE_BEHIND     5

/* What the hook of a device is run with, see srs_add_device: the first byte of the message. */
#define SRS_DEVICE_OPEN            11
#define SRS_DEVICE_CLOSE           12
#define SRS_DEVICE_WRITE           13
#define SRS_DEVICE_READ            14
#define SRS_DEVICE_IOCTL           15
#define SRS_DEVICE_WRITE_BEHIND    16
#define SRS_DEVICE_MIRROR_EVENT    17
#define SRS_DEVICE_MIRROR_OVERFLOW 18

/* First byte of a setting's value, and what kind of setting it is */
#define SRS_VALUE_ANY  0 /* Only for describing settings */
#define SRS_VALUE_BOOL 1 /* 1 byte */
#define SRS_VALUE_INT  2 /* 8 bytes, little endian */
#define SRS_VALUE_STR  3 /* UTF-8, not terminated */
#define SRS_VALUE_LIST 4 /* For each item: length (u32, little endian), value */

/* First byte of a card, matching SEGA eDetectCardType (see docs/plugins.md) */
#define SRS_CARD_MIFARE 0x10 /* uid_len[1], uid[uid_len], sector0[64] (blocks 0..=3) */
#define SRS_CARD_FELICA 0x20 /* IDm[8], optionally PMm[8] */

typedef struct srs_api srs_api;

typedef struct srs_ctx { const srs_api *api; } srs_ctx;
typedef struct srs_interface { const srs_api *api; } srs_interface;
typedef struct srs_exported { const srs_api *api; } srs_exported;
typedef struct srs_state { const srs_api *api; } srs_state;
typedef struct srs_subscription { const srs_api *api; } srs_subscription;
typedef struct srs_forward { const srs_api *api; } srs_forward;
typedef struct srs_hook { const srs_api *api; } srs_hook;
typedef struct srs_hook_ref { const srs_api *api; } srs_hook_ref;

/* One command. Framing, escaping and checksums are already handled. */
typedef struct srs_command srs_command;
struct srs_command {
    uint32_t struct_size;
    uint32_t opcode;     /* Device opcode (e.g. 0x42 on nfc, 0x100 for io4 poll, or IOCTL code) */
    uint32_t unit;       /* LED board index; 0 for everything else */
    uint32_t addr;       /* Where on the line the board is: 0x08 for the LED board of the card reader, 0 for most */
    uint32_t status;     /* Protocol status byte (serial) or Win32 error code (IOCTL), preset 0 */
    uint32_t reply;      /* Whether to send a reply. Preset to what the hardware does */
    uint32_t handled;    /* Whether it has been answered, see srs_answer */
    uint32_t holder;     /* ID of the plugin that is asked first or SRS_NOBODY, see srs_hold */
    uint32_t default_status; /* What status and reply are unless somebody says otherwise */
    uint32_t default_reply;
    uint32_t keep;       /* See srs_keep */
    uint32_t prebuild;   /* Nonzero during speculative mirror prebuild, see srs_command_is_prebuild */
    const uint8_t *data; /* Request payload */
    size_t len;
    uint8_t *out;        /* Reply payload, see srs_reply */
    size_t out_cap;
    size_t out_len;
};

/* What the game process answered from a mirror by itself, see srs_raw_device. Only valid during
   the call. */
typedef struct srs_mirror_event {
    uint32_t kind;        /* SRS_MIRROR_* */
    uint32_t code;        /* IOCTL code or 0 */
    int32_t write_behind; /* Nonzero for a write that the game side sent on by itself */
    const char *slot_name;
    const uint8_t *req;
    size_t req_len;
    const uint8_t *reply;
    size_t reply_len;
} srs_mirror_event;

/* Raw access to a device, below its command parser, for srs_claim_device: the messages of the
   device's hook as calls. Unused callbacks may be NULL. */
typedef struct srs_raw_device {
    void *user_data;
    HRESULT (*on_open)(void *user_data);
    void (*on_close)(void *user_data);
    /* Bytes the game wrote (io4: one OUT report) */
    HRESULT (*on_write)(void *user_data, const uint8_t *data, size_t len);
    /* Bytes for the game (io4: one IN report). Must not block; set *out_len to 0 if there is
       nothing yet and it will be called again. */
    HRESULT (*on_read)(void *user_data, uint8_t *out, size_t out_cap, size_t *out_len);
    /* Return S_FALSE for the usual behavior. */
    HRESULT (*on_ioctl)(void *user_data, uint32_t code, const uint8_t *data, size_t len,
                        uint8_t *out, size_t out_cap, size_t *out_len);
    /* What the game process answered from a mirror by itself, or wrote behind, told afterwards
       and on the plugin's own thread, as state updates are. So is on_mirror_overflow. */
    void (*on_mirror_event)(void *user_data, const srs_mirror_event *event);
    void (*on_mirror_overflow)(void *user_data, uint64_t delta, uint64_t total);
    /* A write that the game side has answered already; on_write if NULL. */
    HRESULT (*on_write_behind)(void *user_data, const uint8_t *data, size_t len);
} srs_raw_device;

typedef void (*srs_write_bytes_fn)(void *user_data, const uint8_t *data, size_t len);
/* `data` is only valid during the call (`NULL` = absent, non-NULL with `len == 0` = empty). */
typedef void (*srs_value_fn)(void *user_data, const uint8_t *data, size_t len);
typedef void (*srs_source_fn)(
        void *user_data, uint32_t plugin_id, const char *plugin_name, uint64_t conn,
        const char *label, uint64_t rev, uint64_t changed_rev, const uint8_t *data, size_t len);
/* `conn` is the connection that set or released, as in `srs_source_fn` and in the connections
   of `srs_graph`: one plugin may hold several with the same label. */
typedef void (*srs_state_update_fn)(
        void *user_data, uint32_t source_id, const char *source_name, uint64_t conn,
        const char *label, const uint8_t *data, size_t data_len, const uint8_t *value,
        size_t value_len, int32_t changed);
typedef int32_t (*srs_command_fn)(void *user_data, srs_command *cmd);
typedef int32_t (*srs_hook_fn)(void *user_data, const uint8_t *input, size_t input_len, srs_write_bytes_fn write_out, void *write_data);

/* Cleans up. Returns a failure if parts of the plugin are still running. */
typedef HRESULT (*srs_stop_fn)(void *user_data);

typedef HRESULT (*srs_init_fn)(void *user_data, srs_ctx *ctx);

/* The settings have changed. S_OK if the plugin has applied them, S_FALSE to start it again. */
typedef HRESULT (*srs_update_fn)(void *user_data);
/* The topology has changed, see srs_on_topology. */
typedef void (*srs_topology_fn)(void *user_data, uint64_t seq);

/* Optional destructor called once when a subscription ends (`srs_state_unsubscribe` or plugin stop). */
typedef void (*srs_drop_fn)(void *user_data);

/* What `srs_plugin_register` and a `srs_loader_fn` get to register a plugin with, see
   srs_register. */
typedef struct srs_registrar {
    uint32_t struct_size;
    uint32_t abi_version;
    void *opaque; /* For the function below */
    HRESULT (*add_plugin)(void *opaque, const char *manifest, srs_init_fn init, void *init_data);
} srs_registrar;

/* Return S_OK after registering a plugin in `reg`, or S_FALSE if you don't know this file.
   `file` is a file in the plugins folder, as lines: its path, absolute and in UTF-8, and then
   what it exports, if it is a DLL. Only valid during the call. */
typedef HRESULT (*srs_loader_fn)(void *user_data, const char *file, srs_registrar *reg);

/* Use the functions below instead of this table. */
struct srs_api {
    uint32_t struct_size;
    uint32_t abi_version;
    uint32_t srs_version;

    void (*log)(void *handle, const char *message); /* Any handle */
    const char *(*game_id)(srs_ctx *);
    const char *(*plugin_name)(srs_ctx *);
    uint32_t (*plugin_id)(srs_ctx *);

    srs_exported *(*open_service)(srs_ctx *, const char *name);
    HRESULT (*close_service)(srs_exported *);
    srs_interface *(*resolve_service)(srs_ctx *, const char *name);
    size_t (*service_provider)(srs_ctx *, const char *name, char *out, size_t cap);
    int32_t (*has_member)(srs_interface *, const char *name);

    srs_state *(*add_state)(srs_exported *, const char *name, uint32_t merge_mode);
    srs_state *(*open_state)(srs_interface *, const char *name, const char *label);
    void (*state_close)(srs_state *);
    uint64_t (*state_set)(srs_state *, const uint8_t *data, size_t len);
    void (*state_release)(srs_state *);
    int32_t (*state_value)(srs_state *, srs_value_fn, void *user_data);
    void (*state_sources)(srs_state *, srs_source_fn, void *user_data);
    srs_subscription *(*state_subscribe)(
            srs_state *, int32_t replay, srs_state_update_fn, void *user_data,
            srs_drop_fn drop_user_data);
    int32_t (*state_has_subscribers)(srs_state *);
    void (*state_unsubscribe)(srs_subscription *);
    HRESULT (*subscription_feeds)(srs_subscription *, srs_state *target);
    srs_forward *(*state_forward)(
            srs_state *, srs_state *target, const uint8_t *payload, size_t len);
    void (*state_unforward)(srs_forward *);

    HRESULT (*add_ref)(
            srs_exported *, const char *name, void *target_service, const char *target_member,
            const char *transform, const uint8_t *descriptor, size_t descriptor_len);
    HRESULT (*set_descriptor)(
            srs_exported *, const char *name, const uint8_t *descriptor, size_t descriptor_len);

    srs_hook *(*add_hook)(srs_exported *, const char *name);
    srs_hook *(*add_exclusive_hook)(srs_exported *, const char *name);
    srs_hook_ref *(*get_hook)(srs_interface *, const char *name);
    HRESULT (*hook_attach)(srs_hook_ref *, srs_hook_fn, void *user_data);
    int32_t (*hook_is_empty)(srs_hook_ref *);
    size_t (*hook_count)(srs_hook_ref *);
    uint64_t (*hook_rev)(srs_hook_ref *);
    int32_t (*hook_run)(
            srs_hook *, uint32_t first, const uint8_t *input, size_t input_len,
            uint32_t *out_provider, srs_write_bytes_fn write_out, void *write_data);
    uint32_t (*hook_detach_stuck)(srs_hook *, uint32_t min_age_ms);

    void (*hook_detach)(srs_hook_ref *);

    srs_hook *(*add_device)(srs_exported *, const char *id, const char *spec);
    HRESULT (*hook_mirror)(srs_hook_ref *, const char *name, const char *spec, srs_state *state);

    HRESULT (*add_loader)(srs_ctx *, srs_loader_fn, void *user_data);
    HRESULT (*on_stop)(void *handle, srs_stop_fn, void *user_data); /* Any handle */
    int32_t (*is_stopping)(void *handle);                     /* Any handle */
    HRESULT (*when)(
            srs_ctx *, const char *const *services, size_t count, srs_init_fn init, void *user_data);

    int32_t (*get_setting)(
            srs_ctx *, const char *key, srs_write_bytes_fn write_out, void *write_data);
    void (*setting_keys)(srs_ctx *, srs_write_bytes_fn write_out, void *write_data);
    HRESULT (*on_update)(srs_ctx *, srs_update_fn, void *user_data);
    int32_t (*wait_for_changes)(srs_ctx *, uint32_t timeout_ms);

    void (*graph)(srs_ctx *, const char *what, srs_write_bytes_fn write_out, void *write_data);
    HRESULT (*on_topology)(srs_ctx *, srs_topology_fn, void *user_data);

    HRESULT (*describe_settings)(srs_ctx *, const char *about);
    HRESULT (*unused_settings)(srs_ctx *, const char *const *aside, size_t aside_count,
                               const char *const *dropped, size_t dropped_count);
};

/* ---- Basics ---- */

static inline void srs_log(srs_ctx *ctx, const char *message)
{
    ctx->api->log(ctx, message);
}

/* Version of srs, to work around its bugs: srs_version(ctx) >= SRS_VERSION(0, 3, 0)
   To find out whether a feature exists, just try to use it. */
#define SRS_VERSION(major, minor, patch) \
    ((uint32_t) (major) << 24 | (uint32_t) (minor) << 16 | (uint32_t) (patch))

static inline uint32_t srs_version(srs_ctx *ctx)
{
    return ctx->api->srs_version;
}

/* Unique ID of this plugin in startup order. */
static inline uint32_t srs_plugin_id(srs_ctx *ctx)
{
    return ctx->api->plugin_id(ctx);
}

/* `platform.game_id` from the config, e.g. "SDEZ" */
static inline const char *srs_game_id(srs_ctx *ctx)
{
    return ctx->api->game_id(ctx);
}

/* Runs `callback` when the plugin stops, once nothing calls into it any more. The last one added
   runs first. End your threads here, and wait for them. */
static inline HRESULT srs_on_stop(srs_ctx *ctx, srs_stop_fn callback, void *user_data)
{
    return ctx->api->on_stop(ctx, callback, user_data);
}

/* Whether it is time for threads to end. */
static inline int srs_is_stopping(srs_ctx *ctx)
{
    return ctx->api->is_stopping(ctx) != 0;
}

/* Runs `init` whenever all `services` are there, for services the plugin can do without. `init` gets
   a ctx of its own. What it registers through that is undone when one of the services goes away. */
static inline HRESULT srs_when(
        srs_ctx *ctx, const char *const *services, size_t count, srs_init_fn init, void *user_data)
{
    return ctx->api->when(ctx, services, count, init, user_data);
}

/* This plugin's registered name. */
static inline const char *srs_plugin_name(srs_ctx *ctx)
{
    return ctx->api->plugin_name(ctx);
}

/* ---- Use what another plugin offers ---- */

/* Whether the service has a state or hook of that name. */
static inline int srs_has_member(srs_interface *from, const char *name)
{
    return from->api->has_member(from, name) != 0;
}

/* This plugin's own handle on a state: connected on first write and kept until the plugin stops
   (srs_state_close does nothing to it). NULL if missing. */
static inline srs_state *srs_get_state(srs_interface *from, const char *name)
{
    return from->api->open_state(from, name, "");
}

/* Opens a separate labelled state connection (empty label returns srs_get_state's handle).
   Close it with srs_state_close when done. */
static inline srs_state *srs_open_state(
        srs_interface *from, const char *name, const char *label)
{
    return from->api->open_state(from, name, label);
}

/* Closes a labelled state connection, removing its source and connection registration. */
static inline void srs_state_close(srs_state *state)
{
    state->api->state_close(state);
}

/* Sets this connection's source, recomputes `value`, and queues subscriber updates asynchronously. */
static inline uint64_t srs_state_set(srs_state *state, const void *data, size_t len)
{
    return state->api->state_set(state, (const uint8_t *) data, len);
}

/* Withdraws this connection's source while keeping the handle open. */
static inline void srs_state_release(srs_state *state)
{
    state->api->state_release(state);
}

/* Invokes `callback` with the synchronously merged state value (`NULL` if absent). */
static inline int srs_state_value(srs_state *state, srs_value_fn callback, void *user_data)
{
    return state->api->state_value(state, callback, user_data) != 0;
}

/* Calls back with every active source on `state`, highest priority first. */
static inline void srs_state_sources(srs_state *state, srs_source_fn callback, void *user_data)
{
    state->api->state_sources(state, callback, user_data);
}

/* Subscribes to asynchronous updates on `state` (`replay != 0` first replays existing sources).
   `drop_user_data` (optional, may be NULL) is called once when the subscription ends
   (`srs_state_unsubscribe` or plugin stop), after no callback can still run. */
static inline srs_subscription *srs_state_subscribe(
        srs_state *state, int replay, srs_state_update_fn callback, void *user_data,
        srs_drop_fn drop_user_data)
{
    return state->api->state_subscribe(
            state, replay != 0, callback, user_data, drop_user_data);
}

static inline int srs_state_has_subscribers(srs_state *state)
{
    return state->api->state_has_subscribers(state) != 0;
}

/* Stops and frees a state subscription created by `srs_state_subscribe`. Safe to call from
   inside the callback itself (`drop_user_data` runs once the callback returns). */
static inline void srs_state_unsubscribe(srs_subscription *sub)
{
    if (sub) {
        sub->api->state_unsubscribe(sub);
    }
}

/* Declares that the callback of `sub` may set `target`, one of the plugin's own state handles.
   Answers that the game side mirrors from `target` then count as being rebuilt from the moment the
   subscription gets an update until the callback has returned, so the game waits a moment for them
   instead of reading the old ones. */
static inline HRESULT srs_subscription_feeds(srs_subscription *sub, srs_state *target)
{
    return sub->api->subscription_feeds(sub, target);
}

/* Every change of `state` (a set, or a source going away) writes `payload` to `target`, one of the
   plugin's own state handles, synchronously and by srs itself: like subscribing and setting
   `target` in the callback, without waiting for a thread. Meant for signals, such as asking a
   multiplexer to rebuild its answers. Ends with `srs_state_unforward` or when the plugin stops. */
static inline srs_forward *srs_state_forward(
        srs_state *state, srs_state *target, const uint8_t *payload, size_t len)
{
    return state->api->state_forward(state, target, payload, len);
}

static inline void srs_state_unforward(srs_forward *forward)
{
    if (forward) {
        forward->api->state_unforward(forward);
    }
}

/* ---- Offer something to other plugins ---- */

/* Adds a state member with an explicit `SRS_MERGE_*` mode. */
static inline srs_state *srs_add_state(
        srs_exported *exported, const char *name, uint32_t merge_mode)
{
    return exported->api->add_state(exported, name, merge_mode);
}

/* Exports a reference onto `target_service.target_member`: a state whose storage and subscribers
   are those of the target. `transform` says how srs turns its values into those of the target, and
   back, in a line: NULL or "identity" for as they are; "bits <src_len> <dst_len> <src>:<dst> ..."
   to move single bits between masks of so many bytes; "int <offset>", with " invert" after it,
   for a signed 16-bit number turned into an unsigned one. `descriptor` is a control descriptor,
   NULL for none. */
static inline HRESULT srs_add_ref(
        srs_exported *exported,
        const char *name,
        void *target_service,
        const char *target_member,
        const char *transform,
        const void *descriptor,
        size_t descriptor_len)
{
    return exported->api->add_ref(
            exported, name, target_service, target_member, transform,
            (const uint8_t *) descriptor, descriptor_len);
}

static inline HRESULT srs_set_descriptor(
        srs_exported *exported, const char *name, const void *descriptor, size_t descriptor_len)
{
    return exported->api->set_descriptor(
            exported, name, (const uint8_t *) descriptor, descriptor_len);
}

/* Writes who has to do with whom on the bus, as lines of fields that tabs separate. `what` says
   which lines:

       "services"       name, ID of the provider, its name
       "members"        service, name, "state" or "hook", merge mode of a state (SRS_MERGE_*), then
                        for a reference the service and the member that it is of and its transform
                        as srs_add_ref takes it, then the descriptor in hex.
                        "members <service>" for those of one service
       "connections"    ID, ID of the plugin, its name, the service and the member through which it
                        is connected, its label
       "listeners"      ID of the plugin, its name, service, member: the subscribers of states and
                        the handlers of hooks

   In a field "\\", "\t" and "\n" stand for a backslash, a tab and a line break. Later versions
   may add fields at the end of a line. `write_out` is called once, with all of it. */
static inline void srs_graph(
        srs_ctx *ctx, const char *what, srs_write_bytes_fn write_out, void *write_data)
{
    ctx->api->graph(ctx, what, write_out, write_data);
}

/* Describes settings that the plugin only knows of while it runs, such as one for each thing that
   it finds: `about` has them as the manifest has settings, in tables `[about.<key>]`. Users read
   of them in the config as of those of the manifest, with their defaults. They take the place of
   those described this way before, and are forgotten when the plugin stops. What is checked and
   what the plugin gets as its settings stay as the manifest says, so have "*" there to go with
   them and fill in their defaults yourself. */
static inline HRESULT srs_describe_settings(srs_ctx *ctx, const char *about)
{
    return ctx->api->describe_settings(ctx, about);
}

/* Says which settings of the plugin's section, of those that are set, are nothing to it: with "*"
   in the manifest, srs takes every key there as one that the plugin uses, so the plugin sees to what
   they are itself. Those of `aside` are turned off in the config, where they stay until the plugin
   describes them by name (srs_describe_settings); those of `dropped` are removed from it. Both
   take the place of those said before, and are forgotten when the plugin stops. */
static inline HRESULT srs_unused_settings(srs_ctx *ctx, const char *const *aside, size_t aside_count,
                                          const char *const *dropped, size_t dropped_count)
{
    return ctx->api->unused_settings(ctx, aside, aside_count, dropped, dropped_count);
}

/* Runs `callback` whenever what srs_graph gives has changed, with a sequence number that grows.
   Several changes at once may be told as one. */
static inline HRESULT srs_on_topology(srs_ctx *ctx, srs_topology_fn callback, void *user_data)
{
    return ctx->api->on_topology(ctx, callback, user_data);
}

/* Teaches srs to load another kind of plugin, such as scripts. The callback is asked about every
   file in the plugins folder that is not a plugin itself. Call this in init. */
static inline HRESULT srs_add_loader(srs_ctx *ctx, srs_loader_fn callback, void *user_data)
{
    return ctx->api->add_loader(ctx, callback, user_data);
}

/* ---- Be the hardware ---- */

/* A device of the cabinet is a hook that only one plugin can have, in the service `raw.<kind>` of
   its kind: `nfc` of `raw.nfc`, the light boards `led_1p` and `led_2p` of `raw.led15070`. The
   state `devices` of that service lists them, one per line as in `declare` of the service
   `devices`. NULL if the service has no such device. Have `raw.<kind>` in `uses` of the manifest,
   or wait for it with srs_when. */
static inline srs_hook_ref *srs_device(srs_interface *raw, const char *id)
{
    return raw->api->get_hook(raw, id);
}

/* Makes `id` a device of the service `svc`, which only whoever says what the cabinet has does:
   the built-in `devices` for what plugins declare in its state `declare`. `spec` says how the game
   reaches it, as TOML: `kind = "virtual"`; `kind = "serial"` with `port` and `baud`; `kind = "hid"`
   with `path`, `report_len` and `period_us`; `kind = "ioctl"` with `path`. srs runs the hook with
   each message of the game and gives the game what the handler writes back. The first byte of a
   message says what it is:

       SRS_DEVICE_OPEN                                      HRESULT (4 bytes LE)
       SRS_DEVICE_CLOSE                                     one byte, 0
       SRS_DEVICE_WRITE, SRS_DEVICE_WRITE_BEHIND, the bytes HRESULT
       SRS_DEVICE_READ, how many at most (u32 LE)           HRESULT, the bytes; must not block
       SRS_DEVICE_IOCTL, code, room for the answer          HRESULT, the output; S_FALSE for the
           (u32 LE each), the input                         usual handling
       SRS_DEVICE_MIRROR_EVENT, SRS_DEVICE_MIRROR_OVERFLOW  none, see srs_serve_device

   A handler that writes nothing back has nothing to say: the game gets S_OK and no bytes, and
   the usual handling for an IOCTL. srs_claim_device attaches a handler that turns the messages
   into the calls of a srs_raw_device. */
static inline srs_hook *srs_add_device(srs_exported *svc, const char *id, const char *spec)
{
    return svc->api->add_device(svc, id, spec);
}

/* ---- Commands ----

   The bytes of a device become commands in the service frame.<device>, and mux.<device> hands these to
   any number of plugins. A command travels as the address of a srs_command in the payload of a hook. */

/* Called with every command. Plugins are asked one after the other, external ones before built-in ones:

   SRS_HOOK_STOP      that is the answer, even if there is no more to it.
   SRS_HOOK_CONTINUE  after srs_answer, srs_reply and the like: that is the answer unless somebody
                      behind you has another one. Otherwise: not yours. */
typedef struct srs_command_handler {
    srs_command_fn callback;
    void *user_data;
} srs_command_handler;

static inline srs_command *srs_command_of(const uint8_t *input, size_t len)
{
    srs_command *cmd = NULL;

    if (len == sizeof(cmd)) {
        memcpy(&cmd, input, sizeof(cmd));
    }

    return cmd;
}

static inline int32_t srs_call_command_handler(
        void *user_data, const uint8_t *input, size_t len, srs_write_bytes_fn write, void *write_data)
{
    const srs_command_handler *handler = (const srs_command_handler *) user_data;
    srs_command *cmd = srs_command_of(input, len);
    uint32_t status, reply, handled, keep;
    size_t out_len;
    int32_t flow;

    (void) write;
    (void) write_data;

    if (cmd == NULL) {
        return SRS_HOOK_CONTINUE;
    }

    /* Somebody before us may have an answer, which stays unless we have one. */
    status = cmd->status;
    reply = cmd->reply;
    out_len = cmd->out_len;
    handled = cmd->handled;
    keep = cmd->keep;
    cmd->status = cmd->default_status;
    cmd->reply = cmd->default_reply;
    cmd->out_len = 0;
    cmd->handled = 0;
    cmd->keep = 0;
    flow = handler->callback(handler->user_data, cmd);

    if (flow == SRS_HOOK_STOP) {
        cmd->handled = 1;
    } else if (!cmd->handled) {
        cmd->status = status;
        cmd->reply = reply;
        cmd->out_len = out_len;
        cmd->handled = handled;
        cmd->keep = keep;
    }

    return flow;
}

static inline int32_t srs_call_reply_handler(
        void *user_data, const uint8_t *input, size_t len, srs_write_bytes_fn write, void *write_data)
{
    const srs_command_handler *handler = (const srs_command_handler *) user_data;
    srs_command *cmd = srs_command_of(input, len);

    (void) write;
    (void) write_data;

    return cmd != NULL ? handler->callback(handler->user_data, cmd) : SRS_HOOK_CONTINUE;
}

static inline HRESULT srs_free_command_handler(void *user_data)
{
    free(user_data);

    return S_OK;
}

static inline HRESULT srs_attach_command_handler(
        srs_interface *from, const char *name, srs_hook_fn call, srs_command_fn callback,
        void *user_data)
{
    srs_hook_ref *hook = from->api->get_hook(from, name);
    srs_command_handler *handler;

    if (hook == NULL) {
        return E_INVALIDARG;
    }

    handler = (srs_command_handler *) malloc(sizeof(*handler));

    if (handler == NULL) {
        return E_OUTOFMEMORY;
    }

    handler->callback = callback;
    handler->user_data = user_data;
    from->api->on_stop(from, srs_free_command_handler, handler);

    return hook->api->hook_attach(hook, call, handler);
}

/* Takes part in answering commands. `mux` is a service such as mux.nfc.
   Handlers run synchronously on the multiplexer's thread: keep them fast (slow ones are logged by
   name, and anything still running after 1.5 s is disabled until the plugin restarts). */
static inline HRESULT srs_on_command(srs_interface *mux, srs_command_fn callback, void *user_data)
{
    return srs_attach_command_handler(
            mux, "command", srs_call_command_handler, callback, user_data);
}

/* Changes replies once they are complete. The changes stay, whatever is returned.
   Runs synchronously like srs_on_command; keep it fast. */
static inline HRESULT srs_on_reply(srs_interface *mux, srs_command_fn callback, void *user_data)
{
    return srs_attach_command_handler(mux, "reply", srs_call_reply_handler, callback, user_data);
}

/* Answers all commands alone. `frame` is a service such as frame.nfc. Its multiplexer stops along with
   all plugins that depend on it. */
static inline HRESULT srs_claim_commands(
        srs_interface *frame, srs_command_fn callback, void *user_data)
{
    return srs_attach_command_handler(
            frame, "commands", srs_call_command_handler, callback, user_data);
}

/* From now on you are asked first, for this unit: when a command starts something that only you can go
   on with. Ends with srs_release, when somebody else does the same, and when the device is opened or
   closed. */
static inline void srs_hold(srs_ctx *ctx, srs_command *cmd)
{
    cmd->holder = ctx->api->plugin_id(ctx);
}

static inline int srs_is_held(srs_ctx *ctx, const srs_command *cmd)
{
    return cmd->holder == ctx->api->plugin_id(ctx);
}

static inline void srs_release(srs_ctx *ctx, srs_command *cmd)
{
    if (srs_is_held(ctx, cmd)) {
        cmd->holder = SRS_NOBODY;
    }
}

/* This answer is also what the game gets while nobody is there to give one, e.g. because you have stopped,
   until you give another one to the same command. Meant for what a device says that has nothing to do:
   games don't forgive it if a device is gone for a while. */
static inline void srs_keep(srs_command *cmd)
{
    cmd->keep = 1;
}

/* Nonzero during speculative mirror prebuild rather than a live game request. */
static inline int srs_command_is_prebuild(const srs_command *cmd)
{
    return cmd->prebuild != 0;
}

/* Answers the command, if there is nothing else to say. */
static inline void srs_answer(srs_command *cmd)
{
    cmd->handled = 1;
}

/* Sets the protocol status byte (serial) or Win32 error code (IOCTL). */
static inline void srs_set_status(srs_command *cmd, uint32_t status)
{
    cmd->handled = 1;
    cmd->status = status;
}

/* Controls whether a reply is sent at all. */
static inline void srs_set_reply(srs_command *cmd, int reply)
{
    cmd->handled = 1;
    cmd->reply = reply != 0;
}

/* Appends to the reply. What does not fit is cut off. */
static inline void srs_reply(srs_command *cmd, const void *data, size_t len)
{
    size_t room = cmd->out_cap - cmd->out_len;

    cmd->handled = 1;
    if (len > room) {
        len = room;
    }

    if (len > 0) {
        memcpy(cmd->out + cmd->out_len, data, len);
        cmd->out_len += len;
    }
}

/* ---- Registration & Global Services ---- */

/* Registers the plugin, in `srs_plugin_register`: `manifest` says what it is, and `init` runs once
   all the services that it uses are there, and again if the plugin is started again after it was
   stopped. The manifest is TOML. All of it may be left out:

       min_srs = "0.5.0"          # the first version of srs that it runs with
       games = ["SDEZ"]           # the games that it is for, any without it
       provides = ["example"]     # services that it opens with srs_open_service
       uses = ["nfc"]             # services that it resolves with srs_resolve_service
       resident = true            # it cannot be stopped before srs ends, as it cannot start
                                  # over; it cannot use services except in srs_when
       game_files = ["..."]       # for the plugin of a game: what the game looks like on disk,
                                  # see "Games" in docs/plugins.md

       [category]                 # what it is for, in a word: lists of plugins show those of a
       order = 300                # category together, the categories by their order. Those of srs:
       en = "Lights"              # 100 Input, 200 Card readers, 300 Lights, 400 Network,
       zh = "灯光"                # 500 Cabinet, 600 Game, 700 srs

       [about]                    # what the plugin is called and what it does, by language
       en = ["Example", "What it does."]

       [about.port]               # a setting `port` in the plugin's section of srs.toml. The user
       default = 5                # is told about any others there
       min = 1                    # for numbers
       max = 16
       level = "advanced"         # written with a warning not to change it without knowing why;
                                  # "hidden" for one that is not written to the config
       secret = true              # a token, a password or the like: nobody is told what it is
       en = ["Port", "The COM port of the reader."]

       [about.token]              # a setting without a default says what it is: "bool", "int",
       type = "string"            # "string", "list", or "any"

   A key may have dots, for a section in the plugin's own, such as "keyboard.test", whose table
   `[about.keyboard]` has the texts of that section; "*" stands for any key, and "urls.*" for any
   of the section "urls": srs gives those to the plugin as they are, which sees to what they are
   itself. Say in the texts what the user has, wants and gets to see, rather than how it works.
   Text in single quotes is as it is, so there is nothing to escape in C; in double quotes, `\n`
   is a line break, for a description of several lines. srs says in its log what it does not know
   of a manifest and leaves it out: a plugin that needs srs to know it says so with `min_srs`.

   The name of the plugin, its version and the URL of its update manifest (see "Updates" in
   docs/plugins.md) are SRS_PLUGIN_NAME, SRS_PLUGIN_VERSION and SRS_PLUGIN_UPDATE_URL, defined
   before this header is included, and not in the manifest. A loader (srs_add_loader) registers
   the plugins that it makes of other files the same way, with `name`, `version` and `update_url`
   in the manifest. */
static inline HRESULT srs_register(
        srs_registrar *reg, const char *manifest, srs_init_fn init, void *init_data)
{
    if (reg == NULL || reg->abi_version != SRS_ABI_VERSION) {
        return E_NOTIMPL;
    }

    return reg->add_plugin(reg->opaque, manifest, init, init_data);
}

/* Opens a service that the plugin has in `provides` of its manifest. One declared with a
   name that ends in ".*", such as "raw.*", stands for any service of that beginning: the plugin
   opens those that it has while it runs, at any time. */
static inline srs_exported *srs_open_service(srs_ctx *ctx, const char *name)
{
    return ctx->api->open_service(ctx, name);
}

/* Takes back a service that was opened under a name declared with ".*", while the plugin goes on.
   Whoever uses it stops, as when the plugin that provides a service stops. */
static inline HRESULT srs_close_service(srs_exported *exported)
{
    return exported->api->close_service(exported);
}

static inline srs_interface *srs_resolve_service(srs_ctx *ctx, const char *name)
{
    return ctx->api->resolve_service(ctx, name);
}

static inline srs_hook *srs_add_hook(srs_exported *exported, const char *name)
{
    return exported->api->add_hook(exported, name);
}

/* Same, but it belongs to the first handler alone. A plugin that only has others in front of it stops
   until it gets its turn. */
static inline srs_hook *srs_add_exclusive_hook(srs_exported *exported, const char *name)
{
    return exported->api->add_exclusive_hook(exported, name);
}

/* Consumer view of an owned hook, for attaching handlers or checking whether any are attached. */
static inline srs_hook_ref *srs_hook_ref_of(srs_hook *hook)
{
    return (srs_hook_ref *) hook;
}

static inline srs_hook_ref *srs_get_hook(srs_interface *from, const char *name)
{
    return from->api->get_hook(from, name);
}

static inline HRESULT srs_hook_attach(srs_hook_ref *hook, srs_hook_fn callback, void *user_data)
{
    return hook->api->hook_attach(hook, callback, user_data);
}

static inline int srs_hook_is_empty(srs_hook_ref *hook)
{
    return hook->api->hook_is_empty(hook) != 0;
}

static inline size_t srs_hook_count(srs_hook_ref *hook)
{
    return hook->api->hook_count(hook);
}

/* Runs all handlers on `input`. Returns SRS_HOOK_OUT_* flags. If there are any, `write_out` is
   called with the result before this returns. `provider` gets the ID of the plugin that returned
   SRS_HOOK_STOP, and may be NULL. */
static inline int32_t srs_hook_run(
        srs_hook *hook, const void *input, size_t len, uint32_t *provider,
        srs_write_bytes_fn write_out, void *write_data)
{
    return hook->api->hook_run(
            hook, SRS_NOBODY, (const uint8_t *) input, len, provider, write_out, write_data);
}

/* Same as srs_hook_run, but the handlers of the plugin with the ID `first` come before all others. */
static inline int32_t srs_hook_run_from(
        srs_hook *hook, uint32_t first, const void *input, size_t len, uint32_t *provider,
        srs_write_bytes_fn write_out, void *write_data)
{
    return hook->api->hook_run(
            hook, first, (const uint8_t *) input, len, provider, write_out, write_data);
}

/* If a handler on `hook` has been running for at least `min_age_ms`, detaches and quarantines its
   plugin and returns its ID (`SRS_NOBODY` if none). */
static inline uint32_t srs_hook_detach_stuck(srs_hook *hook, uint32_t min_age_ms)
{
    return hook->api->hook_detach_stuck(hook, min_age_ms);
}

/* If plugins are starting or stopping right now, waits until that is done and returns nonzero. For those
   that offer a service and find nobody to turn to. */
static inline int srs_wait_for_changes(srs_ctx *ctx, uint32_t timeout_ms)
{
    return ctx->api->wait_for_changes(ctx, timeout_ms) != 0;
}

/* Name of the plugin that provides a service. Returns its length, or 0 if there is none. */
static inline size_t srs_service_provider(
        srs_ctx *ctx, const char *service, char *out, size_t cap)
{
    return ctx->api->service_provider(ctx, service, out, cap);
}

/* ---- Settings ---- */

/* Keys are relative to the plugin's section, e.g. "keyboard.test". If a setting is not set or not
   usable, these return the default it was described with, or else `fallback`. */

typedef struct srs_value_ {
    uint8_t *data;
    size_t cap;
    size_t len;
} srs_value_;

static inline void srs_value_store_(void *user_data, const uint8_t *data, size_t len)
{
    srs_value_ *value = (srs_value_ *) user_data;

    value->len = len;
    memcpy(value->data, data, len < value->cap ? len : value->cap);
}

/* Length of the encoded value, or 0. Only `cap` bytes of it are stored. */
static inline size_t srs_get_setting_(srs_ctx *ctx, const char *key, uint8_t *data, size_t cap)
{
    srs_value_ value = { data, cap, 0 };

    return ctx->api->get_setting(ctx, key, srs_value_store_, &value) != 0 ? value.len : 0;
}

static inline int srs_setting_bool(srs_ctx *ctx, const char *key, int fallback)
{
    uint8_t data[2];

    if (srs_get_setting_(ctx, key, data, sizeof(data)) != 2 || data[0] != SRS_VALUE_BOOL) {
        return fallback;
    }

    return data[1] != 0;
}

static inline int64_t srs_setting_int(srs_ctx *ctx, const char *key, int64_t fallback)
{
    uint8_t data[9];
    int64_t value;

    if (srs_get_setting_(ctx, key, data, sizeof(data)) != 9 || data[0] != SRS_VALUE_INT) {
        return fallback;
    }

    memcpy(&value, data + 1, sizeof(value));

    return value;
}

/* Stores a terminated string. `cap` must be at least 1; what does not fit is cut off. */
static inline void srs_setting_string(
        srs_ctx *ctx, const char *key, const char *fallback, char *out, size_t cap)
{
    /* The terminator takes the place of the first byte. */
    size_t len = srs_get_setting_(ctx, key, (uint8_t *) out, cap);

    if (len > 0 && out[0] == SRS_VALUE_STR) {
        len = (len < cap ? len : cap) - 1;
        memmove(out, out + 1, len);
    } else {
        len = strlen(fallback);
        len = len < cap ? len : cap - 1;
        memcpy(out, fallback, len);
    }

    out[len] = '\0';
}

/* Runs `callback` when the plugin's settings have changed. Without it, the plugin starts again. */
static inline HRESULT srs_on_update(srs_ctx *ctx, srs_update_fn callback, void *user_data)
{
    return ctx->api->on_update(ctx, callback, user_data);
}

static inline uint32_t srs_le32(const uint8_t *p)
{
    return (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24;
}

static inline uint64_t srs_le64(const uint8_t *p)
{
    return (uint64_t)srs_le32(p) | (uint64_t)srs_le32(p + 4) << 32;
}

/* A handler for the hook of a device that turns its messages into the calls of the
   srs_raw_device that `user_data` points to, see srs_add_device. */
static inline int32_t srs_serve_device(
        void *user_data, const uint8_t *in, size_t len, srs_write_bytes_fn write_out,
        void *write_data)
{
    const srs_raw_device *raw = (const srs_raw_device *)user_data;
    void *ud = raw->user_data;
    uint8_t head[4];
    HRESULT hr = S_OK;

    if (len == 0) {
        return SRS_HOOK_STOP;
    }
    switch (in[0]) {
    case SRS_DEVICE_OPEN:
        hr = raw->on_open ? raw->on_open(ud) : S_OK;
        break;
    case SRS_DEVICE_CLOSE:
        if (raw->on_close) {
            raw->on_close(ud);
        }
        head[0] = 0;
        write_out(write_data, head, 1);
        return SRS_HOOK_STOP;
    case SRS_DEVICE_WRITE:
        hr = raw->on_write ? raw->on_write(ud, in + 1, len - 1) : S_OK;
        break;
    case SRS_DEVICE_WRITE_BEHIND:
        if (raw->on_write_behind) {
            hr = raw->on_write_behind(ud, in + 1, len - 1);
        } else {
            hr = raw->on_write ? raw->on_write(ud, in + 1, len - 1) : S_OK;
        }
        break;
    case SRS_DEVICE_READ:
    case SRS_DEVICE_IOCTL: {
        /* The HRESULT, then the bytes */
        int ioctl = in[0] == SRS_DEVICE_IOCTL;
        size_t at = ioctl ? 5 : 1;
        uint8_t fixed[4 + 512];
        uint8_t *out = fixed;
        size_t cap, n = 0;

        if (len < at + 4) {
            return SRS_HOOK_STOP;
        }
        cap = srs_le32(in + at);
        if (cap > sizeof(fixed) - 4) {
            out = (uint8_t *)malloc(4 + cap);
            if (!out) {
                return SRS_HOOK_STOP;
            }
        }
        if (ioctl) {
            hr = raw->on_ioctl
                    ? raw->on_ioctl(ud, srs_le32(in + 1), in + 9, len - 9, out + 4, cap, &n)
                    : S_FALSE;
        } else {
            hr = raw->on_read ? raw->on_read(ud, out + 4, cap, &n) : S_OK;
        }
        if (hr < 0 || (ioctl && hr == S_FALSE)) {
            n = 0;
        } else {
            hr = S_OK;
        }
        memcpy(out, &hr, 4);
        write_out(write_data, out, 4 + (n < cap ? n : cap));
        if (out != fixed) {
            free(out);
        }
        return SRS_HOOK_STOP;
    }
    case SRS_DEVICE_MIRROR_EVENT: {
        /* Kind, write behind and slot (a byte each), the code, then the name of the mirror, the
           request and its answer, each after its length (a byte, and u16 LE for the others). */
        srs_mirror_event event;
        char name[256];
        const uint8_t *p = in + 1;
        const uint8_t *end = in + len;
        size_t name_len;

        if (!raw->on_mirror_event || len < 9 || (size_t)(end - (p + 8)) < p[7]) {
            return SRS_HOOK_STOP;
        }
        event.kind = p[0];
        event.write_behind = p[1];
        event.code = srs_le32(p + 3);
        name_len = p[7];
        memcpy(name, p + 8, name_len);
        name[name_len] = 0;
        event.slot_name = name;
        p += 8 + name_len;
        if (end - p < 2 || (size_t)(end - (p + 2)) < (size_t)(p[0] | p[1] << 8)) {
            return SRS_HOOK_STOP;
        }
        event.req_len = (size_t)(p[0] | p[1] << 8);
        event.req = p + 2;
        p += 2 + event.req_len;
        if (end - p < 2 || (size_t)(end - (p + 2)) < (size_t)(p[0] | p[1] << 8)) {
            return SRS_HOOK_STOP;
        }
        event.reply_len = (size_t)(p[0] | p[1] << 8);
        event.reply = p + 2;
        raw->on_mirror_event(ud, &event);
        return SRS_HOOK_STOP;
    }
    case SRS_DEVICE_MIRROR_OVERFLOW:
        if (raw->on_mirror_overflow && len >= 17) {
            raw->on_mirror_overflow(ud, srs_le64(in + 1), srs_le64(in + 9));
        }
        return SRS_HOOK_STOP;
    default:
        hr = E_FAIL;
        break;
    }
    memcpy(head, &hr, 4);
    write_out(write_data, head, 4);
    return SRS_HOOK_STOP;
}

/* Replaces a device, command parser included: `device` is from srs_device, and `raw` has to stay
   as it is until the plugin stops. Of several plugins, the one loaded last gets the device. Games
   don't forgive a device that does not answer within 2 seconds, so do this once you can. */
static inline HRESULT srs_claim_device(srs_hook_ref *device, const srs_raw_device *raw)
{
    return device->api->hook_attach(device, srs_serve_device, (void *)raw);
}

/* Takes the handlers of the plugin off a hook again, while the plugin goes on. */
static inline void srs_hook_detach(srs_hook_ref *hook)
{
    hook->api->hook_detach(hook);
}

/* Gives a device back to whoever else wants it, such as the built-in emulation. */
static inline void srs_release_device(srs_hook_ref *device)
{
    srs_hook_detach(device);
}

/* Mirrors (`state != NULL`) or clears (`state == NULL`) a response state on a device: the game
   side answers requests that match `spec` from it by itself, while the plugin is the one that
   has the device. `spec` is TOML:

       kind = "serial_req_reply"   # hid_read, ioctl, serial_req_reply, serial_stream, write_behind
       code = 0                    # of an IOCTL, or the period of a stream in microseconds
       exact_len = 0               # how long a request is, 0 for any
       key = [0x30]                # what a request starts with after its frame
       mask = [0xff]               # which bits of `key` count, all without it
       patches = [1, 2, 1]         # bytes copied from the request into the answer: from, to, how many

       [framing]                   # how requests and answers are wrapped, raw without it
       mode = "delimited"
       sync = 0xe0
       escape = "add"              # none, add, sub, xor
       esc = 0xd0
       esc_arg = 1
       include_sync = true
       len_offset = 0
       len_bias = 0
       min_body_len = 0
       checksum = "sum"            # none, sum, neg_sum, xor
       checksum_start = 0 */
static inline HRESULT srs_device_mirror(
        srs_hook_ref *device, const char *name, const char *spec, srs_state *state)
{
    return device->api->hook_mirror(device, name, spec, state);
}

/* ---- Entry points ---- */

#ifdef __cplusplus
#define SRS_EXPORT extern "C" __declspec(dllexport)
#else
#define SRS_EXPORT __declspec(dllexport)
#endif

/* What the DLL says of itself to srs, which reads it from the file before it loads the DLL: which
   interface of srs it was made for, and what it is. srs has two tables of functions for a plugin,
   `srs_api` and `srs_registrar`; a plugin only calls the entries that it knew when it was built,
   so it says how many of each it knows and what they are, as a number made of their names and
   types, and what the structs and function types that go between the two are. srs takes a DLL
   that knows no more than it has, where it has it. The numbers are those of this header, and a
   test of srs keeps them at what its interface is: do not change them.

   Define SRS_PLUGIN_NAME, and SRS_PLUGIN_VERSION and SRS_PLUGIN_UPDATE_URL if the plugin has
   them, before including this header in one file of the plugin: that is where it says its name,
   which srs also reads of a DLL that it does not load, to update it. */
#define SRS_INTERFACE_API_COUNT 51
#define SRS_INTERFACE_API 0x99dbcc862ba65e68ULL
#define SRS_INTERFACE_REGISTRAR_COUNT 4
#define SRS_INTERFACE_REGISTRAR 0x65a26f180d755347ULL
#define SRS_INTERFACE_REST 0xa147d4a2d63d46e6ULL

typedef struct srs_dll_interface {
    char magic[8];
    uint32_t struct_size;
    uint32_t api_count;
    uint32_t registrar_count;
    uint32_t reserved;
    uint64_t api;
    uint64_t registrar;
    uint64_t rest;
    char name[64];
    char version[32];
    char update_url[256];
} srs_dll_interface;

#ifdef SRS_PLUGIN_NAME
#ifndef SRS_PLUGIN_VERSION
#define SRS_PLUGIN_VERSION ""
#endif
#ifndef SRS_PLUGIN_UPDATE_URL
#define SRS_PLUGIN_UPDATE_URL ""
#endif

SRS_EXPORT extern const srs_dll_interface srs_plugin_interface;
__declspec(selectany) const srs_dll_interface srs_plugin_interface = {
    {'s', 'r', 's', '-', 'p', 'l', 'u', 'g'},
    sizeof(srs_dll_interface),
    SRS_INTERFACE_API_COUNT,
    SRS_INTERFACE_REGISTRAR_COUNT,
    0,
    SRS_INTERFACE_API,
    SRS_INTERFACE_REGISTRAR,
    SRS_INTERFACE_REST,
    SRS_PLUGIN_NAME,
    SRS_PLUGIN_VERSION,
    SRS_PLUGIN_UPDATE_URL,
};
#endif

/* Export `srs_plugin_register(srs_registrar *reg)` from your DLL using `SRS_EXPORT`. */
typedef HRESULT (*srs_register_fn)(srs_registrar *reg);
