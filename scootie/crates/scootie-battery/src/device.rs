//! The NFC device abstraction the service talks to. The on-target PN7150 driver
//! is the second implementation: the ported `scootie-pn7150` crate, wired up in
//! `src/lib.rs`. The host-side scenarios drive *this* trait with scripted
//! stubs, so the service under test is never mocked — only its hardware.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NfcError {
    /// The tag left the field — no retry, a clean departure.
    TagDeparted,
    /// Multiple tags in the field.
    MultipleTags,
    /// NTAG arbiter busy — retry after `select_tag(0)`.
    ArbiterBusy,
    /// A HAL-level failure (i2c/NCI): the reader is wedged and needs a reinit.
    Hal,
    /// Transient: log and retry.
    Transient,
}

impl NfcError {
    pub fn is_hal(&self) -> bool {
        matches!(self, NfcError::Hal)
    }
}

/// A tag discovered in the field, with the protocol the controller activated
/// it on. Anything other than a Type 2 Tag is rejected at discovery time
/// before attempting any register reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub uid: Vec<u8>,
    /// Discovered as NFC Forum Type 2 (the battery NTAG).
    pub t2t: bool,
}

/// One slot's NFC reader, addressed by `dev` (0 or 1).
pub trait NfcDevice {
    fn initialize(&mut self, dev: usize) -> Result<(), NfcError>;
    fn deinitialize(&mut self, dev: usize) -> Result<(), NfcError>;
    fn start_discovery(&mut self, dev: usize, poll_period_ms: u32) -> Result<(), NfcError>;
    fn stop_discovery(&mut self, dev: usize) -> Result<(), NfcError>;
    fn select_tag(&mut self, dev: usize, index: u32) -> Result<(), NfcError>;
    /// Blocking detect: the tags currently in the field (empty = none), with
    /// their activation protocol.
    fn detect_tags(&mut self, dev: usize) -> Result<Vec<Tag>, NfcError>;
    /// Wait up to `timeout_ms` for the controller to have a notification.
    /// `Ok(true)` means one is pending; `Ok(false)` is a quiet reader. An idle
    /// empty slot costs one `poll(2)`, not a detect per tick.
    fn wait_event(&mut self, dev: usize, timeout_ms: u32) -> Result<bool, NfcError>;
    fn read_binary(&mut self, dev: usize, address: u16) -> Result<Vec<u8>, NfcError>;
    fn write_binary(&mut self, dev: usize, address: u16, data: &[u8]) -> Result<(), NfcError>;
}
