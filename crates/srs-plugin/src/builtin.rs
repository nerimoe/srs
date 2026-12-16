//! Typed wrappers and wire types for built-in services (`nfc`, `io4`, `vfd`).

use std::ops::Deref;
use std::sync::{Arc, Mutex};

use crate::{Flow, Import, Interface, Result, State, Subscription};

/// Wire type byte for ISO 14443-A / MIFARE cards (matching SEGA `kDETECT_CARDTYPE_14443A`).
pub const CARD_TYPE_MIFARE: u8 = 0x10;
/// Wire type byte for FeliCa cards (matching SEGA `kDETECT_CARDTYPE_FELICA`).
pub const CARD_TYPE_FELICA: u8 = 0x20;

/// A card lying on the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Card {
    /// ISO 14443-A / MIFARE Classic card with optional UID (0..=7 bytes) and full Sector 0
    /// (blocks 0..=3, 64 bytes).
    Mifare {
        uid: [u8; 7],
        uid_len: u8,
        sector0: [u8; 64],
    },
    Felica {
        idm: [u8; 8],
        pmm: Option<[u8; 8]>,
    },
}

impl Card {
    /// Helper for an Aime card: builds a MIFARE card with the 10-byte BCD access code placed in
    /// block 2 (`sector0[38..48]`).
    pub fn aime(luid: [u8; 10]) -> Self {
        Self::aime_with_uid(luid, &[])
    }

    /// Helper for an Aime card with an explicit UID (4 or 7 bytes; empty for default).
    pub fn aime_with_uid(luid: [u8; 10], uid: &[u8]) -> Self {
        let mut sector0 = [0u8; 64];
        sector0[38..48].copy_from_slice(&luid);
        Self::mifare(uid, sector0)
    }

    /// ISO 14443-A / MIFARE card with full 64-byte Sector 0 (blocks 0..=3).
    pub fn mifare(uid: &[u8], sector0: [u8; 64]) -> Self {
        let mut buf = [0u8; 7];
        let len = uid.len().min(7);
        buf[..len].copy_from_slice(&uid[..len]);
        Card::Mifare { uid: buf, uid_len: len as u8, sector0 }
    }

    /// MIFARE card constructed from blocks 1 and 2 (32 bytes, e.g. Banapassport).
    pub fn mifare_blocks(uid: &[u8], blocks12: [u8; 32]) -> Self {
        let mut sector0 = [0u8; 64];
        sector0[16..48].copy_from_slice(&blocks12);
        Self::mifare(uid, sector0)
    }

    pub fn felica(idm: [u8; 8], pmm: Option<[u8; 8]>) -> Self {
        Card::Felica { idm, pmm }
    }

    /// Explicit UID bytes of a MIFARE card, if provided.
    pub fn uid(&self) -> Option<&[u8]> {
        match self {
            Card::Mifare { uid, uid_len, .. } if *uid_len > 0 => Some(&uid[..*uid_len as usize]),
            _ => None,
        }
    }

    /// Builds the SEGA `0x42 CARD_DETECT` entry bytes (after the leading count byte).
    pub fn to_detect_payload(&self, default_uid: &[u8], default_pmm: &[u8; 8]) -> Vec<u8> {
        match self {
            Card::Mifare { uid, uid_len, .. } => {
                let uid = if *uid_len > 0 { &uid[..*uid_len as usize] } else { default_uid };
                let mut out = Vec::with_capacity(2 + uid.len());
                out.push(CARD_TYPE_MIFARE);
                out.push(uid.len() as u8);
                out.extend_from_slice(uid);
                out
            }
            Card::Felica { idm, pmm } => {
                let pmm = pmm.as_ref().unwrap_or(default_pmm);
                let mut out = Vec::with_capacity(18);
                out.push(CARD_TYPE_FELICA);
                out.push(16);
                out.extend_from_slice(idm);
                out.extend_from_slice(pmm);
                out
            }
        }
    }

    pub fn to_bytes(self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Card::Mifare { uid, uid_len, sector0 } => {
                let len = (uid_len as usize).min(7);
                out.reserve(2 + len + 64);
                out.push(CARD_TYPE_MIFARE);
                out.push(len as u8);
                out.extend_from_slice(&uid[..len]);
                out.extend_from_slice(&sector0);
            }
            Card::Felica { idm, pmm } => {
                out.reserve(1 + 8 + if pmm.is_some() { 8 } else { 0 });
                out.push(CARD_TYPE_FELICA);
                out.extend_from_slice(&idm);
                out.extend(pmm.into_iter().flatten());
            }
        }
        out
    }

    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        let (&kind, rest) = data.split_first()?;
        match kind {
            CARD_TYPE_MIFARE => {
                let (&uid_len, rest) = rest.split_first()?;
                let len = uid_len as usize;
                if len > 7 || rest.len() != len + 64 {
                    return None;
                }
                let mut uid = [0u8; 7];
                uid[..len].copy_from_slice(&rest[..len]);
                let sector0: [u8; 64] = rest[len..].try_into().ok()?;
                Some(Card::Mifare { uid, uid_len, sector0 })
            }
            CARD_TYPE_FELICA => {
                let idm: [u8; 8] = rest.get(..8)?.try_into().ok()?;
                let pmm = match &rest[8..] {
                    [] => None,
                    tail => Some(tail.try_into().ok()?),
                };
                Some(Card::Felica { idm, pmm })
            }
            _ => None,
        }
    }
}

/// A card reported by `nfc` along with the plugin ID that supplied it
/// and the monotonic state revision (`rev`) returned by `set_card`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardEvent {
    pub source: u32,
    pub rev: u64,
    pub card: Card,
}

impl CardEvent {
    pub fn to_bytes(self) -> Vec<u8> {
        let card = self.card.to_bytes();
        let mut out = Vec::with_capacity(12 + card.len());
        out.extend_from_slice(&self.source.to_le_bytes());
        out.extend_from_slice(&self.rev.to_le_bytes());
        out.extend_from_slice(&card);
        out
    }

    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        let source = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?);
        let rev = u64::from_le_bytes(data.get(4..12)?.try_into().ok()?);
        let card = Card::from_bytes(data.get(12..)?)?;
        Some(Self { source, rev, card })
    }
}

/// The card reader service (`"nfc"`).
#[derive(Clone)]
pub struct Nfc {
    pub interface: Interface,
    card: Arc<Mutex<Option<State>>>,
}

impl Deref for Nfc {
    type Target = Interface;
    fn deref(&self) -> &Interface {
        &self.interface
    }
}

impl Import for Nfc {
    const INTERFACE: &'static str = "nfc";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface, card: Arc::new(Mutex::new(None)) })
    }
}

impl Nfc {
    /// The address of the LED board of the card reader on its line, see [`Request::addr`]: its
    /// commands are those from 0x80 on. Those of the reader itself are at 0.
    ///
    /// [`Request::addr`]: crate::command::Request::addr
    pub const LED_BOARD: u32 = 0x08;

    /// CARD_DETECT, with which the game waits for a card: there is none yet as long as it says
    /// so. A second at most, as `SEGA_FASTREAD_TIMEOUT_MS` of the HINATA firmware is 1.8 seconds,
    /// but the game gives up after 2.
    pub const WAIT_FOR_CARD: crate::command::Wait = crate::command::Wait {
        addr: 0,
        opcode: 0x42,
        nothing: &[0],
        within: std::time::Duration::from_millis(1000),
    };

    /// Puts a card on the reader until changed or released. Returns the monotonic state revision
    /// (> 0) for `Some`, or `0` after releasing for `None`.
    pub fn set_card(&self, card: Option<Card>) -> u64 {
        let mut guard = self.card.lock().unwrap();
        match card {
            Some(card) => {
                if guard.is_none() {
                    let Ok(state) = self.interface.state("card") else {
                        return 0;
                    };
                    *guard = Some(state);
                }
                guard.as_ref().unwrap().set(&card.to_bytes())
            }
            None => {
                if let Some(state) = guard.as_ref() {
                    state.release();
                }
                0
            }
        }
    }

    /// Withdraws this plugin's card from the reader.
    pub fn release_card(&self) {
        if let Some(state) = self.card.lock().unwrap().as_ref() {
            state.release();
        }
    }

    /// Hold-to-scan control (`nfc.scan`), used by `emulate.nfc.card_file`.
    pub fn scan(&self) -> Result<Button> {
        self.interface.state("scan").map(Button)
    }

    /// Fired on `START_POLLING` (`true`) and `STOP_POLLING` (`false`).
    pub fn on_polling_changed(
        &self,
        f: impl Fn(bool) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.interface.state("nfc.polling.changed")?.subscribe(false, move |u| {
            if let Some(&[on]) = u.data {
                f(on != 0);
            }
        })
    }

    /// Fired every time `CARD_DETECT` hands a card to the game.
    pub fn on_card_read(
        &self,
        f: impl Fn(CardEvent) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.interface.state("nfc.card.read")?.subscribe(false, move |u| {
            if let Some(ev) = u.data.and_then(CardEvent::from_bytes) {
                f(ev);
            }
        })
    }

    /// Edge-triggered: fired when the game first sees a card or a different card.
    pub fn on_card_detected(
        &self,
        f: impl Fn(CardEvent) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.interface.state("nfc.card.detected")?.subscribe(false, move |u| {
            if let Some(ev) = u.data.and_then(CardEvent::from_bytes) {
                f(ev);
            }
        })
    }

    /// Edge-triggered: fired when the card disappears from `CARD_DETECT`.
    pub fn on_card_removed(&self, f: impl Fn() + Send + Sync + 'static) -> Result<Subscription> {
        self.interface.state("nfc.card.removed")?.subscribe(false, move |u| {
            if u.data.is_some() {
                f();
            }
        })
    }

    pub fn on_led_changed(
        &self,
        f: impl Fn(u8, u8, u8) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.interface.state("nfc.led.changed")?.subscribe(false, move |u| {
            if let Some(&[r, g, b]) = u.data {
                f(r, g, b);
            }
        })
    }
}

/// Raw IO4 I/O control board channels. Game-specific controls live in game plugins (e.g.
/// `mai2`, `mu3`, `chusan`, `chuni`).
#[derive(Clone, Copy)]
pub struct Io4 {
    pub interface: Interface,
}

impl Deref for Io4 {
    type Target = Interface;
    fn deref(&self) -> &Interface {
        &self.interface
    }
}

impl Import for Io4 {
    const INTERFACE: &'static str = "io4";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

#[must_use]
#[derive(Clone)]
pub struct Button(pub State);

impl Button {
    pub fn set(&self, pressed: bool) {
        self.0.set(&[pressed as u8]);
    }

    pub fn release(&self) {
        self.0.release();
    }
}

#[must_use]
#[derive(Clone)]
pub struct Adc(pub State);

impl Adc {
    /// Raw 16-bit unsigned ADC / spinner value.
    pub fn set(&self, value: u16) {
        self.0.set(&value.to_le_bytes());
    }

    /// Withdraws this plugin's value so lower-priority plugins or defaults take over.
    pub fn release(&self) {
        self.0.release();
    }
}

impl Io4 {
    /// The command that `frame.io4` asks for each report the game reads: the 64-byte report, to
    /// be filled in. The board has no such command; it is how the report reaches handlers.
    pub const POLL: u32 = 0x100;

    /// One switch bit: `group` in `0..=1`, `bit` in `0..=15`.
    pub fn switch(&self, group: usize, bit: u8) -> Result<Button> {
        self.interface.state(&format!("switch.{group}.{bit}")).map(Button)
    }

    /// Cabinet TEST switch (`switch.0.9`).
    pub fn test(&self) -> Result<Button> {
        self.interface.state("test").map(Button)
    }

    /// Cabinet SERVICE switch (`switch.0.6`).
    pub fn service(&self) -> Result<Button> {
        self.interface.state("service").map(Button)
    }

    /// Raw 16-bit ADC channel `0..=7`.
    pub fn adc(&self, channel: usize) -> Result<Adc> {
        self.interface.state(&format!("adc.{channel}")).map(Adc)
    }

    /// Raw 16-bit spinner channel `0..=3`.
    pub fn spinner(&self, channel: usize) -> Result<Adc> {
        self.interface.state(&format!("spinner.{channel}")).map(Adc)
    }

    pub fn insert_coin(&self, chute: u8, count: u16) -> Result<()> {
        let [a, b] = count.to_le_bytes();
        let coin = self.interface.state("coin")?;
        if coin.has_subscribers() {
            coin.set(&[chute, a, b]);
            Ok(())
        } else {
            crate::err("no subscriber for 'coin'")
        }
    }

    /// Two groups of switch bits as one bitmask state (`[u16; 2]` LE, merged by bitwise OR).
    pub fn switches(&self) -> Result<State> {
        self.interface.state("switches")
    }

    /// The board's two groups of switches as bits, 1 = pressed (merged by bitwise OR).
    /// Keep the returned [`State`] alive as long as the switches should remain asserted.
    pub fn set_switches(&self, groups: [u16; 2]) -> Result<State> {
        let [a, b] = groups[0].to_le_bytes();
        let [c, d] = groups[1].to_le_bytes();
        let state = self.interface.state("switches")?;
        state.set(&[a, b, c, d]);
        Ok(state)
    }

    /// Declares which switch bits are active-low on this cabinet (merged by bitwise OR).
    /// Keep the returned [`State`] alive for the cabinet's lifetime.
    pub fn set_active_low(&self, masks: [u16; 2]) -> Result<State> {
        let [a, b] = masks[0].to_le_bytes();
        let [c, d] = masks[1].to_le_bytes();
        let state = self.interface.state("active_low")?;
        state.set(&[a, b, c, d]);
        Ok(state)
    }

    pub fn on_gpio_changed(
        &self,
        f: impl Fn(&[u8]) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.interface.state("io4.gpio.changed")?.subscribe(false, move |u| {
            if let Some(data) = u.data {
                f(data);
            }
        })
    }

    pub fn on_button_changed(
        &self,
        f: impl Fn([u16; 2]) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.interface.state("io4.button.changed")?.subscribe(false, move |u| {
            if let Some(&[a, b, c, d]) = u.data {
                f([u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d])]);
            }
        })
    }

    pub fn on_coin_inserted(
        &self,
        f: impl Fn(u8, u16, u16) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.interface.state("io4.coin.inserted")?.subscribe(false, move |u| {
            if let Some(&[chute, a, b, c, d]) = u.data {
                f(chute, u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]));
            }
        })
    }

    /// Asks `io4` to re-assemble its report (and refresh the shared-memory snapshot), for `frame`
    /// hook handlers whose output depends on something outside `io4`'s own states.
    pub fn refresh(&self) -> Result<()> {
        self.interface.state("refresh")?.set(&[]);
        Ok(())
    }
}

/// 64-byte IO4 IN poll report flowing through the `"io4"` service's `"frame"` hook.
///
/// Layout matches the SEGA IO4 HID IN report byte-for-byte so handlers can read or mutate
/// fields on the stack with zero allocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Io4Frame(pub [u8; 64]);

impl Io4Frame {
    pub fn from_slice(data: &[u8]) -> Option<Self> {
        let bytes: [u8; 64] = data.try_into().ok()?;
        Some(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8; 64] {
        &self.0
    }

    pub fn adc(&self, channel: usize) -> u16 {
        let off = 1 + channel * 2;
        u16::from_le_bytes([self.0[off], self.0[off + 1]])
    }

    pub fn set_adc(&mut self, channel: usize, value: u16) {
        let off = 1 + channel * 2;
        self.0[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }

    pub fn switches(&self) -> [u16; 2] {
        [u16::from_le_bytes([self.0[29], self.0[30]]), u16::from_le_bytes([self.0[31], self.0[32]])]
    }

    pub fn set_switches(&mut self, groups: [u16; 2]) {
        self.0[29..31].copy_from_slice(&groups[0].to_le_bytes());
        self.0[31..33].copy_from_slice(&groups[1].to_le_bytes());
    }
}

crate::service! {
    /// DNS and the virtual LAN. See docs/plugins.md for what it has, and for the payloads.
    pub struct Net("net");
    /// The display that shows texts. See [`VfdState`].
    pub struct Vfd("vfd");
    /// The LED boards
    pub struct Led15070("led15070");
    /// The LED boards of CHUNITHM
    pub struct Led15093("led15093");
    /// The ground slider of CHUNITHM
    pub struct Slider("slider");
    /// The keychip, as far as it counts credits
    pub struct Nusec("nusec");
    /// Temperatures
    pub struct Hwmon("hwmon");
}

crate::commands! {
    Hwmon = "hwmon",
    Io4 = "io4",
    Led15070 = "led15070",
    Led15093 = "led15093",
    Net = "net",
    Slider = "slider",
    Nfc = "nfc",
    Nusec = "nusec",
    Vfd = "vfd",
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

impl Vfd {
    /// The game has written a text. It continues at the cursor unless the state says otherwise.
    pub fn on_text_written(
        &self,
        f: impl Fn(VfdState, &str) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.state("vfd.text.written")?.subscribe(false, move |u| {
            if let Some((state, text)) = u.data.and_then(VfdState::split_from) {
                f(state, &state.decode(text));
            }
        })
    }

    /// Anything else has changed, such as the cursor, or [`VfdState::clear_seq`].
    pub fn on_state_changed(
        &self,
        f: impl Fn(VfdState) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.state("vfd.state.changed")?.subscribe(false, move |u| {
            if let Some((state, _)) = u.data.and_then(VfdState::split_from) {
                f(state);
            }
        })
    }
}

impl Led15070 {
    /// The board shows new colors on its 32 LEDs: board, then R, G, B and the speed at which it
    /// fades to them, 0 for at once.
    pub fn on_gs_updated(
        &self,
        f: impl Fn(u8, &[[u8; 4]]) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.state("led15070.gs.updated")?.subscribe(false, move |u| {
            if let Some((&board, leds)) = u.data.and_then(<[u8]>::split_first) {
                f(board, leds.as_chunks().0);
            }
        })
    }
}

impl Led15093 {
    /// The board shows new colors: board, then R, G and B of each LED, in the order the board
    /// drives them.
    pub fn on_updated(
        &self,
        f: impl Fn(u8, &[[u8; 3]]) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.state("led15093.updated")?.subscribe(false, move |u| {
            if let Some((&board, leds)) = u.data.and_then(<[u8]>::split_first) {
                f(board, leds.as_chunks().0);
            }
        })
    }
}

/// How many touch cells the slider has: 16 columns of 2, from the right, the upper one first.
pub const SLIDER_CELLS: usize = 32;
/// How many columns the slider has, of two cells each.
pub const SLIDER_COLUMNS: usize = 16;

impl Slider {
    /// The command that `frame.slider` asks for each report while the scan runs, answered with
    /// [`SLIDER_CELLS`] bytes of pressure. The slider sends these by itself; the game never asks.
    pub const REPORT: u32 = 0x01;

    /// How hard each cell is pressed, 0 for not at all: `[u8; SLIDER_CELLS]`. What all plugins set
    /// is merged, the highest value counts.
    pub fn touch(&self) -> Result<State> {
        self.state("touch")
    }

    /// How hard column `1..=16` is pressed, counted from the left as the player sees it: `u8`, 0
    /// for not at all. Both of its cells; merged with [`Self::touch`], the highest value counts.
    pub fn column(&self, column: u8) -> Result<State> {
        self.state(&format!("column.{column}"))
    }

    /// The slider shows new colors: B, R and G of each of its 31 LEDs, from the right, as the
    /// game sends them.
    pub fn on_lights(
        &self,
        f: impl Fn(&[[u8; 3]]) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.state("slider.lights")?.subscribe(false, move |u| {
            if let Some(data) = u.data {
                f(data.as_chunks().0);
            }
        })
    }
}

impl VfdState {
    pub fn as_bytes(&self) -> &[u8; 24] {
        unsafe { &*(self as *const Self as *const [u8; 24]) }
    }

    /// Text in the encoding the display is set to
    pub fn decode(&self, text: &[u8]) -> String {
        #[link(name = "kernel32")]
        extern "system" {
            fn MultiByteToWideChar(
                code_page: u32,
                flags: u32,
                text: *const u8,
                len: i32,
                out: *mut u16,
                cap: i32,
            ) -> i32;
        }
        let code_page = match self.encoding {
            0 => 936, // GB 2312
            1 => 950, // Big5
            3 => 949, // KS C 5601
            _ => 932, // Shift JIS
        };
        // No encoding has more UTF-16 units than bytes.
        let mut wide = vec![0; text.len()];
        let (len, cap) = (text.len() as i32, wide.len() as i32);
        let n = unsafe {
            MultiByteToWideChar(code_page, 0, text.as_ptr(), len, wide.as_mut_ptr(), cap)
        };
        String::from_utf16_lossy(&wide[..n as usize])
    }

    /// Splits an event payload into the state and what follows it.
    pub fn split_from(data: &[u8]) -> Option<(Self, &[u8])> {
        let rest = data.get(24..)?;
        Some((unsafe { std::ptr::read_unaligned(data.as_ptr().cast()) }, rest))
    }
}

/// What srs itself offers (`"srs"`): what it was started with, and a way to end it.
#[derive(Clone, Copy)]
pub struct Srs {
    pub interface: Interface,
}

impl Deref for Srs {
    type Target = Interface;
    fn deref(&self) -> &Interface {
        &self.interface
    }
}

impl Import for Srs {
    const INTERFACE: &'static str = "srs";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Srs {
    fn text(&self, state: &str) -> Result<String> {
        Ok(self.interface.state(state)?.value(|data| {
            data.map(|d| String::from_utf8_lossy(d).into_owned()).unwrap_or_default()
        }))
    }

    /// The path of `srs.toml`.
    pub fn config(&self) -> Result<String> {
        self.text("config")
    }

    /// The path of the plugins folder.
    pub fn plugins(&self) -> Result<String> {
        self.text("plugins")
    }

    /// The version of srs, e.g. `0.1.0`.
    pub fn version(&self) -> Result<String> {
        self.text("version")
    }

    /// The git commit srs was built from, if known.
    pub fn commit(&self) -> Result<String> {
        self.text("commit")
    }

    /// What to start, if it was given on the command line of srs. Empty otherwise.
    pub fn command(&self) -> Result<String> {
        self.text("command")
    }

    /// The DLLs that connect a process to srs, one for each kind of process (x64 and x86).
    pub fn hooks(&self) -> Result<Vec<String>> {
        Ok(self.text("hooks")?.lines().map(String::from).collect())
    }

    /// More DLLs for every process, from the command line of srs.
    pub fn dlls(&self) -> Result<Vec<String>> {
        Ok(self.text("dlls")?.lines().map(String::from).collect())
    }

    /// The language of what srs writes to the config, e.g. `zh`.
    pub fn language(&self) -> Result<String> {
        self.text("language")
    }

    /// Whether srs was asked for debug output.
    pub fn debug(&self) -> Result<bool> {
        Ok(self.text("debug")? == "1")
    }

    /// Whether srs only says what plugins say (`srs.exe --describe`), so that nothing is to start.
    pub fn describing(&self) -> Result<bool> {
        Ok(self.text("describe")? == "1")
    }

    /// Ends srs, with `code` for whoever started it.
    pub fn exit(&self, code: u32) -> Result<()> {
        let state = self.interface.state("exit")?;
        if state.has_subscribers() {
            state.set(&code.to_le_bytes());
            Ok(())
        } else {
            crate::err("no subscriber for 'exit'")
        }
    }

    /// Fired when a process with the hook has read its settings.
    pub fn on_hook_ready(&self, f: impl Fn() + Send + Sync + 'static) -> Result<Subscription> {
        self.interface.state("srs.hook.ready")?.subscribe(false, move |u| {
            if u.data.is_some() {
                f();
            }
        })
    }

    /// Runs when a process with the hook connects, before it learns its devices and settings.
    pub fn on_handshake(&self, f: impl Fn() + Send + Sync + 'static) -> Result<()> {
        self.interface.hook("handshake")?.attach(move |_| {
            f();
            Flow::Continue
        })
    }

    /// DIP switch `n` (1 to 8) of the cabinet. The hook reads it when the game starts.
    pub fn dipsw(&self, n: u8) -> Result<DipSwitch> {
        self.interface.state(&format!("dipsw.{n}")).map(DipSwitch)
    }
}

/// A DIP switch of the cabinet, see [`Srs::dipsw`].
#[must_use]
#[derive(Clone)]
pub struct DipSwitch(pub State);

impl DipSwitch {
    pub fn set(&self, on: bool) {
        self.0.set(&[u8::from(on)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_and_event_encoding_roundtrip_and_reject_bad_lengths() {
        let cards = [
            Card::aime([7; 10]),
            Card::aime_with_uid([7; 10], &[1, 2, 3, 4]),
            Card::mifare(&[1, 2, 3, 4, 5, 6, 7], [9; 64]),
            Card::mifare_blocks(&[4, 3, 2, 1], [5; 32]),
            Card::felica([3; 8], None),
            Card::felica([3; 8], Some([4; 8])),
        ];
        for card in cards {
            assert_eq!(Card::from_bytes(&card.to_bytes()), Some(card));
            let ev = CardEvent { source: 2, rev: 42, card };
            assert_eq!(CardEvent::from_bytes(&ev.to_bytes()), Some(ev));
        }
        assert_eq!(Card::from_bytes(&[CARD_TYPE_MIFARE, 8, 0, 0]), None);
        assert_eq!(Card::from_bytes(&[CARD_TYPE_MIFARE, 0, 1, 2]), None);
        assert_eq!(Card::from_bytes(&[CARD_TYPE_FELICA; 12]), None);
        assert_eq!(Card::from_bytes(&[0x99; 11]), None);
        assert_eq!(CardEvent::from_bytes(&[0; 11]), None);
    }

    #[test]
    fn texts_are_in_the_encoding_of_the_display() {
        let decode =
            |encoding, text: &[u8]| VfdState { encoding, ..Default::default() }.decode(text);
        assert_eq!(decode(2, b"\x83e\x83X\x83g 1"), "テスト 1");
        assert_eq!(decode(0, b"\xD6\xD0"), "中");
        assert_eq!(decode(2, b""), "");
    }
}
