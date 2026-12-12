//! `scootie-keycard` — NFC keycard and phone authentication service.
//!
//! Handles NFC card authentication and roles (authorized card / master card),
//! first-boot master bootstrap, learn mode, card-feedback LED cues, and the
//! management-command interface.
//!
//! Credentials are **settings**: the three credential settings live in the
//! broker's settings capability (`keycard.masters`, `keycard.authorized`,
//! `keycard.phone-keys`), schema-owned, change-notified, and write-on-change
//! persisted. A tap is a settings read; an add/remove is a settings write
//! through the broker.
//!
//! ```text
//! let mut svc = Service::new();
//! svc.start(&mut bus, &mut nfc, &mut led);
//! svc.advance_to(now_ms, &mut bus, &mut nfc, &mut led);
//! ```

pub mod bus;
pub mod device;
pub mod phone;
pub mod service;
pub mod store;
pub mod uid;

pub use phone::{phone_fingerprint, PhoneStore};
pub use service::{Mode, Service};

// ---------------------------------------------------------------------------
// Applet entry point
// ---------------------------------------------------------------------------
//
// `scootie-keycard` — the shipped service entry point.
//
// Connects to the scootie broker, runs the keycard core on a real monotonic
// clock, and reads/publishes through the settings capability and the
// `keycard` hash. Hardware goes behind [`NfcDevice`]/[`LedDevice`]; the
// on-target backends are the PN7150 NCI driver (`scootie-pn7150`) over
// `/dev/pn5xx_i2c2` (woken by kernel IRQ via `poll(2)`) and [`BusLed`], which
// delegates LP5562 ring cues (`scooter:led:ring`) and PWM turn-signal learn
// cues (`scooter:led:fade`) to `scootie-vehicle`.

use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::bus::{Bus, Q_LED_FADE, Q_LED_RING};
use crate::device::{LedDevice, NfcDevice, NfcError, NfcTag, Rgb, TagProtocol};
use scootie_bus::{StopHandle, WakePipe};
use scootie_pn7150::hal::Pn7150 as Reader;
use scootie_pn7150::Error as PnError;

/// Process-wide shutdown flag set by `SIGTERM`/`SIGINT`.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Presence probe cadence while a tag is actively `Present` in the field.
const PRESENCE_PROBE_MS: u64 = 100;
/// Idle cap when no tag is present: PN7150 IRQ, bus `WakePipe`, and `SIGTERM`
/// `StopHandle` all wake `poll(2)` immediately.
const IDLE_CAP_MS: u64 = 60_000;

/// Sleep before the next pass: bounded by [`PRESENCE_PROBE_MS`] only while a
/// tag is actively `Present` in the field, and by [`IDLE_CAP_MS`] otherwise.
fn sleep_budget(next_deadline: Option<u64>, now_ms: u64, tag_present: bool) -> u64 {
    let cap = if tag_present {
        PRESENCE_PROBE_MS
    } else {
        IDLE_CAP_MS
    };
    next_deadline
        .map(|due| due.saturating_sub(now_ms).clamp(1, cap))
        .unwrap_or(cap)
}

/// Wait in `poll(2)` for a PN7150 IRQ (when discovering), a bus mirror update,
/// a shutdown signal, or `timeout_ms`.
fn poll_wait(nfc_fd: Option<RawFd>, wake_fd: RawFd, stop_fd: RawFd, timeout_ms: u64) {
    let mut fds = [
        libc::pollfd {
            fd: nfc_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stop_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: `fds` is a valid array of `pollfd` descriptors; negative fds are
    // ignored by POSIX `poll(2)`.
    unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            timeout_ms.min(i32::MAX as u64) as i32,
        );
    }
}

/// The reader's NCI character device (`i2c-2` bus, PN5xx chip).
const NFC_DEVICE: &str = "/dev/pn5xx_i2c2";

/// NFC discovery poll period, in ms.
const DISCOVERY_POLL_MS: u16 = 200;
/// How often a present card is re-selected with `SelectTag(0)` to confirm it
/// is still in the field.
const PRESENCE_PROBE: Duration = Duration::from_millis(100);

/// The on-target PN7150 backend (`/dev/pn5xx_i2c2`).
///
/// Two states: *discovering* (the field is empty until the kernel IRQ wakes
/// `poll(2)` on [`Pn7150Reader::raw_fd`] and yields a tag) and *present* (a UID
/// is held and re-selected every [`PRESENCE_PROBE`] until a re-select fails,
/// which is the departure).
struct Pn7150Reader {
    dev: Option<Reader>,
    tag: Option<NfcTag>,
    last_probe: Instant,
}

impl Pn7150Reader {
    fn new() -> Pn7150Reader {
        Pn7150Reader {
            dev: None,
            tag: None,
            last_probe: Instant::now(),
        }
    }

    fn raw_fd(&self) -> Option<RawFd> {
        self.dev.as_ref().map(Reader::raw_fd)
    }

    fn tag_present(&self) -> bool {
        self.tag.is_some()
    }
}

/// Map the NCI RF protocol onto the device surface's protocol.
fn tag_protocol(protocol: scootie_pn7150::codec::Protocol) -> TagProtocol {
    match protocol {
        scootie_pn7150::codec::Protocol::T2T => TagProtocol::T2t,
        scootie_pn7150::codec::Protocol::ISODEP => TagProtocol::IsoDep,
        other => TagProtocol::Other(other.0),
    }
}

impl NfcDevice for Pn7150Reader {
    fn initialize(&mut self) -> Result<(), NfcError> {
        let mut dev = Reader::open(NFC_DEVICE).map_err(|_| NfcError::Hal)?;
        dev.initialize().map_err(|_| NfcError::Hal)?;
        dev.start_discovery(DISCOVERY_POLL_MS)
            .map_err(|_| NfcError::Hal)?;
        self.dev = Some(dev);
        self.tag = None;
        Ok(())
    }

    fn poll(&mut self) -> Result<Option<NfcTag>, NfcError> {
        let Some(dev) = self.dev.as_mut() else {
            return Err(NfcError::Hal);
        };

        // Present: the card stays in the field until a re-select fails.
        if let Some(tag) = &self.tag {
            if self.last_probe.elapsed() >= PRESENCE_PROBE {
                self.last_probe = Instant::now();
                if dev.select_tag(0).is_err() {
                    self.tag = None;
                    let _ = dev.start_discovery(DISCOVERY_POLL_MS);
                    return Ok(None);
                }
            }
            return Ok(Some(tag.clone()));
        }

        // Discovering: a readable descriptor is a discovery or activation
        // notification; an empty field is simply not readable yet. An idle wait
        // is not an error.
        match dev.await_readable(Duration::ZERO) {
            Ok(()) => {}
            Err(PnError::Timeout) => return Ok(None),
            Err(_) => {
                self.dev = None;
                self.tag = None;
                return Err(NfcError::Hal);
            }
        }
        let tags = match dev.detect_tags() {
            Ok(tags) => tags,
            Err(_) => {
                // A failed detect restarts discovery; only a wedged reader
                // surfaces as a fault.
                if dev.start_discovery(DISCOVERY_POLL_MS).is_err() {
                    self.dev = None;
                    self.tag = None;
                    return Err(NfcError::Hal);
                }
                return Ok(None);
            }
        };
        match tags.first() {
            Some(tag) => {
                let found = NfcTag {
                    uid: tag.id.clone(),
                    protocol: tag_protocol(tag.protocol),
                };
                self.tag = Some(found.clone());
                self.last_probe = Instant::now();
                Ok(Some(found))
            }
            None => Ok(None),
        }
    }

    fn exchange_apdu(&mut self, apdu: &[u8]) -> Result<Vec<u8>, NfcError> {
        let Some(dev) = self.dev.as_mut() else {
            return Err(NfcError::Hal);
        };
        dev.exchange_apdu(apdu).map_err(|err| match err {
            PnError::Timeout | PnError::TagDeparted | PnError::Transient => NfcError::Transient,
            _ => NfcError::Hal,
        })
    }
}

// ---------------------------------------------------------------------- LED

/// Bus-backed LED backend: queues LP5562 ring cues on [`Q_LED_RING`] and
/// turn-signal learn cues on [`Q_LED_FADE`], flushed through the service's
/// existing bus connection so `scootie-vehicle` remains the single owner of
/// `/dev/i2c-2` and PWM LEDs with zero extra sockets or blink threads.
#[derive(Debug)]
pub struct BusLed {
    restore: Rgb,
    blinking: bool,
    outbox: Vec<(&'static str, String)>,
}

impl Default for BusLed {
    fn default() -> Self {
        Self::new()
    }
}

impl BusLed {
    pub fn new() -> Self {
        Self {
            restore: Rgb::Green,
            blinking: false,
            outbox: Vec::new(),
        }
    }

    /// Drain all pending LED commands onto the bus. Failures are logged, never
    /// propagated — a dark indicator must not alter card authorization.
    pub fn flush(&mut self, bus: &mut dyn Bus) {
        for (queue, payload) in self.outbox.drain(..) {
            if let Err(e) = bus.queue_send(queue, payload.as_bytes()) {
                log::warn!("scootie-keycard: failed to send {queue} cue: {e}");
            }
        }
    }
}

impl LedDevice for BusLed {
    fn set_rgb(&mut self, color: Rgb) {
        self.blinking = false;
        if color == Rgb::Off {
            self.outbox.push((Q_LED_RING, "off".to_string()));
        } else {
            self.restore = color;
            self.outbox
                .push((Q_LED_RING, format!("rgb:{}", color.as_str())));
        }
    }

    fn start_blink(&mut self, interval_ms: u64) {
        if self.blinking {
            return;
        }
        self.blinking = true;
        let interval = interval_ms.max(1);
        let color = if self.restore == Rgb::Off {
            Rgb::Green
        } else {
            self.restore
        };
        self.outbox
            .push((Q_LED_RING, format!("blink:{}:{interval}", color.as_str())));
    }

    fn stop_blink(&mut self) {
        if !self.blinking {
            return;
        }
        self.blinking = false;
        self.outbox.push((Q_LED_RING, "off".to_string()));
    }

    fn pattern(&mut self, led: u8, mode: u8) {
        self.outbox.push((Q_LED_FADE, format!("{led}:{mode}")));
    }
}

/// Run the `keycard` applet. `args` is the full argv, `args[0]` being the applet
/// name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
        println!("usage: {} [--socket PATH]", args[0]);
        return 0;
    }
    let mut socket = scootie_bus::DEFAULT_SOCKET.to_string();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" if i + 1 < args.len() => {
                socket = args[i + 1].clone();
                i += 1;
            }
            other if !other.starts_with('-') => socket = other.to_string(),
            _ => {}
        }
        i += 1;
    }

    log::info!("keycard service starting");
    let stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("cannot create stop handle: {e}");
            std::process::exit(1);
        }
    };
    let (sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::warn!("scootie-keycard: could not install SIGTERM/SIGINT handlers");
    }

    let wake = match WakePipe::new() {
        Ok(w) => w,
        Err(e) => {
            log::error!("cannot create wake pipe: {e}");
            std::process::exit(1);
        }
    };
    let mut service = Service::new();
    let mut bus = match crate::bus::mirrored_builder()
        .wake(wake.wake_callback())
        .stop(stop.clone())
        .connect(&socket)
    {
        Ok(c) => c,
        Err(e) => {
            log::error!("cannot connect to {socket}: {e}");
            std::process::exit(1);
        }
    };
    let mut nfc = Pn7150Reader::new();
    let mut led = BusLed::new();

    let start = Instant::now();
    service.start(&mut bus, &mut nfc, &mut led);
    led.flush(&mut bus);
    log::info!("keycard service running");

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) || stop.is_stopped() {
            log::info!("keycard service shutting down");
            led.stop_blink();
            led.set_rgb(Rgb::Off);
            led.flush(&mut bus);
            bus.stop();
            drop(nfc);
            break;
        }
        wake.drain();
        let now = start.elapsed().as_millis() as u64;
        service.advance_to(now, &mut bus, &mut nfc, &mut led);
        led.flush(&mut bus);
        let sleep = sleep_budget(
            service.next_deadline(),
            start.elapsed().as_millis() as u64,
            nfc.tag_present(),
        );
        let irq_fd = if nfc.tag_present() {
            None
        } else {
            nfc.raw_fd()
        };
        poll_wait(irq_fd, wake.raw_fd(), stop.raw_fd(), sleep);
    }
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-keycard.rs"]
mod bin_tests;
