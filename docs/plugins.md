# Plugins

```text
game ──▶ device          decodes commands, encodes replies       plugins can replace it
            │ cmd.nfc.poll
            ▼
         plugins         asked from last to first, until one does not pass
         b.dll ─pass─▶ a.dll ─pass─▶ builtin
```

Devices never decide what a command does. Plugins do, and the first one, `builtin`, behaves like
a cabinet without extras. It uses the same interface as everyone else's plugins.

There are two ways to take part:

| | Rust | C | |
|---|---|---|---|
| Use what a plugin offers | `host.plugin("builtin")` | `srs_import` | Works alongside others |
| Be the hardware | `host.device("nfc")` | `srs_get_device` | Comes before earlier plugins |

Prefer the first. A card reader or controller only needs `builtin`'s interfaces; answering commands
yourself hides them from earlier plugins unless you pass.

**One order for everything:** `builtin` first, then the others by priority and file name, but always
after the plugins they require. Later plugins are asked first, win when several set the same thing,
and can import from earlier ones. The log shows who handles what and warns when several plugins want
the same command.

**Nobody waits for anybody,** except the game for `init`, command handlers and raw devices. Keep
those short. Do slow work on your own thread; subscribers and inputs already run on one.

Write plugins in Rust with [`crates/srs-plugin`](../crates/srs-plugin/src/lib.rs), or in anything
that can produce a 64-bit native DLL with [`include/srs_plugin.h`](../include/srs_plugin.h). There
are [examples](../examples).

## Installing

Put the DLL into the `plugins` folder next to `srs.exe`. DLLs that are not plugins are ignored, so a
plugin can bring its own. Every plugin can have these settings in `srs.toml`:

```toml
[plugin.example]
enable = false        # default: true
priority = 1          # default: 0. The highest one is asked first
games = ["SDEZ"]      # default: what the plugin says
```

## What a plugin says about itself

| | |
|---|---|
| name | `[plugin.<name>]`, and how others import from it |
| games | Game IDs it is for. Leave it out unless the plugin is about a certain game: a card reader works with any |
| requires | Plugins it imports from, besides `builtin`. They start first |
| min_srs | Oldest srs it works with |

Plugins can ask for the version of srs to work around its bugs. To find out whether something exists,
try to use it: a new srs does not mean that this game has the device.

## Interfaces

A plugin can export interfaces for others to import. They have three kinds of members:

| Kind | Meaning |
|---|---|
| state | Others set it and it stays until changed or cleared. The owner reads it any time |
| input | Others send one-off messages |
| event | The owner sends messages to all subscribers |

### What `builtin` exports

Integers are little-endian unless noted. The interface of a disabled device does not exist.

**nfc**

| | | Payload |
|---|---|---|
| state | `card` | a card, see below. Clear it when the card is gone |
| event | `card_detected` | the card the game sees now |
| event | `card_removed` | |
| event | `led_changed` | r, g, b |
| event | `radio_changed` | 1 = on, 0 = off |
| event | `reset` | |

Cards: `1` + access code [10] (BCD), `2` + MIFARE blocks 1 and 2 [32], `3` + FeliCa IDm [8].
Kinds 1 and 2 may be followed by the UID [4], kind 3 by the PMm [8].

**io4**

| | | Payload |
|---|---|---|
| state | `button.<name>` | 1 = pressed. Pressed if any plugin says so |
| state | `axis.<name>` | i16, from left to right |
| state | `switches` | the board's two groups of switches, u16 each. 1 = pressed |
| state | `adc.0` - `adc.7`, `spinner.0` - `spinner.3` | u16 |
| state | `unique` | up to 29 bytes |
| input | `coin` | chute u8, number of coins u16 |
| event | `gpio_changed` `pwm_changed` `unique_changed` | report payload |

Every game has the buttons `test` and `service`. The others depend on `game_id`:

| Game | Buttons and axes |
|---|---|
| maimai DX | `p1_button1` - `p1_button8`, `p1_select`, same for `p2` |
| O.N.G.E.K.I. | `left1` - `left3`, `right1` - `right3`, `left_side`, `right_side`, `left_menu`, `right_menu`, axis `lever` |

Games are a table in [`wiring.rs`](../crates/plugins/src/builtin/io4/wiring.rs). For one that is not
in there, put the same text into `wiring` under `[plugin.builtin.io4]`.

**Others**

| | | Payload |
|---|---|---|
| led15070 event | `fet_updated` | board index, 3 bytes |
| led15070 event | `dc_updated` | board index, 32 x r, g, b |
| led15070 event | `gs_updated` | board index, 32 x r, g, b, fade speed |
| vfd event | `state_changed` | display state [24], same layout as `aime_io_vfd_state` |
| vfd event | `text_written` | display state [24], text in the current encoding |
| vfd event | `image_drawn` | x u16 be, first line u8, width u16 be, last line u8, pixels |
| nusec event | `play_count_added` | added u32, total u32 |
| hwmon state | `cpu_temp` | degrees C u32 |

## Devices

`io4` `nfc` `led15070.0` `led15070.1` `vfd` `nusec` `hwmon`, and any COM port nothing else emulates,
such as `com5`. Claim one of those to bring a serial device of your own.

Command names are in the `COMMANDS` table of each module in [`crates/devices`](../crates/devices/src).
Payloads are those of the device protocol. A command without a name is called by its opcode, such as
`0x99`. Notes:

- `io4`: `poll` gets the system status byte and returns the 64-byte IN report.
- `nfc`: opcodes are address << 8 | command, so LED commands start at `0x800`.
- `vfd`: `open` is not a real command; the game opened the port.
- `nusec` and `hwmon`: opcodes are IOCTL codes.

## Other kinds of plugins

A plugin can teach srs to load files it does not know, such as scripts: `host.add_loader` in Rust,
`srs_add_loader` in C. It is asked about every file in the plugins folder that is not a plugin itself.
What it makes out of them are plugins like any other, with their own settings, priority and thread.

That is how old `aimeio.dll` / `mai2io.dll` files work: a second plugin that comes with srs, `legacy`,
loads them. `[plugin.legacy] enable = false` turns them all off.

- A DLL with `srs_plugin_info` is never treated as an old one, so one file can support srs and
  segatools.
- Old DLLs are asked once per poll of the game, on a separate thread, so their input arrives one poll
  later.
- Touch (`mai2_io_touch_*`) is not supported yet.
