/* Logs what the card reader does. Shows how to write a plugin in C, listen to `nfc`, and take part in
   answering commands.

   Build it with build.bat. */

#include <stdio.h>
#include <stdint.h>

#include "srs_plugin.h"

static srs_ctx *srs;
static int show_light;

/* Listeners run on a thread of this plugin, so they may take their time. A real plugin would
   talk to an LED strip here. */
static void on_led(void *user_data, const uint8_t *rgb, size_t len)
{
    char text[64];

    (void) user_data;
    if (show_light && len == 3) {
        snprintf(text, sizeof(text), "reader light #%02x%02x%02x", rgb[0], rgb[1], rgb[2]);
        srs_log(srs, text);
    }
}

static void on_card(void *user_data, const uint8_t *card, size_t len)
{
    /* The same function listens to both events; user_data tells them apart. */
    (void) card;
    (void) len;
    srs_log(srs, (const char *) user_data);
}

/* The game waits for this, so it has to be quick. */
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

    srs_subscribe(nfc, "nfc.led.changed", on_led, NULL);
    srs_subscribe(nfc, "nfc.card.detected", on_card, "card detected");
    srs_subscribe(nfc, "nfc.card.removed", on_card, "card removed");
    srs_on_command(mux, on_command, version);

    return S_OK;
}

SRS_EXPORT HRESULT srs_plugin_register(srs_registrar *reg)
{
    srs_reg_name(reg, "lights");
    srs_reg_version(reg, "0.1.0");
    srs_reg_use_service(reg, "nfc");
    srs_reg_use_service(reg, "mux.nfc");
    srs_reg_setting_bool(reg, "show_light", 1, "Whether to log the color of the light, too");
    srs_reg_setting_string(reg, "fw_version", "", "Version of the reader that the game gets to see, if not empty");
    srs_reg_on_init(reg, init, NULL);

    return S_OK;
}
