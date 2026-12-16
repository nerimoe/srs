//! Typed SEGA arcade device and game service wrappers built on [`srs_plugin`].

pub mod devices;
pub mod games;

pub use devices::{
    Adc, Button, Card, CardEvent, Hwmon, Io4, Io4Frame, Led15070, Led15093, Net, Nfc, Nusec,
    Slider, Vfd, VfdState, CARD_TYPE_FELICA, CARD_TYPE_MIFARE, SLIDER_CELLS, SLIDER_COLUMNS,
};
pub use games::{ButtonMask, Chuni, Chusan, Lever, Mai2, Mu3};
