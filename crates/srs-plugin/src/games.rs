//! Typed wrappers for built-in game control plugins (`mai2`, `mu3`, `chusan`, `chuni`).
//!
//! Each game plugin provides a global service (`mai2`, `mu3`, `chusan`, `chuni`) whose states are
//! mapped directly onto `io4` hardware channels under the calling plugin's own priority.

use crate::builtin::Button;
use crate::{Import, Interface, Result, State};

/// Atomic bitmask of all buttons/IR sensors of a cabinet, ordered by its button table.
#[derive(Clone, Copy)]
pub struct ButtonMask(pub State);

impl ButtonMask {
    /// Updates all bits of this plugin atomically in a single state write.
    pub fn set(&self, mask: u32) {
        self.0.set(&mask.to_le_bytes());
    }

    /// Withdraws this plugin's button mask cleanly.
    pub fn release(&self) {
        self.0.release();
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
    /// Names of all buttons
    pub const BUTTONS: &'static [&'static str] = &[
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

    /// One of [`Self::BUTTONS`]
    pub fn button(&self, name: &str) -> Result<Button> {
        self.interface.state(name).map(Button)
    }

    /// Atomic bitmask of all [`Self::BUTTONS`], ordered by its button table.
    pub fn buttons(&self) -> Result<ButtonMask> {
        self.interface.state("buttons").map(ButtonMask)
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
#[derive(Clone, Copy)]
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
    /// Names of all buttons
    pub const BUTTONS: &'static [&'static str] = &[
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

    /// One of [`Self::BUTTONS`]
    pub fn button(&self, name: &str) -> Result<Button> {
        self.interface.state(name).map(Button)
    }

    /// Atomic bitmask of all [`Self::BUTTONS`], ordered by its button table.
    pub fn buttons(&self) -> Result<ButtonMask> {
        self.interface.state("buttons").map(ButtonMask)
    }

    pub fn lever(&self) -> Result<Lever> {
        self.interface.state("lever").map(Lever)
    }
}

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

    /// Atomic 6-bit mask of all IR sensors (`bit 0` = `ir1` .. `bit 5` = `ir6`).
    pub fn irs(&self) -> Result<ButtonMask> {
        self.interface.state("buttons").map(ButtonMask)
    }

    /// The slider, as [`crate::builtin::Slider::touch`].
    pub fn touch(&self) -> Result<State> {
        self.interface.state("touch")
    }

    /// Column `1..=16` of the slider from the left (`slider.<n>`), as
    /// [`crate::builtin::Slider::column`].
    pub fn slider(&self, column: u8) -> Result<State> {
        self.interface.state(&format!("slider.{column}"))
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

    /// Atomic 6-bit mask of all IR sensors (`bit 0` = `ir1` .. `bit 5` = `ir6`).
    pub fn irs(&self) -> Result<ButtonMask> {
        self.interface.state("buttons").map(ButtonMask)
    }
}
