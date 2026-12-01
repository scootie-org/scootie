//! `scootie-pn7150` — the NXP PN7150 NFC reader driver over `/dev/pn5xx_i2c*`.
//!
//! Split into two halves:
//!
//! * [`codec`] — pure NCI framing: request builders, response/notification
//!   parsers, the Type-2-Tag READ payload parser and the RF-deactivate
//!   classifier. No I/O, no state, unit-tested without a device.
//! * [`hal`] — the reader itself over its file descriptor. The descriptor is an
//!   **NCI character device**, not a raw i²c bus: the driver writes whole NCI
//!   packets and reads 3-byte header + payload back through `poll`/`read`.
//!
//! Phone authentication policy belongs in `scootie-keycard`, while the raw
//! ISO-DEP exchange ([`hal::Pn7150::exchange_apdu`]) lives here. For
//! [`hal::Pn7150::read_binary`] and [`hal::Pn7150::write_binary`], only Type 2
//! Tag transfers are implemented.

pub mod codec;
pub mod hal;

/// The reader failure taxonomy mapped by consumers onto their own traits.
///
/// Distinguishes a wedged reader ([`Error::Hal`]) from an idle wait
/// ([`Error::Timeout`]) and retried-only framing or call-state errors
/// ([`Error::Transient`]), plus the three application-level conditions a tag
/// exchange can raise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A HAL-level failure (i²c/NCI): the reader is wedged and needs a reinit.
    Hal,
    /// The reader stayed silent for the whole wait (treated as an idle reader
    /// while polling rather than a fault).
    Timeout,
    /// Transient / recoverable failure (e.g., malformed frame or invalid call
    /// state): logged and retried without reinitialising the reader.
    Transient,
    /// The NTAG arbiter is locked to the i²c side — retry after re-selecting.
    ArbiterBusy,
    /// The tag left the field — a clean departure, not a retry.
    TagDeparted,
    /// More than one tag in the field.
    MultipleTags,
}
