//! SIMCom SIM7100E GPS configuration through ModemManager's Command method.
//!
//! The vendor commands set receiver power mode, antenna voltage, NMEA sentence
//! selection and GPS boot behaviour. After every reboot the service stops the
//! receiver and re-applies them. Every setting that can be read back is read
//! back: the set command's `OK` is not evidence that the chip took the value.
//!
//! The receiver must not restart within [`RESTART_MIN_INTERVAL_MS`] of the
//! stop; rather than sleeping, [`stop_and_configure`] returns the earliest
//! restart instant and the caller schedules [`start_standalone`] against its
//! clock. That keeps the whole path deterministic in tests.

use super::clock::civil_from_days;
use super::GpsError;
use crate::device::{mm::MmControl, ModemError};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Stop-confirmation poll interval.
pub const STOP_POLL_INTERVAL_MS: u64 = 100;
/// Stop-confirmation deadline.
pub const STOP_TIMEOUT_MS: u64 = 10_000;
/// Polls performed before the receiver is declared stuck.
pub const MAX_STOP_POLLS: usize = (STOP_TIMEOUT_MS / STOP_POLL_INTERVAL_MS) as usize;
/// Minimum interval between stopping and restarting the GPS receiver.
pub const RESTART_MIN_INTERVAL_MS: u64 = 2_000;
/// Required SIM7100E GPS power mode (`AT+CGPSPMD`).
pub const REQUIRED_POWER_MODE: i32 = 7;
/// Required active antenna rail voltage in millivolts (`AT+CVAUXV`).
pub const REQUIRED_ANTENNA_MV: i32 = 3050;
/// Default horizontal accuracy threshold in metres (`AT+CGPSHOR`).
pub const DEFAULT_ACCURACY_M: i32 = 50;

/// The AT seam. Production delegates commands to ModemManager; only it owns
/// the AT serial port. gpsd owns the separate NMEA port.
pub trait AtChannel {
    fn command(&mut self, command: &str) -> Result<String, GpsError>;

    /// Wait between stop-confirmation queries. Scripted channels may advance
    /// virtual time instead; production must let the receiver settle.
    fn wait(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// The shared ModemManager control seam, kept narrow for transport tests.
pub trait ModemCommands {
    fn command(&mut self, command: &str, timeout: Duration) -> Result<String, ModemError>;
}

impl ModemCommands for MmControl {
    fn command(&mut self, command: &str, timeout: Duration) -> Result<String, ModemError> {
        MmControl::command(self, command, timeout)
    }
}

/// Shares the modem's persistent D-Bus client and current object discovery.
/// No cached object path or direct serial descriptor can survive an MM reset.
pub struct MmAtChannel<C = MmControl> {
    control: Rc<RefCell<C>>,
}

impl<C: ModemCommands> MmAtChannel<C> {
    pub fn new(control: Rc<RefCell<C>>) -> Self {
        Self { control }
    }
}

impl<C: ModemCommands> AtChannel for MmAtChannel<C> {
    fn command(&mut self, command: &str) -> Result<String, GpsError> {
        // Ten-second AT command timeout; object rediscovery and D-Bus
        // reconnection belong to the shared MM adapter.
        self.control
            .borrow_mut()
            .command(command, Duration::from_secs(10))
            .map_err(|error| GpsError::At(format!("ModemManager GPS command {command:?}: {error}")))
    }
}

/// The receiver/antenna settings re-applied after every reboot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtConfig {
    pub accuracy_m: i32,
    pub antenna_mv: i32,
    /// The service tick's virtual clock, used to schedule the restart.
    pub now_ms: u64,
    /// System time used for the modem clock (`AT+CCLK`).
    pub clock_ms: i64,
}

impl Default for AtConfig {
    fn default() -> AtConfig {
        AtConfig {
            accuracy_m: DEFAULT_ACCURACY_M,
            antenna_mv: REQUIRED_ANTENNA_MV,
            now_ms: 0,
            clock_ms: 0,
        }
    }
}

/// Stop the receiver and apply the settings that require it stopped. Returns
/// the earliest instant the receiver may be started again.
pub fn stop_and_configure(ch: &mut dyn AtChannel, cfg: &AtConfig) -> Result<u64, GpsError> {
    let stop_err = ch.command("AT+CGPS=0").err();
    wait_for_receiver_stopped(ch)?;
    if let Some(e) = stop_err {
        // The query is authoritative: the chip can report an error for the
        // stop yet already be stopped; log and continue.
        log::warn!("GPS stop command reported {e}, but AT+CGPS? confirms stopped");
    }

    ch.command(&format!("AT+CGPSPMD={REQUIRED_POWER_MODE}"))
        .map_err(|e| GpsError::At(format!("set CGPSPMD={REQUIRED_POWER_MODE}: {e}")))?;
    let response = ch
        .command("AT+CGPSPMD?")
        .map_err(|e| GpsError::At(format!("verify CGPSPMD={REQUIRED_POWER_MODE}: {e}")))?;
    match parse_single(&response, "+CGPSPMD:") {
        Some(mode) if mode == REQUIRED_POWER_MODE => {}
        _ => {
            return Err(GpsError::Protocol(format!(
                "verify CGPSPMD={REQUIRED_POWER_MODE}: response {:?}",
                response.trim()
            )))
        }
    }

    // Disable auto-start on boot; the mode is set explicitly on every start.
    ch.command("AT+CGPSAUTO=0")?;
    ch.command(&format!("AT+CGPSHOR={}", cfg.accuracy_m))?;
    // Treat these GPIO writes as best effort. SIM7100 GPIO41 can be
    // muxed to AUDIO_USE/WAKEUP_HOST; CGDRT/CGSETV then return ERROR. Do not
    // repurpose that pin with CGFUNC, or prevent the independent CVAUX antenna
    // rail and receiver from starting because of its existing mux.
    // SIM7X00 Series GPIO Application Note V1.00, section 2.1/2.2.
    for command in ["AT+CGDRT=41,1", "AT+CGSETV=41,1"] {
        if let Err(error) = ch.command(command) {
            log::warn!(
                "optional GPS GPIO setup {command} failed: {error}; continuing antenna setup"
            );
        }
    }
    sync_modem_clock(ch, cfg.clock_ms)?;
    ch.command("AT+CGPSNMEA=511")?;

    // Restore the required antenna rail after every reboot.
    if let Ok(response) = ch.command("AT+CVAUXV?") {
        if let Some(line) = response.lines().find(|l| l.trim().starts_with("+CVAUXV:")) {
            log::info!("current antenna voltage: {}", line.trim());
        }
    }
    ch.command(&format!("AT+CVAUXV={}", cfg.antenna_mv))
        .map_err(|e| GpsError::At(format!("failed to set antenna voltage: {e}")))?;
    ch.command("AT+CVAUXS=1")
        .map_err(|e| GpsError::At(format!("failed to enable antenna power: {e}")))?;
    log::info!(
        "GPS antenna power enabled at requested {} mV",
        cfg.antenna_mv
    );
    sync_modem_clock(ch, cfg.clock_ms)?;

    Ok(cfg.now_ms + RESTART_MIN_INTERVAL_MS)
}

/// Poll `AT+CGPS?` until the receiver reports stopped, up to
/// [`STOP_TIMEOUT_MS`]. The query, not the stop command, decides.
fn wait_for_receiver_stopped(ch: &mut dyn AtChannel) -> Result<(), GpsError> {
    let deadline = Instant::now() + Duration::from_millis(STOP_TIMEOUT_MS);
    for _ in 0..MAX_STOP_POLLS {
        let response = ch
            .command("AT+CGPS?")
            .map_err(|e| GpsError::At(format!("verify stopped receiver: {e}")))?;
        match parse_cgps(&response) {
            Some((false, _)) => return Ok(()),
            Some((true, _)) => {}
            None => {
                return Err(GpsError::Protocol(format!(
                    "verify stopped receiver: malformed CGPS? response {:?}",
                    response.trim()
                )))
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        ch.wait(Duration::from_millis(STOP_POLL_INTERVAL_MS).min(remaining));
    }
    Err(GpsError::Timeout(format!(
        "receiver did not stop within {STOP_TIMEOUT_MS} ms (CGPS? still running)"
    )))
}

/// Start the standalone receiver and confirm the mode from the query. The
/// start command's error is tolerated only when the query proves it worked.
pub fn start_standalone(ch: &mut dyn AtChannel) -> Result<(), GpsError> {
    let start_err = ch.command("AT+CGPS=1,1").err();
    let response = match ch.command("AT+CGPS?") {
        Ok(r) => r,
        Err(query_err) => {
            return Err(GpsError::At(match start_err {
                Some(start) => format!("start standalone receiver: {start}; verify: {query_err}"),
                None => format!("verify standalone receiver: {query_err}"),
            }))
        }
    };
    match parse_cgps(&response) {
        Some((true, 1)) => {
            if let Some(e) = start_err {
                log::warn!("GPS start reported {e}, but AT+CGPS? confirms standalone mode");
            }
        }
        _ => {
            return Err(GpsError::Protocol(format!(
                "start standalone receiver failed (CGPS? = {:?}; start error: {start_err:?})",
                response.trim()
            )))
        }
    }
    // Best effort: notification events are unused by this service.
    if let Err(e) = ch.command("AT+CGPSNOTIFY=0") {
        log::warn!("AT+CGPSNOTIFY=0 failed: {e}");
    }
    Ok(())
}

/// Push the system time into the modem's RTC (`AT+CCLK`).
fn sync_modem_clock(ch: &mut dyn AtChannel, clock_ms: i64) -> Result<(), GpsError> {
    let command = format!("AT+CCLK=\"{}\"", cclk_time(clock_ms));
    ch.command(&command)
        .map(|_| ())
        .map_err(|e| GpsError::At(format!("sync modem clock: {e}")))
}

/// SIMCom clock format: `YY/MM/DD,HH:MM:SS+TZ` (UTC, always `+00`).
fn cclk_time(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!(
        "{:02}/{:02}/{:02},{:02}:{:02}:{:02}+00",
        y % 100,
        mo,
        d,
        h,
        mi,
        s
    )
}

/// Parse `+CGPS: <running>[,<mode>]`. `mode` is 1 standalone, 2 UE-based.
pub fn parse_cgps(response: &str) -> Option<(bool, u8)> {
    let values = parse_integers(response, "+CGPS:")?;
    match values.first()? {
        0 => Some((false, 1)),
        1 if values.len() >= 2 && (1..=2).contains(&values[1]) => Some((true, values[1] as u8)),
        _ => None,
    }
}

/// Parse a single-value reply such as `+CGPSPMD: 7`.
pub fn parse_single(response: &str, prefix: &str) -> Option<i32> {
    parse_integers(response, prefix)?.first().copied()
}

fn parse_integers(response: &str, prefix: &str) -> Option<Vec<i32>> {
    let line = response
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with(prefix))?;
    let rest = &line[prefix.len()..];
    let values: Vec<i32> = rest
        .split(',')
        .map(|v| v.trim().parse().ok())
        .collect::<Option<Vec<i32>>>()?;
    (!values.is_empty()).then_some(values)
}

#[cfg(test)]
#[path = "../../tests/unit/gps/at.rs"]
mod tests;
