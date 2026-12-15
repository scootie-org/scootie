//! `scootie-ui` — the DBC dashboard binary.
//!
//! One process: the bus client, the dashboard service, the in-process backlight
//! controller, the Valhalla routing worker, the MapLibre worker, and the Slint
//! window. All blocking bus RPCs, backlight I/O, Valhalla HTTP queries, and map
//! rendering run off the Slint UI thread so the dashboard never stalls.

#[cfg(feature = "map")]
mod map_worker;
mod render;
mod snapshot;
mod system_info;
mod worker;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;

use crate::backlight::ServiceConfig as BacklightConfig;
use crate::geocoder::DEFAULT_GEOCODER_BIN;
use crate::routing::NavState;
use crate::viewmodel::Blinker;
use crate::{Screen, Service};

#[cfg(feature = "map")]
use self::map_worker::{map_request, start_map_worker, MapScheduler};
use self::render::apply_snapshot;
use self::snapshot::{UiBridge, UiCache, UiSnapshot};
use self::worker::{bus_worker_loop, reader_loop, WorkerEvent};

use scootie_ui_components::*;

#[cfg(all(feature = "desktop", not(feature = "map")))]
#[path = "../navigation_preview.rs"]
mod navigation_preview;

static SIGTERM: AtomicBool = AtomicBool::new(false);

const DEFAULT_MAP_DIR: &str = "/run/maps";
const DEFAULT_MBTILES: &str = "/run/maps/map.mbtiles";
const FALLBACK_MBTILES: &str = "/data/maps/map.mbtiles";

const BLINKER_INTERVAL: Duration = Duration::from_millis(20);
const MAP_LOADING_INTERVAL: Duration = Duration::from_millis(80);
/// Plausibility bound for a wall-clock blinker anchor (a blinker cannot be
/// older than a day in practice; anything older is stale or clock skew).
const MAX_BLINKER_ANCHOR_AGE_MS: u64 = 24 * 60 * 60 * 1_000;

/// Operating mode of the UI-thread animation timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IndicatorTimerMode {
    /// Stopped (0 Hz): neither turn indicators nor the map loading pulse is active.
    Stopped,
    /// 20 ms (50 Hz): turn/hazard indicator envelope active (and ticks map
    /// loading pulse every fourth tick when also loading).
    Blinker,
    /// 80 ms (12.5 Hz): map loading pulse only (`blinker == Blinker::Off`).
    MapLoading,
}

fn desired_indicator_mode(
    blinker: Blinker,
    screen: Screen,
    map_ready: bool,
    load_error_empty: bool,
) -> IndicatorTimerMode {
    if blinker != Blinker::Off {
        IndicatorTimerMode::Blinker
    } else if screen == Screen::Map && !map_ready && load_error_empty {
        IndicatorTimerMode::MapLoading
    } else {
        IndicatorTimerMode::Stopped
    }
}

/// Whether the kernel considers the clock synchronised (`STA_UNSYNC` clear).
///
/// Mirrors `scootie-update`'s check: chronyd clears `STA_UNSYNC` once synced
/// with `rtcsync` enabled. Before that, DBC wall time can be far from the MDB
/// wall time carried in `blinker:start_nanos`.
#[cfg(target_os = "linux")]
fn kernel_clock_synced() -> bool {
    // SAFETY: `modes == 0` makes adjtimex a pure read of the kernel's NTP
    // state into the zeroed struct we own.
    let mut tx: libc::timex = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::adjtimex(&mut tx) };
    rc >= 0 && tx.status & libc::STA_UNSYNC == 0
}

#[cfg(not(target_os = "linux"))]
fn kernel_clock_synced() -> bool {
    true
}

/// Resolve the current phase inside the blinker cycle from MDB's wall-clock
/// anchor, or `None` when the anchor cannot be trusted.
fn resolve_blinker_phase_ms(
    wall_ms: u64,
    clock_synced: bool,
    anchor_nanos: Option<u64>,
) -> Option<u64> {
    if !clock_synced {
        return None;
    }
    let anchor_nanos = anchor_nanos.filter(|&n| n > 0)?;
    let anchor_ms = anchor_nanos / 1_000_000;
    let elapsed_ms = wall_ms.checked_sub(anchor_ms)?;
    if elapsed_ms > MAX_BLINKER_ANCHOR_AGE_MS {
        return None;
    }
    Some(elapsed_ms % scootie_led::BLINK_CYCLE_MS)
}

/// Convert the trusted wall-clock anchor into a local monotonic origin.
///
/// Reducing to the cycle phase before subtracting avoids `Instant` underflow
/// after a short uptime; an untrusted or missing anchor falls back to `now`.
fn resolve_blinker_origin(
    now: Instant,
    wall_ms: u64,
    clock_synced: bool,
    anchor_nanos: Option<u64>,
) -> Instant {
    match resolve_blinker_phase_ms(wall_ms, clock_synced, anchor_nanos) {
        Some(phase_ms) => now
            .checked_sub(Duration::from_millis(phase_ms))
            .unwrap_or(now),
        None => now,
    }
}

struct IndicatorState {
    mode: IndicatorTimerMode,
    blinker: Blinker,
    screen: Screen,
    /// Cached anchor last adopted while the blinker was active.
    anchor_nanos: Option<u64>,
    /// Monotonic origin of phase 0 in the current cycle.
    phase_origin: Instant,
    loading_ticks: u8,
}

impl IndicatorState {
    fn new(now: Instant) -> Self {
        Self {
            mode: IndicatorTimerMode::Stopped,
            blinker: Blinker::Off,
            screen: Screen::Cluster,
            anchor_nanos: None,
            phase_origin: now,
            loading_ticks: 0,
        }
    }

    /// Adopt a new blinker state/anchor while active; ignore anchors while
    /// off and clear the cached one on the transition to off.
    fn update_blinker(
        &mut self,
        now: Instant,
        wall_ms: u64,
        clock_synced: bool,
        blinker: Blinker,
        anchor_nanos: Option<u64>,
    ) -> bool {
        if blinker == Blinker::Off {
            if self.blinker != Blinker::Off || self.anchor_nanos.is_some() {
                self.blinker = Blinker::Off;
                self.anchor_nanos = None;
                self.phase_origin = now;
                return true;
            }
            return false;
        }
        if blinker != self.blinker || anchor_nanos != self.anchor_nanos {
            self.blinker = blinker;
            self.anchor_nanos = anchor_nanos;
            self.phase_origin = resolve_blinker_origin(now, wall_ms, clock_synced, anchor_nanos);
            return true;
        }
        false
    }
}

fn sync_indicator_timer(
    ui: &Dashboard,
    timer: &Rc<slint::Timer>,
    state: &Rc<RefCell<IndicatorState>>,
    started: Instant,
    blinker: Blinker,
    blinker_start_nanos: Option<u64>,
    screen: Screen,
) {
    let map = ui.global::<Map>();
    let next_mode = desired_indicator_mode(
        blinker,
        screen,
        map.get_map_ready(),
        map.get_load_error().is_empty(),
    );
    let now = Instant::now();
    let wall_ms = wall_time_ms();

    let (mode_changed, timing_changed) = {
        let mut s = state.borrow_mut();
        let timing_changed = s.update_blinker(
            now,
            wall_ms,
            kernel_clock_synced(),
            blinker,
            blinker_start_nanos,
        );
        s.screen = screen;
        if s.mode == next_mode {
            (false, timing_changed)
        } else {
            s.mode = next_mode;
            s.loading_ticks = 0;
            (true, timing_changed)
        }
    };

    let current_level = |state: &Rc<RefCell<IndicatorState>>| {
        let s = state.borrow();
        crate::design_arc::blink_level(s.phase_origin.elapsed().as_millis() as u64)
    };

    if !mode_changed {
        if timing_changed && next_mode == IndicatorTimerMode::Blinker {
            ui.global::<DesignState>()
                .set_indicator_level(current_level(state));
        }
        return;
    }

    match next_mode {
        IndicatorTimerMode::Stopped => {
            timer.stop();
            ui.global::<DesignState>().set_indicator_level(0.0);
        }
        IndicatorTimerMode::Blinker | IndicatorTimerMode::MapLoading => {
            let interval = if next_mode == IndicatorTimerMode::Blinker {
                ui.global::<DesignState>()
                    .set_indicator_level(current_level(state));
                BLINKER_INTERVAL
            } else {
                ui.global::<DesignState>().set_indicator_level(0.0);
                MAP_LOADING_INTERVAL
            };
            let ui_weak = ui.as_weak();
            let timer_cb = Rc::clone(timer);
            let state_cb = Rc::clone(state);
            timer.start(slint::TimerMode::Repeated, interval, move || {
                let Some(ui) = ui_weak.upgrade() else {
                    timer_cb.stop();
                    return;
                };
                let map = ui.global::<Map>();
                let map_ready = map.get_map_ready();
                let load_error_empty = map.get_load_error().is_empty();

                let (blinker, screen, phase_origin, stop_now, tick_loading) = {
                    let mut s = state_cb.borrow_mut();
                    let want =
                        desired_indicator_mode(s.blinker, s.screen, map_ready, load_error_empty);
                    if want == IndicatorTimerMode::Stopped {
                        s.mode = IndicatorTimerMode::Stopped;
                        (s.blinker, s.screen, s.phase_origin, true, false)
                    } else {
                        let map_loading = s.screen == Screen::Map && !map_ready && load_error_empty;
                        let tick_loading = match s.mode {
                            IndicatorTimerMode::MapLoading => map_loading,
                            IndicatorTimerMode::Blinker if map_loading => {
                                s.loading_ticks = s.loading_ticks.wrapping_add(1);
                                if s.loading_ticks >= 4 {
                                    s.loading_ticks = 0;
                                    true
                                } else {
                                    false
                                }
                            }
                            IndicatorTimerMode::Blinker => {
                                s.loading_ticks = 0;
                                false
                            }
                            _ => false,
                        };
                        (s.blinker, s.screen, s.phase_origin, false, tick_loading)
                    }
                };

                if stop_now {
                    timer_cb.stop();
                    ui.global::<DesignState>().set_indicator_level(0.0);
                    return;
                }

                if tick_loading && screen == Screen::Map {
                    map.set_loading_phase((started.elapsed().as_millis() % 1600) as f32 / 1600.0);
                }

                if blinker != Blinker::Off {
                    ui.global::<DesignState>()
                        .set_indicator_level(crate::design_arc::blink_level(
                            phase_origin.elapsed().as_millis() as u64,
                        ));
                }
            });
        }
    }
}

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

fn wall_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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

const USAGE: &str =
    "usage: scootie-ui [--socket PATH] [--sensor-path PATH] [--backlight-path PATH]";

struct AppletArgs {
    socket: PathBuf,
    backlight_cfg: BacklightConfig,
    #[cfg(all(feature = "desktop", not(feature = "map")))]
    navigation_preview: bool,
}

fn parse_applet_args(args: &[String]) -> Result<AppletArgs, scootie_bus::args::ArgError> {
    let mut socket = PathBuf::from(scootie_bus::DEFAULT_SOCKET);
    let mut backlight_cfg = BacklightConfig::default();
    #[cfg(all(feature = "desktop", not(feature = "map")))]
    let mut navigation_preview = false;

    let mut parser = scootie_bus::args::Parser::from_argv(args);
    while let Some(arg) = parser.next_arg()? {
        match arg {
            scootie_bus::args::Arg::Flag(flag) => match flag.as_ref() {
                "--socket" => socket = PathBuf::from(parser.take_value("--socket")?),
                #[cfg(all(feature = "desktop", not(feature = "map")))]
                "--navigation-preview" => {
                    navigation_preview = parser.take_bool("--navigation-preview")?;
                }
                "--sensor-path" => {
                    backlight_cfg.sensor_path =
                        Some(PathBuf::from(parser.take_value("--sensor-path")?));
                }
                "--backlight-path" => {
                    backlight_cfg.backlight_path =
                        PathBuf::from(parser.take_value("--backlight-path")?);
                }
                other => return Err(parser.unknown_flag(other)),
            },
            scootie_bus::args::Arg::Positional(other) => {
                return Err(scootie_bus::args::ArgError::UnexpectedPositional(
                    other.to_string(),
                ));
            }
        }
    }

    Ok(AppletArgs {
        socket,
        backlight_cfg,
        #[cfg(all(feature = "desktop", not(feature = "map")))]
        navigation_preview,
    })
}

/// The applet entry point.
pub fn applet_main(args: Vec<String>) -> i32 {
    let AppletArgs {
        socket,
        mut backlight_cfg,
        #[cfg(all(feature = "desktop", not(feature = "map")))]
        navigation_preview,
    } = match parse_applet_args(&args) {
        Ok(parsed) => parsed,
        Err(scootie_bus::args::ArgError::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Err(err) => {
            let prog = scootie_bus::args::prog_name(&args, "scootie-ui");
            eprintln!("{prog}: {err}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    eprintln!(
        "scootie-ui: main entered after {} ms (since exec)",
        ms_since_exec()
    );

    if backlight_cfg.sensor_path.is_none() {
        let iio = PathBuf::from(crate::backlight::DEFAULT_SENSOR_PATH);
        backlight_cfg.sensor_path = iio.exists().then_some(iio);
    }

    let stop = match scootie_bus::StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("scootie-ui: eventfd: {e}");
            return 1;
        }
    };
    let (_sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SIGTERM, &stop);

    let ui = match Dashboard::new() {
        Ok(ui) => ui,
        Err(e) => {
            eprintln!("scootie-ui: slint window: {e}");
            return 1;
        }
    };
    eprintln!(
        "scootie-ui: fonts registered after {} ms (since exec)",
        ms_since_exec()
    );

    // Clear design defaults immediately; the cluster is the first frame.
    let ui_cache = Rc::new(RefCell::new(UiCache::default()));
    let shown_first_frame = Rc::new(Cell::new(false));
    let initial =
        UiSnapshot::from_service(&Service::new(), NavState::default(), local_hhmm(), false);
    apply_snapshot(&ui, &initial, &mut ui_cache.borrow_mut());
    ui.set_screen(Screen::Cluster.index());
    ui.global::<DesignState>().set_animate_telemetry(true);
    ui.global::<Menu>().set_animate(true);
    ui.global::<Map>().set_animate(true);
    #[cfg(not(feature = "map"))]
    ui.global::<Map>().set_load_error("Map unavailable".into());

    let map_ready = Arc::new(AtomicBool::new(false));
    #[cfg(all(feature = "desktop", not(feature = "map")))]
    if navigation_preview {
        navigation_preview::seed(&ui);
        map_ready.store(true, Ordering::Release);
    }

    let started = Instant::now();
    // Stopped by default (0 Hz idle); started on demand at 40 ms for active
    // turn/hazard blinkers or 80 ms while the map loading pulse is visible.
    let indicators = Rc::new(slint::Timer::default());
    let indicator_state = Rc::new(RefCell::new(IndicatorState::new(started)));

    let (worker_tx, worker_rx) = mpsc::channel::<WorkerEvent>();

    #[cfg(feature = "map")]
    let map_worker = Arc::new(start_map_worker(
        &ui,
        Arc::clone(&map_ready),
        worker_tx.clone(),
    ));
    #[cfg(feature = "map")]
    let map_scheduler = Rc::new(RefCell::new(MapScheduler::default()));

    let reader_tx = worker_tx.clone();
    let routing_tx = worker_tx.clone();
    let reader_socket = socket.clone();
    let reader_stop = stop.clone();
    let _ = thread::Builder::new()
        .name("bus-reader".to_string())
        .spawn(move || reader_loop(reader_socket, reader_tx, started, reader_stop));

    let ui_weak = ui.as_weak();
    let snapshot_slot = Arc::new(Mutex::new(None::<UiSnapshot>));
    let snapshot_pending = Arc::new(AtomicBool::new(false));

    {
        let slot = Arc::clone(&snapshot_slot);
        let pending = Arc::clone(&snapshot_pending);
        let cache = ui_cache.clone();
        let shown_first_frame = shown_first_frame.clone();
        let indicators = Rc::clone(&indicators);
        let indicator_state = Rc::clone(&indicator_state);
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
            apply_snapshot(&ui, &snap, &mut cache.borrow_mut());
            sync_indicator_timer(
                &ui,
                &indicators,
                &indicator_state,
                started,
                snap.cluster.vehicle.blinker,
                snap.cluster.vehicle.blinker_start_nanos,
                snap.screen,
            );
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
    let worker_stop = stop.clone();
    let _ = thread::Builder::new()
        .name("bus-worker".to_string())
        .spawn(move || {
            bus_worker_loop(
                socket,
                backlight_cfg,
                worker_rx,
                routing_tx,
                started,
                worker_stop,
                map_ready,
                bridge,
            );
        });

    if let Err(e) = ui.run() {
        eprintln!("scootie-ui: event loop: {e}");
    }
    stop.stop();
    indicators.stop();
    0
}

#[cfg(test)]
mod applet_idle_tests {
    use super::*;
    use crate::applet::worker::{next_minute_delay_ms, plan_next_wakeup};

    #[test]
    fn blinker_origin_helper_guards_sync_skew_and_modulo() {
        let wall = 1_700_000_100_000u64;
        let anchor = (wall - 30_000) * 1_000_000;
        assert_eq!(
            resolve_blinker_phase_ms(wall, true, Some(anchor)),
            Some(400)
        );
        assert_eq!(resolve_blinker_phase_ms(wall, false, Some(anchor)), None);
        assert_eq!(resolve_blinker_phase_ms(wall, true, None), None);
        assert_eq!(resolve_blinker_phase_ms(wall, true, Some(0)), None);
        // DBC behind MDB: negative elapsed.
        let future = (wall + 1) * 1_000_000;
        assert_eq!(resolve_blinker_phase_ms(wall, true, Some(future)), None);
        // DBC far ahead / stale anchor: beyond the 24 h compatibility cap.
        let too_old = (wall - (MAX_BLINKER_ANCHOR_AGE_MS + 1)) * 1_000_000;
        assert_eq!(resolve_blinker_phase_ms(wall, true, Some(too_old)), None);
        let edge = (wall - MAX_BLINKER_ANCHOR_AGE_MS) * 1_000_000;
        assert_eq!(
            resolve_blinker_phase_ms(wall, true, Some(edge)),
            Some(MAX_BLINKER_ANCHOR_AGE_MS % scootie_led::BLINK_CYCLE_MS)
        );
        // A long-running hazard anchor reduces to its cycle phase.
        let old = (wall - (30_801 + 20 * 800)) * 1_000_000;
        assert_eq!(resolve_blinker_phase_ms(wall, true, Some(old)), Some(401));

        let now = Instant::now();
        assert_eq!(
            resolve_blinker_origin(now, wall, true, Some(anchor)),
            now.checked_sub(Duration::from_millis(400)).unwrap()
        );
        assert_eq!(resolve_blinker_origin(now, wall, false, Some(anchor)), now);
        assert_eq!(resolve_blinker_origin(now, wall, true, None), now);
    }

    #[test]
    fn indicator_state_ignores_anchor_changes_while_off_and_clears_on_off() {
        let t0 = Instant::now();
        let wall = 1_700_000_100_000u64;
        let anchor = (wall - 2_000) * 1_000_000;
        let mut state = IndicatorState::new(t0);
        assert!(state.update_blinker(t0, wall, true, Blinker::Left, Some(anchor)));
        assert_eq!(state.anchor_nanos, Some(anchor));
        assert_eq!(
            state.phase_origin,
            t0.checked_sub(Duration::from_millis(2_000 % 800)).unwrap()
        );
        // Off clears the cached anchor even if the stale one is still supplied.
        assert!(state.update_blinker(t0, wall, true, Blinker::Off, Some(anchor)));
        assert_eq!(state.blinker, Blinker::Off);
        assert_eq!(state.anchor_nanos, None);
        // Further Off/old-anchor snapshots do nothing.
        assert!(!state.update_blinker(t0, wall, true, Blinker::Off, Some(anchor)));
        assert_eq!(state.anchor_nanos, None);
    }

    #[test]
    fn indicator_timer_mode_is_stopped_when_idle_and_gated_by_blinker_or_map_loading() {
        assert_eq!(
            desired_indicator_mode(Blinker::Off, Screen::Cluster, false, true),
            IndicatorTimerMode::Stopped
        );
        assert_eq!(
            desired_indicator_mode(Blinker::Off, Screen::Map, true, true),
            IndicatorTimerMode::Stopped
        );
        assert_eq!(
            desired_indicator_mode(Blinker::Off, Screen::Map, false, false),
            IndicatorTimerMode::Stopped
        );
        assert_eq!(
            desired_indicator_mode(Blinker::Off, Screen::Map, false, true),
            IndicatorTimerMode::MapLoading
        );
        assert_eq!(
            desired_indicator_mode(Blinker::Left, Screen::Cluster, false, true),
            IndicatorTimerMode::Blinker
        );
        assert_eq!(
            desired_indicator_mode(Blinker::Both, Screen::Map, false, true),
            IndicatorTimerMode::Blinker
        );
    }

    #[test]
    fn idle_worker_sleeps_until_wall_clock_minute_boundary() {
        let svc = Service::new();
        let started = Instant::now();
        let now = started + Duration::from_secs(10);
        // 15.250 s past the minute -> 44.750 s + 20 ms slack until next minute.
        let wall_ms = 1_700_000_040_000 + 15_250;
        let plan = plan_next_wakeup(started, now, 10_000, wall_ms, &svc, None, None, false);
        assert_eq!(plan.service_due_at, None);
        assert_eq!(plan.backlight_due_at, None);
        assert_eq!(plan.prewarm_due_at, None);
        assert_eq!(
            plan.at.duration_since(now),
            Duration::from_millis(next_minute_delay_ms(wall_ms))
        );
        assert_eq!(next_minute_delay_ms(wall_ms), 44_770);
    }

    #[test]
    fn sonar_cadence_only_runs_on_map_without_recent_fix_when_map_is_ready() {
        let started = Instant::now();
        let now = started + Duration::from_millis(1_050);
        let wall_ms = 1_700_000_040_000;

        // Cluster screen: no sonar wakeup.
        let mut svc = Service::new();
        let p_cluster = plan_next_wakeup(started, now, 1_050, wall_ms, &svc, None, None, true);
        assert_eq!(p_cluster.service_due_at, None);

        // Switch to Map screen (no GPS fix):
        let mut broker_map = scootie_bus::broker::Hash::new();
        broker_map.insert(
            "state".into(),
            scootie_bus::broker::Val::Text("parked".into()),
        );
        // Force Map screen via public shortcut/menu or direct Service verb:
        // Use a mock in-memory bus to switch to Map.
        let _ = broker_map;
        // On Map with map_ready = false: no sonar wakeup yet.
        let mut dev = worker::WorkerDisplay;
        let dir = std::env::temp_dir().join(format!("scootie-ui-sonar-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("bus.sock");
        let broker = Arc::new(scootie_bus::broker::Broker::new(
            scootie_bus::settings::Schema::load(),
            dir.join("settings.toml"),
        ));
        let _ = broker.seed_settings();
        let listener = scootie_bus::broker::bind(&sock).unwrap();
        let stop = scootie_bus::StopHandle::new().unwrap();
        let b_stop = stop.clone();
        let _h = thread::spawn(move || {
            let _ = scootie_bus::broker::serve_listeners(broker, Some(listener), None, b_stop);
        });
        let mut client = scootie_bus::client::Client::connect(&sock).unwrap();
        client
            .state_push(
                scootie_bus::state_keys_capnp::StateKey::Settings,
                &[(
                    "scooter.onboarding-completed".into(),
                    scootie_bus::broker::Val::Bool(true),
                )],
            )
            .unwrap();
        client
            .state_push(
                scootie_bus::state_keys_capnp::StateKey::Vehicle,
                &[(
                    "state".into(),
                    scootie_bus::broker::Val::Text("ready-to-drive".into()),
                )],
            )
            .unwrap();
        svc.start(&mut client, &mut dev, 0).unwrap();
        svc.pump(&mut client, &mut dev).unwrap();
        assert_eq!(svc.screen(), Screen::Cluster);

        // Seatbox long-tap opens shortcut with "view" selected, release activates Map.
        svc.handle_inbound_at(
            100,
            &mut client,
            &mut dev,
            scootie_bus::client::Inbound::Notification(
                scootie_bus::client::Notification::TopicEntry {
                    topic: crate::consts::TOPIC_BUTTONS.into(),
                    seq: 1,
                    payload: b"seatbox:on".to_vec(),
                },
            ),
        )
        .unwrap();
        svc.advance_to(100 + crate::input::LONG_TAP_MS, &mut client, &mut dev)
            .unwrap();
        assert!(svc.shortcut_visible());
        let release_ms = 100 + crate::input::LONG_TAP_MS + 50;
        svc.handle_inbound_at(
            release_ms,
            &mut client,
            &mut dev,
            scootie_bus::client::Inbound::Notification(
                scootie_bus::client::Notification::TopicEntry {
                    topic: crate::consts::TOPIC_BUTTONS.into(),
                    seq: 2,
                    payload: b"seatbox:off".to_vec(),
                },
            ),
        )
        .unwrap();
        assert_eq!(svc.screen(), Screen::Map);

        // Map not ready yet -> no sonar wakeup.
        let now = started + Duration::from_millis(release_ms);
        let p_not_ready =
            plan_next_wakeup(started, now, release_ms, wall_ms, &svc, None, None, false);
        assert_eq!(p_not_ready.service_due_at, None);

        // Map ready & no GPS fix -> 200 ms sonar cadence.
        let p_sonar = plan_next_wakeup(started, now, release_ms, wall_ms, &svc, None, None, true);
        let expected_rem = 200 - (release_ms % 200);
        assert_eq!(
            p_sonar.service_due_at,
            Some(now + Duration::from_millis(expected_rem))
        );

        // Auto-lock countdown wakeup (when parked): schedules window entry then 1 s ticks.
        client
            .state_push(
                scootie_bus::state_keys_capnp::StateKey::Vehicle,
                &[
                    (
                        "state".into(),
                        scootie_bus::broker::Val::Text("parked".into()),
                    ),
                    (
                        "auto-standby-deadline".into(),
                        scootie_bus::broker::Val::Int(1_700_000_200),
                    ),
                ],
            )
            .unwrap();
        svc.pump(&mut client, &mut dev).unwrap();
        // 160 s left -> enters 60 s window in 100 s (+20 ms slack).
        assert_eq!(
            svc.auto_lock_next_wakeup_ms(1_700_000_040_000),
            Some(100_020)
        );
        // 30.250 s left -> next 1 s tick in 750 ms (+20 ms slack).
        assert_eq!(svc.auto_lock_next_wakeup_ms(1_700_000_169_250), Some(770));

        stop.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_snapshot_diff_and_screen_gating_preserve_exact_state() {
        let mut svc = Service::new();
        let snap1 = UiSnapshot::from_service(&svc, NavState::default(), "12:00".into(), false);
        let snap2 = UiSnapshot::from_service(&svc, NavState::default(), "12:00".into(), false);
        assert_eq!(snap1, snap2);
        // On Cluster, sonar_phase is clamped to 0.0 regardless of clock so identical
        // snapshots compare equal across ticks.
        assert_eq!(snap1.sonar_phase, 0.0);

        let snap_min = UiSnapshot::from_service(&svc, NavState::default(), "12:01".into(), false);
        assert_ne!(snap1, snap_min);
        let _ = &mut svc;
    }
}
