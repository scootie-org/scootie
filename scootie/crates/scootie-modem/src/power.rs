//! The SIM7100E power line: GPIO4_IO14 on `gpiochip3` (physical pin 110).
//!
//! Pulsing this line is the only way a cold, unpowered module enumerates:
//! ModemManager D-Bus power (`ModemDevice::power`) needs the module already on
//! the USB bus, so a board whose modem is off has no `/dev/cdc-wdm0`, no
//! `/dev/ttyUSB*`, and therefore no GPS either. The line is pulsed high for
//! 500 ms at service start, pulsed high for 3.5 s at shutdown, and used for the
//! recovery ladder's power-cycle rung.
//!
//! The hardware is a character-device GPIO (uAPI v1). The ioctl structs are the
//! same ones `scootie-vehicle` uses; kept local because this is the only code
//! in this crate that touches a GPIO line.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;

/// GPIO4 bank is the fourth registered chip on this SoC (`gpiochip3`).
pub const POWER_CHIP: u32 = 3;
/// GPIO4_IO14, physical pin 110.
pub const POWER_LINE: u32 = 14;
/// The module latches power on a 500 ms high pulse.
pub const ON_PULSE_MS: u64 = 500;
/// A power-off pulse needs 3.5 s per the SIM7100E hardware specification.
pub const OFF_PULSE_MS: u64 = 3_500;

/// `GPIO_GET_LINEHANDLE_IOCTL` = `_IOWR(0xB4, 0x03, struct gpiohandle_request)`.
const GPIO_GET_LINEHANDLE_IOCTL: libc::c_ulong = 0xC16C_B403;
/// `GPIOHANDLE_SET_LINE_VALUES_IOCTL` = `_IOWR(0xB4, 0x09, struct gpiohandle_data)`.
const GPIOHANDLE_SET_LINE_VALUES_IOCTL: libc::c_ulong = 0xC040_B409;
/// `GPIOHANDLE_REQUEST_OUTPUT`.
const GPIOHANDLE_REQUEST_OUTPUT: u32 = 1 << 1;

#[repr(C)]
struct GpioHandleRequest {
    lineoffsets: [u32; 64],
    flags: u32,
    default_values: [u8; 64],
    consumer_label: [u8; 32],
    lines: u32,
    fd: i32,
}

#[repr(C)]
struct GpioHandleData {
    values: [u8; 64],
}

/// Errors from driving the modem GPIO power line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PowerError {
    Open { path: String, detail: String },
    NotRequested,
    Ioctl { op: &'static str, detail: String },
    Line(String),
}

impl std::fmt::Display for PowerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PowerError::Open { path, detail } => write!(f, "open {path}: {detail}"),
            PowerError::NotRequested => f.write_str("power line not requested"),
            PowerError::Ioctl { op, detail } => write!(f, "{op}: {detail}"),
            PowerError::Line(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for PowerError {}

/// The line, as the service needs it: request it as a low output, then drive it.
pub trait PowerLine {
    fn request_output_low(&mut self) -> Result<(), PowerError>;
    fn set(&mut self, high: bool) -> Result<(), PowerError>;
}

/// The clock seam, so a test does not sleep for real pulses.
pub trait PulseClock {
    fn sleep_ms(&mut self, ms: u64);
}

/// Real time.
pub struct RealSleep;

impl PulseClock for RealSleep {
    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// Production line over `/dev/gpiochipN`.
pub struct LinuxPowerLine {
    chip: u32,
    line: u32,
    handle: Option<File>,
}

impl LinuxPowerLine {
    pub fn new(chip: u32, line: u32) -> LinuxPowerLine {
        LinuxPowerLine {
            chip,
            line,
            handle: None,
        }
    }

    /// The default board line.
    pub fn board() -> LinuxPowerLine {
        LinuxPowerLine::new(POWER_CHIP, POWER_LINE)
    }
}

impl PowerLine for LinuxPowerLine {
    fn request_output_low(&mut self) -> Result<(), PowerError> {
        if self.handle.is_some() {
            return Ok(());
        }
        let path = format!("/dev/gpiochip{}", self.chip);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| PowerError::Open {
                path: path.clone(),
                detail: e.to_string(),
            })?;
        let mut request = GpioHandleRequest {
            lineoffsets: [0; 64],
            flags: GPIOHANDLE_REQUEST_OUTPUT,
            default_values: [0; 64],
            lines: 1,
            consumer_label: [0; 32],
            fd: -1,
        };
        request.lineoffsets[0] = self.line;
        let label = b"scootie-modem";
        request.consumer_label[..label.len()].copy_from_slice(label);
        let rc = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                GPIO_GET_LINEHANDLE_IOCTL,
                &mut request as *mut GpioHandleRequest,
            )
        };
        if rc < 0 {
            return Err(PowerError::Ioctl {
                op: "request gpio line",
                detail: format!("{path}:{}: {}", self.line, std::io::Error::last_os_error()),
            });
        }
        // The handle is an independent fd; the chip fd can be dropped.
        self.handle = Some(unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(request.fd) });
        Ok(())
    }

    fn set(&mut self, high: bool) -> Result<(), PowerError> {
        let handle = self.handle.as_ref().ok_or(PowerError::NotRequested)?;
        let mut data = GpioHandleData { values: [0; 64] };
        data.values[0] = u8::from(high);
        let rc = unsafe {
            libc::ioctl(
                handle.as_raw_fd(),
                GPIOHANDLE_SET_LINE_VALUES_IOCTL,
                &mut data as *mut GpioHandleData,
            )
        };
        if rc < 0 {
            return Err(PowerError::Ioctl {
                op: "set gpio line",
                detail: format!("line {}: {}", self.line, std::io::Error::last_os_error()),
            });
        }
        Ok(())
    }
}

/// Modem GPIO power-pulse controller.
pub struct ModemPower<L: PowerLine, C: PulseClock> {
    line: L,
    clock: C,
    requested: bool,
}

impl<L: PowerLine, C: PulseClock> ModemPower<L, C> {
    pub fn new(line: L, clock: C) -> ModemPower<L, C> {
        ModemPower {
            line,
            clock,
            requested: false,
        }
    }

    fn ensure_requested(&mut self) -> Result<(), PowerError> {
        if !self.requested {
            self.line.request_output_low()?;
            self.requested = true;
        }
        Ok(())
    }

    /// High for 500 ms, then low: the module latches on. Idempotent by request.
    pub fn power_on(&mut self) -> Result<(), PowerError> {
        self.ensure_requested()?;
        self.line.set(true)?;
        self.clock.sleep_ms(ON_PULSE_MS);
        self.line.set(false)
    }

    /// High for 3.5 s, then low: the module powers off.
    pub fn power_off(&mut self) -> Result<(), PowerError> {
        self.ensure_requested()?;
        self.line.set(true)?;
        self.clock.sleep_ms(OFF_PULSE_MS);
        self.line.set(false)
    }
}

#[cfg(test)]
#[path = "../tests/unit/power.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/power_abi_tests.rs"]
mod abi_tests;
