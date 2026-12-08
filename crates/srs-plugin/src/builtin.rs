//! Interfaces of the `builtin` plugin. See `docs/plugins.md` for payloads.

use crate::{Import, Interface, Result, State};

/// A card lying on the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Card {
    Aime {
        luid: [u8; 10],
        uid: Option<[u8; 4]>,
    },
    /// MIFARE card given by the contents of blocks 1 and 2 (needed for Banapassport).
    Mifare {
        blocks: [u8; 32],
        uid: Option<[u8; 4]>,
    },
    Felica {
        idm: [u8; 8],
        pmm: Option<[u8; 8]>,
    },
}

impl Card {
    pub fn aime(luid: [u8; 10]) -> Self {
        Card::Aime { luid, uid: None }
    }

    pub fn to_bytes(self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Card::Aime { luid, uid } => {
                out.push(1);
                out.extend(luid);
                out.extend(uid.into_iter().flatten());
            }
            Card::Mifare { blocks, uid } => {
                out.push(2);
                out.extend(blocks);
                out.extend(uid.into_iter().flatten());
            }
            Card::Felica { idm, pmm } => {
                out.push(3);
                out.extend(idm);
                out.extend(pmm.into_iter().flatten());
            }
        }
        out
    }

    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        /// Splits `rest` into a required part and an all-or-nothing optional part.
        fn parts<const N: usize, const M: usize>(
            rest: &[u8],
        ) -> Option<([u8; N], Option<[u8; M]>)> {
            let head = rest.get(..N)?.try_into().ok()?;
            match &rest[N..] {
                [] => Some((head, None)),
                tail => Some((head, Some(tail.try_into().ok()?))),
            }
        }
        let (kind, rest) = data.split_first()?;
        match kind {
            1 => parts(rest).map(|(luid, uid)| Card::Aime { luid, uid }),
            2 => parts(rest).map(|(blocks, uid)| Card::Mifare { blocks, uid }),
            3 => parts(rest).map(|(idm, pmm)| Card::Felica { idm, pmm }),
            _ => None,
        }
    }
}

/// The card reader.
#[derive(Clone, Copy)]
pub struct Nfc {
    pub interface: Interface,
    card: State,
}

impl Import for Nfc {
    const INTERFACE: &'static str = "nfc";
    fn new(interface: Interface) -> Result<Self> {
        let card = interface.state("card")?;
        Ok(Self { interface, card })
    }
}

impl Nfc {
    /// Puts a card on the reader until the next call. `None` takes it away.
    pub fn set_card(&self, card: Option<Card>) {
        match card {
            Some(card) => self.card.set(&card.to_bytes()),
            None => self.card.clear(),
        }
    }

    pub fn on_led_changed(&self, f: impl Fn(u8, u8, u8) + Send + Sync + 'static) -> Result<()> {
        self.interface.subscribe("led_changed", move |data| {
            if let &[r, g, b] = data {
                f(r, g, b)
            }
        })
    }

    /// The game noticed a card (`Some`) or its absence.
    pub fn on_card_changed(
        &self,
        f: impl Fn(Option<Card>) + Send + Sync + Clone + 'static,
    ) -> Result<()> {
        let removed = f.clone();
        self.interface.subscribe("card_removed", move |_| removed(None))?;
        self.interface.subscribe("card_detected", move |data| f(Card::from_bytes(data)))
    }
}

/// Buttons, levers and coins.
#[derive(Clone, Copy)]
pub struct Io4 {
    pub interface: Interface,
}

impl Import for Io4 {
    const INTERFACE: &'static str = "io4";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

#[derive(Clone, Copy)]
pub struct Button(State);

impl Button {
    pub fn set(&self, pressed: bool) {
        self.0.set(&[pressed as u8])
    }
}

#[derive(Clone, Copy)]
pub struct Axis(State);

impl Axis {
    /// From `i16::MIN` (left) to `i16::MAX` (right).
    pub fn set(&self, position: i16) {
        self.0.set(&position.to_le_bytes())
    }
}

impl Io4 {
    /// A button of the current game, e.g. `p1_button1`. Fails if the game has no such button.
    pub fn button(&self, name: &str) -> Result<Button> {
        self.interface.state(&format!("button.{name}")).map(Button)
    }

    /// A lever of the current game, e.g. `lever`.
    pub fn axis(&self, name: &str) -> Result<Axis> {
        self.interface.state(&format!("axis.{name}")).map(Axis)
    }

    pub fn insert_coin(&self, chute: u8, count: u16) -> Result<()> {
        let [a, b] = count.to_le_bytes();
        self.interface.send("coin", &[chute, a, b])
    }

    /// The board's two groups of switches as bits, 1 = pressed. For games without named
    /// buttons.
    pub fn set_switches(&self, groups: [u16; 2]) -> Result<()> {
        let bytes: Vec<u8> = groups.into_iter().flat_map(u16::to_le_bytes).collect();
        self.interface.state("switches").map(|state| state.set(&bytes))
    }

    pub fn on_gpio_changed(&self, f: impl Fn(&[u8]) + Send + Sync + 'static) -> Result<()> {
        self.interface.subscribe("gpio_changed", f)
    }
}

/// VFD display state, as carried by the events of interface `vfd`. Padding is spelled out
/// because the struct is also sent as bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VfdState {
    pub encoding: u8,
    pub text_speed: u8,
    pub scroll_enabled: u8,
    pub _pad0: u8,
    pub h_scroll: u16,
    pub cursor_x: u16,
    pub cursor_y: u8,
    pub _pad1: u8,
    pub wnd_x0: u16,
    pub wnd_y0: u8,
    pub _pad2: u8,
    pub wnd_x1: u16,
    pub wnd_y1: u8,
    pub rotate: u8,
    pub brightness: u8,
    pub screen_on: u8,
    pub clear_seq: u32,
}

const _: () = assert!(std::mem::size_of::<VfdState>() == 24);

impl VfdState {
    pub fn as_bytes(&self) -> &[u8; 24] {
        unsafe { &*(self as *const Self as *const [u8; 24]) }
    }

    /// Splits an event payload into the state and what follows it.
    pub fn split_from(data: &[u8]) -> Option<(Self, &[u8])> {
        let rest = data.get(24..)?;
        Some((unsafe { std::ptr::read_unaligned(data.as_ptr().cast()) }, rest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_encoding_roundtrips_and_rejects_bad_lengths() {
        let cards = [
            Card::aime([7; 10]),
            Card::Aime { luid: [7; 10], uid: Some([1, 2, 3, 4]) },
            Card::Mifare { blocks: [9; 32], uid: None },
            Card::Felica { idm: [3; 8], pmm: Some([4; 8]) },
        ];
        for card in cards {
            assert_eq!(Card::from_bytes(&card.to_bytes()), Some(card));
        }
        assert_eq!(Card::from_bytes(&[1, 0, 0]), None);
        assert_eq!(Card::from_bytes(&[3; 12]), None);
        assert_eq!(Card::from_bytes(&[9; 11]), None);
    }
}
