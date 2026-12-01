use super::*;

struct MemDevice {
    value: i32,
    writes: Vec<i32>,
    read_err: bool,
    write_err: bool,
}

impl MemDevice {
    fn new(value: i32) -> MemDevice {
        MemDevice {
            value,
            writes: Vec::new(),
            read_err: false,
            write_err: false,
        }
    }
}

impl Device for MemDevice {
    fn read_brightness(&mut self) -> io::Result<i32> {
        if self.read_err {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no panel"));
        }
        Ok(self.value)
    }

    fn write_brightness(&mut self, value: i32) -> io::Result<()> {
        if self.write_err {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "read-only"));
        }
        self.writes.push(value);
        self.value = value;
        Ok(())
    }
}

fn curve() -> &'static [Point] {
    crate::backlight::service::DEFAULT_CURVE
}

#[test]
fn interpolates_at_points_between_and_outside() {
    let manager = Manager::new(Box::new(MemDevice::new(0)), curve(), 0.05, 0.1);
    assert_eq!(manager.interpolate(-5.0), 400);
    assert_eq!(manager.interpolate(0.0), 400);
    assert_eq!(manager.interpolate(0.5), 1300);
    // Halfway between 1:2200 and 2:2900.
    assert_eq!(manager.interpolate(1.5), 2550);
    assert_eq!(manager.interpolate(80.0), 10240);
    assert_eq!(manager.interpolate(500.0), 10240);
    // An empty curve is inert rather than a panic.
    let empty = Manager::new(Box::new(MemDevice::new(0)), &[], 0.05, 0.1);
    assert_eq!(empty.interpolate(10.0), 0);
}

#[test]
fn first_adjust_snaps_then_ema_and_deadband_apply() {
    let mut manager = Manager::new(Box::new(MemDevice::new(0)), curve(), 0.05, 0.1);
    manager.adjust_backlight(1.0).unwrap();
    assert_eq!(manager.smoothed_lux(), 1.0);
    assert_eq!(manager.output(), 2200);
    assert_eq!(manager.target(), 2200);
    // Change <= deadband: target unchanged, output already there, no write.
    manager.adjust_backlight(1.05).unwrap();
    assert_eq!(manager.target(), 2200);
    assert_eq!(manager.output(), 2200);
    // EMA step: smoothed = 0.1*5 + 0.9*1.005.
    manager.adjust_backlight(5.0).unwrap();
    let expected_smoothed = 0.1 * 5.0 + 0.9 * (0.1 * 1.05 + 0.9 * 1.0);
    assert!((manager.smoothed_lux() - expected_smoothed).abs() < 1e-9);
    let target = manager.interpolate(expected_smoothed);
    assert_eq!(manager.target(), target);
    assert!(target - 2200 > TARGET_DEADBAND);
    assert_eq!(
        manager.output(),
        2200 + ((target - 2200) as f64 * 0.05).round() as i32
    );
}

#[test]
fn ramp_converges_and_snaps_below_one_unit() {
    let mut manager = Manager::new(Box::new(MemDevice::new(0)), curve(), 0.05, 1.0);
    manager.adjust_backlight(1.0).unwrap(); // output 2200
    manager.adjust_backlight(80.0).unwrap();
    for _ in 0..500 {
        manager.adjust_backlight(80.0).unwrap();
    }
    assert_eq!(manager.output(), 10240);
    assert_eq!(manager.target(), 10240);
}

#[test]
fn manual_snaps_and_force_off_resumes_from_zero() {
    let mut manager = Manager::new(Box::new(MemDevice::new(0)), curve(), 0.05, 1.0);
    manager.adjust_backlight(1.0).unwrap();
    manager.apply_manual(10240).unwrap();
    assert_eq!(manager.output(), 10240);
    assert_eq!(manager.target(), 10240);
    // Same level again: no extra write.
    manager.apply_manual(10240).unwrap();

    manager.force_off().unwrap();
    assert_eq!((manager.output(), manager.target()), (0, 0));
    // Resume ramps from 0 rather than snapping.
    manager.adjust_backlight(80.0).unwrap();
    assert!(manager.output() > 0 && manager.output() < 10240);
}

#[test]
fn unreadable_panel_starts_uninitialized_and_errors_propagate() {
    let mut device = MemDevice::new(0);
    device.read_err = true;
    let mut manager = Manager::new(Box::new(device), curve(), 0.05, 0.1);
    assert_eq!(manager.output(), -1);
    manager.adjust_backlight(1.0).unwrap();
    assert_eq!(manager.output(), 2200);

    let mut device = MemDevice::new(0);
    device.write_err = true;
    let mut manager = Manager::new(Box::new(device), curve(), 0.05, 0.1);
    assert_eq!(
        manager.adjust_backlight(1.0).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn sysfs_device_reads_and_writes_a_file() {
    let path = std::env::temp_dir().join(format!("scootie-backlight-dev-{}", std::process::id()));
    std::fs::write(&path, "321\n").unwrap();
    let mut device = SysfsBacklight::new(&path);
    assert_eq!(device.path(), path.as_path());
    assert_eq!(device.read_brightness().unwrap(), 321);
    device.write_brightness(42).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "42");
    std::fs::remove_file(path).unwrap();
}
