//! The cabinets of the built-in games as the dashboard shows them: where each control is, and which
//! light the game has for it. See "Drawings" in `docs/plugins.md`.

use serde_json::{json, Value};

/// The drawing `id`, as the state `panels` of `dashboard` has it.
fn panel(id: &str, texts: [&str; 3], size: [u32; 2], shapes: Vec<Value>) -> String {
    let [en, zh, ja] = texts;
    let texts = json!({ "en": en, "zh": zh, "ja": ja });
    format!("{id} {}", json!({ "texts": texts, "size": size, "shapes": shapes }))
}

/// Part of a ring around `center`, from the angle `from` to `to`, clockwise from the top.
fn arc(center: [f64; 2], radius: [f64; 2], from: f64, to: f64) -> String {
    let at = |radius: f64, angle: f64| {
        let (sin, cos) = angle.to_radians().sin_cos();
        format!("{:.1} {:.1}", center[0] + radius * sin, center[1] - radius * cos)
    };
    let [inner, outer] = radius;
    format!(
        "M{}A{outer} {outer} 0 0 1 {}L{}A{inner} {inner} 0 0 0 {}Z",
        at(outer, from),
        at(outer, to),
        at(inner, to),
        at(inner, from)
    )
}

/// Two screens, each with eight buttons around it, from the upper right on. The first eight LEDs of
/// the board of a player are those of the buttons.
pub fn mai2() -> String {
    let mut shapes = Vec::new();
    for player in 0..2u32 {
        let center = [200.0 + 400.0 * f64::from(player), 190.0];
        shapes.push(json!({ "circle": [center[0], center[1], 130] }));
        for button in 0..8u32 {
            let middle = 22.5 + 45.0 * f64::from(button);
            let (sin, cos) = middle.to_radians().sin_cos();
            shapes.push(json!({
                "path": arc(center, [140.0, 178.0], middle - 18.0, middle + 18.0),
                "middle": [center[0] + 159.0 * sin, center[1] - 159.0 * cos],
                "label": (button + 1).to_string(),
                "control": format!("mai2.p{}_button{}", player + 1, button + 1),
                "light": {
                    "state": "led15070.led15070.gs.updated",
                    "when": [0, player],
                    "at": 1 + button * 4,
                },
            }));
        }
        shapes.push(json!({
            "rect": [center[0] - 45.0, 385, 90, 26],
            "round": 6,
            "label": "SELECT",
            "control": format!("mai2.p{}_select", player + 1),
        }));
    }
    panel("mai2", ["maimai DX", "舞萌 DX", "maimai でらっくす"], [800, 420], shapes)
}

/// The buttons on both sides, the ones on the walls, and the lever between them.
pub fn mu3() -> String {
    let mut shapes = Vec::new();
    for (side, x) in [("left", 100), ("right", 440)] {
        for n in 0..3 {
            shapes.push(json!({
                "rect": [x + n * 90, 190, 80, 60],
                "round": 8,
                "label": (n + 1).to_string(),
                "control": format!("mu3.{side}{}", n + 1),
            }));
        }
    }
    for (side, wall, menu) in [("left", 20, 130), ("right", 740, 650)] {
        shapes.push(json!({
            "rect": [wall, 60, 40, 200],
            "round": 6,
            "control": format!("mu3.{side}_side"),
        }));
        shapes.push(json!({
            "circle": [menu, 140, 20],
            "control": format!("mu3.{side}_menu"),
        }));
    }
    shapes.push(json!({ "rect": [200, 80, 400, 30], "round": 15, "control": "mu3.lever" }));
    panel("mu3", ["O.N.G.E.K.I.", "音击", "オンゲキ"], [800, 280], shapes)
}

/// The beams of the air sensors, the lowest one first.
fn beams(service: &str, x: u32, width: u32, bottom: u32) -> impl Iterator<Item = Value> + '_ {
    (0..6).map(move |n| {
        json!({
            "rect": [x, bottom - 16 - n * 22, width, 14],
            "round": 7,
            "label": (n + 1).to_string(),
            "control": format!("{service}.ir{}", n + 1),
        })
    })
}

/// The billboard with the lights of both boards, the air towers with theirs and the sensors
/// between them, and the slider: 16 columns of an upper and a lower cell each, which share a light,
/// and lights between the columns.
pub fn chusan() -> String {
    let mut shapes = Vec::new();
    let board = |unit: u32, led: u32| json!({ "state": "led15093.led15093.updated", "when": [0, unit], "at": 1 + led * 3 });
    // Each half has columns of ten LEDs, one after the other, down and up again in turn.
    for (unit, columns, x) in [(0, 5, 190), (1, 6, 380)] {
        for column in 0..columns {
            for row in 0..10 {
                let led = column * 10 + if column % 2 == 0 { row } else { 9 - row };
                shapes.push(json!({
                    "rect": [x + column * 38, 10 + row * 11, 36, 9],
                    "round": 1,
                    "light": board(unit, led),
                }));
            }
        }
    }
    // Then come three for the tower on that side.
    for (unit, first, x) in [(0, 50, 20), (1, 60, 750)] {
        for n in 0..3 {
            shapes.push(json!({
                "rect": [x, 140 + n * 46, 30, 44],
                "round": 4,
                "light": board(unit, first + n),
            }));
        }
    }
    shapes.extend(beams("chusan", 60, 680, 278));

    let (left, width) = (24, 47);
    // B, R and G of 31 LEDs from the right: a column, what is between it and the next, and so on.
    let slider =
        |led: u32| json!({ "state": "slider.slider.lights", "at": led * 3, "order": "brg" });
    for column in 1..=16u32 {
        let from_right = 16 - column;
        for (part, y, cell) in [("up", 295, 0), ("down", 357, 1)] {
            let mut shape = json!({
                "rect": [left + (column - 1) * width, y, width - 5, 60],
                "round": 3,
                "control": format!("chusan.slider.{column}.{part}"),
                // The whole column presses it too, and so do those who set all cells at once,
                // which count from the right.
                "shows": [
                    { "id": format!("chusan.slider.{column}") },
                    { "id": "slider.touch", "at": from_right * 2 + cell },
                ],
                "light": slider(from_right * 2),
            });
            if part == "up" {
                shape["label"] = json!(column.to_string());
            }
            shapes.push(shape);
        }
        if column < 16 {
            shapes.push(json!({
                "rect": [left + column * width - 4, 295, 3, 122],
                "round": 0,
                "light": slider(from_right * 2 - 1),
            }));
        }
    }
    panel("chusan", ["CHUNITHM", "中二节奏", "CHUNITHM"], [800, 430], shapes)
}

pub fn chuni() -> String {
    let shapes = beams("chuni", 60, 680, 150).collect();
    panel("chuni", ["CHUNITHM", "中二节奏", "CHUNITHM"], [800, 165], shapes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shapes(panel: &str) -> Vec<Value> {
        let (_, json) = panel.split_once(' ').unwrap();
        assert!(!panel.contains('\n'), "one line");
        let panel: Value = serde_json::from_str(json).unwrap();
        panel["shapes"].as_array().unwrap().clone()
    }

    #[test]
    fn every_led_of_chunithm_is_shown_once() {
        let mut lights: Vec<String> = Vec::new();
        for shape in shapes(&chusan()) {
            // The lower cell of a column has the light of the upper one.
            let lower = shape["control"].as_str().is_some_and(|c| c.ends_with(".down"));
            if !lower && !shape["light"].is_null() {
                lights.push(shape["light"].to_string());
            }
        }
        let count = lights.len();
        lights.sort();
        lights.dedup();
        assert_eq!((lights.len(), count), (53 + 63 + 31, 53 + 63 + 31));
        // The leftmost column has the last of the LEDs of the slider and the last of its cells.
        let first = shapes(&chusan());
        let first = first.iter().find(|s| s["control"] == "chusan.slider.1.down").unwrap();
        assert_eq!((&first["light"]["at"], &first["shows"][1]["at"]), (&json!(90), &json!(31)));
    }
}
