//! Background bus reader and service/backlight/routing worker loops.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use scootie_bus::client::{Client, Inbound};
use scootie_bus::{BusError, DisconnectPolicy, MirroredClient};

use crate::backlight::{Service as Backlight, ServiceConfig as BacklightConfig};
use crate::bus::start_mirror;
use crate::geocoder::Geocoder;
use crate::routing::{LatLng, NavState, RoutingInput, RoutingWorker, DEFAULT_VALHALLA_URL};
use crate::viewmodel::Blinker;
use crate::{Display, DisplayError, Phase, Screen, Service};

use super::snapshot::{UiBridge, UiSnapshot};
use super::{ms_since_exec, resolve_geocoder_path, SIGTERM};

const RECONNECT_START: Duration = Duration::from_millis(200);
const RECONNECT_MAX: Duration = Duration::from_secs(5);

/// Events delivered to the background bus worker.
pub(super) enum WorkerEvent {
    Inbound(u64, Inbound),
    StateChanged,
    RoutingUpdated(NavState),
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

/// Persistent reader thread subscribed to `buttons` (and desktop `simulator:view`).
pub(super) fn reader_loop(socket: PathBuf, tx: mpsc::Sender<WorkerEvent>, started: Instant) {
    let mut backoff = RECONNECT_START;
    let mut reader = loop {
        if SIGTERM.load(Ordering::SeqCst) {
            return;
        }
        match Client::connect(&socket) {
            Ok(c) => break c,
            Err(_) => {
                thread::sleep(backoff);
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    };
    let _ = reader.topic_subscribe(crate::consts::TOPIC_BUTTONS, 0);
    #[cfg(feature = "desktop")]
    let _ = reader.topic_subscribe("simulator:view", 0);

    let mut generation = reader.generation();

    loop {
        if SIGTERM.load(Ordering::SeqCst) {
            return;
        }
        let message = reader.read();
        if (message.is_ok() || matches!(message, Err(BusError::Idle)))
            && reader.generation() != generation
        {
            generation = reader.generation();
            if tx.send(WorkerEvent::StateChanged).is_err() {
                return;
            }
        }
        match message {
            Ok(m) => {
                if tx
                    .send(WorkerEvent::Inbound(
                        started.elapsed().as_millis() as u64,
                        m,
                    ))
                    .is_err()
                {
                    return;
                }
            }
            Err(BusError::Idle) => {}
            Err(_) => thread::sleep(RECONNECT_START),
        }
    }
}

/// Background bus & backlight worker: owns all blocking bus RPCs and sysfs I/O
/// so the Slint event loop never stalls.
#[allow(clippy::too_many_arguments)]
pub(super) fn bus_worker_loop(
    socket: PathBuf,
    backlight_cfg: BacklightConfig,
    rx: mpsc::Receiver<WorkerEvent>,
    tx_worker: mpsc::Sender<WorkerEvent>,
    started: Instant,
    indicator_state: Arc<Mutex<(Blinker, Screen)>>,
    bridge: UiBridge,
) {
    let mut backlight = Backlight::new(backlight_cfg);
    backlight.start_sensor_sampler();

    let valhalla_url =
        std::env::var("SCOOTIE_VALHALLA_URL").unwrap_or_else(|_| DEFAULT_VALHALLA_URL.into());
    let tx_routing = tx_worker.clone();
    let router = RoutingWorker::start(valhalla_url, move |nav| {
        let _ = tx_routing.send(WorkerEvent::RoutingUpdated(nav));
    });

    let mut backoff = RECONNECT_START;
    let client = loop {
        if SIGTERM.load(Ordering::SeqCst) {
            backlight.stop();
            return;
        }
        match Client::connect(&socket) {
            Ok(c) => break c,
            Err(e) => {
                eprintln!("scootie-ui: bus connect {}: {e}", socket.display());
                thread::sleep(backoff);
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    };

    let mirror_stop = Arc::new(AtomicBool::new(false));
    let state_wake_pending = Arc::new(AtomicBool::new(false));
    let wake_tx = tx_worker.clone();
    let wake_flag = Arc::clone(&state_wake_pending);
    let mirror = Arc::new(start_mirror(
        socket.clone(),
        Arc::clone(&mirror_stop),
        Some(Arc::new(move || {
            if !wake_flag.swap(true, Ordering::AcqRel) {
                let _ = wake_tx.send(WorkerEvent::StateChanged);
            }
        })),
    ));
    // Wait briefly for the initial StateMirror seed so the first pump already
    // sees all 20 watched keys and 3 fault sets without polling the broker.
    mirror.wait_change(0, Duration::from_millis(500));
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
    let mut next_pump_at = Instant::now();
    let mut next_bl_at = Instant::now();
    let mut first_tick_logged = false;

    loop {
        let now_inst = Instant::now();
        let next_wakeup = next_pump_at.min(next_bl_at);
        let timeout = next_wakeup.saturating_duration_since(now_inst);

        let mut dirty = false;
        let mut state_changed = false;

        let handle_event = |event: WorkerEvent,
                            svc: &mut Service,
                            bus: &mut MirroredClient,
                            dev: &mut WorkerDisplay,
                            nav_state: &mut NavState,
                            dirty: &mut bool,
                            state_changed: &mut bool| match event {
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
        };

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
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                backlight.stop();
                bus.stop();
                return;
            }
        }

        let now_inst = Instant::now();
        if SIGTERM.load(Ordering::SeqCst) {
            backlight.stop();
            bus.stop();
            if svc.phase() != Phase::ShuttingDown {
                let _ = svc.shutdown(&mut dev);
            }
            *indicator_state.lock() = (svc.cluster().vehicle.blinker, svc.screen());
            bridge.publish(UiSnapshot::from_service(&svc, nav_state.clone(), true));
            return;
        }

        // Backlight cadence (50 ms while active, 500 ms when panel disabled).
        if now_inst >= next_bl_at {
            backlight.tick(&mut bus);
            let now_ms = started.elapsed().as_millis() as u64;
            let step_ms = if backlight.next_deadline(now_ms).is_some() {
                backlight.poll_ms()
            } else {
                500
            };
            next_bl_at = now_inst + Duration::from_millis(step_ms);
        }

        // Push-driven state sync (immediate on StateMirror wake) OR periodic
        // 200 ms service pump (for timers/countdowns). Drain any queued
        // button/inbound events first so `advance_to(now_ms)` cannot fire a
        // spurious LongTap or push gesture timestamps forward past an
        // already-delivered release edge.
        let due_periodic = now_inst >= next_pump_at;
        if state_changed || due_periodic {
            while let Ok(more) = rx.try_recv() {
                handle_event(
                    more,
                    &mut svc,
                    &mut bus,
                    &mut dev,
                    &mut nav_state,
                    &mut dirty,
                    &mut state_changed,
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
            if due_periodic {
                next_pump_at = now_inst + Duration::from_millis(200);
            }
            dirty = true;
        }

        if dirty {
            *indicator_state.lock() = (svc.cluster().vehicle.blinker, svc.screen());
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
            bridge.publish(UiSnapshot::from_service(&svc, nav_state.clone(), false));
        }
    }
}
