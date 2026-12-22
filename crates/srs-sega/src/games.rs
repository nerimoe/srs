//! Typed wrappers for built-in game control plugins (`mai2`, `mu3`, `chusan`, `chuni`).
//!
//! Each game plugin provides a global service (`mai2`, `mu3`, `chusan`, `chuni`) whose states are
//! mapped directly onto `io4` hardware channels under the calling plugin's own priority.

use srs_plugin::{Import, Interface, Result, State};

use crate::devices::Button;

/// Several buttons of a cabinet that a source reads at once, such as those a legacy DLL reports
/// as bits. Each is written as the button it is, so that each has its own sources on the bus.
#[must_use]
pub struct Buttons {
    buttons: Vec<Button>,
    last: Option<u32>,
}

impl Buttons {
    fn open(interface: &Interface, names: &[&str], label: &str) -> Result<Self> {
        let buttons = names
            .iter()
            .map(|name| interface.state_as(name, label).map(Button))
            .collect::<Result<_>>()?;
        Ok(Self { buttons, last: None })
    }

    /// Bit `i` of `mask` is button `i`. Only those that changed since the last call are written.
    pub fn set(&mut self, mask: u32) {
        let changed = self.last.map_or(u32::MAX, |last| last ^ mask);
        for (i, button) in self.buttons.iter().enumerate() {
            if changed & (1 << i) != 0 {
                button.set(mask & (1 << i) != 0);
            }
        }
        self.last = Some(mask);
    }

    /// Withdraws all of them.
    pub fn release(&mut self) {
        for button in &self.buttons {
            button.release();
        }
        self.last = None;
    }
}

/// maimai DX (`SDEZ`, `SDGA`, `SDGB`) cabinet controls (`Service("mai2")`).
#[derive(Clone, Copy)]
pub struct Mai2 {
    pub interface: Interface,
}

impl Import for Mai2 {
    const INTERFACE: &'static str = "mai2";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Mai2 {
    /// Player 1, then player 2: the eight buttons around the screen, then select.
    pub const BUTTONS: [&'static str; 18] = [
        "p1_button1",
        "p1_button2",
        "p1_button3",
        "p1_button4",
        "p1_button5",
        "p1_button6",
        "p1_button7",
        "p1_button8",
        "p1_select",
        "p2_button1",
        "p2_button2",
        "p2_button3",
        "p2_button4",
        "p2_button5",
        "p2_button6",
        "p2_button7",
        "p2_button8",
        "p2_select",
    ];

    /// Reads or writes a button control by member name.
    pub fn button(&self, name: &str) -> Result<Button> {
        self.interface.state(name).map(Button)
    }

    /// The buttons in the order of [`Self::BUTTONS`], under `label` (see `Interface::state_as`).
    pub fn buttons(&self, label: &str) -> Result<Buttons> {
        Buttons::open(&self.interface, &Self::BUTTONS, label)
    }

    pub fn p1_button(&self, index: u8) -> Result<Button> {
        self.button(&format!("p1_button{index}"))
    }

    pub fn p2_button(&self, index: u8) -> Result<Button> {
        self.button(&format!("p2_button{index}"))
    }

    pub fn p1_select(&self) -> Result<Button> {
        self.button("p1_select")
    }

    pub fn p2_select(&self) -> Result<Button> {
        self.button("p2_select")
    }
}

/// O.N.G.E.K.I. lever handle (`i16::MIN` left to `i16::MAX` right), mapped onto `io4.adc.0`.
#[must_use]
#[derive(Clone)]
pub struct Lever(pub State);

impl Lever {
    /// From `i16::MIN` (left) to `i16::MAX` (right).
    pub fn set(&self, position: i16) {
        self.0.set(&position.to_le_bytes());
    }

    /// Withdraws this plugin's lever input so lower-priority plugins or the mouse take over.
    pub fn release(&self) {
        self.0.release();
    }
}

/// O.N.G.E.K.I. (`SDDT`) cabinet controls (`Service("mu3")`).
#[derive(Clone, Copy)]
pub struct Mu3 {
    pub interface: Interface,
}

impl Import for Mu3 {
    const INTERFACE: &'static str = "mu3";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Mu3 {
    pub const BUTTONS: [&'static str; 10] = [
        "left1",
        "left2",
        "left3",
        "right1",
        "right2",
        "right3",
        "left_side",
        "right_side",
        "left_menu",
        "right_menu",
    ];

    /// Reads or writes a button control by member name.
    pub fn button(&self, name: &str) -> Result<Button> {
        self.interface.state(name).map(Button)
    }

    /// The buttons in the order of [`Self::BUTTONS`], under `label` (see `Interface::state_as`).
    pub fn buttons(&self, label: &str) -> Result<Buttons> {
        Buttons::open(&self.interface, &Self::BUTTONS, label)
    }

    pub fn lever(&self) -> Result<Lever> {
        self.interface.state("lever").map(Lever)
    }
}

/// The AIR sensors of both CHUNITHMs.
const IRS: [&str; 6] = ["ir1", "ir2", "ir3", "ir4", "ir5", "ir6"];

/// CHUNITHM NEW+ (`SDHD`, `SDGS`) cabinet controls (`Service("chusan")`).
#[derive(Clone, Copy)]
pub struct Chusan {
    pub interface: Interface,
}

impl Import for Chusan {
    const INTERFACE: &'static str = "chusan";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Chusan {
    /// AIR IR beam sensor `1..=6` (`ir1`..`ir6`).
    pub fn ir(&self, index: u8) -> Result<Button> {
        self.interface.state(&format!("ir{index}")).map(Button)
    }

    /// All six IR sensors, `ir1` first, under `label` (see `Interface::state_as`).
    pub fn irs(&self, label: &str) -> Result<Buttons> {
        Buttons::open(&self.interface, &IRS, label)
    }

    /// The slider, as [`crate::Slider::touch`].
    pub fn touch(&self) -> Result<State> {
        self.interface.state("touch")
    }

    /// Column `1..=16` of the slider from the left (`slider.<n>`), as
    /// [`crate::Slider::column`].
    pub fn slider(&self, column: u8) -> Result<State> {
        self.interface.state(&format!("slider.{column}"))
    }

    /// The upper cell of column `1..=16` alone (`slider.<n>.up`).
    pub fn slider_up(&self, column: u8) -> Result<State> {
        self.interface.state(&format!("slider.{column}.up"))
    }

    /// The lower cell of column `1..=16` alone (`slider.<n>.down`).
    pub fn slider_down(&self, column: u8) -> Result<State> {
        self.interface.state(&format!("slider.{column}.down"))
    }
}

/// Legacy CHUNITHM (`SDBT`) cabinet controls (`Service("chuni")`).
#[derive(Clone, Copy)]
pub struct Chuni {
    pub interface: Interface,
}

impl Import for Chuni {
    const INTERFACE: &'static str = "chuni";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Chuni {
    /// AIR IR beam sensor `1..=6` (`ir1`..`ir6`).
    pub fn ir(&self, index: u8) -> Result<Button> {
        self.interface.state(&format!("ir{index}")).map(Button)
    }

    /// All six IR sensors, `ir1` first, under `label` (see `Interface::state_as`).
    pub fn irs(&self, label: &str) -> Result<Buttons> {
        Buttons::open(&self.interface, &IRS, label)
    }
}
