use super::*;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;

use gpsd::{GpsdSession, Report, Satellite, Sky, Tpv};

// ---------------------------------------------------------------- fakes

#[derive(Default)]
struct FakeClock {
    calls: Vec<i64>,
    fail: bool,
}

impl ClockSetter for FakeClock {
    fn set_system_time(&mut self, unix_ms: i64) -> Result<(), GpsError> {
        self.calls.push(unix_ms);
        if self.fail {
            Err(GpsError::Clock("chronyc refused".into()))
        } else {
            Ok(())
        }
    }
}

struct FakeRestarter {
    restarts: usize,
    fail: bool,
}

impl ServiceRestarter for FakeRestarter {
    fn restart_gpsd(&mut self) -> Result<(), GpsError> {
        self.restarts += 1;
        if self.fail {
            Err(GpsError::Restart("s6-svc failed".into()))
        } else {
            Ok(())
        }
    }
}

/// AT channel that tracks the receiver state, so the stop-confirmation poll
/// and the standalone-start confirmation behave like the chip.
struct FakeAt {
    calls: Vec<String>,
    running: bool,
    stop_requested: bool,
    /// How many `AT+CGPS?` polls after the stop still report running.
    polls_before_stopped: usize,
    polls: usize,
    fail_cmd: Option<String>,
}

impl FakeAt {
    fn new() -> FakeAt {
        FakeAt {
            calls: Vec::new(),
            running: true,
            stop_requested: false,
            polls_before_stopped: 2,
            polls: 0,
            fail_cmd: None,
        }
    }
}

impl AtChannel for FakeAt {
    fn wait(&mut self, _: std::time::Duration) {}
    fn command(&mut self, command: &str) -> Result<String, GpsError> {
        self.calls.push(command.to_string());
        if self.fail_cmd.as_deref() == Some(command) {
            return Err(GpsError::At("at failure".into()));
        }
        match command {
            "AT+CGPS=0" => {
                self.stop_requested = true;
                self.polls = 0;
                Ok(String::new())
            }
            "AT+CGPS=1,1" => {
                self.running = true;
                self.stop_requested = false;
                self.polls = 0;
                Ok(String::new())
            }
            "AT+CGPS?" => {
                if self.stop_requested {
                    self.polls += 1;
                    if self.polls > self.polls_before_stopped {
                        self.running = false;
                    }
                }
                Ok(if self.running {
                    "+CGPS: 1,1".into()
                } else {
                    "+CGPS: 0".into()
                })
            }
            "AT+CGPSPMD?" => Ok("+CGPSPMD: 7".into()),
            "AT+CVAUXV?" => Ok("+CVAUXV: 3050".into()),
            _ => Ok(String::new()),
        }
    }
}

struct FakeGpsd {
    connects: usize,
    closes: usize,
    connected: bool,
    connect_result: Result<(), GpsError>,
    batches: VecDeque<Result<Vec<Report>, GpsError>>,
}

impl FakeGpsd {
    fn new() -> FakeGpsd {
        FakeGpsd {
            connects: 0,
            closes: 0,
            connected: false,
            connect_result: Ok(()),
            batches: VecDeque::new(),
        }
    }

    fn with(reports: Vec<Report>) -> FakeGpsd {
        let mut gpsd = FakeGpsd::new();
        gpsd.batches.push_back(Ok(reports));
        gpsd
    }
}

impl GpsdSession for FakeGpsd {
    fn connect(&mut self) -> Result<(), GpsError> {
        self.connects += 1;
        match &self.connect_result {
            Ok(()) => {
                self.connected = true;
                Ok(())
            }
            Err(e) => Err(e.clone()),
        }
    }

    fn close(&mut self) {
        self.closes += 1;
        self.connected = false;
    }

    fn poll(&mut self) -> Result<Vec<Report>, GpsError> {
        if !self.connected {
            return Ok(Vec::new());
        }
        self.batches.pop_front().unwrap_or(Ok(Vec::new()))
    }
}

// -------------------------------------------------------------- helpers

const FIX_TIME: &str = "2026-04-10T12:00:00.000Z";
/// A tick time whose RFC3339 form is stable and in the future of the fix.
const NOW: u64 = 1_800_000_000_000;

fn tpv(mode: u8) -> Tpv {
    Tpv {
        mode,
        time: Some(FIX_TIME.into()),
        lat: 52.5,
        lon: 13.4,
        alt: 34.5,
        track: 90.0,
        speed: 3.0,
        eph: 4.2,
        eps: 0.3,
        ept: 0.005,
    }
}

fn fix() -> i64 {
    clock::parse_rfc3339(FIX_TIME).unwrap()
}

/// Configure at `NOW` and connect at `NOW + 2 s`.
fn connected(
    gpsd: &mut FakeGpsd,
    at: &mut FakeAt,
    clock: &mut FakeClock,
    restarter: &mut FakeRestarter,
) -> GpsService {
    let mut g = GpsService::new(Config::default());
    g.tick(NOW, gpsd, at, clock, restarter);
    assert!(!g.connected(), "waiting out the 2 s restart interval");
    g.tick(NOW + 2_000, gpsd, at, clock, restarter);
    assert!(g.connected(), "connected at the restart instant");
    g
}

// ------------------------------------------------------------ lifecycle

#[test]
fn disabled_gps_stays_off_and_touches_no_seam() {
    let (mut gpsd, mut at, mut clock, mut restarter) = (
        FakeGpsd::new(),
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = GpsService::new(Config {
        enabled: false,
        ..Config::default()
    });
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::Off);
    assert!(!g.connected());
    assert_eq!(gpsd.connects, 0);
    assert!(at.calls.is_empty());
    assert_eq!(restarter.restarts, 0);
}

#[test]
fn configuration_waits_out_the_receiver_restart_interval() {
    let (mut gpsd, mut at, mut clock, mut restarter) = (
        FakeGpsd::new(),
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = GpsService::new(Config::default());
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::Off);
    assert_eq!(g.next_attempt_ms(), NOW + 2_000);
    assert!(at.calls.contains(&"AT+CGPS=0".to_string()));
    assert!(!at.calls.contains(&"AT+CGPS=1,1".to_string()));

    g.tick(NOW + 1_999, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(!at.calls.contains(&"AT+CGPS=1,1".to_string()));

    g.tick(NOW + 2_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(g.connected());
    assert_eq!(g.state(), State::Searching);
    assert_eq!(restarter.restarts, 1, "gpsd restarted after configuration");
    assert_eq!(gpsd.connects, 1);
    assert_eq!(at.calls.last().unwrap(), "AT+CGPSNOTIFY=0");
}

#[test]
fn at_sequence_keeps_the_stop_confirmation_poll() {
    let (mut gpsd, mut at, mut clock, mut restarter) = (
        FakeGpsd::new(),
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = GpsService::new(Config::default());
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    let polls = at.calls.iter().filter(|c| c.as_str() == "AT+CGPS?").count();
    assert_eq!(
        polls, 3,
        "two running replies then the stopped confirmation"
    );
    let stop = at.calls.iter().position(|c| c == "AT+CGPS=0").unwrap();
    let first_poll = at.calls.iter().position(|c| c == "AT+CGPS?").unwrap();
    let power = at.calls.iter().position(|c| c == "AT+CGPSPMD=7").unwrap();
    assert!(stop < first_poll && first_poll < power);
}

#[test]
fn tpv_mode_2_establishes_a_2d_fix_and_sets_the_clock() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(2))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::FixEstablished);
    assert_eq!(g.fix(), FixMode::TwoD);
    assert!(g.is_active(), "a successful settime marks GPS active");
    assert_eq!(clock.calls, vec![fix()]);
    assert_eq!(g.location().latitude, 52.5);
    assert_eq!(g.location().longitude, 13.4);
    assert_eq!(g.location().altitude, 34.5);
    assert_eq!(g.location().speed, 3.0);
    assert_eq!(g.location().course, 90.0);
    assert_eq!(g.location().timestamp_ms, Some(fix()));
    assert_eq!(g.quality().eph, 4.2);
    assert_eq!(g.last_data_ms(), Some(NOW + 2_000));
}

#[test]
fn tpv_mode_3_is_a_3d_fix_and_keeps_last_altitude_when_omitted() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.fix(), FixMode::ThreeD);
    // A 2D follow-up omits altitude/speed/track: keep the last good values.
    gpsd.batches.push_back(Ok(vec![Report::Tpv(Tpv {
        mode: 2,
        alt: 0.0,
        speed: 0.0,
        track: 0.0,
        ..tpv(2)
    })]));
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.fix(), FixMode::TwoD);
    assert_eq!(g.location().altitude, 34.5);
    assert_eq!(g.location().speed, 3.0);
    assert_eq!(g.location().course, 90.0);
    assert_eq!(clock.calls.len(), 1, "no re-sync while the clock is good");
}

#[test]
fn tpv_mode_1_loses_the_fix_and_mode_0_preserves_everything() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(g.is_active());

    gpsd.batches.push_back(Ok(vec![Report::Tpv(tpv(1))]));
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::Searching);
    assert_eq!(g.fix(), FixMode::None);
    assert!(!g.is_active());
    assert!(!g.has_valid_fix());
    assert_eq!(
        g.location().latitude,
        52.5,
        "last known position is retained"
    );

    // Mode 0 is a partial report: no state, position or clock change.
    gpsd.batches.push_back(Ok(vec![Report::Tpv(Tpv {
        mode: 0,
        lat: 0.0,
        lon: 0.0,
        ..Tpv::default()
    })]));
    g.tick(NOW + 4_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::Searching);
    assert_eq!(g.location().latitude, 52.5);
    assert_eq!(g.location().timestamp_ms, Some(fix()));
    assert_eq!(clock.calls.len(), 1);
}

#[test]
fn unknown_tpv_mode_is_ignored() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    gpsd.batches.push_back(Ok(vec![Report::Tpv(tpv(9))]));
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::FixEstablished);
    assert_eq!(g.fix(), FixMode::ThreeD);
    assert_eq!(g.last_data_ms(), Some(NOW + 3_000));
}

#[test]
fn a_fix_older_than_ten_minutes_forces_a_reconnect() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);

    g.tick(
        NOW + 2_000 + 600_000,
        &mut gpsd,
        &mut at,
        &mut clock,
        &mut restarter,
    );
    assert_eq!(g.state(), State::FixEstablished, "exactly at the timeout");

    g.tick(
        NOW + 2_000 + 600_001,
        &mut gpsd,
        &mut at,
        &mut clock,
        &mut restarter,
    );
    assert_eq!(g.state(), State::Searching);
    assert!(!g.connected());
    assert_eq!(g.fix(), FixMode::None);
    assert!(!g.is_active());
    assert_eq!(g.next_attempt_ms(), NOW + 2_000 + 600_001);
    assert!(gpsd.closes >= 1);

    // The next tick reconfigures from scratch.
    let before = at.calls.len();
    g.tick(
        NOW + 2_000 + 600_001,
        &mut gpsd,
        &mut at,
        &mut clock,
        &mut restarter,
    );
    assert!(at.calls[before..].contains(&"AT+CGPS=0".to_string()));
    assert_eq!(g.next_attempt_ms(), NOW + 2_000 + 602_001);
}

// ----------------------------------------------------------- clock rules

#[test]
fn a_short_outage_does_not_resync_the_clock() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);

    gpsd.batches.push_back(Ok(vec![Report::Tpv(tpv(1))]));
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    gpsd.batches.push_back(Ok(vec![Report::Tpv(tpv(3))]));
    let refix = NOW + 3_000 + 299_999;
    g.tick(refix, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::FixEstablished);
    assert!(g.is_active());
    assert_eq!(clock.calls.len(), 1, "first fix only");
}

#[test]
fn a_five_minute_outage_resyncs_the_clock_on_the_next_fix() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);

    gpsd.batches.push_back(Ok(vec![Report::Tpv(tpv(1))]));
    let lost = NOW + 3_000;
    g.tick(lost, &mut gpsd, &mut at, &mut clock, &mut restarter);
    gpsd.batches.push_back(Ok(vec![Report::Tpv(tpv(3))]));
    g.tick(
        lost + 300_000,
        &mut gpsd,
        &mut at,
        &mut clock,
        &mut restarter,
    );
    assert_eq!(clock.calls.len(), 2, "recovery after the 5 min outage");
    assert!(g.is_active());
}

#[test]
fn failed_settime_keeps_active_false_and_is_retried_on_the_next_fix() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut restarter) = (
        FakeAt::new(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut clock = FakeClock {
        fail: true,
        ..FakeClock::default()
    };
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::FixEstablished, "the fix itself is valid");
    assert!(!g.is_active(), "GPS stays inactive without a clock step");

    clock.fail = false;
    gpsd.batches.push_back(Ok(vec![Report::Tpv(tpv(3))]));
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(g.is_active());
    assert_eq!(clock.calls.len(), 2);
}

#[test]
fn week_rollover_is_corrected_before_the_clock_is_set() {
    let mut stale = tpv(3);
    stale.time = Some("2006-04-10T00:00:00.000Z".into());
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(stale)]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    let raw = clock::parse_rfc3339("2006-04-10T00:00:00.000Z").unwrap();
    let corrected = raw + clock::WEEK_ROLLOVER_MS;
    assert_eq!(clock.calls, vec![corrected]);
    assert_eq!(g.location().timestamp_ms, Some(corrected));
    assert!(g.is_active());
}

// ------------------------------------------------------------- failures

#[test]
fn retry_delay_doubles_to_the_cap() {
    let delays: Vec<u64> = (0..10)
        .map(|attempt| retry_delay(attempt, 5_000, 60_000))
        .collect();
    assert_eq!(
        delays,
        vec![5_000, 10_000, 20_000, 40_000, 60_000, 60_000, 60_000, 60_000, 60_000, 60_000]
    );
}

#[test]
fn gpsd_not_ready_retries_without_cycling_the_receiver() {
    let mut gpsd = FakeGpsd {
        connect_result: Err(GpsError::Gpsd("connection refused".into())),
        ..FakeGpsd::new()
    };
    let mut at = FakeAt::new();
    let mut clock = FakeClock::default();
    let mut restarter = FakeRestarter {
        restarts: 0,
        fail: false,
    };
    let mut g = GpsService::new(Config::default());
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    let mut t = NOW + 2_000;
    for attempt in 1..=11 {
        g.tick(t, &mut gpsd, &mut at, &mut clock, &mut restarter);
        assert_eq!(g.state(), State::Error);
        let delay = retry_delay(if attempt == 11 { 0 } else { attempt - 1 }, 5_000, 60_000);
        assert_eq!(g.next_attempt_ms(), t + delay);
        assert_eq!(restarter.restarts, if attempt == 11 { 2 } else { 1 });
        t = g.next_attempt_ms();
    }
    assert_eq!(g.retries(), 0, "retry budget resets after daemon restart");
    assert_eq!(at.calls.iter().filter(|c| *c == "AT+CGPS=0").count(), 1);
    assert_eq!(at.calls.iter().filter(|c| *c == "AT+CGPS=1,1").count(), 1);
    let commands = at.calls.len();
    gpsd.connect_result = Ok(());
    g.tick(t, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(g.connected());
    assert_eq!(
        at.calls.len(),
        commands,
        "listener readiness needs no AT changes"
    );
    assert_eq!(restarter.restarts, 2);
}

#[test]
fn no_attempt_before_the_backoff_expires() {
    let mut gpsd = FakeGpsd {
        connect_result: Err(GpsError::Gpsd("connection refused".into())),
        ..FakeGpsd::new()
    };
    let mut at = FakeAt::new();
    let mut clock = FakeClock::default();
    let mut restarter = FakeRestarter {
        restarts: 0,
        fail: false,
    };
    let mut g = GpsService::new(Config::default());
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    g.tick(NOW + 2_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    let calls = at.calls.len();
    g.tick(NOW + 4_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(
        at.calls.len(),
        calls,
        "no AT traffic before next_attempt_ms"
    );
    assert_eq!(g.state(), State::Error);
}

#[test]
fn at_configuration_failure_is_an_error_and_retried() {
    let mut gpsd = FakeGpsd::new();
    let mut at = FakeAt::new();
    at.fail_cmd = Some("AT+CGPSPMD=7".into());
    let mut clock = FakeClock::default();
    let mut restarter = FakeRestarter {
        restarts: 0,
        fail: false,
    };
    let mut g = GpsService::new(Config::default());
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::Error);
    assert_eq!(g.retries(), 1);
    assert!(!g.connected());
    assert_eq!(g.next_attempt_ms(), NOW + 5_000);

    at.fail_cmd = None;
    g.tick(NOW + 5_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.next_attempt_ms(), NOW + 7_000);
    g.tick(NOW + 7_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(g.connected());
    assert_eq!(g.retries(), 0);
}

#[test]
fn gpsd_read_failure_reconnects_immediately() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    gpsd.batches
        .push_back(Err(GpsError::Gpsd("gpsd closed".into())));
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::Searching);
    assert!(!g.connected());
    assert_eq!(g.fix(), FixMode::None);
    assert!(!g.is_active());
    assert_eq!(g.next_attempt_ms(), NOW + 3_000);
    // Retry at the same instant: AT configuration runs again.
    let before = at.calls.len();
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(at.calls[before..].contains(&"AT+CGPS=0".to_string()));
}

#[test]
fn restart_failure_is_recorded_and_backed_off() {
    let mut gpsd = FakeGpsd::new();
    let mut at = FakeAt::new();
    let mut clock = FakeClock::default();
    let mut restarter = FakeRestarter {
        restarts: 0,
        fail: true,
    };
    let mut g = GpsService::new(Config::default());
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    g.tick(NOW + 2_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::Error);
    assert_eq!(restarter.restarts, 1);
    assert_eq!(g.retries(), 1);
    assert!(!g.connected());
}

// ---------------------------------------------------------------- SKY

#[test]
fn sky_prefers_used_satellite_snr_then_visible_then_zero() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);

    let sky = |sats: Vec<Satellite>| {
        Report::Sky(Sky {
            hdop: 0.9,
            vdop: 1.4,
            pdop: 1.7,
            satellites: sats,
        })
    };
    gpsd.batches.push_back(Ok(vec![sky(vec![
        Satellite {
            used: true,
            ss: 30.0,
        },
        Satellite {
            used: true,
            ss: 40.0,
        },
        Satellite {
            used: false,
            ss: 10.0,
        },
    ])]));
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.quality().snr, 35.0, "average over used satellites");
    assert_eq!(g.quality().satellites_used, 2);
    assert_eq!(g.quality().satellites_visible, 3);
    assert_eq!(
        (g.quality().hdop, g.quality().vdop, g.quality().pdop),
        (0.9, 1.4, 1.7)
    );

    // None used: average the visible birds with measurable signal.
    gpsd.batches.push_back(Ok(vec![sky(vec![
        Satellite {
            used: false,
            ss: 20.0,
        },
        Satellite {
            used: false,
            ss: 40.0,
        },
        Satellite {
            used: false,
            ss: 0.0,
        },
    ])]));
    g.tick(NOW + 4_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.quality().snr, 30.0);
    assert_eq!(g.quality().satellites_used, 0);

    // No measurable signal at all.
    gpsd.batches.push_back(Ok(vec![sky(vec![Satellite {
        used: false,
        ss: 0.0,
    }])]));
    g.tick(NOW + 5_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.quality().snr, 0.0);

    // An empty list leaves the previous counts untouched.
    gpsd.batches.push_back(Ok(vec![sky(Vec::new())]));
    g.tick(NOW + 6_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.quality().satellites_visible, 1);
    assert_eq!(g.quality().hdop, 0.9);
}

// ------------------------------------------------------------ shutdown

#[test]
fn disabling_closes_gpsd_and_clears_the_clock_timestamp() {
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(g.is_active());

    g.set_enabled(false);
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::Off);
    assert!(!g.connected());
    assert!(!g.is_active());
    assert_eq!(g.fix(), FixMode::None);
    assert_eq!(
        g.location().timestamp_ms,
        None,
        "no stale GPS time for chrony"
    );
    assert_eq!(g.location().latitude, 52.5, "last known position kept");
    let closes = gpsd.closes;

    // A second disabled tick does not re-close.
    g.tick(NOW + 4_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(gpsd.closes, closes);

    // Re-enabling starts from scratch.
    g.set_enabled(true);
    assert_eq!(g.next_attempt_ms(), 0);
    g.tick(NOW + 5_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    assert_eq!(g.state(), State::Off, "configuration is in progress");
    assert_eq!(g.next_attempt_ms(), NOW + 7_000);
}

// ------------------------------------------------------------- publish

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn broker_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("SCOOTIE_BROKER_BIN") {
        return PathBuf::from(p);
    }
    let ws = workspace_root();
    for prof in ["debug", "release"] {
        let p = ws.join("target").join(prof).join("scootie-broker");
        if p.is_file() {
            return p;
        }
    }
    panic!(
        "scootie-broker binary not found; repro: cargo build -p scootie-bus --bin scootie-broker"
    );
}

struct Broker {
    child: Child,
    socket: PathBuf,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_broker(tag: &str) -> Broker {
    let dir = std::env::temp_dir().join(format!("scootie-modem-gps-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    std::fs::write(&settings, "[scooter]\n").unwrap();
    let child = Command::new(broker_binary())
        .arg("--socket")
        .arg(&socket)
        .arg("--settings-file")
        .arg(&settings)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning scootie-broker");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "broker never bound {}",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Broker { child, socket }
}

fn bus_connect(socket: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Client::connect(socket) {
            Ok(c) => return c,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "connect {}: {e}",
                    socket.display()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn hash_field(bus: &mut Client, key: &str) -> Val {
    bus.state_get(StateKey::Gps)
        .unwrap()
        .remove(key)
        .unwrap_or(Val::Absent)
}

#[test]
fn publish_writes_the_gps_hash_and_the_tpv_snapshot() {
    let broker = start_broker("publish");
    let mut bus = bus_connect(&broker.socket);
    let mut subscriber = bus_connect(&broker.socket);
    subscriber.topic_subscribe("gps:tpv", 0).unwrap();

    let mut gpsd = FakeGpsd::with(vec![
        Report::Sky(Sky {
            hdop: 0.9,
            vdop: 1.4,
            pdop: 1.7,
            satellites: vec![
                Satellite {
                    used: true,
                    ss: 30.0,
                },
                Satellite {
                    used: false,
                    ss: 40.0,
                },
            ],
        }),
        Report::Tpv(tpv(3)),
    ]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(g.publish(&mut bus));

    let hash = bus.state_get(StateKey::Gps).unwrap();
    assert_eq!(hash.len(), 20, "every contract field is present");
    assert_eq!(hash["state"], Val::Text("fix-established".into()));
    assert_eq!(hash["fix"], Val::Text("3d".into()));
    assert_eq!(hash["active"], Val::Bool(true));
    assert_eq!(hash["connected"], Val::Bool(true));
    assert_eq!(hash["snr"], Val::Float(30.0));
    assert_eq!(hash["hdop"], Val::Float(0.9));
    assert_eq!(hash["vdop"], Val::Float(1.4));
    assert_eq!(hash["pdop"], Val::Float(1.7));
    assert_eq!(hash["eph"], Val::Float(4.2));
    assert_eq!(hash["eps"], Val::Float(0.3));
    assert_eq!(hash["ept"], Val::Float(0.005));
    assert_eq!(hash["satellites-used"], Val::Int(1));
    assert_eq!(hash["satellites-visible"], Val::Int(2));
    assert_eq!(hash["latitude"], Val::Text("52.500000".into()));
    assert_eq!(hash["longitude"], Val::Text("13.400000".into()));
    assert_eq!(hash["altitude"], Val::Text("34.500000".into()));
    assert_eq!(hash["speed"], Val::Text("10.800000".into()), "m/s → km/h");
    assert_eq!(hash["course"], Val::Text("90.000000".into()));
    assert_eq!(hash["timestamp"], Val::Text(FIX_TIME.into()));
    assert_eq!(
        hash["updated"],
        Val::Text("2027-01-15T08:00:02.000Z".into())
    );

    let entry = match subscriber.next_notification().unwrap() {
        Notification::TopicEntry { topic, payload, .. } => {
            assert_eq!(topic, "gps:tpv");
            payload
        }
        other => panic!("unexpected notification {other:?}"),
    };
    let json: serde_json::Value = serde_json::from_slice(&entry).unwrap();
    assert_eq!(json["state"], "fix-established");
    assert_eq!(json["speed"], "10.800000");
    assert_eq!(json["active"], true);
    assert_eq!(json["satellites-used"], 1);
    assert_eq!(json.as_object().unwrap().len(), 20);
}

#[test]
fn publish_uses_the_wall_clock_for_updated() {
    let broker = start_broker("wall-clock-updated");
    let mut bus = bus_connect(&broker.socket);
    let mut g = GpsService::new(Config::default());
    let mut gpsd = FakeGpsd::new();
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    g.set_wall_now_ms((NOW + 3_000) as i64);
    g.publish(&mut bus);
    assert_eq!(
        hash_field(&mut bus, "updated"),
        Val::Text("2027-01-15T08:00:03.000Z".into())
    );
}

#[test]
fn a_successful_gps_settime_publishes_the_clock_sync() {
    let broker = start_broker("clock-sync");
    let mut bus = bus_connect(&broker.socket);
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    g.publish(&mut bus);

    let hash = bus.state_get(StateKey::Clock).unwrap();
    assert_eq!(hash["source"], Val::Text("gps".into()));
    assert_eq!(
        hash["synced-at"],
        Val::Text("2026-04-10T12:00:00Z".into()),
        "the accepted fix time, second-precision RFC3339"
    );
    assert_eq!(
        hash["updated"],
        Val::Text("2027-01-15T08:00:02Z".into()),
        "the tick that set the clock"
    );

    // A later tick that does not set the clock writes nothing.
    let (_, generations) = bus.state_get_gen(StateKey::Clock).unwrap();
    g.publish(&mut bus);
    let (_, again) = bus.state_get_gen(StateKey::Clock).unwrap();
    assert_eq!(generations, again);
}

#[test]
fn events_that_do_not_set_the_clock_write_no_clock_hash() {
    // Nothing to set: no fix.
    let broker = start_broker("clock-none");
    let mut bus = bus_connect(&broker.socket);
    let mut g = GpsService::new(Config::default());
    let mut gpsd = FakeGpsd::new();
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    g.publish(&mut bus);
    assert!(!bus
        .state_get(StateKey::Clock)
        .unwrap()
        .contains_key("source"));

    // A fix whose settime fails is not a GPS-confirmed clock set.
    let broker = start_broker("clock-failed");
    let mut bus = bus_connect(&broker.socket);
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let mut clock = FakeClock {
        fail: true,
        ..FakeClock::default()
    };
    let mut restarter = FakeRestarter {
        restarts: 0,
        fail: false,
    };
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    assert!(!g.is_active());
    g.publish(&mut bus);
    assert!(!bus
        .state_get(StateKey::Clock)
        .unwrap()
        .contains_key("source"));
}

#[test]
fn publish_without_a_fix_zeroes_the_fix_errors() {
    let broker = start_broker("no-fix");
    let mut bus = bus_connect(&broker.socket);
    let mut g = GpsService::new(Config::default());
    let mut gpsd = FakeGpsd::new();
    let (mut at, mut clock, mut restarter) = (
        FakeAt::new(),
        FakeClock::default(),
        FakeRestarter {
            restarts: 0,
            fail: false,
        },
    );
    g.tick(NOW, &mut gpsd, &mut at, &mut clock, &mut restarter);
    g.publish(&mut bus);

    let hash = bus.state_get(StateKey::Gps).unwrap();
    assert_eq!(hash["state"], Val::Text("off".into()));
    assert_eq!(hash["fix"], Val::Text("none".into()));
    assert_eq!(hash["active"], Val::Bool(false));
    assert_eq!(hash["connected"], Val::Bool(false));
    assert_eq!(hash["eph"], Val::Float(0.0));
    assert_eq!(hash["latitude"], Val::Text("0.000000".into()));
    assert_eq!(hash["timestamp"], Val::Text(String::new()));
    assert_eq!(
        hash["updated"],
        Val::Text("2027-01-15T08:00:00.000Z".into())
    );

    // Searching after a lost fix keeps the last known position but zeroes
    // the fix-specific error estimates.
    let mut gpsd = FakeGpsd::with(vec![Report::Tpv(tpv(3))]);
    let mut g = connected(&mut gpsd, &mut at, &mut clock, &mut restarter);
    gpsd.batches.push_back(Ok(vec![Report::Tpv(tpv(1))]));
    g.tick(NOW + 3_000, &mut gpsd, &mut at, &mut clock, &mut restarter);
    g.publish(&mut bus);
    assert_eq!(hash_field(&mut bus, "state"), Val::Text("searching".into()));
    assert_eq!(hash_field(&mut bus, "eph"), Val::Float(0.0));
    assert_eq!(
        hash_field(&mut bus, "latitude"),
        Val::Text("52.500000".into())
    );
    assert_eq!(hash_field(&mut bus, "connected"), Val::Bool(true));
}

#[test]
fn s6_restarter_reports_success_and_failure() {
    let mut ok = S6Restarter {
        program: "/bin/true".into(),
        args: Vec::new(),
    };
    assert!(ok.restart_gpsd().is_ok());

    let mut missing = S6Restarter {
        program: "/nonexistent/s6-svc".into(),
        args: Vec::new(),
    };
    assert!(missing
        .restart_gpsd()
        .unwrap_err()
        .to_string()
        .contains("spawn"));

    let mut failing = S6Restarter {
        program: "/bin/false".into(),
        args: Vec::new(),
    };
    assert!(failing.restart_gpsd().is_err());
    assert_eq!(S6Restarter::default().program, "s6-svc");
}

#[test]
fn gps_handle_is_the_typed_registry_key() {
    assert_eq!(StateKey::Gps, StateKey::Gps);
}
