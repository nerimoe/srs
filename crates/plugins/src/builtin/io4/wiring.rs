//! Which button of a game is wired to which input of the IO4 board.

/// Each entry is `name=input=default key`.
///
/// Buttons are `group.bit`, with `!` in front if they read as 0 while pressed. Levers are
/// `adc<channel>`, with `-` in front if the value falls from left to right.
const GAMES: &[(&[&str], &str)] = &[
    (
        // maimai DX
        &["SDEZ", "SDGA", "SDGB"],
        "p1_button1=!0.2=W p1_button2=!0.3=E p1_button3=!0.0=D p1_button4=!0.15=C \
         p1_button5=!0.14=X p1_button6=!0.13=Z p1_button7=!0.12=A p1_button8=!0.11=Q \
         p1_select=0.1=3 \
         p2_button1=!1.2=Numpad8 p2_button2=!1.3=Numpad9 p2_button3=!1.0=Numpad6 \
         p2_button4=!1.15=Numpad3 p2_button5=!1.14=Numpad2 p2_button6=!1.13=Numpad1 \
         p2_button7=!1.12=Numpad4 p2_button8=!1.11=Numpad7 p2_select=1.4=NumpadMultiply",
    ),
    (
        // O.N.G.E.K.I.
        &["SDDT"],
        "left1=0.0=A left2=0.5=S left3=0.4=D right1=0.1=J right2=1.0=K right3=0.15=L \
         left_side=!1.15=Q right_side=!0.14=E left_menu=1.14=U right_menu=0.13=O \
         lever=-adc0=Mouse",
    ),
];

/// The same on every cabinet.
const COMMON: &str = "test=0.9=F1 service=0.6=F2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Button { group: usize, bit: u8, active_low: bool },
    Axis { channel: usize, reversed: bool },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Wire {
    pub name: String,
    pub input: Input,
    pub key: String,
}

fn parse_wire(text: &str) -> Option<Wire> {
    let (name, rest) = text.split_once('=')?;
    let (input, key) = rest.split_once('=').unwrap_or((rest, ""));
    let input = if let Some((sign, channel)) = input.split_once("adc") {
        Input::Axis {
            channel: channel.parse().ok().filter(|c| *c < 8)?,
            reversed: sign == "-",
        }
    } else {
        let (group, bit) = input.trim_start_matches('!').split_once('.')?;
        Input::Button {
            group: group.parse().ok().filter(|g| *g < 2)?,
            bit: bit.parse().ok().filter(|b| *b < 16)?,
            active_low: input.starts_with('!'),
        }
    };
    Some(Wire {
        name: name.to_string(),
        input,
        key: key.to_string(),
    })
}

/// Parses entries separated by spaces. `Err` is the first one that makes no sense.
pub fn parse(text: &str) -> Result<Vec<Wire>, &str> {
    text.split_whitespace().map(|t| parse_wire(t).ok_or(t)).collect()
}

/// Wiring of a game, or just the common buttons if we don't know it.
pub fn for_game(game_id: &str) -> String {
    let game = GAMES.iter().find(|(ids, _)| ids.contains(&game_id)).map_or("", |(_, w)| w);
    format!("{COMMON} {game}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::keys::Key;

    #[test]
    fn wiring_tables_are_valid() {
        for id in GAMES.iter().flat_map(|(ids, _)| *ids) {
            let text = for_game(id);
            let wires = parse(&text).unwrap();
            for (i, wire) in wires.iter().enumerate() {
                assert!(wire.key == "Mouse" || Key::parse(&wire.key).is_some(), "{wire:?}");
                for other in &wires[..i] {
                    assert!(other.name != wire.name && other.key != wire.key, "{wire:?}");
                    assert_ne!(other.input, wire.input);
                }
            }
        }
        assert_eq!(parse(&for_game("????")).unwrap().len(), 2);
        for bad in ["a", "a=0", "a=2.0", "a=0.16", "a=adc8"] {
            assert_eq!(parse(bad), Err(bad));
        }
    }
}
