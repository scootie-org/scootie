//! Lux-to-brightness interpolation curve and ramping backlight controller.

use std::io;
use std::path::{Path, PathBuf};

/// One lux→brightness mapping on the interpolation curve.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub lux: f64,
    pub brightness: i32,
}

/// Anti-flicker target deadband.
pub const TARGET_DEADBAND: i32 = 150;

/// The panel brightness file. Injectable so host tests can use a temp file.
pub trait Device {
    fn read_brightness(&mut self) -> io::Result<i32>;
    fn write_brightness(&mut self, value: i32) -> io::Result<()>;
}

/// `/sys/class/backlight/backlight/brightness`.
pub struct SysfsBacklight {
    path: PathBuf,
}

impl SysfsBacklight {
    pub fn new(path: impl Into<PathBuf>) -> SysfsBacklight {
        SysfsBacklight { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Device for SysfsBacklight {
    fn read_brightness(&mut self) -> io::Result<i32> {
        let data = std::fs::read_to_string(&self.path)?;
        data.trim()
            .parse()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn write_brightness(&mut self, value: i32) -> io::Result<()> {
        std::fs::write(&self.path, value.to_string())
    }
}

pub struct Manager {
    device: Box<dyn Device>,
    curve: &'static [Point],
    /// Current brightness written to sysfs.
    output: i32,
    /// Desired brightness from interpolation.
    target: i32,
    /// EMA-filtered lux, `-1` before the first sample.
    smoothed_lux: f64,
    lux_alpha: f64,
    ramp_rate: f64,
    target_deadband: i32,
    initialized: bool,
    /// The brightness a `force_off` replaced. `stop` puts it back so a stopped
    /// service does not leave the panel dark; cleared when the panel is
    /// re-enabled (the normal path already resumed from 0).
    saved: Option<i32>,
}

impl Manager {
    pub fn new(
        device: Box<dyn Device>,
        curve: &'static [Point],
        ramp_rate: f64,
        lux_alpha: f64,
    ) -> Manager {
        let mut manager = Manager {
            device,
            curve,
            output: -1,
            target: -1,
            smoothed_lux: -1.0,
            lux_alpha,
            ramp_rate,
            target_deadband: TARGET_DEADBAND,
            initialized: false,
            saved: None,
        };
        match manager.device.read_brightness() {
            Ok(brightness) => {
                manager.output = brightness;
                manager.target = brightness;
                crate::ui_log!("initialized from hardware brightness {brightness}");
            }
            Err(e) => crate::ui_log!("could not read hardware brightness: {e}"),
        }
        manager
    }

    /// Linear interpolation between the surrounding curve points, clamped at
    /// both ends.
    pub fn interpolate(&self, lux: f64) -> i32 {
        let Some(first) = self.curve.first() else {
            return 0;
        };
        if lux <= first.lux {
            return first.brightness;
        }
        let last = self.curve.last().expect("non-empty");
        if lux >= last.lux {
            return last.brightness;
        }
        for pair in self.curve.windows(2) {
            let (p0, p1) = (pair[0], pair[1]);
            if lux <= p1.lux {
                let t = (lux - p0.lux) / (p1.lux - p0.lux);
                let b = f64::from(p0.brightness) + t * f64::from(p1.brightness - p0.brightness);
                return b.round() as i32;
            }
        }
        last.brightness
    }

    /// Smooth the lux input, compute a target, then ramp the output towards it.
    pub fn adjust_backlight(&mut self, lux: f64) -> io::Result<()> {
        if self.smoothed_lux < 0.0 {
            self.smoothed_lux = lux;
        } else {
            self.smoothed_lux = self.lux_alpha * lux + (1.0 - self.lux_alpha) * self.smoothed_lux;
        }

        let new_target = self.interpolate(self.smoothed_lux);
        if !self.initialized {
            self.target = new_target;
            self.output = new_target;
            self.initialized = true;
            crate::ui_log!("lux={lux:.1} -> brightness {} (initial)", self.output);
            return self.write_brightness(self.output);
        }

        if (new_target - self.target).abs() > self.target_deadband {
            self.target = new_target;
        }
        self.ramp_to_target()
    }

    /// Move one ramp step toward the target, snapping when the step rounds to
    /// zero.
    fn ramp_to_target(&mut self) -> io::Result<()> {
        if self.target == self.output {
            return Ok(());
        }
        let diff = f64::from(self.target - self.output);
        let step = (diff * self.ramp_rate).round() as i32;
        if step == 0 {
            self.output = self.target;
        } else {
            self.output += step;
        }
        self.write_brightness(self.output)
    }

    /// Pin the brightness to a manual level; a deliberate choice snaps.
    pub fn apply_manual(&mut self, target: i32) -> io::Result<()> {
        self.target = target;
        if self.output == target {
            return Ok(());
        }
        self.output = target;
        self.write_brightness(self.output)
    }

    pub fn target(&self) -> i32 {
        self.target
    }

    pub fn output(&self) -> i32 {
        self.output
    }

    pub fn smoothed_lux(&self) -> f64 {
        self.smoothed_lux
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn is_ramping(&self) -> bool {
        self.output != self.target
    }

    /// Force the panel off; the state becomes 0/0 so a resume ramps up from 0.
    /// The brightness being replaced is remembered for [`Manager::restore_saved`].
    pub fn force_off(&mut self) -> io::Result<()> {
        if self.saved.is_none() && self.output > 0 {
            self.saved = Some(self.output);
        }
        self.output = 0;
        self.target = 0;
        self.write_brightness(0)
    }

    /// Put back the brightness `force_off` replaced (`Service::stop`). A no-op
    /// when the panel was never forced off; the saved value is consumed.
    pub fn restore_saved(&mut self) -> io::Result<()> {
        let Some(brightness) = self.saved.take() else {
            return Ok(());
        };
        self.output = brightness;
        self.target = brightness;
        self.write_brightness(brightness)
    }

    /// The panel was re-enabled through the normal path; the pre-disable value
    /// is no longer what the rider should see.
    pub fn forget_saved(&mut self) {
        self.saved = None;
    }

    fn write_brightness(&mut self, value: i32) -> io::Result<()> {
        self.device.write_brightness(value)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/backlight/manager.rs"]
mod tests;
