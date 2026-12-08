/* srs plugin API, version 1.

   A plugin is a 64-bit DLL in the `plugins` folder next to srs.exe. It exports one function that
   tells srs about it, which SRS_PLUGIN writes for you:

       static HRESULT init(srs_host *host) { ... return S_OK; }

       SRS_PLUGIN(.name = "example", .init = init)

   See srs_plugin_info_t for what else you can say. If init returns anything but S_OK, what it
   registered is undone.

   There are two ways to take part:

       srs_import      use what another plugin offers, e.g. builtin's card reader
       srs_get_device  be the hardware: answer commands, or replace a whole device

   `builtin` is loaded first, then the others by priority and file name, but always after the
   plugins they require. Later ones are asked first when the game sends a command, and can import
   from earlier ones.

   Threads: the game waits for `init`, command handlers and raw devices, so keep them short.
   Subscribers and inputs run on a thread of the plugin's own. All functions may be called from
   any thread. Everything the host hands out stays valid for the life of the process.

   Names and payloads are listed in docs/plugins.md. */

#pragma once

#include <windows.h>

#include <stddef.h>
#include <stdint.h>

#define SRS_ABI_VERSION 1

/* What a command handler returns. Failure codes make the command fail. */
#define SRS_HANDLED S_OK
#define SRS_PASS S_FALSE /* Leave it to the plugin loaded before, in the end `builtin` */

/* First byte of a card, see docs/plugins.md */
#define SRS_CARD_AIME 1   /* Access code[10] as BCD, optionally UID[4] */
#define SRS_CARD_MIFARE 2 /* Blocks 1 and 2 [32], optionally UID[4] */
#define SRS_CARD_FELICA 3 /* IDm[8], optionally PMm[8] */

typedef struct srs_api srs_api;

typedef struct srs_host { const srs_api *api; } srs_host;
typedef struct srs_interface { const srs_api *api; } srs_interface;
typedef struct srs_exported { const srs_api *api; } srs_exported;
typedef struct srs_state { const srs_api *api; } srs_state;
typedef struct srs_event { const srs_api *api; } srs_event;
typedef struct srs_device { const srs_api *api; } srs_device;

/* One command. Framing, escaping and checksums are already handled. */
typedef struct srs_command {
    uint32_t struct_size;
    uint32_t unit;       /* LED board index; 0 for everything else */
    const uint8_t *data; /* Request payload */
    size_t len;
    uint8_t *out;        /* Reply payload, see srs_reply */
    size_t out_cap;
    size_t out_len;
    uint32_t status;     /* Status byte of the reply (nfc, led15070). Preset to the usual one */
    uint32_t reply;      /* Whether to send a reply. Preset to what the hardware does */
} srs_command;

/* Raw access to a device, below its command parser. Unused callbacks may be NULL. */
typedef struct srs_raw_device {
    uint32_t struct_size;
    void *ctx;
    HRESULT (*on_open)(void *ctx);
    void (*on_close)(void *ctx);
    /* Bytes the game wrote (io4: one OUT report) */
    HRESULT (*on_write)(void *ctx, const uint8_t *data, size_t len);
    /* Bytes for the game (io4: one IN report). Must not block; set *out_len to 0 if there is
       nothing yet and it will be called again. */
    HRESULT (*on_read)(void *ctx, uint8_t *out, size_t out_cap, size_t *out_len);
    /* Return S_FALSE for the usual behavior. */
    HRESULT (*on_ioctl)(void *ctx, uint32_t code, const uint8_t *data, size_t len,
                        uint8_t *out, size_t out_cap, size_t *out_len);
} srs_raw_device;

/* `data` is only valid during the call. */
typedef void (*srs_data_fn)(void *ctx, const uint8_t *data, size_t len);
typedef HRESULT (*srs_command_fn)(void *ctx, srs_command *cmd);

/* A file in the plugins folder. Only valid during the call. */
typedef struct srs_file {
    uint32_t struct_size;
    const char *path;           /* Absolute, UTF-8 */
    const char *const *exports; /* Functions it exports, if it is a DLL */
    size_t export_count;
} srs_file;

/* A plugin made out of a file. The strings are copied right after the call, and mean the same as
   in srs_plugin_info_t. */
typedef struct srs_found {
    uint32_t struct_size;
    const char *name;
    const char *version;
    const char *games;
    const char *requires_plugins;
    const char *min_srs;
    /* Called at most once, when it is this plugin's turn to start */
    HRESULT (*init)(void *ctx, srs_host *host);
    void *ctx;
} srs_found;

/* Return S_OK after filling in `found`, or S_FALSE if you don't know this kind of file. */
typedef HRESULT (*srs_loader_fn)(void *ctx, const srs_file *file, srs_found *found);

/* Use the functions below instead of this table. It only ever grows at the end. */
struct srs_api {
    uint32_t struct_size;
    uint32_t abi_version;
    uint32_t srs_version;

    void (*log)(srs_host *, const char *message);
    const char *(*game_id)(srs_host *);
    int32_t (*config_bool)(srs_host *, const char *key, int32_t def);
    int64_t (*config_int)(srs_host *, const char *key, int64_t def);
    size_t (*config_string)(srs_host *, const char *key, const char *def, char *out, size_t cap);

    srs_interface *(*import_interface)(srs_host *, const char *plugin, const char *name);
    srs_state *(*get_state)(srs_interface *, const char *name);
    HRESULT (*send)(srs_interface *, const char *input, const uint8_t *data, size_t len);
    HRESULT (*subscribe)(srs_interface *, const char *event, srs_data_fn, void *ctx);

    srs_exported *(*export_interface)(srs_host *, const char *name);
    srs_state *(*add_state)(srs_exported *, const char *name);
    HRESULT (*on_input)(srs_exported *, const char *name, srs_data_fn, void *ctx);
    srs_event *(*add_event)(srs_exported *, const char *name);

    void (*state_set)(srs_state *, const uint8_t *data, size_t len);
    void (*state_clear)(srs_state *);
    void (*state_for_each)(srs_state *, srs_data_fn, void *ctx);
    void (*publish)(srs_event *, const uint8_t *data, size_t len);

    srs_device *(*get_device)(srs_host *, const char *name);
    HRESULT (*on_request)(srs_device *, const char *command, srs_command_fn, void *ctx);
    HRESULT (*claim_device)(srs_device *, const srs_raw_device *raw);

    HRESULT (*add_loader)(srs_host *, srs_loader_fn, void *ctx);
};

/* ---- Basics ---- */

static inline void srs_log(srs_host *host, const char *message)
{
    host->api->log(host, message);
}

/* Version of srs, to work around its bugs: srs_version(host) >= SRS_VERSION(0, 3, 0)
   To find out whether a feature exists, just try to use it. */
#define SRS_VERSION(major, minor, patch) \
    ((uint32_t) (major) << 24 | (uint32_t) (minor) << 16 | (uint32_t) (patch))

static inline uint32_t srs_version(srs_host *host)
{
    return host->api->srs_version;
}

/* `platform.game_id` from the config, e.g. "SDEZ" */
static inline const char *srs_game_id(srs_host *host)
{
    return host->api->game_id(host);
}

/* Settings from [plugin.<name>]. Read them in init: keys nobody has read by then are reported
   to the user as mistakes. "a.b" is key b in [plugin.<name>.a]. */
static inline int srs_config_bool(srs_host *host, const char *key, int def)
{
    return host->api->config_bool(host, key, def);
}

static inline int64_t srs_config_int(srs_host *host, const char *key, int64_t def)
{
    return host->api->config_int(host, key, def);
}

/* UTF-8. Cut off if it does not fit; returns the full length. */
static inline size_t srs_config_string(
        srs_host *host, const char *key, const char *def, char *out, size_t cap)
{
    return host->api->config_string(host, key, def, out, cap);
}

/* ---- Use what another plugin offers ---- */

/* NULL if the plugin is not loaded before this one, or has no such interface. */
static inline srs_interface *srs_import(srs_host *host, const char *plugin, const char *name)
{
    return host->api->import_interface(host, plugin, name);
}

/* NULL if there is no such state. */
static inline srs_state *srs_get_state(srs_interface *from, const char *name)
{
    return from->api->get_state(from, name);
}

/* Sets this plugin's value. It stays until changed or cleared. */
static inline void srs_state_set(srs_state *state, const void *data, size_t len)
{
    state->api->state_set(state, (const uint8_t *) data, len);
}

static inline void srs_state_clear(srs_state *state)
{
    state->api->state_clear(state);
}

/* Sends a message to an input, without waiting for it to arrive. */
static inline HRESULT srs_send(srs_interface *to, const char *input, const void *data, size_t len)
{
    return to->api->send(to, input, (const uint8_t *) data, len);
}

/* Listens to an event. This cannot affect the game or other plugins. */
static inline HRESULT srs_subscribe(
        srs_interface *to, const char *event, srs_data_fn callback, void *ctx)
{
    return to->api->subscribe(to, event, callback, ctx);
}

/* ---- Offer something to other plugins ---- */

static inline srs_exported *srs_export(srs_host *host, const char *name)
{
    return host->api->export_interface(host, name);
}

/* Something others set and this plugin reads, with srs_state_for_each. */
static inline srs_state *srs_add_state(srs_exported *exported, const char *name)
{
    return exported->api->add_state(exported, name);
}

/* Calls back with what each plugin has set, the one loaded last first, before it returns. */
static inline void srs_state_for_each(srs_state *state, srs_data_fn callback, void *ctx)
{
    state->api->state_for_each(state, callback, ctx);
}

/* Messages others send to this plugin. */
static inline HRESULT srs_on_input(
        srs_exported *exported, const char *name, srs_data_fn callback, void *ctx)
{
    return exported->api->on_input(exported, name, callback, ctx);
}

/* Messages this plugin sends to whoever subscribes, with srs_publish. */
static inline srs_event *srs_add_event(srs_exported *exported, const char *name)
{
    return exported->api->add_event(exported, name);
}

static inline void srs_publish(srs_event *event, const void *data, size_t len)
{
    event->api->publish(event, (const uint8_t *) data, len);
}

/* Teaches srs to load another kind of plugin, such as scripts. The callback is asked about every
   file in the plugins folder that is not a plugin itself. Call this in init. */
static inline HRESULT srs_add_loader(srs_host *host, srs_loader_fn callback, void *ctx)
{
    return host->api->add_loader(host, callback, ctx);
}

/* ---- Be the hardware ---- */

/* "nfc", "io4", "led15070" (all boards), "led15070.0", ..., or an unused port like "com5".
   NULL if there is no such device or it is disabled. */
static inline srs_device *srs_get_device(srs_host *host, const char *name)
{
    return host->api->get_device(host, name);
}

/* Handles a command, given by name or as "0x<opcode>". */
static inline HRESULT srs_on_request(
        srs_device *device, const char *command, srs_command_fn callback, void *ctx)
{
    return device->api->on_request(device, command, callback, ctx);
}

/* Appends to the reply. What does not fit is cut off. */
static inline void srs_reply(srs_command *cmd, const void *data, size_t len)
{
    size_t room = cmd->out_cap - cmd->out_len;

    if (len > room) {
        len = room;
    }

    if (len > 0) {
        memcpy(cmd->out + cmd->out_len, data, len);
        cmd->out_len += len;
    }
}

/* Replaces a device, command parser included. `raw` is copied. */
static inline HRESULT srs_claim_device(srs_device *device, const srs_raw_device *raw)
{
    return device->api->claim_device(device, raw);
}

/* ---- Entry points ---- */

#ifdef __cplusplus
#define SRS_EXPORT extern "C" __declspec(dllexport)
#else
#define SRS_EXPORT __declspec(dllexport)
#endif

/* What a plugin says about itself. Lists are separated by spaces. Only name and init are
   required; SRS_PLUGIN fills in the first two. */
typedef struct srs_plugin_info_t {
    uint32_t struct_size;
    uint32_t abi_version;
    const char *name;     /* [plugin.<name>] in the config, and how others import from it */
    const char *version;  /* Yours, for the log */
    const char *games;    /* "SDEZ SDGA". Leave out unless it is about a certain game */
    const char *requires_plugins; /* Plugins it imports from, besides builtin */
    const char *min_srs;  /* "0.2" */
    HRESULT (*init)(srs_host *host);
} srs_plugin_info_t;

/* Put this after `init`, without a semicolon. Keep the order of the fields if it has to compile
   as C++, which needs C++20. */
#define SRS_PLUGIN(...)                                               \
    SRS_EXPORT const srs_plugin_info_t *srs_plugin_info(void)         \
    {                                                                 \
        static const srs_plugin_info_t info = {                       \
            .struct_size = sizeof(srs_plugin_info_t),                 \
            .abi_version = SRS_ABI_VERSION,                           \
            __VA_ARGS__                                               \
        };                                                            \
        return &info;                                                 \
    }
