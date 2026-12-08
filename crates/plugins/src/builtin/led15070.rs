use std::collections::BTreeMap;

use windows_sys::Win32::Foundation::E_INVALIDARG;

use srs_plugin::{Device, Event, Failed, Handled, Host, Outcome, Request, Result};

use super::Commands;

const NLEDS: usize = 32;

#[derive(Default)]
struct Board {
    gs: [[u8; 4]; NLEDS],
    gs_fade: [Option<[u8; 4]>; NLEDS],
    dc: [[u8; 3]; NLEDS],
    eeprom: [u8; 8],
    bootloader: bool,
}

struct Boards {
    /// By unit.
    boards: BTreeMap<u32, Board>,
    board_number: [u8; 8],
    fw_ver: u8,
    fw_sum: u16,
    fet_updated: Event,
    dc_updated: Event,
    gs_updated: Event,
}

impl Boards {
    fn board(&mut self, cmd: &Request) -> &mut Board {
        self.boards.entry(cmd.unit).or_default()
    }
}

/// Event payloads start with the board index.
fn publish(event: &Event, cmd: &Request, data: &[u8]) -> Outcome {
    event.publish(&[&[cmd.unit as u8], data].concat());
    Handled
}

/// LEDs addressed by the multi flash/fade commands.
fn led_range(start: u8, count: u8, skip: u8) -> std::ops::Range<usize> {
    let (mut start, mut count, skip) = (start as usize, (count as usize).min(NLEDS), skip as usize);
    if skip <= count {
        start += skip;
        count -= skip;
    }
    start.min(NLEDS)..(start + count).min(NLEDS)
}

fn board_number(text: &str) -> [u8; 8] {
    let mut number = *b"15070-04";
    for (dst, src) in number.iter_mut().zip(text.bytes()) {
        *dst = src;
    }
    number
}

pub fn init(host: Host, device: Device) -> Result<()> {
    let config = host.config().section("led15070");
    let export = host.export("led15070")?;
    let led = Commands::new(
        device,
        Boards {
            boards: BTreeMap::new(),
            board_number: board_number(&config.string("board_number", "15070-04")),
            fw_ver: config.int("fw_ver", 0x90) as u8,
            fw_sum: config.int("fw_sum", 0xADF7) as u16,
            fet_updated: export.event("fet_updated")?,
            dc_updated: export.event("dc_updated")?,
            gs_updated: export.event("gs_updated")?,
        },
    );

    led.on("reset", |st, cmd| {
        st.board(cmd).bootloader = false;
        Handled
    })?;
    led.on("to_boot_mode", |st, cmd| {
        st.board(cmd).bootloader = true;
        Handled
    })?;
    for command in [
        "set_input",
        "set_normal_12bit",
        "set_palette_7_normal_led",
        "set_palette_6_flash_led",
        "set_15dc_out",
        "set_15gs_out",
        "set_psc_max",
        "set_gs_palette",
        "rotate",
        "ack_on",
        "ack_off",
        "fw_update",
    ] {
        led.on(command, |_, _| Handled)?;
    }

    led.on("set_normal_8bit", |st, cmd| {
        let &[index, r, g, b, ..] = cmd.data else {
            return Failed(E_INVALIDARG);
        };
        let board = st.board(cmd);
        if let Some(led) = board.gs.get_mut(index as usize) {
            *led = [r, g, b, 0];
            board.gs_fade[index as usize] = None;
        }
        Handled
    })?;
    led.on("set_multi_flash_8bit", |st, cmd| {
        let &[start, count, skip, r, g, b, speed, ..] = cmd.data else {
            return Failed(E_INVALIDARG);
        };
        let board = st.board(cmd);
        for i in led_range(start, count, skip) {
            board.gs[i] = [r, g, b, speed];
            board.gs_fade[i] = None;
        }
        Handled
    })?;
    led.on("set_multi_fade_8bit", |st, cmd| {
        let &[start, count, skip, r, g, b, speed, ..] = cmd.data else {
            return Failed(E_INVALIDARG);
        };
        for i in led_range(start, count, skip) {
            st.board(cmd).gs_fade[i] = Some([r, g, b, speed]);
        }
        Handled
    })?;
    led.on("set_dc_data", |st, cmd| {
        let &[start, end, skip, r, g, b, ..] = cmd.data else {
            return Failed(E_INVALIDARG);
        };
        let (mut start, end) = (start as usize, end as usize);
        if start + skip as usize <= end + 1 {
            start += skip as usize;
        }
        // At least one LED is always written.
        for led in st.board(cmd).dc.iter_mut().take(end.max(start + 1)).skip(start) {
            *led = [r, g, b];
        }
        Handled
    })?;

    led.on("set_fet", |st, cmd| match cmd.data.get(..3) {
        Some(fet) => publish(&st.fet_updated, cmd, fet),
        None => Failed(E_INVALIDARG),
    })?;
    led.on("dc_update", |st, cmd| {
        let dc = st.board(cmd).dc;
        publish(&st.dc_updated, cmd, dc.as_flattened())
    })?;
    led.on("gs_update", |st, cmd| {
        let event = st.gs_updated;
        let board = st.board(cmd);
        if board.gs_fade.iter().any(Option::is_some) {
            // First jump to the colors the fade starts from, then fade.
            let start = board.gs.map(|[r, g, b, _]| [r, g, b, 0]);
            publish(&event, cmd, start.as_flattened());
            for (led, fade) in board.gs.iter_mut().zip(&mut board.gs_fade) {
                *led = fade.take().unwrap_or(*led);
            }
        }
        publish(&event, cmd, board.gs.as_flattened())
    })?;

    led.on("eeprom_write", |st, cmd| {
        let &[address, value, ..] = cmd.data else {
            return Failed(E_INVALIDARG);
        };
        let Some(cell) = st.board(cmd).eeprom.get_mut(address as usize) else {
            return Failed(E_INVALIDARG);
        };
        *cell = value;
        cmd.reply(&[address, value]);
        Handled
    })?;
    led.on("eeprom_read", |st, cmd| {
        let address = cmd.data.first().map_or(usize::MAX, |a| *a as usize);
        let Some(value) = st.board(cmd).eeprom.get(address).copied() else {
            return Failed(E_INVALIDARG);
        };
        cmd.reply(&[value]);
        Handled
    })?;

    led.on("get_board_info", |st, cmd| {
        cmd.reply(&st.board_number);
        cmd.reply(&[0xFF, st.fw_ver]);
        Handled
    })?;
    led.on("get_board_status", |_, cmd| {
        cmd.reply(&[0; 4]);
        Handled
    })?;
    led.on("get_fw_sum", |st, cmd| {
        cmd.reply(&st.fw_sum.to_be_bytes());
        Handled
    })?;
    led.on("get_protocol_ver", |st, cmd| {
        let bootloader = st.board(cmd).bootloader;
        cmd.reply(if bootloader { &[0, 1, 1] } else { &[1, 1, 4] });
        Handled
    })
}

#[cfg(test)]
mod tests {
    use devices::led15070::{request, Board};

    use super::*;
    use crate::builtin::test::Rig;

    #[test]
    fn ranges_match_the_board() {
        assert_eq!(led_range(0, 32, 0), 0..32);
        assert_eq!(led_range(4, 4, 0), 4..8);
        assert_eq!(led_range(4, 4, 1), 5..8);
        assert_eq!(led_range(4, 4, 9), 4..8);
        assert!(led_range(0, 0, 0).is_empty());
        assert!(led_range(200, 200, 0).is_empty());
    }

    #[test]
    fn updates_name_the_board_and_start_fades_from_the_old_color() {
        let rig = Rig::new("", "SDEZ", |bus| [0, 1].map(|i| Board::new(i, bus)));
        let log = rig.record("led15070", &["fet_updated", "gs_updated"]);
        rig.device[1].process(&mut request(0x39, &[10, 20, 30]));
        rig.device[1].process(&mut request(0x31, &[0, 1, 2, 3]));
        rig.device[1].process(&mut request(0x33, &[0, 1, 0, 7, 8, 9, 5]));
        rig.device[0].process(&mut request(0x3C, &[]));
        rig.device[1].process(&mut request(0x3C, &[]));
        let events = rig.recorded(&log);
        assert_eq!(events[0].1, [1, 10, 20, 30]);
        let starts: Vec<_> = events[1..].iter().map(|(_, data)| &data[..5]).collect();
        assert_eq!(starts, [[0, 0, 0, 0, 0], [1, 1, 2, 3, 0], [1, 7, 8, 9, 5]]);
    }
}
