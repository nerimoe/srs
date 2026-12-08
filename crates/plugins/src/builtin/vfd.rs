use windows_sys::Win32::Foundation::E_INVALIDARG;

use srs_plugin::builtin::VfdState;
use srs_plugin::{Device, Event, Failed, Handled, Host, Outcome, Request, Result};

use super::Commands;

const ENC_SHIFT_JIS: u8 = 2;

struct Display {
    vfd: VfdState,
    state_changed: Event,
    text_written: Event,
    image_drawn: Event,
}

fn initial() -> VfdState {
    VfdState {
        encoding: ENC_SHIFT_JIS,
        ..VfdState::default()
    }
}

impl Display {
    fn change(&mut self, f: impl FnOnce(&mut VfdState)) -> Outcome {
        f(&mut self.vfd);
        self.state_changed.publish(self.vfd.as_bytes());
        Handled
    }

    fn write_text(&mut self, cmd: &mut Request) -> Outcome {
        self.text_written.publish(&[self.vfd.as_bytes(), cmd.data].concat());
        Handled
    }
}

pub fn init(host: Host, device: Device) -> Result<()> {
    let export = host.export("vfd")?;
    let vfd = Commands::new(
        device,
        Display {
            vfd: initial(),
            state_changed: export.event("state_changed")?,
            text_written: export.event("text_written")?,
            image_drawn: export.event("image_drawn")?,
        },
    );
    /// A command that stores its only argument.
    macro_rules! set_byte {
        ($name:literal, $field:ident) => {
            vfd.on($name, |st, cmd| match *cmd.data {
                [value] => st.change(|vfd| vfd.$field = value),
                _ => Failed(E_INVALIDARG),
            })?
        };
    }

    // Lets subscribers draw the initial state.
    vfd.on("open", |st, _| st.change(|_| {}))?;
    vfd.on("reset", |st, _| st.change(|vfd| *vfd = initial()))?;
    vfd.on("clear_screen", |st, _| {
        st.change(|vfd| vfd.clear_seq = vfd.clear_seq.wrapping_add(1))
    })?;
    set_byte!("set_brightness", brightness);
    set_byte!("set_screen_on", screen_on);
    set_byte!("set_encoding", encoding);
    set_byte!("set_text_speed", text_speed);
    set_byte!("rotate", rotate);
    vfd.on("enable_scroll", |st, _| st.change(|vfd| vfd.scroll_enabled = 1))?;
    vfd.on("disable_scroll", |st, _| st.change(|vfd| vfd.scroll_enabled = 0))?;
    vfd.on("set_h_scroll", |st, cmd| match *cmd.data {
        [x1, x0] => st.change(|vfd| vfd.h_scroll = u16::from_be_bytes([x1, x0])),
        _ => Failed(E_INVALIDARG),
    })?;
    vfd.on("set_cursor", |st, cmd| match *cmd.data {
        [x1, x0, y] => st.change(|vfd| {
            vfd.cursor_x = u16::from_be_bytes([x1, x0]);
            vfd.cursor_y = y;
        }),
        _ => Failed(E_INVALIDARG),
    })?;
    // Request: x (be16), y, width (be16), height.
    vfd.on("set_text_wnd", |st, cmd| match *cmd.data {
        [x1, x0, y, w1, w0, h] => st.change(|vfd| {
            vfd.wnd_x0 = u16::from_be_bytes([x1, x0]);
            vfd.wnd_y0 = y;
            vfd.wnd_x1 = vfd.wnd_x0.wrapping_add(u16::from_be_bytes([w1, w0]));
            vfd.wnd_y1 = y.wrapping_add(h);
        }),
        _ => Failed(E_INVALIDARG),
    })?;

    vfd.on("write_static", Display::write_text)?;
    vfd.on("write_text", Display::write_text)?;
    // Request: x (be16), first line, width (be16), last line, pixels.
    vfd.on("draw_image", |st, cmd| {
        st.image_drawn.publish(cmd.data);
        Handled
    })?;
    vfd.on("get_version", |_, cmd| {
        cmd.reply(b"01.20\x01");
        Handled
    })?;
    vfd.on("create_char", |_, _| Handled)?;
    vfd.on("create_char2", |_, _| Handled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::test::Rig;

    #[test]
    fn text_event_carries_the_state() {
        let rig = Rig::new("", "SDEZ", devices::vfd::Display::new);
        let log = rig.record("vfd", &["text_written"]);
        let reply = rig.device.process(&mut b"\x1B\x41\x09\x1B\x50\x02hi\x1B\x5B\x01".to_vec());
        assert_eq!(reply, b"01.20\x01");
        let events = rig.recorded(&log);
        let (state, text) = VfdState::split_from(&events[0].1).unwrap();
        assert_eq!((state.text_speed, text), (9, &b"hi"[..]));
    }
}
