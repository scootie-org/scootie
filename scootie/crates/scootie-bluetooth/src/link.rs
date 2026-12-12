//! The nRF52 link seam and the UART link manager.
//!
//! The service never touches a UART itself: it writes framed bytes to a
//! [`NrfLink`] and reads whatever bytes the peer sent. On the board that is the
//! real `/dev/ttymxc1` USOCK port (H3, `HARDWARE-CHECKLIST.md`); in the harness
//! it is the scripted nRF52 behind the `Devices` facade. One trait, two
//! implementations, and the *service is never mocked* — only the wire is.
//!
//! [`LinkManager`] owns the negotiated baud rate (`115200` ↔ `1 Mbaud`),
//! probes the firmware's `LINK_CAPS`, supervises the fast link with a keepalive
//! `PING`, and falls back to the boot baud rate after two missed PINGs, or one
//! missed PING in a tick that also saw a burst of framing garbage. The timers
//! are an explicit state machine driven by
//! the service's virtual clock (`Service::advance_to`), so the same protocol is
//! exercised deterministically in tests and paced for real on the transport.

use std::time::Duration;

use crate::cbor::{self, Value};
use crate::consts::*;
use crate::usock::{self, Stats};

/// A link failure (open/read/write). Carries the operator-facing reason.
#[derive(Debug)]
pub struct LinkError(pub String);

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<std::io::Error> for LinkError {
    fn from(e: std::io::Error) -> LinkError {
        LinkError(e.to_string())
    }
}

/// A byte pipe to the nRF52.
pub trait NrfLink {
    /// Open the port. Called only after the bus is reachable.
    fn open(&mut self) -> Result<(), LinkError>;
    /// Close the port; idempotent.
    fn close(&mut self);
    /// Write a complete, already-framed chunk.
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError>;
    /// Read whatever bytes arrived; `None`/empty when idle. Never blocks.
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError>;

    /// Reopen the same port at `baud`.
    ///
    /// The default closes and reopens, which is what a carrier that cannot
    /// retune coalesces to; a real UART backend overrides this with the termios
    /// reconfiguration (H3). Tests override it to record the rate.
    fn reopen_at_baud(&mut self, baud: u32) -> Result<(), LinkError> {
        let _ = baud;
        self.close();
        self.open()
    }

    /// Space two protocol frames. The real transport sleeps; the harness
    /// advances its virtual clock so tests stay fast.
    fn pace(&mut self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    /// Ask a bootloader in DFU mode for its version over SLIP. A peer that
    /// speaks only USOCK (or a test wire) has no bootloader to answer, so the
    /// default reports "not available" without touching the wire.
    fn probe_bootloader_version(&mut self, _timeout_ms: u64) -> Result<u32, String> {
        Err("bootloader probe not available".to_string())
    }
}

/// A negotiation or verification the manager is waiting on.
#[derive(Clone, Copy)]
enum Op {
    Caps {
        attempts: u8,
        deadline_ms: u64,
    },
    BaudAck {
        attempts: u8,
        deadline_ms: u64,
    },
    Ping {
        attempts: u8,
        deadline_ms: u64,
        nonce: u32,
    },
}

impl Op {
    fn deadline_ms(&self) -> u64 {
        match self {
            Op::Caps { deadline_ms, .. }
            | Op::BaudAck { deadline_ms, .. }
            | Op::Ping { deadline_ms, .. } => *deadline_ms,
        }
    }
}

/// Supervision of the 1 Mbaud link after a successful upshift.
struct Keepalive {
    next_ping_ms: u64,
    /// The PING awaiting its echo: `(deadline, nonce)`.
    awaiting: Option<(u64, u32)>,
    misses: u8,
    stats: Stats,
}

/// The negotiated baud state of the USOCK link.
pub struct LinkManager {
    current_baud: u32,
    caps: u32,
    suspended: bool,
    stopped: bool,
    op: Option<Op>,
    keepalive: Option<Keepalive>,
    /// The cumulative decoder counters seen by the last `tick`. The port reopen
    /// does not reset the decoder, so a new keepalive must start from these
    /// rather than from zero or it reads prior garbage as a fresh storm.
    last_stats: Stats,
    nonce: u32,
    /// The manager repaired the port (or found a dead one); the service must
    /// re-run `InitializeNRF52`.
    needs_reinit: bool,
    /// An upshift reopened the port; the service must re-push cached state.
    needs_resync: bool,
    /// A negotiation reached a completion branch, so the service must request
    /// the retained clock (request the nRF time at each branch end).
    negotiation_complete: bool,
    /// The last write failure, for the service's `ble`/1 serial surface. The
    /// manager has no bus, so it hands the error to the service instead.
    link_error: Option<String>,
}

impl Default for LinkManager {
    fn default() -> Self {
        LinkManager::new()
    }
}

impl LinkManager {
    pub fn new() -> LinkManager {
        LinkManager {
            current_baud: LINK_BAUD_DEFAULT,
            caps: 0,
            suspended: false,
            stopped: false,
            op: None,
            keepalive: None,
            last_stats: Stats::default(),
            nonce: 0,
            needs_reinit: false,
            needs_resync: false,
            negotiation_complete: false,
            link_error: None,
        }
    }

    pub fn current_baud(&self) -> u32 {
        self.current_baud
    }

    pub fn caps(&self) -> u32 {
        self.caps
    }

    pub fn suspended(&self) -> bool {
        self.suspended
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Earliest link timer (negotiation deadline, PING deadline or next PING).
    /// `None` once the manager is parked/stopped.
    pub fn next_deadline(&self) -> Option<u64> {
        if self.stopped || self.suspended {
            return None;
        }
        let op = self.op.as_ref().map(Op::deadline_ms);
        let keepalive = self.keepalive.as_ref().map(|k| {
            k.awaiting
                .map(|(deadline, _)| deadline)
                .unwrap_or(k.next_ping_ms)
        });
        [op, keepalive].into_iter().flatten().min()
    }

    /// True once the service should re-run the init sequence.
    pub fn take_needs_reinit(&mut self) -> bool {
        std::mem::take(&mut self.needs_reinit)
    }

    /// True once the service should re-push every cached state field.
    pub fn take_needs_resync(&mut self) -> bool {
        std::mem::take(&mut self.needs_resync)
    }

    /// True once a negotiation reached a completion branch and the service
    /// should request the retained clock.
    pub fn take_negotiation_complete(&mut self) -> bool {
        std::mem::take(&mut self.negotiation_complete)
    }

    /// The pending link write failure, for the service's `ble`/1 fault.
    pub fn take_link_error(&mut self) -> Option<String> {
        self.link_error.take()
    }

    /// `writeUARTMessage` for the link service. A failed write is recorded for
    /// the service and logged; the manager has no bus, so it cannot raise the
    /// `ble`/1 fault itself. Every link-frame write goes through here.
    fn send(
        &mut self,
        link: &mut dyn NrfLink,
        msg_type: u16,
        subtype: u16,
        value: &Value,
    ) -> Result<(), LinkError> {
        match send(link, msg_type, subtype, value) {
            Ok(()) => Ok(()),
            Err(e) => {
                log::warn!("link write failed (0x{msg_type:04x}/0x{subtype:04x}): {e}");
                self.link_error = Some(e.0.clone());
                Err(e)
            }
        }
    }

    /// `StartNegotiation`: probe caps and, when supported, upshift to 1 Mbaud.
    /// Collapses to a no-op while suspended, busy or already fast.
    pub fn start_negotiation(&mut self, now_ms: u64, link: &mut dyn NrfLink) {
        if self.stopped || self.suspended || self.op.is_some() {
            return;
        }
        if self.current_baud != LINK_BAUD_DEFAULT {
            // Already upshifted; the keepalive supervises the link. Negotiation
            // still completes here and requests the clock.
            self.negotiation_complete = true;
            return;
        }
        self.caps = 0;
        self.keepalive = None;
        self.op = Some(Op::Caps {
            attempts: 1,
            deadline_ms: now_ms + LINK_PROBE_TIMEOUT_MS,
        });
        if self
            .send(link, T_LINK, S_LINK_CAPS, &Value::U64(0))
            .is_err()
        {
            // The probe lost the descriptor; repair it through the recovery
            // path.
            self.fallback(link);
        }
    }

    /// A decoded `LINK`-service response (`HandleLinkMessage`).
    pub fn on_link_message(
        &mut self,
        now_ms: u64,
        subtype_abs: u16,
        value: &Value,
        link: &mut dyn NrfLink,
    ) {
        let Some(v) = value.as_u64() else { return };
        log::debug!("link msg 0x{:04x} value={v}", subtype_abs);
        match subtype_abs.wrapping_sub(T_LINK) {
            S_LINK_CAPS => {
                let Some(Op::Caps { .. }) = self.op else {
                    return;
                };
                let caps = v as u32;
                self.caps = caps;
                if caps & LINK_CAP_BAUD_1M == 0 {
                    // No 1 Mbaud capability: stay at the boot baud rate forever.
                    self.op = None;
                    self.negotiation_complete = true;
                    return;
                }
                self.op = Some(Op::BaudAck {
                    attempts: 1,
                    deadline_ms: now_ms + LINK_ACK_TIMEOUT_MS,
                });
                if self
                    .send(
                        link,
                        T_LINK,
                        S_LINK_BAUD_SET,
                        &Value::U64(LINK_BAUD_FAST as u64),
                    )
                    .is_err()
                {
                    self.fallback(link);
                }
            }
            S_LINK_BAUD_SET => {
                let Some(Op::BaudAck { .. }) = self.op else {
                    return;
                };
                if v as u32 != LINK_BAUD_FAST {
                    // The nRF refused: it never commits to the switch.
                    self.op = None;
                    self.negotiation_complete = true;
                    return;
                }
                // Let the ACK drain out of the nRF shifter before reopening.
                link.pace(LINK_REOPEN_DELAY_MS);
                if link.reopen_at_baud(LINK_BAUD_FAST).is_err() {
                    // The nRF will revert after its verify window; restore a
                    // live descriptor at the boot rate.
                    link.pace(3_000);
                    if let Err(e) = link.reopen_at_baud(LINK_BAUD_DEFAULT) {
                        log::warn!("restoring {LINK_BAUD_DEFAULT} after a failed upshift: {e}");
                    }
                    self.op = None;
                    return;
                }
                self.current_baud = LINK_BAUD_FAST;
                self.nonce = self.nonce.wrapping_add(1);
                let nonce = self.nonce;
                self.op = Some(Op::Ping {
                    attempts: 1,
                    deadline_ms: now_ms + LINK_PING_TIMEOUT_MS,
                    nonce,
                });
                if self
                    .send(link, T_LINK, S_LINK_PING, &Value::U64(nonce as u64))
                    .is_err()
                {
                    self.fallback(link);
                }
            }
            S_LINK_PING => {
                let v = v as u32;
                match self.op {
                    Some(Op::Ping { nonce, .. }) if nonce == v => {
                        self.op = None;
                        self.keepalive = Some(Keepalive {
                            next_ping_ms: now_ms + KEEPALIVE_PERIOD_MS,
                            awaiting: None,
                            misses: 0,
                            stats: self.last_stats,
                        });
                        self.needs_resync = true;
                        self.negotiation_complete = true;
                    }
                    _ => {
                        if let Some(k) = &mut self.keepalive {
                            if matches!(k.awaiting, Some((_, n)) if n == v) {
                                k.awaiting = None;
                                k.misses = 0;
                            }
                        }
                    }
                }
            }
            // Stats arrive as an array and are only logged; garbage is measured
            // from the decoder counters instead.
            S_LINK_STATS => {}
            _ => {}
        }
    }

    /// Advance timers: negotiation timeouts, keepalive PINGs and fallback.
    /// `stats` are the decoder's cumulative counters.
    pub fn tick(&mut self, now_ms: u64, link: &mut dyn NrfLink, stats: Stats) {
        if self.stopped || self.suspended {
            return;
        }

        self.last_stats = stats;

        while let Some(op) = self.op {
            if op.deadline_ms() > now_ms {
                break;
            }
            self.retry_or_fail(now_ms, link);
        }

        let mut fall_back = false;
        let mut send_ping = false;
        let mut missed = false;
        let mut garbage = false;
        if let Some(k) = &mut self.keepalive {
            if let Some((deadline, _)) = k.awaiting {
                if deadline <= now_ms {
                    k.misses += 1;
                    missed = true;
                    if k.misses >= KEEPALIVE_MAX_MISSES {
                        fall_back = true;
                    } else {
                        send_ping = true;
                    }
                }
            }
            if !fall_back {
                garbage = stats.sync_discards.saturating_sub(k.stats.sync_discards)
                    >= GARBAGE_DISCARD_LIMIT
                    || stats
                        .header_crc_fails
                        .saturating_sub(k.stats.header_crc_fails)
                        >= GARBAGE_CRC_LIMIT;
                // The window closes every tick, but garbage alone is not a link
                // failure: it only condemns a tick that also missed its PING.
                k.stats = stats;
                if garbage && missed {
                    fall_back = true;
                } else if now_ms >= k.next_ping_ms {
                    send_ping = true;
                }
            }
        }
        if fall_back {
            self.fallback(link);
        } else if send_ping && !self.ping(now_ms, link) {
            // A failed PING write returns false without waiting; the loop
            // counts that as a miss and falls back at the limit.
            let misses = self.keepalive.as_ref().map_or(0, |k| k.misses);
            if misses >= KEEPALIVE_MAX_MISSES || garbage {
                self.fallback(link);
            }
        }
    }

    /// Send a keepalive PING and arm its echo deadline. Returns false when the
    /// write failed, which is one miss immediately.
    fn ping(&mut self, now_ms: u64, link: &mut dyn NrfLink) -> bool {
        self.nonce = self.nonce.wrapping_add(1);
        let nonce = self.nonce;
        log::trace!("ping nonce={nonce}");
        let sent = self
            .send(link, T_LINK, S_LINK_PING, &Value::U64(nonce as u64))
            .is_ok();
        let Some(k) = &mut self.keepalive else {
            return false;
        };
        k.next_ping_ms = now_ms + KEEPALIVE_PERIOD_MS;
        if sent {
            k.awaiting = Some((now_ms + KEEPALIVE_TIMEOUT_MS, nonce));
        } else {
            k.misses += 1;
        }
        sent
    }

    fn retry_or_fail(&mut self, now_ms: u64, link: &mut dyn NrfLink) {
        match self.op {
            Some(Op::Caps { attempts, .. }) => {
                if attempts < LINK_PROBE_RETRIES {
                    self.op = Some(Op::Caps {
                        attempts: attempts + 1,
                        deadline_ms: now_ms + LINK_PROBE_TIMEOUT_MS,
                    });
                    if self
                        .send(link, T_LINK, S_LINK_CAPS, &Value::U64(0))
                        .is_err()
                    {
                        self.fallback(link);
                    }
                } else {
                    // No CAPS after every retry: stay at 115200.
                    self.caps = 0;
                    self.op = None;
                    self.negotiation_complete = true;
                }
            }
            Some(Op::BaudAck { attempts, .. }) => {
                if attempts < 2 {
                    self.op = Some(Op::BaudAck {
                        attempts: attempts + 1,
                        deadline_ms: now_ms + LINK_ACK_TIMEOUT_MS,
                    });
                    if self
                        .send(
                            link,
                            T_LINK,
                            S_LINK_BAUD_SET,
                            &Value::U64(LINK_BAUD_FAST as u64),
                        )
                        .is_err()
                    {
                        self.fallback(link);
                    }
                } else {
                    // The nRF never committed, so the link is still consistent.
                    self.op = None;
                    self.negotiation_complete = true;
                }
            }
            Some(Op::Ping { attempts, .. }) => {
                if attempts < LINK_PING_RETRIES {
                    self.nonce = self.nonce.wrapping_add(1);
                    let nonce = self.nonce;
                    self.op = Some(Op::Ping {
                        attempts: attempts + 1,
                        deadline_ms: now_ms + LINK_PING_TIMEOUT_MS,
                        nonce,
                    });
                    if self
                        .send(link, T_LINK, S_LINK_PING, &Value::U64(nonce as u64))
                        .is_err()
                    {
                        self.fallback(link);
                    }
                } else {
                    // The upshift did not verify; the nRF reverts on its own
                    // after the verify window.
                    self.op = None;
                    link.pace(3_000);
                    if link.reopen_at_baud(LINK_BAUD_DEFAULT).is_err() {
                        self.fallback(link);
                    } else {
                        self.current_baud = LINK_BAUD_DEFAULT;
                        self.negotiation_complete = true;
                    }
                }
            }
            None => {}
        }
    }

    /// Repair the link after a dead descriptor or a lost fast link: reopen at
    /// the boot baud rate and ask the service to re-initialise (the nRF most
    /// likely rebooted).
    fn fallback(&mut self, link: &mut dyn NrfLink) {
        log::warn!("link fallback to {LINK_BAUD_DEFAULT} baud");
        self.keepalive = None;
        self.op = None;
        match link.reopen_at_baud(LINK_BAUD_DEFAULT) {
            Ok(()) => self.current_baud = LINK_BAUD_DEFAULT,
            Err(e) => log::warn!("reopening at {LINK_BAUD_DEFAULT} during fallback: {e}"),
        }
        self.needs_reinit = true;
    }

    /// `EnsureLinkBaud`: bring the port to `baud` cooperatively. Used before
    /// nRF DFU, whose bootloader talks 115200 only. Returns false when the
    /// manager is suspended/stopped or the port cannot be reopened.
    pub fn ensure_baud(&mut self, baud: u32, link: &mut dyn NrfLink) -> bool {
        if self.stopped || self.suspended {
            return false;
        }
        if self.current_baud == baud {
            return true;
        }
        self.keepalive = None;
        self.op = None;
        // Command the switch first; the nRF ACKs at the current baud. A failed
        // command is recorded by `send`; the reopen below still settles the wire.
        let _ = self.send(link, T_LINK, S_LINK_BAUD_SET, &Value::U64(baud as u64));
        link.pace(LINK_REOPEN_DELAY_MS);
        if link.reopen_at_baud(baud).is_err() {
            if let Err(e) = link.reopen_at_baud(LINK_BAUD_DEFAULT) {
                log::warn!("restoring {LINK_BAUD_DEFAULT} after {baud} failed: {e}");
            }
            self.current_baud = LINK_BAUD_DEFAULT;
            return false;
        }
        self.current_baud = baud;
        true
    }

    /// `DownshiftForSuspend`: wire-silent local reopen after the nRF acked the
    /// suspending state and retuned itself (a reply would wake the iMX).
    pub fn downshift_for_suspend(&mut self, link: &mut dyn NrfLink) {
        self.keepalive = None;
        self.op = None;
        if self.current_baud == LINK_BAUD_DEFAULT {
            return;
        }
        if self.reopen_default(link) {}
    }

    fn reopen_default(&mut self, link: &mut dyn NrfLink) -> bool {
        if link.reopen_at_baud(LINK_BAUD_DEFAULT).is_ok() {
            self.current_baud = LINK_BAUD_DEFAULT;
            true
        } else {
            false
        }
    }

    /// Hand exclusive port ownership to the caller (the nRF firmware updater).
    pub fn suspend(&mut self) {
        self.suspended = true;
        self.keepalive = None;
        self.op = None;
    }

    /// Lift a temporary suspend. A stopped manager never resumes.
    pub fn resume(&mut self) -> bool {
        if self.stopped {
            return false;
        }
        self.suspended = false;
        true
    }

    /// Terminal shutdown: no further link operation.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.suspended = true;
        self.keepalive = None;
        self.op = None;
    }
}

/// `writeUARTMessage` for the link service.
fn send(
    link: &mut dyn NrfLink,
    msg_type: u16,
    subtype: u16,
    value: &Value,
) -> Result<(), LinkError> {
    let payload = cbor::encode(msg_type, subtype, value);
    let frame = usock::try_encode_frame((msg_type & 0xFF) as u8, &payload)
        .map_err(|e| LinkError(e.to_string()))?;
    link.write(&frame)
}
