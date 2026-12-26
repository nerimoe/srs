/* Logs what the card reader does. Shows how to write a plugin in C, listen to `nfc`, and take part in
   answering commands.

   Build it with build.bat. */

#include <stdio.h>
#include <stdint.h>

/* What the plugin is, said once: the header puts it into what the DLL says of itself, and
   `srs_plugin_register` below registers the same. */
#define SRS_PLUGIN_NAME "lights"
#define SRS_PLUGIN_VERSION "0.1.0"

#include "srs_plugin.h"

static srs_ctx *srs;
static int show_light;

/* State subscribers (`srs_state_subscribe`) run asynchronously on a thread of this plugin, so they
   may take their time without blocking anyone else. A real plugin would talk to an LED strip here. */
static void on_led(
        void *user_data, uint32_t source_id, const char *source_name, uint64_t conn,
        const char *label, const uint8_t *rgb, size_t len, const uint8_t *value, size_t value_len,
        int32_t changed)
{
    char text[64];

    (void) user_data;
    (void) source_id;
    (void) source_name;
    (void) conn;
    (void) label;
    (void) value;
    (void) value_len;
    (void) changed;
    if (show_light && rgb != NULL && len == 3) {
        snprintf(text, sizeof(text), "reader light #%02x%02x%02x", rgb[0], rgb[1], rgb[2]);
        srs_log(srs, text);
    }
}

static void on_card(
        void *user_data, uint32_t source_id, const char *source_name, uint64_t conn,
        const char *label, const uint8_t *card, size_t len, const uint8_t *value, size_t value_len,
        int32_t changed)
{
    /* The same function listens to both states; user_data tells them apart. */
    (void) source_id;
    (void) source_name;
    (void) conn;
    (void) label;
    (void) len;
    (void) value;
    (void) value_len;
    (void) changed;
    if (card != NULL) {
        srs_log(srs, (const char *) user_data);
    }
}

/* Advanced: `srs_on_command` runs synchronously on the mux worker thread, so it must return
   quickly (slow handlers >= 50 ms are logged by plugin name, and handlers stalling > 1.5 s are
   disabled until the plugin restarts). Most plugins only need `srs_state_set` / `srs_state_subscribe`. */
static int32_t on_command(void *user_data, srs_command *cmd)
{
    const char *version = (const char *) user_data;

    if (cmd->opcode != 0x030 || version[0] == '\0') {
        return SRS_HOOK_CONTINUE;
    }

    srs_reply(cmd, version, strlen(version));

    return SRS_HOOK_STOP;
}

static HRESULT init(void *user_data, srs_ctx *ctx)
{
    static char version[32];
    srs_interface *nfc;
    srs_interface *mux;

    (void) user_data;
    srs = ctx;
    show_light = srs_setting_bool(ctx, "show_light", 1);
    srs_setting_string(ctx, "fw_version", "", version, sizeof(version));
    nfc = srs_resolve_service(ctx, "nfc");
    mux = srs_resolve_service(ctx, "mux.nfc");

    if (nfc == NULL || mux == NULL) {
        return E_FAIL;
    }

    srs_state *led = srs_get_state(nfc, "nfc.led.changed");
    srs_state *detected = srs_get_state(nfc, "nfc.card.detected");
    srs_state *removed = srs_get_state(nfc, "nfc.card.removed");
    if (led == NULL || detected == NULL || removed == NULL) {
        return E_FAIL;
    }
    srs_state_subscribe(led, 0, on_led, NULL, NULL);
    srs_state_subscribe(detected, 0, on_card, "card detected", NULL);
    srs_state_subscribe(removed, 0, on_card, "card removed", NULL);
    srs_on_command(mux, on_command, version);

    return S_OK;
}

SRS_EXPORT HRESULT srs_plugin_register(srs_registrar *reg)
{
    srs_reg_name(reg, SRS_PLUGIN_NAME);
    srs_reg_version(reg, SRS_PLUGIN_VERSION);
    srs_reg_use_service(reg, "nfc");
    srs_reg_use_service(reg, "mux.nfc");
    srs_reg_text(reg, "", "en", "Reader lights", "Logs what the card reader shows, and answers the game with a version of its own.");
    srs_reg_text(reg, "", "zh", "读卡器灯光", "在日志里记下读卡器的灯光，并可向游戏报告指定的读卡器版本。");
    srs_reg_text(reg, "", "ja", "リーダーのライト", "カードリーダーのライトをログに記録し、指定したバージョンをゲームに返します。");

    srs_reg_setting_bool(reg, "show_light", 1, 0);
    srs_reg_text(reg, "show_light", "en", "Log the light", "Also logs the color of the light.");
    srs_reg_text(reg, "show_light", "zh", "记录灯光", "同时在日志里记下灯光的颜色。");
    srs_reg_text(reg, "show_light", "ja", "ライトを記録", "ライトの色もログに記録します。");

    srs_reg_setting_string(reg, "fw_version", "", SRS_SETTING_ADVANCED);
    srs_reg_text(reg, "fw_version", "en", "Reader version", "The version of the reader that the game gets to see. Empty for that of srs.");
    srs_reg_text(reg, "fw_version", "zh", "读卡器版本", "游戏看到的读卡器版本。留空则使用 srs 的。");
    srs_reg_text(reg, "fw_version", "ja", "リーダーのバージョン", "ゲームに見せるリーダーのバージョン。空欄なら srs のものを使います。");
    srs_reg_on_init(reg, init, NULL);

    return S_OK;
}
