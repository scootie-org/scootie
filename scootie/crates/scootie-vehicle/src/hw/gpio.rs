//! GPIO output line driver.
//!
//! The board kernel is 5.4, so this speaks the **v1** character-device uAPI:
//! `GPIO_GET_LINEHANDLE_IOCTL` to request one line as an output with an initial
//! value, and `GPIOHANDLE_SET_LINE_VALUES_IOCTL` to drive it later. All the
//! ioctl numbers are computed for the v1 structs; the MDB is ARM32 and the
//! struct layout is architecture-independent (fixed-width fields, alignment 4).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;

use crate::device::HwError;

/// Digital output channel to `(gpiochip, line)` mappings.
pub const OUTPUT_MAPPINGS: [(&str, u32, u32); 7] = [
    ("seatbox_lock", 2, 10),
    ("horn", 2, 9),
    ("engine_brake", 2, 11),
    ("handlebar_lock_close", 4, 6),
    ("handlebar_lock_open", 4, 7),
    ("dashboard_power", 1, 18),
    ("engine_power", 2, 17),
];

/// `GPIO_GET_LINEHANDLE_IOCTL` = `_IOWR(0xB4, 0x03, struct gpiohandle_request)`.
/// The struct is 364 bytes: 64 × u32 offsets, u32 flags, 64 × u8 defaults,
/// 32-byte consumer label, u32 lines, u32 fd.
const GPIO_GET_LINEHANDLE_IOCTL: libc::c_ulong = 0xC16C_B403;
/// `GPIOHANDLE_SET_LINE_VALUES_IOCTL` = `_IOWR(0xB4, 0x09, struct gpiohandle_data)`
/// (64-byte values array).
const GPIOHANDLE_SET_LINE_VALUES_IOCTL: libc::c_ulong = 0xC040_B409;
/// `GPIOHANDLE_REQUEST_OUTPUT`.
const GPIOHANDLE_REQUEST_OUTPUT: u32 = 1 << 1;

/// `struct gpiohandle_request` (uAPI v1).
#[repr(C)]
struct GpioHandleRequest {
    lineoffsets: [u32; 64],
    flags: u32,
    default_values: [u8; 64],
    consumer_label: [u8; 32],
    lines: u32,
    fd: i32,
}

/// `struct gpiohandle_data` (uAPI v1).
#[repr(C)]
struct GpioHandleData {
    values: [u8; 64],
}

/// Find a channel's `(chip, line)` in [`OUTPUT_MAPPINGS`].
pub fn mapping(channel: &str) -> Option<(u32, u32)> {
    OUTPUT_MAPPINGS
        .iter()
        .find(|(name, _, _)| *name == channel)
        .map(|(_, chip, line)| (*chip, *line))
}

/// The device seam: request a line as an output and drive it. The production
/// implementation is [`LinuxLineWriter`]; tests drive a fake.
pub trait LineWriter {
    /// Whether the chip node exists. A missing chip fails immediately rather
    /// than being retried as a busy line.
    fn chip_available(&self, _chip: u32) -> bool {
        true
    }
    /// Request `chip`/`line` as an output with `initial`. `LineFailed` means the
    /// request failed and the caller may retry on a busy line.
    fn request(&mut self, channel: &str, chip: u32, line: u32, initial: u8) -> Result<(), HwError>;
    /// Drive an already-requested line.
    fn set(&mut self, channel: &str, value: u8) -> Result<(), HwError>;
    fn release(&mut self, _channel: &str) {}
}

/// The seven digital outputs.
///
/// Lines are requested **lazily on first write**, with that write's value as the
/// uAPI v1 `default_values` initial level. Requesting at 0 and correcting
/// afterwards would emit a low pulse on `dashboard_power`/`engine_power` on
/// every boot of a restored parked/ready-to-drive vehicle — a visible DBC power
/// cut that defeats state restoration. Lazy request guarantees the initial
/// level at request time without needing a separate configuration pass.
///
/// Missing lines are retried by the board recovery tick without sleeping or
/// resetting healthy handles. Failed momentary outputs are recovered low.
pub struct GpioOutputs {
    writer: Option<Box<dyn LineWriter>>,
    requested: BTreeSet<&'static str>,
    failed: BTreeSet<&'static str>,
    desired: BTreeMap<&'static str, bool>,
}

impl GpioOutputs {
    /// A backend with no lines at all (host tests).
    pub fn unavailable() -> GpioOutputs {
        GpioOutputs {
            writer: None,
            requested: BTreeSet::new(),
            failed: BTreeSet::new(),
            desired: BTreeMap::new(),
        }
    }

    /// Assemble the backend. No line is requested here: the first write carries
    /// the initial level (see the type comment).
    pub fn init(writer: Box<dyn LineWriter>) -> GpioOutputs {
        GpioOutputs {
            writer: Some(writer),
            requested: BTreeSet::new(),
            failed: BTreeSet::new(),
            desired: BTreeMap::new(),
        }
    }

    /// Drive a known channel. The first write requests the line as an output
    /// with `value` as its initial level; later writes only set the value.
    /// Unknown names are `UnknownChannel` (a wiring mistake); known channels
    /// without a usable writer are `LineFailed`.
    pub fn write(&mut self, channel: &str, value: bool) -> Result<(), HwError> {
        let Some(&(name, chip, line)) = OUTPUT_MAPPINGS.iter().find(|(n, _, _)| *n == channel)
        else {
            return Err(HwError::UnknownChannel);
        };
        // Retain steady rail intent for recovery, but never replay an old pulse.
        self.desired.insert(
            name,
            if matches!(
                name,
                "seatbox_lock" | "horn" | "handlebar_lock_close" | "handlebar_lock_open"
            ) {
                false
            } else {
                value
            },
        );
        let GpioOutputs {
            writer,
            requested,
            failed,
            ..
        } = self;
        let Some(writer) = writer.as_mut() else {
            return Err(HwError::LineFailed);
        };

        if !requested.contains(name) {
            if !writer.chip_available(chip) {
                log::warn!("GPIO chip {chip} unavailable for {name}");
                failed.insert(name);
                return Err(HwError::LineFailed);
            }
            let initial = u8::from(value);
            // Never sleep in the hardware owner. A busy/missing line is retried
            // by the bounded recovery tick while healthy handles stay open.
            if let Err(e) = writer.request(name, chip, line, initial) {
                if failed.insert(name) {
                    log::warn!("failed to request GPIO {name} (chip {chip}, line {line}): {e:?}");
                }
                return Err(e);
            }
            requested.insert(name);
            log::info!("configured DO {name}: chip={chip}, line={line}, initial={initial}");
        }

        match writer.set(name, u8::from(value)) {
            Ok(()) => {
                if failed.remove(name) {
                    log::info!("GPIO {name} recovered");
                }
                Ok(())
            }
            Err(e) => {
                if failed.insert(name) {
                    log::warn!("GPIO {name} write failed: {e:?}");
                }
                requested.remove(name);
                writer.release(name);
                Err(e)
            }
        }
    }

    /// Retry only failed outputs, preserving every healthy handle and rail.
    pub fn recover(&mut self) {
        let retry: Vec<_> = self
            .failed
            .iter()
            .filter_map(|name| self.desired.get(name).map(|value| (*name, *value)))
            .collect();
        for (name, value) in retry {
            let _ = self.write(name, value);
        }
    }

    pub fn has_failed(&self) -> bool {
        !self.failed.is_empty()
    }

    pub fn healthy(&self) -> bool {
        self.failed.is_empty()
            && ["engine_brake", "engine_power", "dashboard_power"]
                .iter()
                .all(|name| self.requested.contains(name))
    }

    /// Whether the line has been requested (written at least once).
    #[cfg(test)]
    pub fn is_open(&self, channel: &str) -> bool {
        self.requested.contains(channel)
    }
}

/// Production writer over `/dev/gpiochipN`.
#[derive(Default)]
pub struct LinuxLineWriter {
    handles: std::collections::BTreeMap<String, File>,
}

impl LinuxLineWriter {
    pub fn new() -> LinuxLineWriter {
        LinuxLineWriter::default()
    }

    fn request_handle(chip: u32, line: u32, initial: u8) -> Result<File, HwError> {
        let path = format!("/dev/gpiochip{chip}");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| {
                log::warn!("cannot open {path}: {e}");
                HwError::LineFailed
            })?;
        let mut request = GpioHandleRequest {
            lineoffsets: [0; 64],
            flags: GPIOHANDLE_REQUEST_OUTPUT,
            default_values: [0; 64],
            lines: 1,
            consumer_label: [0; 32],
            fd: -1,
        };
        Self::handle_request(&file, line, initial, &mut request)
    }

    fn handle_request(
        file: &File,
        line: u32,
        initial: u8,
        request: &mut GpioHandleRequest,
    ) -> Result<File, HwError> {
        request.lineoffsets[0] = line;
        request.default_values[0] = initial;
        let label = b"scootie-vehicle";
        request.consumer_label[..label.len()].copy_from_slice(label);
        let rc = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                GPIO_GET_LINEHANDLE_IOCTL,
                request as *mut GpioHandleRequest,
            )
        };
        if rc < 0 {
            log::warn!(
                "GPIO_GET_LINEHANDLE_IOCTL line {line} failed: {}",
                std::io::Error::last_os_error()
            );
            return Err(HwError::LineFailed);
        }
        // The handle is an independent fd; the chip fd can be dropped.
        Ok(unsafe { <File as std::os::unix::io::FromRawFd>::from_raw_fd(request.fd) })
    }

    fn set_value(file: &File, value: u8) -> Result<(), HwError> {
        let mut data = GpioHandleData { values: [0; 64] };
        data.values[0] = value;
        let rc = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                GPIOHANDLE_SET_LINE_VALUES_IOCTL,
                &mut data as *mut GpioHandleData,
            )
        };
        if rc < 0 {
            log::warn!(
                "GPIOHANDLE_SET_LINE_VALUES_IOCTL failed: {}",
                std::io::Error::last_os_error()
            );
            return Err(HwError::LineFailed);
        }
        Ok(())
    }
}

impl LineWriter for LinuxLineWriter {
    fn release(&mut self, channel: &str) {
        self.handles.remove(channel);
    }

    fn chip_available(&self, chip: u32) -> bool {
        std::path::Path::new(&format!("/dev/gpiochip{chip}")).exists()
    }

    fn request(&mut self, channel: &str, chip: u32, line: u32, initial: u8) -> Result<(), HwError> {
        let file = Self::request_handle(chip, line, initial)?;
        self.handles.insert(channel.to_string(), file);
        Ok(())
    }

    fn set(&mut self, channel: &str, value: u8) -> Result<(), HwError> {
        match self.handles.get(channel) {
            Some(file) => Self::set_value(file, value),
            None => Err(HwError::LineFailed),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/hw/gpio.rs"]
mod tests;
