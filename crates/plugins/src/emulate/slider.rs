//! The ground slider of CHUNITHM: its touch cells and its lights.

use srs_plugin::builtin::{self, SLIDER_CELLS, SLIDER_COLUMNS};
use srs_plugin::command::Handlers;
use srs_plugin::control::Control;
use srs_plugin::{Ctx, Export, Flow, MergeMode, Result};

use super::Emulator;

/// What the slider says about itself, as segatools has it.
const BOARD_INFO: &[u8; 16] = b"15330   \xA006712\xFF\x90";

pub struct Slider;

impl Emulator for Slider {
    const NAME: &'static str = "slider";
    const PLUGIN: &'static str = "emulate.slider";
    type Device = builtin::Slider;
    type Config = ();

    fn init(_ctx: Ctx, commands: Handlers, svc: Export, (): ()) -> Result<()> {
        let touch = svc.state("touch", MergeMode::Max)?;
        let mut columns = Vec::with_capacity(SLIDER_COLUMNS);
        for c in 1..=SLIDER_COLUMNS {
            let name = format!("column.{c}");
            let state = svc.state(&name, MergeMode::Max)?;
            svc.describe(
                &name,
                &Control::pressure()
                    .advanced()
                    .group("slider")
                    .group_texts(&[("en", "Slider"), ("zh", "滑条"), ("ja", "スライダー")])
                    .order(c as u16)
                    .text("en", &format!("Slider column {c}"), "")
                    .text("zh", &format!("滑条第 {c} 列"), "")
                    .text("ja", &format!("スライダー列 {c}"), ""),
            )?;
            columns.push(state);
        }
        let lights = svc.state("slider.lights", MergeMode::Latest)?;
        commands.on_command(move |cmd| {
            match cmd.opcode {
                builtin::Slider::REPORT => {
                    let mut cells = [0u8; SLIDER_CELLS];
                    touch.value(|data| {
                        if let Some(data) = data {
                            for (cell, &pressure) in cells.iter_mut().zip(data) {
                                *cell = pressure;
                            }
                        }
                    });
                    // Columns from the left, cells from the right.
                    for (i, column) in columns.iter().enumerate() {
                        let at = (SLIDER_COLUMNS - 1 - i) * 2;
                        let pressure =
                            column.value(|data| data.and_then(|d| d.first().copied()).unwrap_or(0));
                        if pressure > 0 {
                            for cell in &mut cells[at..at + 2] {
                                *cell = (*cell).max(pressure);
                            }
                        }
                    }
                    cmd.reply(&cells);
                }
                // Brightness, then the colors.
                0x02 => {
                    if let Some(colors) = cmd.data.get(1..) {
                        lights.set(colors);
                    }
                }
                0x03 | 0x04 | 0x09 | 0x0A | 0x10 => {}
                0xF0 => {
                    let mut info = [0u8; 32];
                    info[..BOARD_INFO.len()].copy_from_slice(BOARD_INFO);
                    cmd.reply(&info);
                }
                _ => return Flow::Continue,
            }
            cmd.keep();
            Flow::Stop
        })
    }
}

#[cfg(test)]
mod tests {
    use srs_plugin::builtin::Slider as Touch;

    use super::*;
    use crate::emulate::test::Rig;
    use crate::frame::slider::{frames, request, Slider as Frame};

    #[test]
    fn reports_the_hardest_touch_of_all_plugins() {
        let rig = Rig::new("slider", "", "SDHD", Frame::new);
        let touch = rig.service_as::<Touch>().touch().unwrap();
        let mut cells = [0u8; SLIDER_CELLS];
        cells[0] = 40;
        touch.set(&cells);
        let (_, other) = rig.plugin_using("other", &["slider"]);
        let other = other.service_as::<Touch>().unwrap().touch().unwrap();
        cells[0] = 10;
        cells[31] = 128;
        other.set(&cells);

        let info = rig.device.process(&request(0xF0, &[]));
        assert_eq!(frames(&info)[0].1[..16], *BOARD_INFO);
        rig.device.process(&request(0x03, &[]));
        let mut out = [0u8; 256];
        let n = srs_plugin::device::RawDevice::on_read(&rig.device, &mut out).unwrap();
        let report = &frames(&out[..n])[0];
        assert_eq!(report.0 as u32, builtin::Slider::REPORT);
        assert_eq!((report.1[0], report.1[1], report.1[31]), (40, 0, 128));
    }

    #[test]
    fn columns_count_from_the_left_and_press_both_cells() {
        let rig = Rig::new("slider", "", "SDHD", Frame::new);
        let slider = rig.service_as::<Touch>();
        let _c1 = slider.column(1).unwrap();
        _c1.set(&[128]);
        let _c16 = slider.column(16).unwrap();
        _c16.set(&[60]);
        rig.device.process(&request(0x03, &[]));
        let mut out = [0u8; 256];
        let n = srs_plugin::device::RawDevice::on_read(&rig.device, &mut out).unwrap();
        let cells = &frames(&out[..n])[0].1;
        // The cells count from the right, so the leftmost column is last.
        assert_eq!(cells[30..32], [128, 128]);
        assert_eq!(cells[0..2], [60, 60]);
        assert_eq!(cells[2..30], [0; 28]);
    }

    #[test]
    fn lights_reach_plugins() {
        let rig = Rig::new("slider", "", "SDHD", Frame::new);
        let log = rig.record("slider", &["slider.lights"]);
        let mut payload = vec![0x28];
        payload.extend((0..96).map(|i| i as u8));
        assert!(rig.device.process(&request(0x02, &payload)).is_empty());
        assert_eq!(rig.recorded(&log)[0].1, payload[1..]);
    }
}
