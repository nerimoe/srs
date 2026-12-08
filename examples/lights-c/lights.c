/* Logs what the card reader does. Shows how to write a plugin in C, listen to `builtin`, and
   look at a command without taking it away from anyone.

       [plugin.lights]
       log_polls = false

   Build it with build.bat. */

#include <stdio.h>

#include "srs_plugin.h"

static srs_host *srs;

/* Listeners run on a thread of this plugin, so they may take their time. A real plugin would
   talk to an LED strip here. */
static void on_led(void *ctx, const uint8_t *rgb, size_t len)
{
    char text[64];

    if (len == 3) {
        snprintf(text, sizeof(text), "reader light #%02x%02x%02x", rgb[0], rgb[1], rgb[2]);
        srs_log(srs, text);
    }
}

static void on_card(void *ctx, const uint8_t *card, size_t len)
{
    /* The same function listens to both events; ctx tells them apart. */
    srs_log(srs, (const char *) ctx);
}

/* The game waits for this one. */
static HRESULT on_poll(void *ctx, srs_command *cmd)
{
    srs_log(srs, "the game looks for a card");

    return SRS_PASS;
}

static HRESULT init(srs_host *host)
{
    srs_interface *nfc;

    srs = host;
    nfc = srs_import(host, "builtin", "nfc");

    if (nfc == NULL) {
        return E_FAIL;
    }

    srs_subscribe(nfc, "led_changed", on_led, NULL);
    srs_subscribe(nfc, "card_detected", on_card, "card detected");
    srs_subscribe(nfc, "card_removed", on_card, "card removed");

    if (srs_config_bool(host, "log_polls", 0)) {
        srs_on_request(srs_get_device(host, "nfc"), "poll", on_poll, NULL);
    }

    return S_OK;
}

SRS_PLUGIN(.name = "lights", .version = "0.1.0", .init = init)
