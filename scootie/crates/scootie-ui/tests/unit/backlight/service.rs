use std::collections::{BTreeMap, HashMap};
use std::io;

use scootie_bus::state_keys_capnp::StateKey;

use super::*;

#[derive(Default)]
struct FakeBus {
    data: HashMap<StateKey, BTreeMap<String, String>>,
    writes: Vec<(StateKey, String, String)>,
    error: bool,
}

impl FakeBus {
    fn put(&mut self, key: StateKey, field: &str, value: &str) {
        self.data
            .entry(key)
            .or_default()
            .insert(field.to_string(), value.to_string());
    }

    fn get_field(&self, key: StateKey, field: &str) -> Option<&str> {
        self.data.get(&key)?.get(field).map(String::as_str)
    }

    fn writes(&self, key: StateKey, field: &str) -> Vec<String> {
        self.writes
            .iter()
            .filter(|(k, f, _)| *k == key && f == field)
            .map(|(_, _, v)| v.clone())
            .collect()
    }
}

impl Bus for FakeBus {
    fn get(&mut self, key: StateKey, field: &str) -> Result<Option<String>, String> {
        if self.error {
            return Err("bus down".to_string());
        }
        Ok(self.data.get(&key).and_then(|h| h.get(field)).cloned())
    }

    fn set(&mut self, key: StateKey, field: &str, value: &str) -> Result<(), String> {
        if self.error {
            return Err("bus down".to_string());
        }
        self.put(key, field, value);
        self.writes
            .push((key, field.to_string(), value.to_string()));
        Ok(())
    }
}

struct MemDevice {
    value: i32,
    writes: std::rc::Rc<std::cell::RefCell<Vec<i32>>>,
}

impl MemDevice {
    fn new(value: i32) -> MemDevice {
        MemDevice {
            value,
            writes: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
        }
    }
}

impl Device for MemDevice {
    fn read_brightness(&mut self) -> io::Result<i32> {
        Ok(self.value)
    }

    fn write_brightness(&mut self, value: i32) -> io::Result<()> {
        self.writes.borrow_mut().push(value);
        self.value = value;
        Ok(())
    }
}

fn service(sensor_path: Option<PathBuf>) -> Service {
    let config = ServiceConfig {
        sensor_path,
        ..ServiceConfig::default()
    };
    Service::with_device(config, Box::new(MemDevice::new(0)))
}

fn temp_sensor(tag: &str, value: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "scootie-backlight-sensor-{tag}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("in_illuminance_input");
    std::fs::write(&path, value).unwrap();
    path
}

#[test]
fn manual_high_selects_10240_without_sampling() {
    let mut bus = FakeBus::default();
    bus.put(StateKey::Settings, S_BACKLIGHT_MODE, "high");
    let mut svc = service(None);
    svc.tick(&mut bus);
    assert_eq!(svc.mode(), "high");
    assert_eq!(svc.manager().output(), 10240);
    assert_eq!(
        bus.get_field(StateKey::Dashboard, F_BACKLIGHT),
        Some("10240")
    );
    // No sensor, so no lux publication.
    assert!(bus.writes(StateKey::Dashboard, F_BRIGHTNESS).is_empty());
}

#[test]
fn manual_high_ignores_an_unreadable_sensor() {
    let mut bus = FakeBus::default();
    bus.put(StateKey::Settings, S_BACKLIGHT_MODE, "high");
    let missing = std::env::temp_dir().join("scootie-backlight-absent-sensor");
    let mut svc = service(Some(missing));
    svc.tick(&mut bus);
    assert_eq!(svc.manager().output(), 10240);
    assert_eq!(
        bus.get_field(StateKey::Dashboard, F_BACKLIGHT),
        Some("10240")
    );
    assert!(
        bus.writes(StateKey::Dashboard, F_BRIGHTNESS).is_empty(),
        "a failed sensor read publishes no lux"
    );
}

#[test]
fn auto_reads_dashboard_brightness_when_no_sensor_is_configured() {
    let mut bus = FakeBus::default();
    bus.put(StateKey::Dashboard, F_BRIGHTNESS, "1.0");
    let mut svc = service(None);
    svc.tick(&mut bus);
    assert_eq!(svc.manager().output(), 2200);
    assert_eq!(
        bus.get_field(StateKey::Dashboard, F_BACKLIGHT),
        Some("2200")
    );
    // The bus source is not re-published.
    assert!(bus.writes(StateKey::Dashboard, F_BRIGHTNESS).is_empty());

    // Invalid and missing values are handled: missing means 0 lux.
    let mut bus = FakeBus::default();
    bus.put(StateKey::Dashboard, F_BRIGHTNESS, "nonsense");
    let mut bad = service(None);
    bad.tick(&mut bus);
    assert_eq!(bad.manager().output(), 0, "a bad read keeps the output");
    let mut bus = FakeBus::default();
    let mut absent = service(None);
    absent.tick(&mut bus);
    assert_eq!(absent.manager().output(), 400, "absent brightness is 0 lux");
}

#[test]
fn disabled_writes_zero_once_and_resumes_from_zero() {
    let mut bus = FakeBus::default();
    bus.put(StateKey::Dashboard, F_BACKLIGHT_ENABLED, "false");
    let device = MemDevice::new(0);
    let writes = device.writes.clone();
    let mut svc = Service::with_device(ServiceConfig::default(), Box::new(device));
    svc.tick(&mut bus);
    svc.tick(&mut bus);
    assert!(svc.backlight_disabled());
    assert_eq!(*writes.borrow(), [0], "force-off writes the panel once");

    bus.put(StateKey::Dashboard, F_BACKLIGHT_ENABLED, "true");
    svc.tick(&mut bus);
    assert!(!svc.backlight_disabled());
    // Resumes from 0 at 0 lux -> 400.
    assert_eq!(*writes.borrow(), [0, 400]);
    assert_eq!(
        bus.writes(StateKey::Dashboard, F_BACKLIGHT),
        ["400"],
        "the first successful adjust publishes the backlight"
    );
}

#[test]
fn sensor_lux_is_published_with_two_decimals_at_half_lux_steps() {
    let path = temp_sensor("publish", "123.456");
    let mut svc = service(Some(path.clone()));
    svc.refresh_sensor_now().unwrap();
    let mut bus = FakeBus::default();
    svc.tick(&mut bus);
    assert_eq!(
        bus.writes(StateKey::Dashboard, F_BRIGHTNESS),
        ["123.46"],
        "first reading is always published, rounded to 2 decimals"
    );
    assert_eq!(
        bus.get_field(StateKey::Dashboard, F_BACKLIGHT),
        Some("10240")
    );

    std::fs::write(&path, "123.9").unwrap();
    svc.refresh_sensor_now().unwrap();
    svc.tick(&mut bus);
    assert_eq!(
        bus.writes(StateKey::Dashboard, F_BRIGHTNESS),
        ["123.46"],
        "a sub-0.5 lux move is suppressed"
    );

    std::fs::write(&path, "200").unwrap();
    svc.refresh_sensor_now().unwrap();
    svc.tick(&mut bus);
    assert_eq!(
        bus.writes(StateKey::Dashboard, F_BRIGHTNESS),
        ["123.46", "200.00"],
        "the raw sensor reading is published once it moves 0.5 lux"
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn backlight_publishes_at_the_100_unit_threshold() {
    let path = temp_sensor("threshold", "0");
    let mut svc = service(Some(path.clone()));
    svc.refresh_sensor_now().unwrap();
    let mut bus = FakeBus::default();
    svc.tick(&mut bus);
    assert_eq!(bus.writes(StateKey::Dashboard, F_BACKLIGHT), ["400"]);

    // 5 lux pulls the target to 4000; the ramp moves 45 units first.
    std::fs::write(&path, "5").unwrap();
    svc.refresh_sensor_now().unwrap();
    svc.tick(&mut bus);
    assert_eq!(svc.manager().output(), 445);
    assert_eq!(bus.writes(StateKey::Dashboard, F_BACKLIGHT), ["400"]);

    // The next tick accumulates past 100 units.
    svc.tick(&mut bus);
    let published = bus.writes(StateKey::Dashboard, F_BACKLIGHT);
    assert_eq!(published.len(), 2, "published {published:?}");
    assert!(published[1].parse::<i32>().unwrap() - 400 >= 100);
    std::fs::remove_file(path).unwrap();
}

/// A sensor that has not produced a sample yet (the first conversions after
/// start) must neither block nor fail the tick: the bus source drives the
/// curve instead, and its value is not republished as a lux reading.
#[test]
fn a_cache_miss_falls_back_to_the_bus_source() {
    let unsampled = std::env::temp_dir().join("scootie-backlight-unsampled");
    let mut svc = service(Some(unsampled));
    let mut bus = FakeBus::default();
    svc.tick(&mut bus);
    assert_eq!(
        svc.manager().output(),
        400,
        "absent dashboard.brightness is 0 lux"
    );
    assert!(
        bus.writes(StateKey::Dashboard, F_BRIGHTNESS).is_empty(),
        "a bus fallback is not republished"
    );

    let unsampled = std::env::temp_dir().join("scootie-backlight-unsampled");
    let mut svc = service(Some(unsampled));
    let mut bus = FakeBus::default();
    bus.put(StateKey::Dashboard, F_BRIGHTNESS, "2.0");
    svc.tick(&mut bus);
    assert_eq!(
        svc.manager().output(),
        2900,
        "the bus value drives the curve"
    );
    assert!(bus.writes(StateKey::Dashboard, F_BRIGHTNESS).is_empty());
}

/// A sample the sampler stopped refreshing is not trusted: past the staleness
/// bound the bus source takes over again.
#[test]
fn a_stale_sample_falls_back_to_the_bus() {
    let path = temp_sensor("stale", "80");
    let mut svc = service(Some(path.clone()));
    svc.refresh_sensor_now().unwrap();
    *svc.sample.lock() = Some(Sample {
        lux: 80.0,
        at: Instant::now() - SENSOR_STALE_AFTER - Duration::from_millis(1),
    });
    let mut bus = FakeBus::default();
    bus.put(StateKey::Dashboard, F_BRIGHTNESS, "1.0");
    svc.tick(&mut bus);
    assert_eq!(
        svc.manager().output(),
        2200,
        "1 lux from the bus beats the stale 80-lux sample"
    );
    assert!(bus.writes(StateKey::Dashboard, F_BRIGHTNESS).is_empty());
    std::fs::remove_file(path).unwrap();
}

/// A fresh sample is used without touching the filesystem: the file is gone, so
/// a read would fail (and log); the tick still applies the cached reading.
#[test]
fn a_fresh_sample_is_used_without_reading_the_sensor() {
    let path = temp_sensor("cached", "10");
    let mut svc = service(Some(path.clone()));
    assert_eq!(svc.refresh_sensor_now().unwrap(), 10.0);
    std::fs::remove_file(&path).unwrap();
    let mut bus = FakeBus::default();
    svc.tick(&mut bus);
    assert!(!path.exists());
    assert_eq!(svc.manager().output(), 5200);
    assert_eq!(bus.writes(StateKey::Dashboard, F_BRIGHTNESS), ["10.00"]);
}

/// The sampler thread is what the binary starts: it fills the cache off the
/// calling thread and shortens the integration time first.
#[test]
fn the_sampler_thread_fills_the_cache() {
    let path = temp_sensor("sampler", "5");
    let mut svc = service(Some(path.clone()));
    svc.start_sensor_sampler();
    let mut sampled = None;
    for _ in 0..100 {
        if let Some(sample) = *svc.sample.lock() {
            sampled = Some(sample.lux);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(sampled, Some(5.0), "the sampler thread cached the reading");
    let integration = path.with_file_name("in_illuminance_integration_time");
    assert_eq!(
        std::fs::read_to_string(&integration).unwrap().trim(),
        "0.1",
        "the sampler shortens the integration time best-effort"
    );
    svc.stop();
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(integration);
}

/// A bus failure with no usable sample still skips the tick: nothing is
/// applied or published on an unknown lux.
#[test]
fn a_bus_failure_without_a_sample_skips_the_tick() {
    let path = temp_sensor("busfail", "1");
    let mut svc = service(Some(path.clone()));
    let mut bus = FakeBus {
        error: true,
        ..FakeBus::default()
    };
    svc.tick(&mut bus);
    assert!(bus.writes.is_empty(), "a failed fallback must not publish");
    std::fs::remove_file(path).unwrap();
}

/// SIGTERM while `dashboard.backlight-enabled=false`: shutdown/hibernation
/// must leave a disabled panel off instead of flashing it back on.
#[test]
fn stop_keeps_a_disabled_panel_off() {
    let mut bus = FakeBus::default();
    let device = MemDevice::new(1000);
    let writes = device.writes.clone();
    let mut svc = Service::with_device(ServiceConfig::default(), Box::new(device));
    bus.put(StateKey::Dashboard, F_BACKLIGHT_ENABLED, "false");
    svc.tick(&mut bus);
    assert!(svc.backlight_disabled());
    assert_eq!(*writes.borrow(), [0], "the disable writes 0");

    svc.stop();
    assert!(svc.backlight_disabled());
    assert_eq!(*writes.borrow(), [0], "stop must keep a disabled panel off");

    svc.stop();
    assert_eq!(*writes.borrow(), [0]);
}

/// Stopping or dropping `Service` wakes and joins the sampler thread cleanly
/// without waiting for the full sample interval or leaking a thread.
#[test]
fn sampler_thread_exits_cleanly_on_stop_and_drop() {
    let path = temp_sensor("sampler-stop", "12");
    let integration = path.with_file_name("in_illuminance_integration_time");

    // Verify `stop()` wakes and joins immediately and double-start is a no-op.
    let marker = Arc::new(());
    let m1 = Arc::clone(&marker);
    let mut svc = service(Some(path.clone()));
    svc.start_sensor_sampler_with_wake(Some(Arc::new(move || {
        let _keep = &m1;
    })));
    assert!(svc.sampler.is_some());
    assert_eq!(Arc::strong_count(&marker), 2);

    // Second start must be ignored while already running.
    let m2 = Arc::clone(&marker);
    svc.start_sensor_sampler_with_wake(Some(Arc::new(move || {
        let _keep = &m2;
    })));
    assert_eq!(
        Arc::strong_count(&marker),
        2,
        "second start must not spawn another sampler thread"
    );

    // Wait for at least one sample so the thread is parked in `wait_for`.
    for _ in 0..100 {
        if svc.sample.lock().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let started_stop = Instant::now();
    svc.stop();
    assert!(svc.sampler.is_none());
    assert_eq!(
        Arc::strong_count(&marker),
        1,
        "stop() must join the sampler thread"
    );
    assert!(
        started_stop.elapsed() < Duration::from_millis(500),
        "stop() took {:?}, expected immediate wakeup",
        started_stop.elapsed()
    );

    // Verify `Drop` also wakes and joins cleanly without leaking the thread.
    let drop_marker = Arc::new(());
    let dm = Arc::clone(&drop_marker);
    let mut svc_drop = service(Some(path.clone()));
    svc_drop.start_sensor_sampler_with_wake(Some(Arc::new(move || {
        let _keep = &dm;
    })));
    assert_eq!(Arc::strong_count(&drop_marker), 2);
    for _ in 0..100 {
        if svc_drop.sample.lock().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let started_drop = Instant::now();
    drop(svc_drop);
    assert_eq!(
        Arc::strong_count(&drop_marker),
        1,
        "Drop must join the sampler thread"
    );
    assert!(
        started_drop.elapsed() < Duration::from_millis(500),
        "Drop took {:?}, expected immediate wakeup",
        started_drop.elapsed()
    );

    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(integration);
}

/// A stop without a force-off writes nothing: the panel already shows the
/// normal brightness and must not flicker.
#[test]
fn stop_without_a_disable_does_not_touch_the_panel() {
    let device = MemDevice::new(2000);
    let writes = device.writes.clone();
    let mut svc = Service::with_device(ServiceConfig::default(), Box::new(device));
    svc.stop();
    assert!(writes.borrow().is_empty(), "writes: {:?}", writes.borrow());
}

#[test]
fn next_deadline_is_none_when_settled_manual_or_converged_auto() {
    // Settled manual mode -> None (0 Hz idle).
    let mut bus = FakeBus::default();
    bus.put(StateKey::Settings, S_BACKLIGHT_MODE, "high");
    let mut svc = service(None);
    svc.tick(&mut bus);
    assert_eq!(svc.manager().output(), 10240);
    assert_eq!(svc.next_deadline(1_000), None);

    // Auto mode: initial tick snaps -> converged -> None.
    bus.put(StateKey::Settings, S_BACKLIGHT_MODE, "auto");
    bus.put(StateKey::Dashboard, F_BRIGHTNESS, "0.0");
    let mut auto_svc = service(None);
    auto_svc.tick(&mut bus);
    assert_eq!(auto_svc.next_deadline(1_000), None);

    // Step lux up -> ramping & EMA converging -> active 50 ms deadline.
    bus.put(StateKey::Dashboard, F_BRIGHTNESS, "10.0");
    auto_svc.tick(&mut bus);
    assert_eq!(auto_svc.next_deadline(1_000), Some(1_050));

    // Advance until settled -> returns to None (0 Hz idle).
    for _ in 0..300 {
        auto_svc.tick(&mut bus);
        if auto_svc.next_deadline(1_000).is_none() {
            break;
        }
    }
    assert_eq!(auto_svc.next_deadline(1_000), None);
}

#[test]
fn sampler_clears_cache_and_wakes_on_sensor_error_then_recovers_at_same_lux() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let dir = std::env::temp_dir().join(format!(
        "scootie-backlight-err-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let sensor = dir.join("in_illuminance_raw");
    std::fs::write(&sensor, "120\n").unwrap();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let mut svc = service(Some(sensor.clone()));
    svc.start_sensor_sampler_with_wake(Some(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    })));

    // Wait for initial sample wake.
    let deadline = Instant::now() + Duration::from_secs(2);
    while wakes.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(wakes.load(Ordering::SeqCst), 1);

    // Break sensor (remove file): sampler must clear cache and wake once.
    std::fs::remove_file(&sensor).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while wakes.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(wakes.load(Ordering::SeqCst), 2);
    // Repeated errors must not spam wakes.
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(wakes.load(Ordering::SeqCst), 2);

    // Restore sensor with the exact same lux value: must wake again.
    std::fs::write(&sensor, "120\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while wakes.load(Ordering::SeqCst) < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(wakes.load(Ordering::SeqCst), 3);

    svc.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
