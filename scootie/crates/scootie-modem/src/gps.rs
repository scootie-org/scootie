//! GPS/location state machine.
//!
//! [`GpsService::tick`] is driven by the service's virtual clock and four
//! hardware seams ([`gpsd::GpsdSession`], [`at::AtChannel`],
//! [`clock::ClockSetter`], [`ServiceRestarter`]); it configures the receiver,
//! connects gpsd, drains TPV/SKY reports, applies the week-rollover fix, feeds
//! chrony, and reconnects with a 5 s → 60 s exponential backoff.
//!
//! `off → searching → fix-established → error`: a mode-1 TPV or a lost gpsd
//! connection returns to `searching`; configuration/connect failures are
//! `error` until the next backoff expires. `mode=0` (a partial report) changes
//! nothing. A fix older than [`Config::timeout_ms`] (10 min) forces a reconnect.
//! After [`Config::max_retries`] consecutive failures the gpsd service is
//! restarted through [`ServiceRestarter`].
//!
//! `gps.active` is true only with a valid fix **and** a `chronyc settime` that
//! succeeded. Each successful set also writes
//! `clock.source`/`clock.synced-at`/`clock.updated` so bluetooth's
//! retained-clock seed fires.
//!
//! Receiver configuration goes through the shared ModemManager D-Bus client;
//! gpsd reads the separate NMEA port.

pub mod at;
pub mod clock;
pub mod gpsd;
pub mod model;

use crate::bus::Bus;
use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use at::{AtChannel, AtConfig};
use clock::{ClockSetter, SetOutcome};
use gpsd::{GpsdSession, Report, Tpv};
use model::{FixMode, Location, Quality, State, Status};

/// Typed errors across the GPS receiver, gpsd transport, clock-sync, and
/// service-restart seams.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpsError {
    At(String),
    Gpsd(String),
    Clock(String),
    Restart(String),
    Timeout(String),
    Protocol(String),
}

impl std::fmt::Display for GpsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GpsError::At(m)
            | GpsError::Gpsd(m)
            | GpsError::Clock(m)
            | GpsError::Restart(m)
            | GpsError::Timeout(m)
            | GpsError::Protocol(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for GpsError {}

/// gpsd restart seam. On target, [`S6Restarter`] restarts the s6 service.
pub trait ServiceRestarter {
    fn restart_gpsd(&mut self) -> Result<(), GpsError>;
}

/// s6 adapter: `s6-svc -wr -T 5000 -r /run/service/gpsd`. On-target only.
#[derive(Clone, Debug)]
pub struct S6Restarter {
    pub program: String,
    pub args: Vec<String>,
}

impl Default for S6Restarter {
    fn default() -> S6Restarter {
        S6Restarter {
            program: "s6-svc".into(),
            args: ["-wr", "-T", "5000", "-r", "/run/service/gpsd"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }
}

impl ServiceRestarter for S6Restarter {
    fn restart_gpsd(&mut self) -> Result<(), GpsError> {
        let out = std::process::Command::new(&self.program)
            .args(&self.args)
            .output()
            .map_err(|e| GpsError::Restart(format!("{} spawn: {e}", self.program)))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(GpsError::Restart(format!(
                "{} {}: {}",
                self.program,
                self.args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }
}

/// GPS runtime configuration and timings.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// GPS is enabled by default.
    pub enabled: bool,
    pub accuracy_m: i32,
    pub antenna_mv: i32,
    /// A fix older than this forces a reconnect.
    pub timeout_ms: u64,
    /// Initial and maximum reconnect backoff.
    pub retry_base_ms: u64,
    pub retry_max_ms: u64,
    /// Consecutive failures before restarting gpsd.
    pub max_retries: u32,
    /// A fix lost for at least this long triggers a fresh `settime` on the next
    /// fix (default 5 min).
    pub clock_outage_ms: u64,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            enabled: true,
            accuracy_m: at::DEFAULT_ACCURACY_M,
            antenna_mv: at::REQUIRED_ANTENNA_MV,
            timeout_ms: 600_000,
            retry_base_ms: 5_000,
            retry_max_ms: 60_000,
            max_retries: 10,
            clock_outage_ms: 300_000,
        }
    }
}

/// Exponential reconnect backoff: `base_ms` doubling to `max_ms`.
pub fn retry_delay(attempt: u32, base_ms: u64, max_ms: u64) -> u64 {
    let mut delay = base_ms;
    for _ in 0..attempt {
        if delay >= max_ms {
            break;
        }
        delay = (delay * 2).min(max_ms);
    }
    delay
}

/// The GPS state machine. Owns the last fix, the quality snapshot and the
/// published `gps` view; the service calls [`GpsService::tick`] and
/// [`GpsService::publish`] once per monitor interval.
pub struct GpsService {
    cfg: Config,
    state: State,
    fix: FixMode,
    quality: Quality,
    location: Location,
    /// True only with a valid fix **and** a successful `settime`.
    active: bool,
    connected: bool,
    enabled: bool,
    retries: u32,
    next_attempt_ms: u64,
    /// Receiver configured; waiting for the 2 s restart interval to elapse.
    pending_restart_at: Option<u64>,
    /// Receiver started; retry gpsd connections without repeatedly cycling it.
    awaiting_gpsd: bool,
    last_data_ms: Option<u64>,
    last_fix_ms: Option<u64>,
    /// When the fix was lost, for the 5-minute clock re-validation rule.
    lost_ms: Option<u64>,
    clock_synced: bool,
    /// Fix time of a `chronyc settime` accepted since the last publish; written
    /// to the `clock` hash once on the next publish.
    pending_clock_sync: Option<i64>,
    now_ms: u64,
    /// Wall-clock milliseconds for the published `updated` fields. The service
    /// clock is monotonic uptime, so production supplies this before publish;
    /// direct tests fall back to `now_ms`.
    wall_now_ms: Option<i64>,
}

impl GpsService {
    pub fn new(cfg: Config) -> GpsService {
        GpsService {
            enabled: cfg.enabled,
            cfg,
            state: State::Off,
            fix: FixMode::None,
            quality: Quality::default(),
            location: Location::default(),
            active: false,
            connected: false,
            retries: 0,
            next_attempt_ms: 0,
            pending_restart_at: None,
            awaiting_gpsd: false,
            last_data_ms: None,
            last_fix_ms: None,
            lost_ms: None,
            clock_synced: false,
            pending_clock_sync: None,
            now_ms: 0,
            wall_now_ms: None,
        }
    }

    /// Set the real-time clock value used for the next publish.
    pub fn set_wall_now_ms(&mut self, ms: i64) {
        self.wall_now_ms = Some(ms);
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn fix(&self) -> FixMode {
        self.fix
    }

    pub fn has_valid_fix(&self) -> bool {
        self.fix != FixMode::None
    }

    /// The published `gps.active` flag (valid fix and accepted clock sync).
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn connected(&self) -> bool {
        self.connected
    }

    pub fn location(&self) -> &Location {
        &self.location
    }

    pub fn quality(&self) -> &Quality {
        &self.quality
    }

    /// Timestamp of the last gpsd stanza of any class.
    pub fn last_data_ms(&self) -> Option<u64> {
        self.last_data_ms
    }

    pub fn retries(&self) -> u32 {
        self.retries
    }

    pub fn next_attempt_ms(&self) -> u64 {
        self.next_attempt_ms
    }

    /// Enable/disable GPS. Disabling takes effect on the next tick, which
    /// closes gpsd and clears the fix (last-known position is retained).
    pub fn set_enabled(&mut self, on: bool) {
        if on && !self.enabled {
            self.next_attempt_ms = 0;
        }
        self.enabled = on;
    }

    /// One monitor interval. `now_ms` is the service clock; nothing here sleeps.
    pub fn tick(
        &mut self,
        now_ms: u64,
        gpsd: &mut dyn GpsdSession,
        at: &mut dyn AtChannel,
        clock: &mut dyn ClockSetter,
        restarter: &mut dyn ServiceRestarter,
    ) {
        self.now_ms = now_ms;
        if !self.enabled {
            if self.state != State::Off || self.connected || self.pending_restart_at.is_some() {
                self.shutdown(gpsd);
            }
            return;
        }

        if !self.connected {
            if now_ms < self.next_attempt_ms {
                return;
            }
            if !self.connect(now_ms, gpsd, at, restarter) {
                return;
            }
        }

        match gpsd.poll() {
            Ok(reports) => {
                for report in reports {
                    self.apply(report, clock);
                }
            }
            Err(e) => {
                log::warn!("gpsd read failed: {e}; reconnecting");
                self.drop_connection(gpsd, now_ms);
                return;
            }
        }
        self.check_timeout(gpsd, now_ms);
    }

    /// Configure the receiver, start it, restart gpsd and connect. Returns
    /// `false` when the tick should stop (waiting for the restart interval or
    /// after a recorded failure).
    fn connect(
        &mut self,
        now_ms: u64,
        gpsd: &mut dyn GpsdSession,
        at: &mut dyn AtChannel,
        restarter: &mut dyn ServiceRestarter,
    ) -> bool {
        if !self.awaiting_gpsd {
            let restart_at = match self.pending_restart_at {
                Some(r) => r,
                None => {
                    let cfg = AtConfig {
                        accuracy_m: self.cfg.accuracy_m,
                        antenna_mv: self.cfg.antenna_mv,
                        now_ms,
                        clock_ms: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64,
                    };
                    match at::stop_and_configure(at, &cfg) {
                        Ok(r) => {
                            self.pending_restart_at = Some(r);
                            r
                        }
                        Err(e) => {
                            self.fail(now_ms, restarter, &e.to_string());
                            return false;
                        }
                    }
                }
            };
            if now_ms < restart_at {
                // The receiver must stay stopped for 2 s; the next tick at or after
                // `restart_at` starts it.
                self.next_attempt_ms = restart_at;
                return false;
            }
            if let Err(e) = at::start_standalone(at) {
                self.pending_restart_at = None;
                self.fail(now_ms, restarter, &e.to_string());
                return false;
            }
            self.pending_restart_at = None;
            if let Err(e) = restarter.restart_gpsd() {
                self.fail(now_ms, restarter, &format!("restart gpsd: {e}"));
                return false;
            }
            self.awaiting_gpsd = true;
        }
        if let Err(e) = gpsd.connect() {
            self.fail(now_ms, restarter, &e.to_string());
            return false;
        }
        log::info!("GPS configured and connected to gpsd");
        self.connected = true;
        self.awaiting_gpsd = false;
        self.retries = 0;
        self.state = State::Searching;
        true
    }

    /// Record a failed attempt, arm the backoff and restart the service once
    /// the retry budget is spent.
    fn fail(&mut self, now_ms: u64, restarter: &mut dyn ServiceRestarter, err: &str) {
        self.state = State::Error;
        self.retries += 1;
        let stage = if self.awaiting_gpsd {
            "gpsd connection"
        } else {
            "configuration"
        };
        log::warn!("GPS {stage} attempt {} failed: {err}", self.retries);
        if self.retries > self.cfg.max_retries {
            log::warn!(
                "GPS failed {} times; restarting the gpsd service",
                self.cfg.max_retries
            );
            if let Err(e) = restarter.restart_gpsd() {
                log::warn!("gpsd restart failed: {e}");
            }
            self.retries = 0;
        }
        self.next_attempt_ms = now_ms
            + retry_delay(
                self.retries.saturating_sub(1),
                self.cfg.retry_base_ms,
                self.cfg.retry_max_ms,
            );
    }

    fn drop_connection(&mut self, gpsd: &mut dyn GpsdSession, now_ms: u64) {
        gpsd.close();
        self.connected = false;
        self.awaiting_gpsd = false;
        self.next_attempt_ms = now_ms;
        self.lose_fix(now_ms);
        self.state = State::Searching;
    }

    fn lose_fix(&mut self, now_ms: u64) {
        if (self.fix != FixMode::None || self.active) && self.lost_ms.is_none() {
            self.lost_ms = Some(now_ms);
        }
        self.fix = FixMode::None;
        self.active = false;
    }

    /// `GPSTimeout`: a fix that stopped updating forces a reconnect even though
    /// the socket is still open.
    fn check_timeout(&mut self, gpsd: &mut dyn GpsdSession, now_ms: u64) {
        if self.state != State::FixEstablished {
            return;
        }
        let Some(last) = self.last_fix_ms else {
            return;
        };
        if now_ms.saturating_sub(last) > self.cfg.timeout_ms {
            log::warn!(
                "no GPS fix updates for {} ms; reconnecting",
                now_ms.saturating_sub(last)
            );
            self.drop_connection(gpsd, now_ms);
        }
    }

    fn apply(&mut self, report: Report, clock: &mut dyn ClockSetter) {
        self.last_data_ms = Some(self.now_ms);
        match report {
            Report::Sky(sky) => self.apply_sky(sky),
            Report::Tpv(tpv) => self.apply_tpv(tpv, clock),
        }
    }

    /// SKY carries the per-satellite signal and the dilution of precision.
    /// SNR prefers the satellites used in the fix, then the visible ones with
    /// measurable signal, so a search keeps showing live acquisition progress
    /// instead of the last fix's stale value.
    fn apply_sky(&mut self, sky: gpsd::Sky) {
        self.quality.hdop = sky.hdop;
        self.quality.vdop = sky.vdop;
        self.quality.pdop = sky.pdop;
        if sky.satellites.is_empty() {
            return;
        }
        let mut used = 0i64;
        let mut used_snr = 0.0;
        let mut visible = 0i64;
        let mut visible_snr = 0.0;
        for sat in &sky.satellites {
            if sat.used {
                used += 1;
                used_snr += sat.ss;
            }
            if sat.ss > 0.0 {
                visible += 1;
                visible_snr += sat.ss;
            }
        }
        self.quality.satellites_used = used;
        self.quality.satellites_visible = sky.satellites.len() as i64;
        self.quality.snr = if used > 0 {
            used_snr / used as f64
        } else if visible > 0 {
            visible_snr / visible as f64
        } else {
            0.0
        };
    }

    fn apply_tpv(&mut self, tpv: Tpv, clock: &mut dyn ClockSetter) {
        // Mode 0 is a partial report with no fix update: preserve everything.
        if tpv.mode == 0 {
            return;
        }
        let now = self.now_ms;
        match tpv.mode {
            1 => {
                if self.fix != FixMode::None {
                    log::info!("GPS fix lost: tpv mode=1");
                }
                self.lose_fix(now);
                self.state = State::Searching;
            }
            2 | 3 => {
                let outage = self.lost_ms.take();
                self.fix = if tpv.mode == 2 {
                    FixMode::TwoD
                } else {
                    FixMode::ThreeD
                };
                self.state = State::FixEstablished;
                self.quality.eph = tpv.eph;
                self.quality.eps = tpv.eps;
                self.quality.ept = tpv.ept;

                let mut loc = self.location.clone();
                loc.latitude = tpv.lat;
                loc.longitude = tpv.lon;
                // gpsd omits fields that did not change (or that a 2D fix
                // cannot report); keep the last good value in that case.
                if tpv.alt != 0.0 {
                    loc.altitude = tpv.alt;
                }
                if tpv.speed != 0.0 {
                    loc.speed = tpv.speed;
                }
                if tpv.track != 0.0 {
                    loc.course = tpv.track;
                }
                loc.timestamp_ms = Some(match tpv.time_ms() {
                    Some(raw) => {
                        let (corrected, applied) = clock::correct_week_rollover(raw);
                        if applied {
                            log::info!(
                                "GPS week-rollover correction: receiver reports {}",
                                clock::rfc3339(raw)
                            );
                        }
                        corrected
                    }
                    None => now as i64,
                });
                self.location = loc;
                self.last_fix_ms = Some(now);

                let outage_long =
                    outage.is_some_and(|lost| now.saturating_sub(lost) >= self.cfg.clock_outage_ms);
                if !self.clock_synced || outage_long {
                    self.try_set_clock(clock);
                } else {
                    self.active = true;
                }
            }
            other => log::warn!("ignoring unknown TPV mode {other}"),
        }
    }

    /// `chronyc settime` from the corrected fix time; success is the only way
    /// `gps.active` becomes true.
    fn try_set_clock(&mut self, clock: &mut dyn ClockSetter) {
        let Some(ms) = self.location.timestamp_ms else {
            return;
        };
        match clock::set_clock(clock, ms) {
            SetOutcome::Set => {
                log::info!("system clock set from GPS: {}", clock::rfc3339(ms));
                self.clock_synced = true;
                self.active = true;
                self.pending_clock_sync = Some(ms);
            }
            SetOutcome::Refused => {
                log::warn!(
                    "refusing to set the system clock from {} (before the rollover epoch)",
                    clock::rfc3339(ms)
                );
                self.clock_synced = false;
                self.active = false;
            }
            SetOutcome::Failed(e) => {
                log::warn!("failed to set the system clock from GPS: {e}");
                self.clock_synced = false;
                self.active = false;
            }
        }
    }

    fn shutdown(&mut self, gpsd: &mut dyn GpsdSession) {
        gpsd.close();
        self.connected = false;
        self.awaiting_gpsd = false;
        self.state = State::Off;
        self.fix = FixMode::None;
        self.active = false;
        self.clock_synced = false;
        self.pending_clock_sync = None;
        self.pending_restart_at = None;
        self.retries = 0;
        self.next_attempt_ms = 0;
        self.lost_ms = None;
        self.last_fix_ms = None;
        // Never replay a stale GPS timestamp into chrony after resume; the
        // last known position stays available as an explicitly inactive fix.
        self.location.timestamp_ms = None;
    }

    /// Write the `gps` hash and publish the `gps:tpv` JSON snapshot. Called by
    /// the service every tick, whether or not a fix exists. A clock set since
    /// the previous publish also writes the `clock` hash once; any other tick
    /// leaves it untouched.
    pub fn publish(&mut self, bus: &mut dyn Bus) -> bool {
        let updated_ms = self.wall_now_ms.unwrap_or(self.now_ms as i64);
        if let Some(ms) = self.pending_clock_sync {
            let fields = [
                ("source".to_string(), Val::Text("gps".into())),
                (
                    "synced-at".to_string(),
                    Val::Text(clock::rfc3339_seconds(ms)),
                ),
                (
                    "updated".to_string(),
                    Val::Text(clock::rfc3339_seconds(updated_ms)),
                ),
            ];
            match bus.state_push(StateKey::Clock, &fields) {
                Ok(_) => self.pending_clock_sync = None,
                Err(e) => log::warn!("clock sync publish failed: {e}"),
            }
        }
        let status = Status {
            state: self.state,
            fix: self.fix,
            active: self.active,
            connected: self.connected,
            quality: &self.quality,
            location: &self.location,
            updated_ms,
        };
        let fields = model::describe(&status);
        let pushed = match bus.state_push(StateKey::Gps, &fields) {
            Ok(_) => true,
            Err(e) => {
                log::warn!("gps hash publish failed: {e}");
                false
            }
        };
        let json = model::snapshot_json(&status);
        if let Err(e) =
            bus.topic_publish(model::T_GPS_TPV, json.as_bytes(), model::SNAPSHOT_MAX_LEN)
        {
            log::warn!("gps snapshot publish failed: {e}");
        }
        pushed
    }
}

#[cfg(test)]
#[path = "../tests/unit/gps.rs"]
mod tests;
