//! Background bus reader and zero-wakeup deadline-driven service/backlight/routing worker.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use scootie_bus::client::{Client, Inbound};
use scootie_bus::{DisconnectPolicy, MirroredClient, StopHandle};

use crate::backlight::{Service as Backlight, ServiceConfig as BacklightConfig};
use crate::bus::start_mirror;
use crate::geocoder::Geocoder;
use crate::routing::{LatLng, NavState, RoutingInput, RoutingWorker, DEFAULT_VALHALLA_URL};
use crate::{Display, DisplayError, Phase, Screen, Service};

use super::snapshot::{UiBridge, UiSnapshot};
use super::{local_hhmm, ms_since_exec, resolve_geocoder_path, wall_time_ms, SIGTERM};

const RECONNECT_START: Duration = Duration::from_millis(200);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
const SONAR_PERIOD_MS: u64 = 200;
const MINUTE_MS: u64 = 60_000;
const CLOCK_SLACK_MS: u64 = 20;
#[cfg(feature = "map")]
const MAP_PREWARM_WAKE_DELAY: Duration = Duration::from_millis(1550);

/// Events delivered to the background bus worker.
pub(super) enum WorkerEvent {
    Inbound(u64, Inbound),
    StateChanged,
    RoutingUpdated(NavState),
    BacklightSample,
    #[cfg(feature = "map")]
    MapReady,
    Shutdown,
}

/// Pure display sink owned by the background bus worker.
pub(super) struct WorkerDisplay;

impl Display for WorkerDisplay {
    fn first_frame(&mut self) -> Result<(), DisplayError> {
        Ok(())
    }
    fn blackout(&mut self) -> Result<(), DisplayError> {
        Ok(())
    }
    fn backlight(&mut self, _on: bool) -> Result<(), DisplayError> {
        Ok(())
    }
}

/// Exact next-wakeup schedule computed from service timers, countdowns,
/// backlight state, map prewarm/sonar, and the wall-clock minute boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WakePlan {
    pub(super) at: Instant,
    pub(super) service_due_at: Option<Instant>,
    pub(super) backlight_due_at: Option<Instant>,
    pub(super) prewarm_due_at: Option<Instant>,
    pub(super) minute_due_at: Instant,
}

/// Milliseconds until the next local-clock minute rollover (with small slack so
/// `localtime_r` is guaranteed to return the new minute when the timer fires).
pub(super) fn next_minute_delay_ms(wall_ms: u64) -> u64 {
    MINUTE_MS - (wall_ms % MINUTE_MS) + CLOCK_SLACK_MS
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_next_wakeup(
    started: Instant,
    now_inst: Instant,
    now_ms: u64,
    wall_ms: u64,
    svc: &Service,
    backlight_deadline_ms: Option<u64>,
    prewarm_at: Option<Instant>,
    map_ready: bool,
) -> WakePlan {
    let mut service_due_at: Option<Instant> = None;
    let mut push_svc = |t: Instant| {
        service_due_at = Some(match service_due_at {
            Some(cur) => cur.min(t),
            None => t,
        });
    };

    if let Some(d) = svc.next_deadline() {
        push_svc(started + Duration::from_millis(d));
    }
    if let Some(d) = svc.gps_stale_deadline() {
        push_svc(started + Duration::from_millis(d));
    }
    if let Some(d) = svc.countdown_deadline_ms() {
        push_svc(started + Duration::from_millis(d));
    }
    if let Some(delay_ms) = svc.auto_lock_next_wakeup_ms(wall_ms) {
        push_svc(now_inst + Duration::from_millis(delay_ms));
    }
    if svc.screen() == Screen::Map && !svc.gps_recent_fix() && !svc.route_overview() && map_ready {
        let rem = SONAR_PERIOD_MS - (now_ms % SONAR_PERIOD_MS);
        push_svc(now_inst + Duration::from_millis(rem));
    }

    let backlight_due_at = backlight_deadline_ms.map(|d| started + Duration::from_millis(d));
    let minute_due_at = now_inst + Duration::from_millis(next_minute_delay_ms(wall_ms));

    let mut at = minute_due_at;
    if let Some(t) = service_due_at {
        at = at.min(t);
    }
    if let Some(t) = backlight_due_at {
        at = at.min(t);
    }
    if let Some(t) = prewarm_at {
        at = at.min(t);
    }

    WakePlan {
        at,
        service_due_at,
        backlight_due_at,
        prewarm_due_at: prewarm_at,
        minute_due_at,
    }
}

fn shutdown_requested(stop: &StopHandle) -> bool {
    SIGTERM.load(Ordering::SeqCst) || stop.is_stopped()
}

/// Persistent zero-wakeup reader thread subscribed to `buttons` (and desktop
/// `simulator:view`), waking immediately from `poll(-1)` on broker frames or
/// `StopHandle` / `SIGTERM`.
pub(super) fn reader_loop(
    socket: PathBuf,
    tx: mpsc::Sender<WorkerEvent>,
    started: Instant,
    stop: StopHandle,
) {
    let mut connected_once = false;
    let mut backoff = RECONNECT_START;

    while !shutdown_requested(&stop) {
        let mut reader = match Client::connect(&socket) {
            Ok(c) => {
                backoff = RECONNECT_START;
                c
            }
            Err(_) => {
                if stop.wait_timeout(backoff) || shutdown_requested(&stop) {
                    break;
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
                continue;
            }
        };

        if reader
            .topic_subscribe(crate::consts::TOPIC_BUTTONS, 0)
            .is_err()
        {
            if stop.wait_timeout(RECONNECT_START) || shutdown_requested(&stop) {
                break;
            }
            continue;
        }
        #[cfg(feature = "desktop")]
        let _ = reader.topic_subscribe("simulator:view", 0);

        if connected_once && tx.send(WorkerEvent::StateChanged).is_err() {
            return;
        }
        connected_once = true;

        while !shutdown_requested(&stop) {
            match reader.next_notification_interruptible(stop.raw_fd()) {
                Ok(Some(note)) => {
                    if tx
                        .send(WorkerEvent::Inbound(
                            started.elapsed().as_millis() as u64,
                            Inbound::Notification(note),
                        ))
                        .is_err()
                    {
                        return;
                    }
                }
                Ok(None) => {
                    let _ = tx.send(WorkerEvent::Shutdown);
                    return;
                }
                Err(_) => {
                    if stop.wait_timeout(RECONNECT_START) || shutdown_requested(&stop) {
                        let _ = tx.send(WorkerEvent::Shutdown);
                        return;
                    }
                    break;
                }
            }
        }
    }
    let _ = tx.send(WorkerEvent::Shutdown);
}

/// Background bus & backlight worker: owns all blocking bus RPCs and sysfs I/O
/// so the Slint event loop never stalls, sleeping until the next exact deadline
/// or bus event.
#[allow(clippy::too_many_arguments)]
pub(super) fn bus_worker_loop(
    socket: PathBuf,
    backlight_cfg: BacklightConfig,
    rx: mpsc::Receiver<WorkerEvent>,
    tx_worker: mpsc::Sender<WorkerEvent>,
    started: Instant,
    stop: StopHandle,
    map_ready: Arc<AtomicBool>,
    bridge: UiBridge,
) {
    let mut backlight = Backlight::new(backlight_cfg);
    let bl_tx = tx_worker.clone();
    backlight.start_sensor_sampler_with_wake(Some(Arc::new(move || {
        let _ = bl_tx.send(WorkerEvent::BacklightSample);
    })));

    let valhalla_url =
        std::env::var("SCOOTIE_VALHALLA_URL").unwrap_or_else(|_| DEFAULT_VALHALLA_URL.into());
    let tx_routing = tx_worker.clone();
    let router = RoutingWorker::start(valhalla_url, move |nav| {
        let _ = tx_routing.send(WorkerEvent::RoutingUpdated(nav));
    });

    let mut backoff = RECONNECT_START;
    let client = loop {
        if shutdown_requested(&stop) {
            backlight.stop();
            return;
        }
        match Client::connect(&socket) {
            Ok(c) => break c,
            Err(e) => {
                eprintln!("scootie-ui: bus connect {}: {e}", socket.display());
                if stop.wait_timeout(backoff) || shutdown_requested(&stop) {
                    backlight.stop();
                    return;
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    };

    let state_wake_pending = Arc::new(AtomicBool::new(false));
    let wake_tx = tx_worker.clone();
    let wake_flag = Arc::clone(&state_wake_pending);
    let mirror = Arc::new(start_mirror(
        socket.clone(),
        stop.clone(),
        Some(Arc::new(move || {
            if !wake_flag.swap(true, Ordering::AcqRel) {
                let _ = wake_tx.send(WorkerEvent::StateChanged);
            }
        })),
    ));
    // Wait for the initial StateMirror seed so the first pump immediately sees
    // all 20 watched keys and 3 fault sets without missed pre-startup state.
    mirror.wait_connected(Duration::from_secs(2));
    let mut bus = MirroredClient::from_parts(client, mirror, DisconnectPolicy::ServeCached);

    let mut svc = Service::new();
    let gc_path = resolve_geocoder_path();
    match Geocoder::open(&gc_path) {
        Ok(gc) => {
            eprintln!(
                "scootie-ui: loaded geocoder {} ({} places, {} streets, {} addresses)",
                gc_path.display(),
                gc.place_count(),
                gc.street_count(),
                gc.address_count()
            );
            svc.set_geocoder(Some(Arc::new(gc)));
        }
        Err(e) => {
            eprintln!(
                "scootie-ui: geocoder {} unavailable ({e}); address search disabled",
                gc_path.display()
            );
            svc.set_geocoder(None);
        }
    }
    let mut dev = WorkerDisplay;
    if let Err(e) = svc.start(&mut bus, &mut dev, started.elapsed().as_millis() as u64) {
        eprintln!("scootie-ui: start: {e}");
    }

    let mut nav_state = router.latest();
    let mut last_routing_input: Option<RoutingInput> = None;
    let mut last_published: Option<UiSnapshot> = None;
    let mut first_tick_logged = false;
    let mut prewarm_at: Option<Instant> = None;
    #[cfg(feature = "map")]
    let mut prewarm_armed = false;

    loop {
        let now_inst = Instant::now();
        let now_ms = started.elapsed().as_millis() as u64;
        let plan = if !first_tick_logged {
            WakePlan {
                at: now_inst,
                service_due_at: Some(now_inst),
                backlight_due_at: Some(now_inst),
                prewarm_due_at: None,
                minute_due_at: now_inst + Duration::from_secs(60),
            }
        } else {
            plan_next_wakeup(
                started,
                now_inst,
                now_ms,
                wall_time_ms(),
                &svc,
                backlight.next_deadline(now_ms),
                prewarm_at,
                map_ready.load(Ordering::Acquire),
            )
        };
        let timeout = plan.at.saturating_duration_since(now_inst);

        let mut dirty = false;
        let mut state_changed = false;
        let mut backlight_sample = false;
        let mut got_shutdown = false;

        let handle_event = |event: WorkerEvent,
                            svc: &mut Service,
                            bus: &mut MirroredClient,
                            dev: &mut WorkerDisplay,
                            nav_state: &mut NavState,
                            dirty: &mut bool,
                            state_changed: &mut bool,
                            backlight_sample: &mut bool,
                            got_shutdown: &mut bool| match event {
            WorkerEvent::Inbound(at, msg) => {
                if let Err(e) = svc.handle_inbound_at(at, bus, dev, msg) {
                    eprintln!("scootie-ui: inbound: {e}");
                }
                *dirty = true;
            }
            WorkerEvent::StateChanged => {
                *state_changed = true;
            }
            WorkerEvent::RoutingUpdated(nav) => {
                *nav_state = nav;
                *dirty = true;
            }
            WorkerEvent::BacklightSample => {
                *backlight_sample = true;
            }
            #[cfg(feature = "map")]
            WorkerEvent::MapReady => {}
            WorkerEvent::Shutdown => {
                *got_shutdown = true;
            }
        };

        if !timeout.is_zero() {
            match rx.recv_timeout(timeout) {
                Ok(ev) => {
                    handle_event(
                        ev,
                        &mut svc,
                        &mut bus,
                        &mut dev,
                        &mut nav_state,
                        &mut dirty,
                        &mut state_changed,
                        &mut backlight_sample,
                        &mut got_shutdown,
                    );
                    while let Ok(more) = rx.try_recv() {
                        handle_event(
                            more,
                            &mut svc,
                            &mut bus,
                            &mut dev,
                            &mut nav_state,
                            &mut dirty,
                            &mut state_changed,
                            &mut backlight_sample,
                            &mut got_shutdown,
                        );
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    stop.stop();
                    backlight.stop();
                    bus.stop();
                    return;
                }
            }
        } else {
            while let Ok(more) = rx.try_recv() {
                handle_event(
                    more,
                    &mut svc,
                    &mut bus,
                    &mut dev,
                    &mut nav_state,
                    &mut dirty,
                    &mut state_changed,
                    &mut backlight_sample,
                    &mut got_shutdown,
                );
            }
        }

        let now_inst = Instant::now();
        if got_shutdown || shutdown_requested(&stop) {
            stop.stop();
            backlight.stop();
            bus.stop();
            if svc.phase() != Phase::ShuttingDown {
                let _ = svc.shutdown(&mut dev);
            }
            bridge.publish(UiSnapshot::from_service(
                &svc,
                nav_state.clone(),
                local_hhmm(),
                true,
            ));
            return;
        }

        let due_bl = plan.backlight_due_at.is_some_and(|t| now_inst >= t);
        if !first_tick_logged || state_changed || backlight_sample || due_bl {
            backlight.tick(&mut bus);
        }

        // Push-driven state sync (immediate on StateMirror wake) OR exact
        // service/countdown/sonar deadline expiry. Drain any queued button
        // edges first so `advance_to(now_ms)` cannot fire a spurious LongTap
        // past an already-delivered release edge.
        let due_svc = plan.service_due_at.is_some_and(|t| now_inst >= t);
        if !first_tick_logged || state_changed || due_svc {
            while let Ok(more) = rx.try_recv() {
                handle_event(
                    more,
                    &mut svc,
                    &mut bus,
                    &mut dev,
                    &mut nav_state,
                    &mut dirty,
                    &mut state_changed,
                    &mut backlight_sample,
                    &mut got_shutdown,
                );
            }
            state_wake_pending.store(false, Ordering::Release);
            if !first_tick_logged {
                first_tick_logged = true;
                eprintln!(
                    "scootie-ui: first pump tick after {} ms (since exec)",
                    ms_since_exec()
                );
            }
            let now_ms = started.elapsed().as_millis() as u64;
            if let Err(e) = svc.advance_to(now_ms, &mut bus, &mut dev) {
                eprintln!("scootie-ui: pump: {e}");
            }
            dirty = true;
        }

        if now_inst >= plan.minute_due_at {
            dirty = true;
        }

        let mut force_prewarm_publish = false;
        if plan.prewarm_due_at.is_some_and(|t| now_inst >= t) {
            prewarm_at = None;
            force_prewarm_publish = true;
            dirty = true;
        }

        if dirty {
            let c = svc.cluster();
            let routing_input = RoutingInput {
                destination: match (c.nav.active, c.nav.dest_lat, c.nav.dest_lon) {
                    (true, Some(lat), Some(lon)) => Some((
                        LatLng::new(lat, lon),
                        c.nav.dest_address.clone().unwrap_or_default(),
                    )),
                    _ => None,
                },
                position: match (c.gps.lat, c.gps.lon) {
                    (Some(lat), Some(lon)) => Some(LatLng::new(lat, lon)),
                    _ => None,
                },
                heading: c.gps.course,
                has_fix: svc.gps_recent_fix(),
            };
            if last_routing_input.as_ref() != Some(&routing_input) {
                last_routing_input = Some(routing_input.clone());
                router.submit(routing_input);
            }

            let snap = UiSnapshot::from_service(&svc, nav_state.clone(), local_hhmm(), false);
            if force_prewarm_publish || last_published.as_ref() != Some(&snap) {
                #[cfg(feature = "map")]
                if !prewarm_armed {
                    prewarm_armed = true;
                    prewarm_at = Some(now_inst + MAP_PREWARM_WAKE_DELAY);
                }
                last_published = Some(snap.clone());
                bridge.publish(snap);
            }
        }
    }
}
