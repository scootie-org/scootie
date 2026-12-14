use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::device::PlatformError;

/// The only platform call a scheduled dispatch makes is the marker write;
/// any other call is a regression and panics loudly.
#[derive(Default)]
struct RecordingDevice {
    calls: Vec<String>,
    marker_fails: bool,
}

impl PmDevice for RecordingDevice {
    fn power(&mut self, _cmd: PowerCmd) -> Result<Option<String>, PlatformError> {
        unreachable!("a scheduled dispatch must not issue a power call")
    }
    fn set_governor(&mut self, _governor: &str) -> Result<(), PlatformError> {
        unreachable!("a scheduled dispatch must not set a governor")
    }
    fn enable_wakeup(&mut self, _tty: &str) -> Result<(), PlatformError> {
        unreachable!("a scheduled dispatch must not touch a wakeup line")
    }
    fn write_marker(&mut self, path: &str) -> Result<(), PlatformError> {
        self.calls.push(format!("write_marker:{path}"));
        if self.marker_fails {
            return Err(PlatformError::Io("no /data".into()));
        }
        Ok(())
    }
    fn take_marker(&mut self, _path: &str) -> Result<bool, PlatformError> {
        unreachable!("taking the marker is a startup action, not a dispatch")
    }
}

fn queued_hibernate(svc: &Service) -> Option<&Payload> {
    svc.queue
        .iter()
        .find(|e| e.id == EV_POWER_HIBERNATE_FOR)
        .map(|e| &e.payload)
}

/// 2026-01-01T21:00:00Z: the 22:00 occurrence is one hour ahead.
fn base_ms() -> i64 {
    1_767_225_600_000 + 21 * 3_600_000
}

fn scheduled(svc: &mut Service, base: i64) {
    svc.sched = Scheduler::new_in(svc.cfg.wake_timer_max_seconds, crate::cron::TimeZone::Utc);
    svc.set_wall(base);
    svc.sched.start(base, 0);
    svc.sched.set_cron("0 22 * * *", base);
    svc.sched.set_duration_ms(8 * 3_600_000);
    svc.sched.set_enabled(true, base);
    svc.sched.on_vehicle_state("stand-by", base);
}

#[test]
fn catch_up_dispatch_requires_an_established_guard() {
    let base = base_ms();

    // A readable CLOCK_BOOTTIME anchors the guard valid; only then does the
    // accepted evidence dispatch the occurrence missed before the latch.
    let mut svc = Service::new(ServiceConfig::default());
    scheduled(&mut svc, base);
    svc.now_ms = 3_600_000;
    svc.wall_ms = base + 3_600_000;
    svc.set_clock_sources(ClockSources::injected(
        PathBuf::from("/"),
        || Some(3_600_000),
        || None,
    ));
    assert_eq!(svc.accept_time_sync(true), Some(28_800));
    assert!(svc.clock_sync.time_synced);

    // Without the probe the evidence is accepted but the guard stays
    // unanchored: no catch-up is ever dispatched.
    let mut svc = Service::new(ServiceConfig::default());
    scheduled(&mut svc, base);
    svc.now_ms = 3_600_000;
    svc.wall_ms = base + 3_600_000;
    svc.set_clock_sources(ClockSources::injected(PathBuf::from("/"), || None, || None));
    assert_eq!(svc.accept_time_sync(true), None);
    assert!(svc.clock_sync.time_synced);
}

/// The shipped binary seeds the wall from `CLOCK_REALTIME` before `start`;
/// the service alone starts at wall 0 and only adds monotonic deltas. With
/// no seed the plausibility floor never passes, so the time-sync latch and
/// the clock guard never open and no scheduled hibernation can fire.
#[test]
fn real_wall_seed_opens_the_gate_while_wall_zero_stays_shut() {
    let base = base_ms();
    // A fixed epoch floor (2025-12-31T21:00:00Z): no host /etc is read.
    let floor = base - 86_400_000;
    let cfg = ServiceConfig {
        clock_floor_ms: Some(floor),
        ..ServiceConfig::default()
    };

    // Seeded with a real wall reading: evidence is accepted, the guard is
    // anchored on the matching boot probe and the occurrence missed before
    // the latch is dispatched as a catch-up.
    let mut svc = Service::new(cfg.clone());
    svc.load_clock_floor();
    assert_eq!(svc.clock_sync.floor, Some(floor));
    scheduled(&mut svc, base);
    svc.now_ms = 3_600_000;
    svc.set_wall(base + 3_600_000);
    svc.set_clock_sources(ClockSources::injected(
        PathBuf::from("/"),
        || Some(3_600_000),
        || None,
    ));
    assert_eq!(svc.accept_time_sync(true), Some(28_800));
    assert!(
        svc.clock_sync.time_synced,
        "a real wall seed must open the latch"
    );

    // Wall 0, monotonically advanced by uptime: below the floor forever.
    let mut svc = Service::new(cfg);
    svc.load_clock_floor();
    scheduled(&mut svc, 0);
    svc.now_ms = 3_600_000;
    svc.wall_ms = 3_600_000; // what `advance_to` accumulates from wall 0
    svc.set_clock_sources(ClockSources::injected(
        PathBuf::from("/"),
        || Some(3_600_000),
        || None,
    ));
    assert_eq!(svc.accept_time_sync(true), None);
    assert!(
        !svc.clock_sync.time_synced,
        "uptime must never pass the build floor"
    );
    // The scheduler gate stays shut as well.
    assert_eq!(svc.sched.tick(svc.wall_ms, svc.now_ms), None);

    // Without an override the floor comes from the clock root; a root with
    // No build stamp or saved synthetic clock yields `None` (check disabled).
    let mut svc = Service::new(ServiceConfig {
        clock_root: PathBuf::from("/nonexistent"),
        ..ServiceConfig::default()
    });
    svc.load_clock_floor();
    assert_eq!(svc.clock_sync.floor, None);
}

#[test]
fn ntp_probe_is_cached_between_polls() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mut svc = Service::new(ServiceConfig::default());
    svc.set_clock_sources(ClockSources::injected(
        PathBuf::from("/"),
        || Some(0),
        move || {
            counter.fetch_add(1, Ordering::SeqCst);
            None
        },
    ));
    svc.now_ms = 1_000;
    assert!(!svc.ntp_evidence(1_000));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!svc.ntp_evidence(2_000));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "chronyc re-run inside the poll interval"
    );
    assert!(!svc.ntp_evidence(31_000));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn gps_evidence_skips_the_ntp_probe() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mut svc = Service::new(ServiceConfig::default());
    svc.set_wall(base_ms());
    svc.now_ms = 5_000;
    svc.set_clock_sources(ClockSources::injected(
        PathBuf::from("/"),
        || Some(5_000),
        move || {
            counter.fetch_add(1, Ordering::SeqCst);
            None
        },
    ));
    // Accepted evidence is `true`; the scheduler has no schedule installed,
    // so no catch-up seconds exist.
    assert_eq!(svc.accept_time_sync(true), None);
    assert!(svc.clock_sync.time_synced);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "GPS evidence must not exec chronyc"
    );
    // The probe itself is functional; it was simply not consulted.
    assert!(!svc.ntp_evidence(0));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// Every scheduled dispatch writes the persistent marker **before** the
/// power event, so a boot after the poweroff suppresses the first window.
#[test]
fn scheduled_fire_writes_marker_before_hibernate() {
    let mut svc = Service::new(ServiceConfig::default());
    let mut dev = RecordingDevice::default();

    svc.dispatch_scheduled_hibernate(28_800, &mut dev);

    assert_eq!(
        dev.calls,
        vec![format!("write_marker:{SCHEDULED_MARKER}")],
        "the marker must be written before anything else"
    );
    assert_eq!(
        svc.queue.len(),
        1,
        "exactly one hibernate event: {:?}",
        svc.queue
    );
    assert_eq!(
        queued_hibernate(&svc),
        Some(&Payload::Power {
            target: T_HIBERNATE_FOR.to_string(),
            explicit: false,
            wake_seconds: 28_800,
        })
    );
}

/// A marker write failure is logged and the fire still proceeds.
#[test]
fn marker_write_failure_still_dispatches() {
    let mut svc = Service::new(ServiceConfig::default());
    let mut dev = RecordingDevice {
        marker_fails: true,
        ..RecordingDevice::default()
    };

    svc.dispatch_scheduled_hibernate(3_600, &mut dev);

    let journal = svc.journal();
    assert!(
        journal
            .iter()
            .any(|l| l.starts_with("scheduled-hibernate marker: ")),
        "marker failure not logged: {journal:?}"
    );
    assert_eq!(
        queued_hibernate(&svc),
        Some(&Payload::Power {
            target: T_HIBERNATE_FOR.to_string(),
            explicit: false,
            wake_seconds: 3_600,
        })
    );
}

/// The vehicle-state site (`Scheduler::on_vehicle_state`) is a scheduled
/// dispatch and must write the marker too.
#[test]
fn vehicle_state_dispatch_writes_marker() {
    let base = base_ms();
    let mut svc = Service::new(ServiceConfig::default());
    scheduled(&mut svc, base);
    svc.sched.set_time_synced(true, base, 0);
    svc.sched.set_clock_valid(true);
    // Parked at 22:00: the fire defers to the 06:00 wake-by target.
    assert_eq!(svc.sched.on_vehicle_state("parked", base), None);
    svc.wall_ms = base + 3_600_000;
    svc.now_ms = 60_000;
    assert_eq!(svc.sched.tick(svc.wall_ms, svc.now_ms), None);
    assert!(svc.sched.pending_wake().is_some());

    let mut dev = RecordingDevice::default();
    svc.on_vehicle_input("stand-by", &mut dev);

    assert_eq!(
        dev.calls,
        vec![format!("write_marker:{SCHEDULED_MARKER}")],
        "the stand-by dispatch did not write the marker"
    );
    assert_eq!(
        queued_hibernate(&svc),
        Some(&Payload::Power {
            target: T_HIBERNATE_FOR.to_string(),
            explicit: false,
            wake_seconds: 28_800,
        }),
        "the preserved wake-by dispatch was not enqueued: {:?}",
        svc.queue
    );
}

/// The failure handler publishes the payload's error verbatim, so the
/// preparation timeout and vehicle rejection stay two distinct observables.
/// Only an empty payload error falls back to the default rejection reason.
#[test]
fn prep_failure_reason_keeps_the_payload_error() {
    assert_eq!(
        prep_failure_reason(PREP_TIMEOUT_REASON),
        "vehicle preparation timed out"
    );
    assert_eq!(
        prep_failure_reason(PREP_REJECTED_REASON),
        "vehicle rejected hibernation preparation"
    );
    assert_ne!(
        prep_failure_reason(PREP_TIMEOUT_REASON),
        prep_failure_reason(PREP_REJECTED_REASON),
        "the timeout and rejection reasons must not collapse into one string"
    );
    assert_eq!(
        prep_failure_reason(""),
        "vehicle rejected hibernation preparation",
        "an empty payload error must fall back to the default rejection reason"
    );
    assert_eq!(prep_failure_reason("vehicle says no"), "vehicle says no");
}
