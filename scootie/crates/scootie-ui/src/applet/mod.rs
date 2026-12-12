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
use std::time::{Duration, Instant};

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

slint::include_modules!();

#[cfg(all(feature = "desktop", not(feature = "map")))]
#[path = "../navigation_preview.rs"]
mod navigation_preview;

static SIGTERM: AtomicBool = AtomicBool::new(false);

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

    // Clear design defaults immediately; the cluster is the first frame.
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
