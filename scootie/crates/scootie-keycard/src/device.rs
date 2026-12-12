//! The device abstractions the service talks to. The on-target PN7150 and
//! LP5562/PWM drivers are the second implementations: the PN7150 NCI framing is
//! the ported `scootie-pn7150` crate, wired up in `src/lib.rs`. The
//! host-side scenarios drive *these* traits with scripted stubs, so the service
//! under test is never mocked — only its hardware.

/// PN7150 reader at `/dev/pn5xx_i2c2` (i²c-2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NfcError {
    /// A HAL-level failure (i²c/NCI): the reader is wedged and needs a reinit,
    /// which is the reader-unavailable fault the service raises.
    Hal,
    /// Transient: retry.
    Transient,
}

/// The tag's RF protocol. Phone authentication routes on ISO-DEP; a Type 2 Tag
/// is the physical keycard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagProtocol {
    T2t,
    IsoDep,
    /// Any other NCI RF protocol, carried verbatim.
    Other(u8),
}

/// The tag in the field: its UID (NFCID1) and protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NfcTag {
    pub uid: Vec<u8>,
    pub protocol: TagProtocol,
}

pub trait NfcDevice {
    fn initialize(&mut self) -> Result<(), NfcError>;
    /// The tag currently in the field, or `None` when the field is empty. A
    /// change of UID is an arrival; `None` is the departure.
    fn poll(&mut self) -> Result<Option<NfcTag>, NfcError>;
    /// Exchange one short ISO-7816 APDU with an activated ISO-DEP tag (the
    /// phone handshake). The response bytes include the trailing status word.
    fn exchange_apdu(&mut self, apdu: &[u8]) -> Result<Vec<u8>, NfcError>;
}

/// Card-feedback colour of the LP5562 tri-colour LED (i²c-2, address 0x30).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rgb {
    Off,
    Amber,
    Green,
    Red,
}

impl Rgb {
    pub fn as_str(self) -> &'static str {
        match self {
            Rgb::Off => "off",
            Rgb::Amber => "amber",
            Rgb::Green => "green",
            Rgb::Red => "red",
        }
    }
}

/// The card-feedback ring LED plus the learn-mode turn-signal indicators
/// (routed over `scooter:led:ring` and `scooter:led:fade` to `scootie-vehicle`
/// on target). A cue that fails must not change what the vehicle does about
/// the card in front of it, so these calls have no error.
pub trait LedDevice {
    fn set_rgb(&mut self, color: Rgb);
    /// Blink the RGB LED at `interval_ms` until stopped (master learning).
    fn start_blink(&mut self, interval_ms: u64);
    fn stop_blink(&mut self);
    /// PWM pattern for one indicator LED (`<led>:<mode>` on `scooter:led:fade`).
    fn pattern(&mut self, led: u8, mode: u8);
}
