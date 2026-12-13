//! The backlight poll loop: illuminance source, overrides, mode, and bus
//! publishing, driven in-process by `scootie-ui`.
//!
//! The sensor's one-shot conversion takes 1.3–2.1 s on the DBC, so it is read
//! by a dedicated sampler thread (`start_sensor_sampler`) and the 50 ms loop
//! only ever consults the cached sample — the event loop must never block on
//! i2c.

use parking_lot::{Condvar, Mutex};
use scootie_bus::state_keys_capnp::StateKey;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::backlight::bus::{
    Bus, F_BACKLIGHT, F_BACKLIGHT_ENABLED, F_BRIGHTNESS, S_BACKLIGHT_MODE,
};
use crate::backlight::manager::{Device, Manager, Point, SysfsBacklight};

pub const DEFAULT_CURVE: &[Point] = &[
    Point {
        lux: 0.0,
        brightness: 400,
    },
    Point {
        lux: 0.5,
        brightness: 1300,
    },
    Point {
        lux: 1.0,
        brightness: 2200,
    },
    Point {
        lux: 2.0,
        brightness: 2900,
    },
    Point {
        lux: 5.0,
        brightness: 4000,
    },
    Point {
        lux: 10.0,
        brightness: 5200,
    },
    Point {
        lux: 20.0,
        brightness: 7000,
    },
    Point {
        lux: 35.0,
        brightness: 8600,
    },
    Point {
        lux: 50.0,
        brightness: 9600,
    },
    Point {
        lux: 80.0,
        brightness: 10240,
    },
];
pub const DEFAULT_BACKLIGHT_PATH: &str = "/sys/class/backlight/backlight/brightness";
/// The DBC's IIO illuminance input path, used whenever the sysfs node exists.
pub const DEFAULT_SENSOR_PATH: &str = "/sys/bus/iio/devices/iio:device0/in_illuminance_input";
pub const DEFAULT_POLL_MS: u64 = 50;
/// How often the sampler thread refreshes the cached illuminance. One one-shot
/// read takes ~0.17 s at the shortened integration time, so this keeps the
/// sensor's i2c duty cycle low while the cache stays far fresher than the
/// staleness bound.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// A cached sample older than this is not trusted. It only takes a sample the
/// sampler thread stopped refreshing (a wedged i2c read) to cross it, so the
/// UI degrades to the bus source instead of freezing on a stale reading.
pub const SENSOR_STALE_AFTER: Duration = Duration::from_secs(3);
pub const DEFAULT_LUX_ALPHA: f64 = 0.1;
pub const DEFAULT_RAMP_RATE: f64 = 0.05;
/// Publish a lux reading only when it moved by at least this much.
pub const LUX_PUBLISH_DELTA: f64 = 0.5;
/// Publish `dashboard.backlight` only on a change of at least this much.
pub const BACKLIGHT_PUBLISH_DELTA: i32 = 100;

/// One illuminance reading and the moment it was taken.
#[derive(Clone, Copy, Debug)]
struct Sample {
    lux: f64,
    at: Instant,
}

/// The sampler thread's cache, handed to the service that reads it from the
/// event loop. `Mutex<Option<_>>` rather than `RwLock`: one writer per second
/// and one uncontended reader per tick make the cheapest lock the right one.
type SampleSlot = Arc<Mutex<Option<Sample>>>;

/// This tick's lux and whether it came from the IIO sensor — the only source
/// this service republishes as `dashboard.brightness`.
#[derive(Clone, Copy, Debug)]
struct Lux {
    value: f64,
    from_sensor: bool,
}

/// One synchronous sensor read: a 1.3–2.1 s one-shot conversion on the DBC at
/// the default integration time. Only the sampler thread (and the test seam)
/// may call it — never [`Service::tick`].
fn read_sensor(path: &Path) -> Result<f64, String> {
    let data = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read sensor {}: {e}", path.display()))?;
    data.trim()
        .parse()
        .map_err(|e| format!("invalid sensor value: {e}"))
}

fn store_sample(slot: &SampleSlot, lux: f64) {
    *slot.lock() = Some(Sample {
        lux,
        at: Instant::now(),
    });
}

#[derive(Clone, Debug)]
pub struct ServiceConfig {
    /// The IIO illuminance input. Empty/`None` means read `dashboard.brightness`.
    pub sensor_path: Option<PathBuf>,
    pub backlight_path: PathBuf,
    pub poll_ms: u64,
    pub ramp_rate: f64,
    pub lux_alpha: f64,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            sensor_path: None,
            backlight_path: PathBuf::from(DEFAULT_BACKLIGHT_PATH),
            poll_ms: DEFAULT_POLL_MS,
            ramp_rate: DEFAULT_RAMP_RATE,
            lux_alpha: DEFAULT_LUX_ALPHA,
        }
    }
}

pub struct Service {
    config: ServiceConfig,
    manager: Manager,
    last_published_brightness: Option<i32>,
    last_published_lux: Option<f64>,
    last_lux: Option<f64>,
    last_lux_error: Option<String>,
    manual_settled: Option<i32>,
    backlight_disabled: bool,
    mode: String,
    /// Latest illuminance sample, filled by the sampler thread.
    sample: SampleSlot,
    sampler_stop: Arc<(Mutex<bool>, Condvar)>,
    sampler: Option<std::thread::JoinHandle<()>>,
}

impl Service {
    pub fn new(config: ServiceConfig) -> Service {
        let device = Box::new(SysfsBacklight::new(config.backlight_path.clone()));
        Service::with_device(config, device)
    }

    /// Build with an injected panel writer (host tests, or a future non-sysfs
    /// panel).
    pub fn with_device(config: ServiceConfig, device: Box<dyn Device>) -> Service {
        let manager = Manager::new(device, DEFAULT_CURVE, config.ramp_rate, config.lux_alpha);
        Service {
            config,
            manager,
            last_published_brightness: None,
            last_published_lux: None,
            last_lux: None,
            last_lux_error: None,
            manual_settled: None,
            backlight_disabled: false,
            mode: "auto".to_string(),
            sample: Arc::new(Mutex::new(None)),
            sampler_stop: Arc::new((Mutex::new(false), Condvar::new())),
            sampler: None,
        }
    }

    /// Start the off-loop illuminance sampler. The binary calls this once,
    /// right after construction; from then on [`Service::tick`] reads only the
    /// cache, never the sensor filesystem.
    ///
    /// A no-op without a sensor: the bus source is a cheap state read.
    ///
    /// The OPT3001's integration time is shortened first, best-effort. At the
    /// default 0.8 s a one-shot conversion blocks the reader for 1.3–2.1 s, so
    /// a sampler would hold the i2c bus essentially 100 % of the time even at
    /// [`SAMPLE_INTERVAL`]; at 0.1 s one read takes ~0.17 s, about 17 % duty.
    /// Measured on the DBC: 2.06 s → 0.17 s. A failed write (absent or
    /// read-only node) costs power only, never correctness, so it is ignored.
    pub fn start_sensor_sampler(&mut self) {
        self.start_sensor_sampler_with_wake(None);
    }

    /// Start the off-loop illuminance sampler, invoking `wake` whenever a new
    /// sample differs noticeably from the previous reading so an idle worker
    /// wakes only when ambient light changes.
    pub fn start_sensor_sampler_with_wake(&mut self, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        if self.sampler.is_some() {
            return;
        }
        let Some(path) = self.config.sensor_path.clone() else {
            return;
        };
        let _ = std::fs::write(
            path.with_file_name("in_illuminance_integration_time"),
            "0.1",
        );
        *self.sampler_stop.0.lock() = false;
        let slot = Arc::clone(&self.sample);
        let stop = Arc::clone(&self.sampler_stop);
        let spawned = std::thread::Builder::new()
            .name("illuminance-sampler".to_string())
            .spawn(move || {
                let (lock, cvar) = &*stop;
                let mut last_notified: Option<f64> = None;
                let mut last_error: Option<String> = None;
                loop {
                    if *lock.lock() {
                        break;
                    }
                    match read_sensor(&path) {
                        Ok(lux) => {
                            if last_error.take().is_some() {
                                crate::ui_log!("illuminance sensor recovered");
                            }
                            store_sample(&slot, lux);
                            if let Some(ref cb) = wake {
                                if last_notified.is_none_or(|prev| (lux - prev).abs() >= 0.05) {
                                    last_notified = Some(lux);
                                    cb();
                                }
                            }
                        }
                        Err(e) => {
                            let was_ok = last_error.is_none();
                            if last_error.as_deref() != Some(e.as_str()) {
                                crate::ui_log!("failed to read illuminance: {e}");
                                last_error = Some(e);
                            }
                            if was_ok {
                                *slot.lock() = None;
                                last_notified = None;
                                if let Some(ref cb) = wake {
                                    cb();
                                }
                            }
                        }
                    }
                    let mut stopped = lock.lock();
                    if !*stopped {
                        cvar.wait_for(&mut stopped, SAMPLE_INTERVAL);
                    }
                    if *stopped {
                        break;
                    }
                }
            });
        match spawned {
            Ok(handle) => self.sampler = Some(handle),
            Err(e) => crate::ui_log!("failed to start the illuminance sampler: {e}"),
        }
    }

    /// Test seam: read the sensor once on the calling thread and cache it, the
    /// way the sampler thread does in the binary. Keeps the loop tests
    /// synchronous while `tick` stays filesystem-free.
    #[cfg(test)]
    fn refresh_sensor_now(&mut self) -> Result<f64, String> {
        let path = self
            .config
            .sensor_path
            .clone()
            .ok_or_else(|| "no sensor configured".to_string())?;
        let lux = read_sensor(&path)?;
        store_sample(&self.sample, lux);
        Ok(lux)
    }

    pub fn poll_ms(&self) -> u64 {
        self.config.poll_ms
    }

    /// Next control-loop deadline.
    ///
    /// Returns `Some(now_ms + poll_ms)` only while brightness is actively
    /// ramping or auto-EMA smoothing is still converging. Disabled panels,
    /// settled manual modes, and converged auto modes return `None` so the
    /// caller can sleep at 0 Hz until a bus or illuminance change wakes it.
    pub fn next_deadline(&self, now_ms: u64) -> Option<u64> {
        if self.backlight_disabled {
            return None;
        }
        let manual = match self.mode.as_str() {
            "low" => Some(1300),
            "medium" => Some(4000),
            "high" => Some(10240),
            _ => None,
        };
        if let Some(level) = manual {
            if self.manual_settled == Some(level) && self.manager.output() == level {
                return None;
            }
            return Some(now_ms.saturating_add(self.config.poll_ms));
        }
        if self.manager.is_ramping() {
            return Some(now_ms.saturating_add(self.config.poll_ms));
        }
        if let Some(lux) = self.last_lux {
            if (lux - self.manager.smoothed_lux()).abs() > 0.01 {
                return Some(now_ms.saturating_add(self.config.poll_ms));
            }
        }
        None
    }

    pub fn manager(&self) -> &Manager {
        &self.manager
    }

    pub fn mode(&self) -> &str {
        &self.mode
    }

    pub fn backlight_disabled(&self) -> bool {
        self.backlight_disabled
    }

    /// Stop the illuminance sampler thread and join it cleanly.
    ///
    /// Leaves the panel brightness as-is so shutdown or hibernation never
    /// flashes a disabled backlight back on.
    pub fn stop(&mut self) {
        let (lock, cvar) = &*self.sampler_stop;
        *lock.lock() = true;
        cvar.notify_all();
        if let Some(handle) = self.sampler.take() {
            let _ = handle.join();
        }
    }

    /// One poll: overrides, mode refresh, adjustment and publishing. The binary
    /// calls this every [`ServiceConfig::poll_ms`]; tests call it directly.
    pub fn tick(&mut self, bus: &mut dyn Bus) {
        self.check_override(bus);
        self.refresh_mode(bus);
        if self.backlight_disabled {
            self.last_lux = None;
            self.manual_settled = None;
            return;
        }

        // A manual level is a deliberate choice and must not depend on the
        // sensor: apply it even when the illuminance read fails (or there is no
        // sensor at all). Auto mode is the only path that needs lux.
        let manual = match self.mode.as_str() {
            "low" => Some(1300),
            "medium" => Some(4000),
            "high" => Some(10240),
            _ => None,
        };
        let (lux, result) = match manual {
            Some(level) => {
                self.last_lux = None;
                let r = self.manager.apply_manual(level);
                if r.is_ok() {
                    self.manual_settled = Some(level);
                }
                (None, r)
            }
            None => {
                let lux = match self.read_lux(bus) {
                    Ok(lux) => {
                        self.last_lux_error = None;
                        lux
                    }
                    Err(e) => {
                        if self.last_lux_error.as_deref() != Some(e.as_str()) {
                            crate::ui_log!("failed to read illuminance: {e}");
                            self.last_lux_error = Some(e);
                        }
                        return;
                    }
                };
                self.manual_settled = None;
                let r = self.manager.adjust_backlight(lux.value);
                if r.is_ok() {
                    self.last_lux = Some(lux.value);
                }
                (Some(lux), r)
            }
        };
        if let Err(e) = result {
            crate::ui_log!("failed to set backlight: {e}");
            return;
        }

        // When the IIO sensor is the source, this service owns
        // `dashboard.brightness` too, publishing the raw reading rather than
        // the EMA state used for the ramp. A bus fallback is not republished:
        // the value already came from there.
        if let Some(Lux { value: lux, .. }) = lux.filter(|l| l.from_sensor) {
            let should = match self.last_published_lux {
                None => true,
                Some(last) => (lux - last).abs() >= LUX_PUBLISH_DELTA,
            };
            if should {
                match bus.set(StateKey::Dashboard, F_BRIGHTNESS, &format!("{lux:.2}")) {
                    Ok(()) => self.last_published_lux = Some(lux),
                    Err(e) => crate::ui_log!("failed to publish brightness: {e}"),
                }
            }
        }

        let brightness = self.manager.output();
        let should = match self.last_published_brightness {
            None => true,
            Some(last) => (brightness - last).abs() >= BACKLIGHT_PUBLISH_DELTA,
        };
        if should {
            match bus.set(StateKey::Dashboard, F_BACKLIGHT, &brightness.to_string()) {
                Ok(()) => self.last_published_brightness = Some(brightness),
                Err(e) => crate::ui_log!("failed to publish backlight: {e}"),
            }
        }
    }

    fn check_override(&mut self, bus: &mut dyn Bus) {
        let enabled = match bus.get(StateKey::Dashboard, F_BACKLIGHT_ENABLED) {
            Ok(Some(v)) => v == "true",
            // The key is absent until something disables it.
            Ok(None) => true,
            Err(e) => {
                crate::ui_log!("failed to check backlight-enabled: {e}");
                return;
            }
        };
        if !enabled && !self.backlight_disabled {
            self.backlight_disabled = true;
            match self.manager.force_off() {
                Ok(()) => crate::ui_log!("backlight disabled"),
                Err(e) => crate::ui_log!("failed to force backlight off: {e}"),
            }
        } else if enabled && self.backlight_disabled {
            self.backlight_disabled = false;
            crate::ui_log!("backlight enabled, resuming auto-adjustment");
        }
    }

    fn refresh_mode(&mut self, bus: &mut dyn Bus) {
        match bus.get(StateKey::Settings, S_BACKLIGHT_MODE) {
            Ok(Some(mode)) => {
                if mode != self.mode {
                    self.mode = mode;
                    crate::ui_log!("backlight mode: {}", self.mode);
                }
            }
            Ok(None) => {}
            Err(e) => crate::ui_log!("failed to read backlight mode: {e}"),
        }
    }

    /// This tick's lux. With a sensor configured this only reads the sampler's
    /// cache: a one-shot OPT3001 read blocks for 1.3–2.1 s, and doing it here
    /// stalled the UI's whole event loop (15 s to a repaint on the DBC). A
    /// sample older than [`SENSOR_STALE_AFTER`] — or none yet, e.g. during the
    /// first conversions after start — falls back to the bus source, the
    /// pre-existing `dashboard.brightness` path.
    fn read_lux(&self, bus: &mut dyn Bus) -> Result<Lux, String> {
        if self.config.sensor_path.is_some() {
            let sample = *self.sample.lock();
            if let Some(sample) = sample.filter(|s| s.at.elapsed() < SENSOR_STALE_AFTER) {
                return Ok(Lux {
                    value: sample.lux,
                    from_sensor: true,
                });
            }
        }
        Self::bus_lux(bus)
    }

    fn bus_lux(bus: &mut dyn Bus) -> Result<Lux, String> {
        // Treat an absent value as 0 lux.
        let value: f64 = match bus.get(StateKey::Dashboard, F_BRIGHTNESS)? {
            Some(v) => v
                .trim()
                .parse()
                .map_err(|e| format!("invalid illuminance value: {e}"))?,
            None => 0.0,
        };
        Ok(Lux {
            value,
            from_sensor: false,
        })
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
#[path = "../../tests/unit/backlight/service.rs"]
mod tests;
