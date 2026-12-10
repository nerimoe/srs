//! Typed wrappers for built-in game control plugins (`mai2`, `mu3`, `chusan`, `chuni`).
//!
//! Each game plugin provides a global service (`mai2`, `mu3`, `chusan`, `chuni`) whose states are
//! mapped directly onto `io4` hardware channels under the calling plugin's own priority.

use crate::builtin::Button;
use crate::{Import, Interface, Result, State};

/// maimai DX (`SDEZ`, `SDGA`, `SDGB`) cabinet controls (`Service("mai2")`).
#[derive(Clone, Copy)]
pub struct Mai2 {
    pub interface: Interface,
}

impl Import for Mai2 {
    const INTERFACE: &'static str = "game.mai2";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Mai2 {
    /// Named control: `p1_button1`..`p1_button8`, `p1_select`, `p2_button1`..`p2_button8`,
    /// `p2_select`.
    pub fn button(&self, name: &str) -> Result<Button> {
        self.interface.state(name).map(Button)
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
    const INTERFACE: &'static str = "game.mu3";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Mu3 {
    /// Named button: `left1`..`left3`, `right1`..`right3`, `left_side`, `right_side`,
    /// `left_menu`, `right_menu`.
    pub fn button(&self, name: &str) -> Result<Button> {
        self.interface.state(name).map(Button)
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
    const INTERFACE: &'static str = "game.chusan";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Chusan {
    /// AIR IR beam sensor `1..=6` (`ir1`..`ir6`).
    pub fn ir(&self, index: u8) -> Result<Button> {
        self.interface.state(&format!("ir{index}")).map(Button)
    }
}

/// Legacy CHUNITHM (`SDBT`) cabinet controls (`Service("chuni")`).
#[derive(Clone, Copy)]
pub struct Chuni {
    pub interface: Interface,
}

impl Import for Chuni {
    const INTERFACE: &'static str = "game.chuni";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Chuni {
    /// AIR IR beam sensor `1..=6` (`ir1`..`ir6`).
    pub fn ir(&self, index: u8) -> Result<Button> {
        self.interface.state(&format!("ir{index}")).map(Button)
    }
}
