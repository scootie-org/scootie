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
// `/dev/pn5xx_i2c2` and the LP5562 card-feedback LED over i²c-2 plus
// `ledcontrol.sh` for the learn-mode indicators.

use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::device::{LedDevice, NfcDevice, NfcError, NfcTag, Rgb, TagProtocol};
use parking_lot::Mutex;
use scootie_pn7150::hal::Pn7150 as Reader;
use scootie_pn7150::Error as PnError;

/// PN7150 presence probe while the reader is open (a card can arrive at any
/// time, so this is a real 100 ms timer, not an idle tick).
const PRESENCE_PROBE_MS: u64 = 100;
/// Idle cap while the reader is down: only the reopen backoff and LED/auth
/// deadlines matter.
const IDLE_CAP_MS: u64 = 500;

/// Sleep before the next pass: to the earliest armed deadline, bounded by the
/// presence probe while the reader is up and by the idle cap otherwise.
fn sleep_budget(next_deadline: Option<u64>, now_ms: u64, reader_up: bool) -> u64 {
    let cap = if reader_up {
        PRESENCE_PROBE_MS
    } else {
        IDLE_CAP_MS
    };
    next_deadline
        .map(|due| due.saturating_sub(now_ms).clamp(1, cap))
        .unwrap_or(cap)
}

/// The reader's NCI character device (`i2c-2` bus, PN5xx chip).
const NFC_DEVICE: &str = "/dev/pn5xx_i2c2";
/// The LP5562's i²c bus and address.
const LED_DEVICE: &str = "/dev/i2c-2";
const LED_ADDRESS: u8 = 0x30;
/// The learn-mode indicator script.
const LED_CONTROL_SCRIPT: &str = "/usr/bin/ledcontrol.sh";

/// NFC discovery poll period, in ms.
const DISCOVERY_POLL_MS: u16 = 200;
/// How often a present card is re-selected with `SelectTag(0)` to confirm it
/// is still in the field.
const PRESENCE_PROBE: Duration = Duration::from_millis(100);

/// The on-target PN7150 backend (`/dev/pn5xx_i2c2`).
///
/// The ported framing lives in `scootie-pn7150`; this is the keycard's discovery
/// cycle over it. Two states: *discovering* (the field is empty until a readable
/// descriptor yields a tag) and *present* (a UID is held and re-selected every
/// [`PRESENCE_PROBE`] until a re-select fails, which is the departure).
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
            Err(_) => return Err(NfcError::Hal),
        }
        let tags = match dev.detect_tags() {
            Ok(tags) => tags,
            Err(_) => {
                // A failed detect restarts discovery; only a wedged reader
                // surfaces as a fault.
                if dev.start_discovery(DISCOVERY_POLL_MS).is_err() {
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

/// LP5562 PWM register order: amber, green, red.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LpColor {
    amber: u8,
    green: u8,
    red: u8,
}

const COLOR_OFF: LpColor = LpColor {
    amber: 0,
    green: 0,
    red: 0,
};
const COLOR_RED: LpColor = LpColor {
    amber: 0,
    green: 0,
    red: 255,
};
const COLOR_GREEN: LpColor = LpColor {
    amber: 0,
    green: 255,
    red: 0,
};
const COLOR_AMBER: LpColor = LpColor {
    amber: 255,
    green: 0,
    red: 0,
};

const REG_ENABLE: u8 = 0x00;
const REG_MISC_CONFIG: u8 = 0x01;
const REG_PWM_BASE: u8 = 0x02; // PWM0..2 are amber, green, red.
const REG_CURRENT_BASE: u8 = 0x05;
const REG_CLOCK_CONFIG: u8 = 0x08;
const REG_RESET: u8 = 0x0D;
const REG_PWM_CONFIG: u8 = 0x70;

const ENABLE_CHIP: u8 = 0xC0; // bit6=CHIP_EN, bit7=OUTPUT_EN
const RESET_VALUE: u8 = 0xFF;
const PWM_DIRECT_CONTROL: u8 = 0x3F;
const PWM_OVER_I2C: u8 = 0x00;
const INTERNAL_CLOCK: u8 = 0x61; // bit0=internal clock, bit5+6=PWM clock enable
const DEFAULT_CURRENT: u8 = 0xAF; // ~175, matching the hardware reference

/// `I2C_SLAVE_FORCE`: bind the slave address even if a kernel driver holds it.
const I2C_SLAVE_FORCE: libc::c_ulong = 0x0706;

/// The LP5562's state: the descriptor and the colour `on` restores.
struct Lp5562Inner {
    fd: libc::c_int,
    /// The colour a blink's "on" phase writes: updated by [`LedDevice::set_rgb`]
    /// so blinking reflects the active cue colour (e.g. red for unknown card).
    restore: LpColor,
}

impl Lp5562Inner {
    fn write_reg(&self, reg: u8, value: u8) -> std::io::Result<()> {
        let buf = [reg, value];
        let n = unsafe { libc::write(self.fd, buf.as_ptr() as *const libc::c_void, 2) };
        if n != 2 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Operating mode, clock, enable and drive current.
    ///
    /// Re-asserted before every colour change: when the optional DBC blinker
    /// LED setting is on, vehicle-service writes to this same LP5562 through
    /// `I2C_SLAVE_FORCE`, and its off frame changes the drive current and clock
    /// configuration.
    fn apply_config(&self) -> std::io::Result<()> {
        self.write_reg(REG_MISC_CONFIG, PWM_DIRECT_CONTROL)?;
        self.write_reg(REG_PWM_CONFIG, PWM_OVER_I2C)?;
        self.write_reg(REG_CLOCK_CONFIG, INTERNAL_CLOCK)?;
        self.write_reg(REG_ENABLE, ENABLE_CHIP)?;
        for i in 0..3u8 {
            self.write_reg(REG_CURRENT_BASE + i, DEFAULT_CURRENT)?;
        }
        Ok(())
    }

    fn set_color(&self, color: LpColor) -> std::io::Result<()> {
        self.write_reg(REG_PWM_BASE, color.amber)?;
        self.write_reg(REG_PWM_BASE + 1, color.green)?;
        self.write_reg(REG_PWM_BASE + 2, color.red)?;
        Ok(())
    }

    fn init(&self) -> std::io::Result<()> {
        self.write_reg(REG_RESET, RESET_VALUE)?;
        self.apply_config()?;
        self.set_color(COLOR_OFF)
    }
}

/// A running blink: the stop signal and the thread that toggles the LED.
struct Blink {
    stop: mpsc::Sender<()>,
    handle: JoinHandle<()>,
}

/// The on-target LED backend: the LP5562 RGB card-feedback LED over i²c-2, plus
/// `ledcontrol.sh` for the PWM learn-mode indicators (LEDs 3 and 7).
///
/// When the LP5562 is not present (open or init failed) the RGB half is a no-op
/// while the indicator script still runs.
struct Lp5562Led {
    inner: Option<Arc<Mutex<Lp5562Inner>>>,
    blink: Option<Blink>,
}

impl Lp5562Led {
    fn new() -> Lp5562Led {
        let inner = Self::open().map_err(|e| {
            log::warn!("scootie-keycard: LP5562 unavailable, RGB feedback disabled: {e}");
            e
        });
        Lp5562Led {
            inner: inner.ok(),
            blink: None,
        }
    }

    fn open() -> std::io::Result<Arc<Mutex<Lp5562Inner>>> {
        let path = std::ffi::CString::new(LED_DEVICE).unwrap();
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let rc = unsafe { libc::ioctl(fd, I2C_SLAVE_FORCE, LED_ADDRESS as libc::c_ulong) };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(e);
        }
        let inner = Lp5562Inner {
            fd,
            restore: COLOR_GREEN,
        };
        inner.init()?;
        Ok(Arc::new(Mutex::new(inner)))
    }

    /// Write a colour: re-assert the config, then the PWM registers, and record
    /// it as the colour a blink restores. Failures are logged, never propagated
    /// — a dark indicator must not change what the vehicle does about the card
    /// in front of it.
    fn write_color(&self, color: LpColor) {
        if let Some(inner) = &self.inner {
            let mut inner = inner.lock();
            inner.restore = color;
            if let Err(e) = inner.apply_config().and_then(|()| inner.set_color(color)) {
                log::warn!("scootie-keycard: LP5562 i²c write failed: {e}");
            }
        }
    }
}

/// The LP5562 channel values for a card-feedback colour (`Rgb`). The channel
/// order is amber, green, red.
fn color_of(rgb: Rgb) -> LpColor {
    match rgb {
        Rgb::Off => COLOR_OFF,
        Rgb::Amber => COLOR_AMBER,
        Rgb::Green => COLOR_GREEN,
        Rgb::Red => COLOR_RED,
    }
}

impl LedDevice for Lp5562Led {
    fn set_rgb(&mut self, color: Rgb) {
        self.write_color(color_of(color));
    }

    fn start_blink(&mut self, interval_ms: u64) {
        // Ignore if a blink is already running.
        if self.blink.is_some() {
            return;
        }
        let Some(inner) = self.inner.clone() else {
            return;
        };
        let (stop, rx) = mpsc::channel::<()>();
        let interval = Duration::from_millis(interval_ms.max(1));
        let handle = std::thread::spawn(move || {
            let mut on = false;
            loop {
                match rx.recv_timeout(interval) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                        // Stopping a blink leaves the LED off.
                        let inner = inner.lock();
                        let _ = inner
                            .apply_config()
                            .and_then(|()| inner.set_color(COLOR_OFF));
                        return;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        on = !on;
                        let inner = inner.lock();
                        let color = if on { inner.restore } else { COLOR_OFF };
                        let _ = inner.apply_config().and_then(|()| inner.set_color(color));
                    }
                }
            }
        });
        self.blink = Some(Blink { stop, handle });
    }

    fn stop_blink(&mut self) {
        if let Some(blink) = self.blink.take() {
            let _ = blink.stop.send(());
            let _ = blink.handle.join();
        }
    }

    fn pattern(&mut self, led: u8, mode: u8) {
        if let Err(e) = Command::new(LED_CONTROL_SCRIPT)
            .arg(led.to_string())
            .arg(mode.to_string())
            .status()
        {
            log::warn!("scootie-keycard: {LED_CONTROL_SCRIPT} {led} {mode} failed: {e}");
        }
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
    let mut service = Service::new();
    let mirror_stop = Arc::new(AtomicBool::new(false));
    let mut bus = match crate::bus::LiveBus::connect(&socket, mirror_stop) {
        Ok(c) => c,
        Err(e) => {
            log::error!("cannot connect to {socket}: {e}");
            std::process::exit(1);
        }
    };
    let mut nfc = Pn7150Reader::new();
    let mut led = Lp5562Led::new();

    let start = Instant::now();
    service.start(&mut bus, &mut nfc, &mut led);
    log::info!("keycard service running");

    loop {
        let mirror_gen = bus.mirror().generation();
        let now = start.elapsed().as_millis() as u64;
        service.advance_to(now, &mut bus, &mut nfc, &mut led);
        let sleep = sleep_budget(
            service.next_deadline(),
            start.elapsed().as_millis() as u64,
            service.reader_is_up(),
        );
        bus.mirror()
            .wait_change(mirror_gen, Duration::from_millis(sleep));
    }
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-keycard.rs"]
mod bin_tests;
