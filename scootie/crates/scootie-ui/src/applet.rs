//! `scootie-ui` — the DBC dashboard binary.
//!
//! One process: the bus client, the dashboard service, the in-process backlight
//! controller, the Valhalla routing worker, the MapLibre worker, and the Slint
//! window. All blocking bus RPCs, backlight I/O, Valhalla HTTP queries, and map
//! rendering run off the Slint UI thread so the dashboard never stalls.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use scootie_bus::client::{Client, Inbound};
use scootie_bus::BusError;
use slint::{ModelRc, VecModel};

use crate::address_search::AddressView;
use crate::backlight::{Service as Backlight, ServiceConfig as BacklightConfig};
use crate::bus::{start_mirror, LiveBus};
use crate::geocoder::{Geocoder, DEFAULT_GEOCODER_BIN};
use crate::routing::{
    format_distance_m, format_duration_s, valhalla_tiles_present, LatLng, NavState, RoutingInput,
    RoutingWorker, DEFAULT_VALHALLA_URL,
};
use crate::viewmodel::Blinker;
use crate::{Display, DisplayError, Notice, Phase, Screen, Service, ShortcutItem};

slint::include_modules!();

#[cfg(all(feature = "desktop", not(feature = "map")))]
#[path = "navigation_preview.rs"]
mod navigation_preview;

static SIGTERM: AtomicBool = AtomicBool::new(false);

const RECONNECT_START: Duration = Duration::from_millis(200);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
const DEFAULT_MAP_DIR: &str = "/run/maps";
const DEFAULT_MBTILES: &str = "/run/maps/map.mbtiles";
const FALLBACK_MBTILES: &str = "/data/maps/map.mbtiles";

fn resolve_mbtiles_path() -> String {
    if let Ok(p) = std::env::var("SCOOTIE_MAP_MBTILES") {
        if std::fs::metadata(&p)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
        {
            return p;
        }
    }
    if std::fs::metadata(DEFAULT_MBTILES)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
    {
        return DEFAULT_MBTILES.into();
    }
    if std::fs::metadata(FALLBACK_MBTILES)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
    {
        return FALLBACK_MBTILES.into();
    }
    std::env::var("SCOOTIE_MAP_MBTILES").unwrap_or_else(|_| DEFAULT_MBTILES.into())
}

fn resolve_geocoder_path() -> PathBuf {
    std::env::var("SCOOTIE_GEOCODER_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_GEOCODER_BIN))
}

fn read_map_manifest() -> Option<serde_json::Value> {
    let dir = std::env::var("SCOOTIE_MAP_DIR").unwrap_or_else(|_| DEFAULT_MAP_DIR.into());
    let path = PathBuf::from(dir).join("manifest.json");
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Events delivered to the background bus worker.
enum WorkerEvent {
    Inbound(u64, Inbound),
    StateChanged,
    RoutingUpdated(NavState),
}

/// Pure display sink owned by the background bus worker.
struct WorkerDisplay;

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

#[derive(Clone, Debug, PartialEq, Eq)]
struct MenuItemSnap {
    id: String,
    title: String,
    subtitle: String,
    kind: String,
    value_label: String,
    leading_icon: String,
    caution: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct UiSnapshot {
    screen: Screen,
    phase: Phase,
    quit: bool,
    cluster: crate::viewmodel::Cluster,
    theme_dark: bool,
    road_display: String,
    map_view_2d: bool,
    route_overview: bool,
    gps_recent_fix: bool,
    marker_circle_px: f32,
    sonar_phase: f32,
    #[cfg(feature = "map")]
    map_position: (f64, f64),
    menu_background: Screen,
    menu_title: String,
    menu_selected: i32,
    menu_parent_title: String,
    menu_items: Vec<MenuItemSnap>,
    shortcut_visible: bool,
    shortcut_selected: i32,
    shortcut_actions: Vec<ShortcutItem>,
    notice: Option<Notice>,
    system_info_page: i32,
    about_scroll_px: i32,
    maintenance_label: String,
    hibernation_mode: i32,
    hibernation_both_brakes: bool,
    hibernation_countdown_active: bool,
    hibernation_countdown: i32,
    auto_lock_remaining: i32,
    keycard_enrolled_count: usize,
    keycard_enrolling: bool,
    hopon_has_combo: bool,
    hopon_learn_tokens: i32,
    hopon_learn_seconds: i32,
    address: AddressView,
    nav: NavState,
    message_overlay: Option<crate::service::MessageOverlayState>,
}

impl UiSnapshot {
    fn from_service(svc: &Service, nav: NavState, quit: bool) -> Self {
        let menu_items = svc
            .menu()
            .items()
            .iter()
            .map(|it| {
                let (title, subtitle, icon) = it.presentation();
                MenuItemSnap {
                    id: it.id.to_string(),
                    title: title.to_string(),
                    subtitle: subtitle.to_string(),
                    kind: it.kind.to_string(),
                    value_label: svc.menu_value(it.id),
                    leading_icon: icon.to_string(),
                    caution: false,
                }
            })
            .collect();
        let (hib_cd_active, hib_cd) = svc.hibernation_countdown();
        UiSnapshot {
            screen: svc.screen(),
            phase: svc.phase(),
            quit,
            cluster: svc.cluster().clone(),
            theme_dark: svc.theme_dark(),
            road_display: svc.road_display().to_string(),
            map_view_2d: svc.map_view_2d(),
            route_overview: svc.route_overview(),
            gps_recent_fix: svc.gps_recent_fix(),
            marker_circle_px: svc.marker_circle_px(),
            sonar_phase: svc.sonar_phase(),
            #[cfg(feature = "map")]
            map_position: svc.map_position(),
            menu_background: svc.menu_background(),
            menu_title: svc.menu().title().to_string(),
            menu_selected: svc.menu().selected() as i32,
            menu_parent_title: svc.menu().parent_title().to_string(),
            menu_items,
            shortcut_visible: svc.shortcut_visible(),
            shortcut_selected: svc.shortcut_selected() as i32,
            shortcut_actions: svc.shortcut_actions(),
            notice: svc.notice().cloned(),
            system_info_page: svc.menu().page_index(),
            about_scroll_px: svc.about_scroll_px(),
            maintenance_label: svc.cluster().ota_maintenance_label().unwrap_or_default(),
            hibernation_mode: svc.hibernation_mode(),
            hibernation_both_brakes: svc.both_brakes_held(),
            hibernation_countdown_active: hib_cd_active,
            hibernation_countdown: hib_cd,
            auto_lock_remaining: svc.auto_lock_remaining_s(),
            keycard_enrolled_count: svc.keycard_enrolled_count(),
            keycard_enrolling: svc.keycard_enrolling(),
            hopon_has_combo: svc.hop_on().has_combo(),
            hopon_learn_tokens: svc.hop_on().captured().len() as i32,
            hopon_learn_seconds: svc.hopon_learn_seconds(),
            address: svc.address_view(),
            nav,
            message_overlay: svc.message_overlay().cloned(),
        }
    }
}

/// UI-thread cache preventing redundant `VecModel` allocations on every pump.
#[derive(Default)]
struct UiCache {
    menu_items: Vec<MenuItemSnap>,
    shortcut_actions: Vec<ShortcutItem>,
    fault_items: Vec<String>,
    about_versions: Vec<(String, String)>,
    addr_chars: Vec<String>,
    addr_items: Vec<crate::address_search::AddressListItem>,
    sysinfo_signature: Option<Vec<(String, String)>>,
}

/// Coalescing bridge from background threads to the Slint UI event loop.
struct UiBridge {
    ui: slint::Weak<Dashboard>,
    slot: Arc<Mutex<Option<UiSnapshot>>>,
    pending: Arc<AtomicBool>,
}

impl UiBridge {
    fn publish(&self, snap: UiSnapshot) {
        *self.slot.lock() = Some(snap);
        if self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.ui.upgrade_in_event_loop(|ui| {
            ui.invoke_input_ready();
        });
    }
}

/// Persistent reader thread subscribed to `buttons` (and desktop `simulator:view`).
fn reader_loop(socket: PathBuf, tx: mpsc::Sender<WorkerEvent>, started: Instant) {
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
fn bus_worker_loop(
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
    let mut bus = LiveBus::new(client, mirror);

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
                            bus: &mut LiveBus,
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
                bus.mirror().stop();
                return;
            }
        }

        let now_inst = Instant::now();
        if SIGTERM.load(Ordering::SeqCst) {
            backlight.stop();
            bus.mirror().stop();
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

/// Milliseconds since **exec**, on the kernel's boot clock.
fn ms_since_exec() -> u128 {
    let start_ticks: u64 = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|stat| {
            let after_comm = &stat[stat.rfind(')')? + 1..];
            after_comm.split_whitespace().nth(19)?.parse().ok()
        })
        .unwrap_or(0);
    let boot_s = scootie_bus::sys::try_boottime_ms()
        .map(|ms| ms as f64 / 1_000.0)
        .unwrap_or_else(|| {
            std::fs::read_to_string("/proc/uptime")
                .ok()
                .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
                .unwrap_or(0.0)
        });
    ((boot_s - start_ticks as f64 / 100.0).max(0.0) * 1000.0) as u128
}

/// The applet entry point.
pub fn applet_main(args: Vec<String>) -> i32 {
    eprintln!(
        "scootie-ui: main entered after {} ms (since exec)",
        ms_since_exec()
    );
    let mut socket = PathBuf::from("/run/scootie/bus.sock");
    let mut backlight_cfg = BacklightConfig::default();
    #[cfg(all(feature = "desktop", not(feature = "map")))]
    let mut navigation_preview = false;
    let mut args = args.into_iter().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--socket" => socket = args.next().unwrap_or_default().into(),
            #[cfg(all(feature = "desktop", not(feature = "map")))]
            "--navigation-preview" => navigation_preview = true,
            "--sensor-path" => {
                backlight_cfg.sensor_path = Some(args.next().unwrap_or_default().into())
            }
            "--backlight-path" => {
                backlight_cfg.backlight_path = args.next().unwrap_or_default().into()
            }
            "--help" | "-h" => {
                eprintln!(
                    "usage: scootie-ui [--socket PATH] [--sensor-path PATH] [--backlight-path PATH]"
                );
                return 0;
            }
            other => {
                eprintln!("scootie-ui: unknown argument {other}");
                std::process::exit(2);
            }
        }
    }

    if backlight_cfg.sensor_path.is_none() {
        let iio = PathBuf::from(crate::backlight::DEFAULT_SENSOR_PATH);
        backlight_cfg.sensor_path = iio.exists().then_some(iio);
    }

    scootie_bus::sys::install_shutdown_handlers(&SIGTERM);

    let ui = Dashboard::new().expect("slint window");
    eprintln!(
        "scootie-ui: fonts registered after {} ms (since exec)",
        ms_since_exec()
    );

    // Clear capture defaults immediately; the cluster is the first frame.
    let ui_cache = Rc::new(RefCell::new(UiCache::default()));
    let shown_shortcut = Rc::new(Cell::new(false));
    let shown_first_frame = Rc::new(Cell::new(false));
    let initial = UiSnapshot::from_service(&Service::new(), NavState::default(), false);
    apply_snapshot(&ui, &initial, &mut ui_cache.borrow_mut(), &shown_shortcut);
    ui.set_screen(Screen::Cluster.index());
    ui.global::<DesignState>().set_animate_telemetry(true);
    ui.global::<Map>().set_animate(true);
    #[cfg(not(feature = "map"))]
    ui.global::<Map>().set_load_error("Map unavailable".into());
    #[cfg(all(feature = "desktop", not(feature = "map")))]
    if navigation_preview {
        navigation_preview::seed(&ui);
    }

    #[cfg(feature = "map")]
    let map_worker = Arc::new(start_map_worker(ui.as_weak()));
    #[cfg(feature = "map")]
    let map_scheduler = Rc::new(RefCell::new(MapScheduler::default()));

    let indicator_state = Arc::new(Mutex::new((Blinker::Off, Screen::Cluster)));
    let started = Instant::now();

    let (worker_tx, worker_rx) = mpsc::channel::<WorkerEvent>();
    let reader_tx = worker_tx.clone();
    let routing_tx = worker_tx.clone();
    let reader_socket = socket.clone();
    let _ = thread::Builder::new()
        .name("bus-reader".to_string())
        .spawn(move || reader_loop(reader_socket, reader_tx, started));

    // UI-thread snapshot applier invoked from `upgrade_in_event_loop`.
    // Because `apply_fn` is called exclusively inside `upgrade_in_event_loop`
    // on the Slint UI thread, wrap UI-thread-only `Rc`s via a local helper.
    let ui_weak = ui.as_weak();
    let snapshot_slot = Arc::new(Mutex::new(None::<UiSnapshot>));
    let snapshot_pending = Arc::new(AtomicBool::new(false));

    // Use a dedicated Slint callback or direct event-loop closure; since `Rc` is
    // not `Send`, keep `ui_cache`/`shown_shortcut`/`map_requested` inside a
    // Slint callback on `Dashboard` (`input-ready` reused as `snapshot-ready`
    // wake on UI thread!). That keeps everything 100% safe with zero `unsafe`.
    {
        let slot = Arc::clone(&snapshot_slot);
        let pending = Arc::clone(&snapshot_pending);
        let cache = ui_cache.clone();
        let shown_shortcut = shown_shortcut.clone();
        let shown_first_frame = shown_first_frame.clone();
        #[cfg(feature = "map")]
        let map_worker = Arc::clone(&map_worker);
        #[cfg(feature = "map")]
        let map_scheduler = map_scheduler.clone();
        let weak = ui.as_weak();
        ui.on_input_ready(move || {
            pending.store(false, Ordering::Release);
            let Some(ui) = weak.upgrade() else { return };
            let Some(snap) = slot.lock().take() else {
                return;
            };
            apply_snapshot(&ui, &snap, &mut cache.borrow_mut(), &shown_shortcut);
            if !shown_first_frame.replace(true) {
                eprintln!(
                    "scootie-ui: first frame after {} ms (since exec)",
                    ms_since_exec()
                );
            }
            #[cfg(feature = "map")]
            {
                let show_map = snap.screen == Screen::Map
                    || (snap.screen == Screen::Menu && snap.menu_background == Screen::Map);
                let map_ready = ui.global::<Map>().get_map_ready();
                let req = map_request(&snap);
                if let Some(job) = map_scheduler.borrow_mut().next_job(
                    Instant::now(),
                    show_map,
                    snap.gps_recent_fix,
                    map_ready,
                    req,
                ) {
                    map_worker.submit(job);
                }
            }
            if snap.quit {
                let _ = slint::quit_event_loop();
            }
        });
    }

    let bridge = UiBridge {
        ui: ui_weak,
        slot: snapshot_slot,
        pending: snapshot_pending,
    };
    let worker_indicator = Arc::clone(&indicator_state);
    let _ = thread::Builder::new()
        .name("bus-worker".to_string())
        .spawn(move || {
            bus_worker_loop(
                socket,
                backlight_cfg,
                worker_rx,
                routing_tx,
                started,
                worker_indicator,
                bridge,
            );
        });

    // 25 fps UI-only animation timer (turn-signal envelope & map loading pulse).
    let indicators = slint::Timer::default();
    {
        let ui = ui.as_weak();
        let indicator_state = Arc::clone(&indicator_state);
        let mut previous = Blinker::Off;
        let mut since = Instant::now();
        let mut loading_tick = false;
        indicators.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(40),
            move || {
                let Some(ui) = ui.upgrade() else {
                    return;
                };
                let (current, screen) = *indicator_state.lock();
                let map = ui.global::<Map>();
                if screen == Screen::Map && !map.get_map_ready() && map.get_load_error().is_empty()
                {
                    // Pace the loading pulse at 12.5 Hz (every other 40 ms tick) so
                    // FemtoVG redraws compete less with MapLibre's cold start on CPU 1 / GC880.
                    loading_tick = !loading_tick;
                    if loading_tick {
                        map.set_loading_phase(
                            (started.elapsed().as_millis() % 1600) as f32 / 1600.0,
                        );
                    }
                }
                if current != previous {
                    since = Instant::now();
                    previous = current;
                }
                ui.global::<DesignState>()
                    .set_indicator_level(if current == Blinker::Off {
                        0.0
                    } else {
                        crate::design_arc::blink_level(since.elapsed().as_millis() as u64)
                    });
            },
        );
    }

    if let Err(e) = ui.run() {
        eprintln!("scootie-ui: event loop: {e}");
    }
    drop(indicators);
    0
}

#[cfg(feature = "map")]
const MAP_PREWARM_DELAY: Duration = Duration::from_millis(1500);

#[cfg(feature = "map")]
#[derive(Clone, Debug, PartialEq)]
struct MapRequest {
    camera: scootie_map::Camera,
    course: f64,
    dark: bool,
    view2d: bool,
    route: Option<String>,
}

#[cfg(feature = "map")]
#[derive(Clone, Debug, PartialEq)]
struct MapJob {
    request: MapRequest,
    /// Background warm-up while the Cluster screen is shown: skip silently
    /// when `map.mbtiles` is missing and never spin in retry loops or surface
    /// load errors until the user explicitly opens the Map screen.
    prewarm: bool,
    /// Jump straight to `request.camera` without a 200 ms interpolation sweep
    /// (used on prewarm and when re-entering the Map screen).
    snap_camera: bool,
}

#[cfg(feature = "map")]
#[derive(Default)]
struct MapScheduler {
    first_frame_at: Option<Instant>,
    last: Option<MapRequest>,
    was_shown: bool,
    prewarmed: bool,
    prewarmed_with_fix: bool,
}

#[cfg(feature = "map")]
impl MapScheduler {
    fn next_job(
        &mut self,
        now: Instant,
        show_map: bool,
        gps_recent_fix: bool,
        map_ready: bool,
        req: MapRequest,
    ) -> Option<MapJob> {
        let first_frame_at = *self.first_frame_at.get_or_insert(now);
        let was_shown = std::mem::replace(&mut self.was_shown, show_map);

        if show_map {
            self.prewarmed = true;
            if gps_recent_fix {
                self.prewarmed_with_fix = true;
            }
            let force_live = !was_shown && !map_ready;
            if self.last.as_ref() != Some(&req) || force_live {
                self.last = Some(req.clone());
                return Some(MapJob {
                    request: req,
                    prewarm: false,
                    snap_camera: !was_shown,
                });
            }
            return None;
        }

        // Wait until after the Cluster boot sweep settles before warming up
        // MapLibre so boot-to-first-frame and startup animation are untouched.
        if now.saturating_duration_since(first_frame_at) < MAP_PREWARM_DELAY {
            return None;
        }

        // Warm once after startup, and at most once more when the first real
        // GPS fix arrives while still in Cluster mode (replacing fallback
        // Berlin tiles with the rider's actual neighborhood).
        let want_initial = !self.prewarmed;
        let want_fix_refresh = self.prewarmed && !self.prewarmed_with_fix && gps_recent_fix;
        if !want_initial && !want_fix_refresh {
            return None;
        }
        self.prewarmed = true;
        if gps_recent_fix {
            self.prewarmed_with_fix = true;
        }
        if self.last.as_ref() != Some(&req) {
            self.last = Some(req.clone());
            return Some(MapJob {
                request: req,
                prewarm: true,
                snap_camera: true,
            });
        }
        None
    }
}

#[cfg(feature = "map")]
fn map_request(snap: &UiSnapshot) -> MapRequest {
    let c = &snap.cluster;
    let (lat, lon) = snap.map_position;
    let course = c.gps.course.unwrap_or(0.0);

    #[cfg(feature = "desktop")]
    let (route, nav_maneuver_m) = if c.nav.simulator.route.is_some() {
        (
            c.nav.simulator.route.clone(),
            Some(c.nav.simulator.maneuver_m as f64),
        )
    } else {
        (
            snap.nav.route_geojson.clone(),
            snap.nav
                .route_geojson
                .as_ref()
                .map(|_| snap.nav.maneuver_m as f64),
        )
    };
    #[cfg(not(feature = "desktop"))]
    let (route, nav_maneuver_m) = (
        snap.nav.route_geojson.clone(),
        snap.nav
            .route_geojson
            .as_ref()
            .map(|_| snap.nav.maneuver_m as f64),
    );

    let zoom = match nav_maneuver_m {
        Some(m) => crate::mapstate::nav_zoom(m),
        None => crate::mapstate::ZOOM_DEFAULT,
    };
    MapRequest {
        camera: crate::mapstate::dash_camera(lat, lon, zoom, course, snap.map_view_2d),
        course,
        dark: snap.theme_dark,
        view2d: snap.map_view_2d,
        route,
    }
}

/// One worker owns the native GL context and loaded tiles for its lifetime.
#[cfg(feature = "map")]
fn start_map_worker(ui: slint::Weak<Dashboard>) -> MapWorker {
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    let latest = Arc::new(Mutex::new(None::<MapJob>));
    let worker_latest = latest.clone();
    thread::spawn(move || {
        if rx.recv().is_err() {
            return;
        }
        let (w, h) = crate::mapstate::VIEWPORT_PX;
        let mut renderer = None;
        let mbtiles = resolve_mbtiles_path();
        let mut style_key = None;
        let mut style_file: Option<PathBuf> = None;
        let mut style_url = String::new();
        let mut generation = 0u64;
        let mut shown = None;
        let frame_slot = Arc::new(Mutex::new(None));
        let frame_pending = Arc::new(AtomicBool::new(false));
        let mut pending = true;
        let mut first_frame_at = None;
        let mut last_error = String::new();
        loop {
            if !pending && rx.recv().is_err() {
                break;
            }
            pending = false;
            while rx.try_recv().is_ok() {}
            let Some(job) = worker_latest.lock().take() else {
                continue;
            };
            let prewarm = job.prewarm;
            let snap_camera = job.snap_camera;
            let request = job.request;
            if shown.is_none() {
                let error = match std::fs::metadata(&mbtiles) {
                    Ok(file) if file.is_file() && file.len() > 0 => "",
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => "Map not installed",
                    _ => "Map file unreadable",
                };
                if prewarm {
                    if !error.is_empty() {
                        pending = worker_latest.lock().is_some();
                        continue;
                    }
                } else {
                    if !error.is_empty()
                        || matches!(
                            last_error.as_str(),
                            "Map not installed" | "Map file unreadable"
                        )
                    {
                        report_map_error(&ui, &mut last_error, error);
                    }
                    if !error.is_empty() {
                        if !retry_map_request(
                            &rx,
                            &worker_latest,
                            MapJob {
                                request,
                                prewarm,
                                snap_camera,
                            },
                        ) {
                            break;
                        }
                        pending = true;
                        continue;
                    }
                }
            }
            if renderer.is_none() {
                first_frame_at = Some(Instant::now());
                let init_started = Instant::now();
                match scootie_map::Renderer::new(w, h) {
                    Ok(value) => {
                        renderer = Some(value);
                        eprintln!(
                            "scootie-ui: map renderer initialized in {} ms{}",
                            init_started.elapsed().as_millis(),
                            if prewarm { " (prewarm)" } else { "" }
                        );
                    }
                    Err(e) => {
                        eprintln!("scootie-ui: map renderer: {e}");
                        if prewarm {
                            pending = worker_latest.lock().is_some();
                            continue;
                        }
                        report_map_error(&ui, &mut last_error, "Map could not load");
                        if !retry_map_request(
                            &rx,
                            &worker_latest,
                            MapJob {
                                request,
                                prewarm,
                                snap_camera,
                            },
                        ) {
                            break;
                        }
                        pending = true;
                        continue;
                    }
                }
            }
            let key = (request.dark, request.view2d, request.route.clone());
            let changed_style = style_key.as_ref() != Some(&key);
            if changed_style {
                generation += 1;
                let json = scootie_map::style::compose(
                    request.dark,
                    request.view2d,
                    &mbtiles,
                    request.route.as_deref(),
                );
                let tag = format!("live-{}-{generation}", std::process::id());
                match scootie_map::style::write_temp_style(&json, &tag) {
                    Ok((path, url)) => {
                        if let Some(old) = style_file.replace(path) {
                            let _ = std::fs::remove_file(old);
                        }
                        style_url = url;
                        style_key = Some(key);
                    }
                    Err(e) => {
                        eprintln!("scootie-ui: map style: {e}");
                        if prewarm {
                            pending = worker_latest.lock().is_some();
                            continue;
                        }
                        report_map_error(&ui, &mut last_error, "Map could not load");
                        if !retry_map_request(
                            &rx,
                            &worker_latest,
                            MapJob {
                                request,
                                prewarm,
                                snap_camera,
                            },
                        ) {
                            break;
                        }
                        pending = true;
                        continue;
                    }
                }
            }
            let from = if changed_style || snap_camera {
                request.camera
            } else {
                shown.unwrap_or(request.camera)
            };
            let started = Instant::now();
            loop {
                let frame_started = Instant::now();
                let fraction = (started.elapsed().as_secs_f64() / 0.2).min(1.0);
                let camera = crate::mapstate::interpolate_camera(from, request.camera, fraction);
                let final_frame = fraction >= 1.0 || from == request.camera;
                match renderer
                    .as_mut()
                    .unwrap()
                    .render(&style_url, camera, u32::from(final_frame))
                {
                    Ok(frame) => {
                        if let Some(started) = first_frame_at.take() {
                            eprintln!(
                                "scootie-ui: first map frame in {} ms{}",
                                started.elapsed().as_millis(),
                                if prewarm { " (prewarm)" } else { "" }
                            );
                        }
                        report_map_error(&ui, &mut last_error, "");
                        shown = Some(camera);
                        *frame_slot.lock() = Some((camera, request.course, frame));
                        if !frame_pending.swap(true, Ordering::AcqRel) {
                            let slot = frame_slot.clone();
                            let flag = frame_pending.clone();
                            if ui
                                .upgrade_in_event_loop(move |ui| {
                                    flag.store(false, Ordering::Release);
                                    if let Some((camera, course, frame)) = slot.lock().take() {
                                        apply_map_frame(&ui, camera, course, frame);
                                    }
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("scootie-ui: map render: {e}");
                        if prewarm {
                            pending = worker_latest.lock().is_some();
                            break;
                        }
                        if !matches!(e, scootie_map::MapError::StyleTimeout) {
                            report_map_error(&ui, &mut last_error, "Map could not load");
                        }
                        if !retry_map_request(
                            &rx,
                            &worker_latest,
                            MapJob {
                                request: request.clone(),
                                prewarm,
                                snap_camera,
                            },
                        ) {
                            return;
                        }
                        pending = true;
                        break;
                    }
                }
                if final_frame {
                    break;
                }
                let wait = Duration::from_millis(50).saturating_sub(frame_started.elapsed());
                match rx.recv_timeout(wait) {
                    Ok(()) => {
                        pending = true;
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        }
        if let Some(path) = style_file {
            let _ = std::fs::remove_file(path);
        }
    });
    MapWorker { wake: tx, latest }
}

#[cfg(feature = "map")]
fn report_map_error(ui: &slint::Weak<Dashboard>, last: &mut String, message: &str) {
    if last == message {
        return;
    }
    *last = message.to_owned();
    let message = message.to_owned();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        ui.global::<Map>().set_load_error(message.into());
    });
}

#[cfg(feature = "map")]
fn retry_map_request(
    wake: &mpsc::Receiver<()>,
    latest: &Mutex<Option<MapJob>>,
    job: MapJob,
) -> bool {
    latest.lock().get_or_insert(job);
    !matches!(
        wake.recv_timeout(Duration::from_secs(1)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    )
}

#[cfg(feature = "map")]
struct MapWorker {
    wake: mpsc::SyncSender<()>,
    latest: Arc<Mutex<Option<MapJob>>>,
}

#[cfg(feature = "map")]
impl MapWorker {
    fn submit(&self, job: MapJob) {
        *self.latest.lock() = Some(job);
        let _ = self.wake.try_send(());
    }
}

#[cfg(feature = "map")]
fn apply_map_frame(
    ui: &Dashboard,
    camera: scootie_map::Camera,
    course: f64,
    frame: scootie_map::MapFrame,
) {
    let map = ui.global::<Map>();
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        &frame.rgba,
        frame.width,
        frame.height,
    );
    map.set_map_image(slint::Image::from_rgba8(buffer));
    map.set_map_ready(true);
    map.set_view_2d(camera.pitch == 0.0);
    map.set_vehicle_offset_y(camera.offset_y as f32);
    map.set_vehicle_pitch(camera.pitch as f32);
    map.set_chevron_path(crate::mapstate::chevron_path((course - camera.bearing) as f32).into());
}

/// Apply one coalesced `UiSnapshot` on the Slint UI thread with zero redundant
/// `VecModel` allocations.
fn apply_snapshot(
    ui: &Dashboard,
    snap: &UiSnapshot,
    cache: &mut UiCache,
    shown_shortcut: &Cell<bool>,
) {
    // Capture frosted backdrop only on shortcut rising edge.
    if snap.shortcut_visible && !shown_shortcut.get() {
        if let Some(image) = crate::backdrop::capture(ui.window(), crate::backdrop::SHORTCUT_SIGMA)
        {
            ui.global::<ShortcutMenu>().set_backdrop(image);
        }
    }
    shown_shortcut.set(snap.shortcut_visible);
    ui.set_screen(snap.screen.index());

    let c = &snap.cluster;
    let clock = local_hhmm();
    let modem_state = if c.connectivity.internet_status.as_deref() == Some("connected") {
        2 + (c.connectivity.signal_quality.unwrap_or(0).clamp(0, 100) * 4 / 100) as i32
    } else if c.connectivity.modem_power_state.as_deref() == Some("off") {
        0
    } else {
        1
    };

    refresh_design(ui, snap, &clock, modem_state);

    ui.global::<Theme>().set_dark(snap.theme_dark);

    // TopBar (`Cluster` global): populate every status field including clock & modem.
    let g = ui.global::<Cluster>();
    match c.packs[0].charge_pct {
        Some(pct) => {
            g.set_battery0_present(true);
            g.set_battery0_pct(pct as i32);
        }
        None => g.set_battery0_present(false),
    }
    match c.packs[1].charge_pct {
        Some(pct) => {
            g.set_battery1_present(true);
            g.set_battery1_pct(pct as i32);
        }
        None => g.set_battery1_present(false),
    }
    g.set_cb_visible(c.low_voltage.cb_present);
    g.set_cb_pct(c.low_voltage.cb_charge_pct.unwrap_or(0) as i32);
    g.set_aux_visible(c.low_voltage.aux_present && c.low_voltage.aux_charge_pct.is_some());
    g.set_aux_pct(c.low_voltage.aux_charge_pct.unwrap_or(0) as i32);
    g.set_clock_text(clock.as_str().into());
    g.set_temp_visible(c.vehicle.temp_c.is_some());
    g.set_temp_text(
        c.vehicle
            .temp_c
            .map(|t| format!("{}", t.round() as i64))
            .unwrap_or_default()
            .into(),
    );
    g.set_modem_visible(c.connectivity.internet_status.is_some());
    g.set_modem_state(modem_state);
    g.set_access_tech(
        c.connectivity
            .access_tech
            .clone()
            .unwrap_or_default()
            .into(),
    );

    // Map & Turn-by-Turn HUD (ALL builds — real Valhalla on DBC + simulator fallback on desktop).
    let map = ui.global::<Map>();
    map.set_has_recent_fix(snap.gps_recent_fix);
    map.set_eph_circle(snap.marker_circle_px);
    map.set_sonar_phase(snap.sonar_phase);
    map.set_route_overview(snap.route_overview);
    refresh_navigation_hud(&map, snap);

    // Menu tree: only rebuild VecModel when items actually changed.
    let m = ui.global::<Menu>();
    m.set_animate(true);
    m.set_background_screen(snap.menu_background.index());
    m.set_title(snap.menu_title.as_str().into());
    m.set_selected(snap.menu_selected);
    m.set_parent_title(snap.menu_parent_title.as_str().into());
    if cache.menu_items != snap.menu_items {
        cache.menu_items = snap.menu_items.clone();
        m.set_items(ModelRc::from(Rc::new(VecModel::from(
            snap.menu_items
                .iter()
                .map(|it| MenuItem {
                    id: it.id.as_str().into(),
                    title: it.title.as_str().into(),
                    subtitle: it.subtitle.as_str().into(),
                    kind: it.kind.as_str().into(),
                    value_label: it.value_label.as_str().into(),
                    leading_icon: it.leading_icon.as_str().into(),
                    caution: it.caution,
                })
                .collect::<Vec<_>>(),
        ))));
    }

    // Shortcut menu overlay: only rebuild VecModel when actions changed.
    ui.set_shortcut_visible(snap.shortcut_visible);
    let sm = ui.global::<ShortcutMenu>();
    if cache.shortcut_actions != snap.shortcut_actions {
        cache.shortcut_actions = snap.shortcut_actions.clone();
        sm.set_actions(ModelRc::from(Rc::new(VecModel::from(
            snap.shortcut_actions
                .iter()
                .map(|a| ShortcutAction {
                    kind: a.kind.as_str().into(),
                    label: a.label.as_str().into(),
                    icon: a.icon.as_str().into(),
                })
                .collect::<Vec<_>>(),
        ))));
    }
    sm.set_selected(snap.shortcut_selected);

    // Attention dock.
    match &snap.notice {
        Some(n) => {
            ui.set_notification_visible(true);
            ui.set_notification_title(n.title.as_str().into());
            ui.set_notification_body(n.body.as_str().into());
            ui.set_notification_priority(n.priority);
            ui.set_notification_kind(n.kind.into());
        }
        None => ui.set_notification_visible(false),
    }

    // State-driven overlays: Maintenance, VersionInfo, Hibernation, AutoLock, MessageOverlay.
    ui.global::<Maintenance>()
        .set_state_raw(snap.maintenance_label.as_str().into());

    let mo = ui.global::<MessageOverlay>();
    match &snap.message_overlay {
        Some(ov) => {
            let glyph = match ov.icon.to_ascii_lowercase().as_str() {
                "map" => "\u{e55b}",
                "sync" | "refresh" | "download" => "\u{e863}",
                "check" | "ok" | "success" => "\u{f0be}",
                "warning" | "warn" => "\u{f083}",
                "info" => "\u{e88e}",
                "lock" => "\u{e899}",
                "power" => "\u{f8c7}",
                "" => {
                    if ov.busy {
                        "\u{e863}"
                    } else {
                        "\u{e88e}"
                    }
                }
                _ => ov.icon.as_str(),
            };
            mo.set_visible(true);
            mo.set_title(ov.title.as_str().into());
            mo.set_body(ov.body.as_str().into());
            mo.set_caption(ov.caption.as_str().into());
            mo.set_busy(ov.busy);
            mo.set_icon(glyph.into());
        }
        None => {
            mo.set_visible(false);
        }
    }

    let vi = ui.global::<VersionInfo>();
    vi.set_mdb(c.firmware.mdb.as_deref().unwrap_or("—").into());
    vi.set_dbc(c.firmware.dbc.as_deref().unwrap_or("—").into());
    vi.set_nrf(c.firmware.nrf.as_deref().unwrap_or("—").into());
    vi.set_ecu(
        c.firmware
            .ecu_fw
            .as_deref()
            .or(c.firmware.ecu_app.as_deref())
            .unwrap_or("—")
            .into(),
    );
    vi.set_aux_mv(c.low_voltage.aux_voltage_mv.unwrap_or(0) as i32);
    vi.set_aux_charge(c.low_voltage.aux_charge_pct.unwrap_or(0) as i32);
    vi.set_cb_charge(c.low_voltage.cb_charge_pct.unwrap_or(0) as i32);
    vi.set_serial_visible(c.firmware.serial_number.is_some());
    vi.set_serial(c.firmware.serial_number.as_deref().unwrap_or("").into());
    vi.set_dark(snap.theme_dark);

    let hib = ui.global::<Hibernation>();
    hib.set_mode(snap.hibernation_mode);
    hib.set_both_brakes_held(snap.hibernation_both_brakes);
    hib.set_countdown_active(snap.hibernation_countdown_active);
    hib.set_countdown(snap.hibernation_countdown);

    ui.global::<AutoLock>()
        .set_remaining(snap.auto_lock_remaining);

    // About screen (live version rows + smooth scroll offset).
    let about = ui.global::<About>();
    about.set_scroll_offset(snap.about_scroll_px as f32);
    let version_rows = vec![
        (
            "MDB:".to_string(),
            c.firmware.mdb.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "DBC:".to_string(),
            c.firmware.dbc.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "nRF:".to_string(),
            c.firmware.nrf.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "ECU:".to_string(),
            c.firmware
                .ecu_fw
                .clone()
                .or_else(|| c.firmware.ecu_app.clone())
                .unwrap_or_else(|| "—".into()),
        ),
    ];
    if cache.about_versions != version_rows {
        cache.about_versions = version_rows.clone();
        about.set_version_rows(ModelRc::from(Rc::new(VecModel::from(
            version_rows
                .into_iter()
                .map(|(label, value)| VersionRow {
                    label: label.into(),
                    value: value.into(),
                })
                .collect::<Vec<_>>(),
        ))));
    }

    // S4 live screens: Faults, Bluetooth PIN, KeycardEnroll, HopOnInfo, HopOnLearn.
    let s4 = ui.global::<S4>();
    let fault_entries = c.active_fault_entries();
    s4.set_faults_count_text(format!("{} active", fault_entries.len()).into());
    s4.set_faults_empty_text("No active faults".into());
    if cache.fault_items != fault_entries {
        cache.fault_items = fault_entries.clone();
        s4.set_faults_items(ModelRc::from(Rc::new(VecModel::from(
            fault_entries
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        ))));
    }

    s4.set_bt_pin(c.connectivity.ble_pin.as_deref().unwrap_or("").into());

    s4.set_kc_title(
        if snap.keycard_enrolling {
            "Tap card or phone now"
        } else {
            "Add unlock card or phone"
        }
        .into(),
    );
    let kc_status = if snap.keycard_enrolling {
        "Enrollment active. Hold your NFC card or phone against the dashboard reader.".to_string()
    } else if let Some(ref err) = c.keycard.command_error {
        format!("Last error: {err}")
    } else if let Some(ref res) = c.keycard.command_result {
        format!(
            "{} enrolled. Last status: {res}",
            snap.keycard_enrolled_count
        )
    } else {
        format!(
            "{} card(s)/phone(s) enrolled. Press Start to enroll a new unlock credential.",
            snap.keycard_enrolled_count
        )
    };
    s4.set_kc_body(kc_status.into());
    s4.set_kc_action(
        if snap.keycard_enrolling {
            "Stop"
        } else {
            "Start"
        }
        .into(),
    );

    s4.set_hopon_title("Hop On / Hop Off".into());
    s4.set_hopon_body1(
        "Lock your scooter briefly using a secret handlebar brake sequence — no keycard needed to hop back on.".into(),
    );
    s4.set_hopon_body2(
        if snap.hopon_has_combo {
            "A combo is configured. Press Start to record a new sequence."
        } else {
            "No combo configured yet. Press Start to record your unlock sequence."
        }
        .into(),
    );
    s4.set_learn_tokens(snap.hopon_learn_tokens);
    s4.set_learn_seconds(snap.hopon_learn_seconds);

    // Offline address search screen (`AddressSelectionScreen`, screen 15).
    let addr = &snap.address;
    s4.set_addr_mode(addr.mode.into());
    s4.set_addr_eyebrow(addr.eyebrow.as_str().into());
    s4.set_addr_title(addr.title.as_str().into());
    s4.set_addr_prefix(addr.prefix.as_str().into());
    s4.set_addr_match_hint(addr.match_hint.as_str().into());
    s4.set_addr_char_index(addr.char_index as i32);
    s4.set_addr_list_index(addr.list_index as i32);
    s4.set_addr_confirm_primary(addr.confirm_primary.as_str().into());
    s4.set_addr_confirm_secondary(addr.confirm_secondary.as_str().into());
    s4.set_addr_confirm_distance(addr.confirm_distance.as_str().into());
    s4.set_addr_error(addr.error.as_str().into());
    if cache.addr_chars != addr.chars {
        cache.addr_chars = addr.chars.clone();
        s4.set_addr_chars(ModelRc::from(Rc::new(VecModel::from(
            addr.chars
                .iter()
                .map(|s| slint::SharedString::from(s.as_str()))
                .collect::<Vec<_>>(),
        ))));
    }
    if cache.addr_items != addr.items {
        cache.addr_items = addr.items.clone();
        s4.set_addr_items(ModelRc::from(Rc::new(VecModel::from(
            addr.items
                .iter()
                .map(|it| AddressItem {
                    label: it.label.as_str().into(),
                    subtitle: it.subtitle.as_str().into(),
                })
                .collect::<Vec<_>>(),
        ))));
    }

    // SystemInfo screen (only populate/rebuild models when SystemInfo is open).
    if snap.screen == Screen::SystemInfo {
        refresh_system_info(ui, snap, cache);
    }
}

fn refresh_navigation_hud(map: &Map<'_>, snap: &UiSnapshot) {
    #[cfg(feature = "desktop")]
    if snap.cluster.nav.simulator.route.is_some() {
        let nav = &snap.cluster.nav.simulator;
        map.set_navigating(true);
        map.set_nav_maneuver(nav.maneuver.as_str().into());
        map.set_nav_distance(if nav.arrived {
            "Arrived".into()
        } else {
            format_distance_m(nav.maneuver_m).into()
        });
        map.set_nav_instruction(if nav.next_street.is_empty() {
            nav.instruction.as_str().into()
        } else {
            nav.next_street.as_str().into()
        });
        map.set_nav_dest_distance(format_distance_m(nav.remaining_m).into());
        map.set_nav_dest_time("".into());
        map.set_nav_dest_eta("".into());
        return;
    }

    let nav = &snap.nav;
    map.set_navigating(nav.active);
    if !nav.active {
        map.set_nav_maneuver("straight".into());
        map.set_nav_distance("".into());
        map.set_nav_instruction("".into());
        map.set_nav_dest_distance("".into());
        map.set_nav_dest_time("".into());
        map.set_nav_dest_eta("".into());
        return;
    }

    map.set_nav_maneuver(nav.maneuver.as_str().into());
    map.set_nav_distance(if nav.arrived {
        "Arrived".into()
    } else if nav.route_geojson.is_some() || nav.routing_unavailable {
        format_distance_m(nav.maneuver_m).into()
    } else {
        "…".into()
    });
    map.set_nav_instruction(nav.instruction.as_str().into());
    map.set_nav_dest_distance(if nav.remaining_m > 0 || nav.arrived {
        format_distance_m(nav.remaining_m).into()
    } else {
        "".into()
    });
    map.set_nav_dest_time(format_duration_s(nav.remaining_s).into());
    map.set_nav_dest_eta(eta_hhmm(nav.remaining_s).into());
}

fn info_row(label: &str, value: impl Into<String>) -> InfoRow {
    InfoRow {
        label: label.into(),
        value: value.into().into(),
        has_icon: false,
        before: "".into(),
        after: "".into(),
        icon_code: 0,
    }
}

fn rows_model(rows: Vec<InfoRow>) -> ModelRc<InfoRow> {
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

fn refresh_system_info(ui: &Dashboard, snap: &UiSnapshot, cache: &mut UiCache) {
    let c = &snap.cluster;
    let si = ui.global::<SystemInfo>();
    si.set_page(snap.system_info_page);

    let mbtiles_path = resolve_mbtiles_path();
    let map_tiles_installed = std::fs::metadata(&mbtiles_path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false);
    let valhalla_tiles_installed = valhalla_tiles_present();
    let manifest = read_map_manifest();
    let pack_region = manifest
        .as_ref()
        .and_then(|m| m.get("region"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let pack_version = manifest
        .as_ref()
        .and_then(|m| m.get("version"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let pack_addrs = manifest
        .as_ref()
        .and_then(|m| m.get("geocoder"))
        .and_then(|g| g.get("addresses"))
        .and_then(|v| v.as_u64());

    let sig: Vec<(String, String)> = vec![
        ("page".into(), snap.system_info_page.to_string()),
        ("mdb".into(), c.firmware.mdb.clone().unwrap_or_default()),
        ("dbc".into(), c.firmware.dbc.clone().unwrap_or_default()),
        ("nrf".into(), c.firmware.nrf.clone().unwrap_or_default()),
        ("ecu".into(), c.firmware.ecu_fw.clone().unwrap_or_default()),
        ("state".into(), c.vehicle.state.clone()),
        ("odo".into(), c.drive.odometer_m.to_string()),
        (
            "bt".into(),
            c.connectivity.bluetooth_status.clone().unwrap_or_default(),
        ),
        (
            "net".into(),
            c.connectivity.internet_status.clone().unwrap_or_default(),
        ),
        (
            "sig".into(),
            c.connectivity
                .signal_quality
                .map(|v| v.to_string())
                .unwrap_or_default(),
        ),
        (
            "b0".into(),
            format!("{:?}/{:?}", c.packs[0].charge_pct, c.packs[0].voltage_mv),
        ),
        (
            "b1".into(),
            format!("{:?}/{:?}", c.packs[1].charge_pct, c.packs[1].voltage_mv),
        ),
        (
            "cb".into(),
            format!(
                "{:?}/{:?}",
                c.low_voltage.cb_charge_pct, c.low_voltage.cb_voltage_mv
            ),
        ),
        (
            "aux".into(),
            format!(
                "{:?}/{:?}",
                c.low_voltage.aux_charge_pct, c.low_voltage.aux_voltage_mv
            ),
        ),
        (
            "gps".into(),
            format!(
                "{:?}/{:?}/{:?}",
                c.gps.fix, c.gps.satellites_used, snap.nav.routing_status
            ),
        ),
    ];
    if cache.sysinfo_signature.as_ref() == Some(&sig) {
        return;
    }
    cache.sysinfo_signature = Some(sig);

    // Page 0: Components
    si.set_mdb(rows_model(vec![
        info_row("Version:", c.firmware.mdb.as_deref().unwrap_or("Unknown")),
        info_row(
            "State:",
            if c.vehicle.state.is_empty() {
                "—"
            } else {
                &c.vehicle.state
            },
        ),
    ]));
    si.set_dbc(rows_model(vec![
        info_row("Version:", c.firmware.dbc.as_deref().unwrap_or("Unknown")),
        info_row("UI:", env!("CARGO_PKG_VERSION")),
    ]));
    si.set_nrf(rows_model(vec![info_row(
        "Firmware:",
        c.firmware.nrf.as_deref().unwrap_or("Unknown"),
    )]));
    si.set_ecu(rows_model(vec![
        info_row(
            "Firmware:",
            c.firmware.ecu_fw.as_deref().unwrap_or("Unknown"),
        ),
        info_row(
            "Odometer:",
            format!("{} km", crate::viewmodel::total_text(c.drive.odometer_m)),
        ),
    ]));

    // Page 1: Connectivity
    si.set_bluetooth(rows_model(vec![
        info_row(
            "Status:",
            c.connectivity.bluetooth_status.as_deref().unwrap_or("Off"),
        ),
        info_row(
            "Pairing PIN:",
            c.connectivity.ble_pin.as_deref().unwrap_or("None"),
        ),
    ]));
    si.set_identity(rows_model(vec![
        info_row("IMEI:", c.connectivity.sim_imei.as_deref().unwrap_or("—")),
        info_row("ICCID:", c.connectivity.sim_iccid.as_deref().unwrap_or("—")),
        info_row(
            "Modem:",
            c.connectivity.modem_power_state.as_deref().unwrap_or("—"),
        ),
    ]));
    si.set_network(rows_model(vec![
        info_row(
            "Internet:",
            c.connectivity
                .internet_status
                .as_deref()
                .unwrap_or("Disconnected"),
        ),
        info_row(
            "Signal:",
            c.connectivity
                .signal_quality
                .map(|q| {
                    format!(
                        "{q}% {}",
                        c.connectivity.access_tech.as_deref().unwrap_or("")
                    )
                })
                .unwrap_or_else(|| "—".into()),
        ),
        info_row(
            "Cloud:",
            c.connectivity.cloud_status.as_deref().unwrap_or("—"),
        ),
        info_row("APN:", c.connectivity.modem_apn.as_deref().unwrap_or("—")),
    ]));

    // Page 2: Batteries
    let fmt_pack = |pack: &crate::viewmodel::MainBatteryPack, faults: usize| {
        vec![
            info_row(
                "Charge:",
                pack.charge_pct
                    .map(|p| format!("{p}%"))
                    .unwrap_or_else(|| "Absent".into()),
            ),
            info_row(
                "Health:",
                pack.health_pct
                    .map(|h| format!("{h}%"))
                    .unwrap_or_else(|| "—".into()),
            ),
            info_row(
                "Voltage:",
                pack.voltage_mv
                    .map(|v| format!("{:.2} V", v as f64 / 1000.0))
                    .unwrap_or_else(|| "—".into()),
            ),
            info_row("Faults:", faults.to_string()),
        ]
    };
    si.set_battery0(rows_model(fmt_pack(&c.packs[0], c.faults.battery0.len())));
    si.set_battery1(rows_model(fmt_pack(&c.packs[1], c.faults.battery1.len())));
    si.set_cbb(rows_model(vec![
        info_row(
            "Charge:",
            c.low_voltage
                .cb_charge_pct
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "—".into()),
        ),
        info_row(
            "Voltage:",
            c.low_voltage
                .cb_voltage_mv
                .map(|v| format!("{v} mV"))
                .unwrap_or_else(|| "—".into()),
        ),
    ]));
    si.set_aux(rows_model(vec![
        info_row(
            "Charge:",
            c.low_voltage
                .aux_charge_pct
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "—".into()),
        ),
        info_row(
            "Voltage:",
            c.low_voltage
                .aux_voltage_mv
                .map(|v| format!("{v} mV"))
                .unwrap_or_else(|| "—".into()),
        ),
    ]));

    // Page 3: Maps & Routing
    let sats = match (c.gps.satellites_used, c.gps.satellites_visible) {
        (Some(u), Some(v)) => format!("{u} / {v}"),
        (Some(u), None) => u.to_string(),
        _ => "—".into(),
    };
    si.set_region(rows_model(vec![
        info_row(
            "Map Pack:",
            pack_region.as_deref().unwrap_or("Not installed"),
        ),
        info_row("Version:", pack_version.as_deref().unwrap_or("—")),
        info_row("GPS Fix:", c.gps.fix.as_deref().unwrap_or("None")),
        info_row("Satellites:", sats),
    ]));
    si.set_display(rows_model(vec![
        info_row(
            "Map Tiles:",
            if map_tiles_installed {
                "Installed"
            } else {
                "Not installed"
            },
        ),
        info_row(
            "Addresses:",
            pack_addrs.map(|n| n.to_string()).unwrap_or_else(|| {
                if snap.address.mode == "unavailable" {
                    "Not installed".into()
                } else {
                    "Ready".into()
                }
            }),
        ),
        info_row(
            "View:",
            if snap.map_view_2d {
                "2D North-Up"
            } else {
                "3D Follow"
            },
        ),
    ]));
    si.set_routing(rows_model(vec![
        info_row(
            "Routing Tiles:",
            if valhalla_tiles_installed {
                "Installed"
            } else {
                "Not installed"
            },
        ),
        info_row(
            "Engine:",
            if snap.nav.routing_status.is_empty() {
                "Idle"
            } else {
                &snap.nav.routing_status
            },
        ),
    ]));
}

/// Fast telemetry fields shared by event-driven and periodic refreshes.
fn refresh_driving(ui: &Dashboard, snap: &UiSnapshot) {
    let c = &snap.cluster;
    let d = ui.global::<DesignState>();
    let parked = c.parked() && c.drive.speed_kmh <= 0;
    d.set_speed_text(if parked {
        "P".into()
    } else {
        c.drive.speed_kmh.max(0).to_string().into()
    });
    d.set_energy_pct(c.energy_pct());
    d.set_speed_unit_visible(!parked);
    d.set_power_text(format!("{:.1} KW", c.power_kw().abs()).into());
    d.set_power_chevron(c.drive.power_w != 0);
    d.set_reku_active(c.regenerating());
    d.set_reku_pct(c.regen_frac() * 100.0);
    d.set_overspeed(c.overspeed());
}

fn refresh_design(ui: &Dashboard, snap: &UiSnapshot, clock: &str, modem_state: i32) {
    let c = &snap.cluster;
    let d = ui.global::<DesignState>();
    refresh_driving(ui, snap);
    d.set_ambient_halo(false);
    d.set_indicator_mode(
        match c.vehicle.blinker {
            Blinker::Off => "off",
            Blinker::Left => "left",
            Blinker::Right => "right",
            Blinker::Both => "hazard",
        }
        .into(),
    );
    let battery = c.packs[0].charge_pct.or(c.packs[1].charge_pct);
    d.set_battery_present(battery.is_some());
    d.set_battery_pct(battery.unwrap_or(0) as f32);
    d.set_battery_big_text(
        battery
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "—".into())
            .into(),
    );
    d.set_battery_small_text(
        if c.dual_battery() {
            format!("{}%", c.packs[1].charge_pct.unwrap())
        } else {
            String::new()
        }
        .into(),
    );
    d.set_battery_dual(c.dual_battery());
    d.set_charging(c.charging());

    d.set_clock_text(clock.into());
    d.set_temperature_visible(c.vehicle.temp_c.is_some());
    d.set_temperature_text(
        c.vehicle
            .temp_c
            .map(|t| format!("{}°", t.round() as i64))
            .unwrap_or_default()
            .into(),
    );
    d.set_cold(c.vehicle.temp_c.is_some_and(|t| t <= 3.0));
    d.set_aux_visible(c.low_voltage.aux_voltage_mv.is_some_and(|mv| mv < 11700));
    d.set_cbb_visible(
        c.low_voltage.cb_present && c.low_voltage.cb_charge_pct.is_some_and(|p| p < 50),
    );
    d.set_fault_visible(c.engine_fault() || c.has_battery_fault());
    d.set_lamps_visible(false);
    d.set_engine_visible(c.engine_fault());
    d.set_hazard_visible(c.vehicle.blinker == Blinker::Both);
    d.set_turtle_visible(c.packs[0].low_soc);
    d.set_bluetooth_visible(c.connectivity.bluetooth_status.is_some());
    d.set_bluetooth_connected(c.connectivity.bluetooth_status.as_deref() == Some("connected"));
    d.set_cloud_visible(c.connectivity.cloud_status.is_some());
    d.set_cloud_connected(c.connectivity.cloud_status.as_deref() == Some("connected"));
    d.set_modem_visible(c.connectivity.internet_status.is_some());
    d.set_modem_state(modem_state);
    d.set_access_tech(
        c.connectivity
            .access_tech
            .clone()
            .unwrap_or_default()
            .into(),
    );
    let effective_road_name = c
        .nav
        .road_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(snap.nav.current_road_name.as_deref())
        .unwrap_or("");
    let effective_speed_limit = c
        .nav
        .speed_limit
        .as_deref()
        .filter(|s| s.parse::<u32>().is_ok_and(|n| n > 0))
        .or_else(|| {
            snap.nav
                .current_speed_limit
                .as_deref()
                .filter(|s| s.parse::<u32>().is_ok_and(|n| n > 0))
        })
        .unwrap_or("");
    d.set_road_name(effective_road_name.into());
    d.set_speed_limit(effective_speed_limit.into());
    d.set_road_layout(
        if snap.road_display == "street" && effective_road_name.is_empty() {
            "limit"
        } else {
            snap.road_display.as_str()
        }
        .into(),
    );
    d.set_range_text(
        c.range_km()
            .map(|km| format!("{km} KM"))
            .unwrap_or_else(|| "— KM".into())
            .into(),
    );
    d.set_trip_text(
        c.drive
            .trip_distance_m
            .map(|m| format!("{:.1}", m.max(0) as f64 / 1000.0))
            .unwrap_or_else(|| "—".into())
            .into(),
    );
    d.set_total_text(format!("{} KM", crate::viewmodel::total_text(c.drive.odometer_m)).into());
}

fn local_hhmm() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return "—:—".into();
        }
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

fn eta_hhmm(remaining_s: i64) -> String {
    if remaining_s <= 0 {
        return String::new();
    }
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let eta = now.saturating_add(remaining_s as libc::time_t);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&eta, &mut tm).is_null() {
            return String::new();
        }
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

#[cfg(all(test, feature = "map"))]
mod map_scheduler_tests {
    use super::*;

    fn req(lat: f64, lon: f64) -> MapRequest {
        MapRequest {
            camera: crate::mapstate::dash_camera(
                lat,
                lon,
                crate::mapstate::ZOOM_DEFAULT,
                0.0,
                false,
            ),
            course: 0.0,
            dark: true,
            view2d: false,
            route: None,
        }
    }

    #[test]
    fn prewarms_once_after_cluster_settle_and_refreshes_once_on_first_gps_fix() {
        let mut sched = MapScheduler::default();
        let t0 = Instant::now();
        let berlin = req(52.52, 13.405);
        let munich = req(48.137, 11.576);
        let munich2 = req(48.138, 11.577);

        // Too early after boot: stay silent so boot sweep is untouched.
        assert_eq!(
            sched.next_job(t0, false, false, false, berlin.clone()),
            None
        );
        assert_eq!(
            sched.next_job(
                t0 + Duration::from_millis(1000),
                false,
                false,
                false,
                berlin.clone()
            ),
            None
        );

        // After MAP_PREWARM_DELAY: submit one background prewarm.
        let job = sched
            .next_job(t0 + MAP_PREWARM_DELAY, false, false, false, berlin.clone())
            .expect("initial prewarm");
        assert!(job.prewarm);
        assert!(job.snap_camera);
        assert_eq!(job.request, berlin);

        // Subsequent cluster frames without GPS fix do not re-render.
        assert_eq!(
            sched.next_job(
                t0 + Duration::from_secs(5),
                false,
                false,
                true,
                berlin.clone()
            ),
            None
        );

        // First real GPS fix triggers one warm refresh in Cluster mode.
        let fix_job = sched
            .next_job(
                t0 + Duration::from_secs(6),
                false,
                true,
                true,
                munich.clone(),
            )
            .expect("first GPS fix prewarm refresh");
        assert!(fix_job.prewarm);
        assert!(fix_job.snap_camera);
        assert_eq!(fix_job.request, munich);

        // Ongoing GPS movement while still in Cluster mode does zero background rendering.
        assert_eq!(
            sched.next_job(
                t0 + Duration::from_secs(7),
                false,
                true,
                true,
                munich2.clone()
            ),
            None
        );

        // Switching to Map view snaps directly to the latest position.
        let live = sched
            .next_job(
                t0 + Duration::from_secs(8),
                true,
                true,
                true,
                munich2.clone(),
            )
            .expect("live map switch");
        assert!(!live.prewarm);
        assert!(live.snap_camera);
        assert_eq!(live.request, munich2);

        // Subsequent updates while staying on Map view interpolate smoothly.
        let munich3 = req(48.139, 11.578);
        let pan = sched
            .next_job(
                t0 + Duration::from_secs(9),
                true,
                true,
                true,
                munich3.clone(),
            )
            .expect("smooth pan on map");
        assert!(!pan.prewarm);
        assert!(!pan.snap_camera);
    }

    #[test]
    fn switching_to_map_forces_live_job_when_prewarm_did_not_produce_a_frame() {
        let mut sched = MapScheduler::default();
        let t0 = Instant::now();
        let berlin = req(52.52, 13.405);

        assert_eq!(
            sched.next_job(t0, false, false, false, berlin.clone()),
            None
        );
        let pre = sched
            .next_job(t0 + MAP_PREWARM_DELAY, false, false, false, berlin.clone())
            .expect("prewarm");
        assert!(pre.prewarm);

        // Prewarm skipped (e.g. map.mbtiles absent -> map_ready is still false).
        // Opening Map with the exact same request must submit a live job so errors/retries run.
        let live = sched
            .next_job(
                t0 + Duration::from_secs(3),
                true,
                false,
                false,
                berlin.clone(),
            )
            .expect("live job must run when map is not ready");
        assert!(!live.prewarm);
        assert!(live.snap_camera);
    }
}
