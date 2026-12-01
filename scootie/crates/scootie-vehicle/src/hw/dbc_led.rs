//! The DBC's LP5562 blinker LED, ported from `vehicle-service/internal/hardware/
//! dbc_led.go`.
//!
//! The chip shares `/dev/i2c-2` address `0x30` with keycard-service, so the fd
//! is claimed with `I2C_SLAVE_FORCE` (the kernel driver does not own it). Each
//! write is one 10-byte frame starting at register 0: `[reg, ctrl, cfg, ch0,
//! ch1, ch2, t0, t1, t2, mode]`. The off frame parks all channels; the on frame
//! scales the colour's wiring-specific triple by the requested brightness.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;

use crate::device::HwError;

pub const DBC_LED_I2C_DEVICE: &str = "/dev/i2c-2";
pub const DBC_LED_I2C_ADDR: i32 = 0x30;
/// `I2C_SLAVE_FORCE` — bypasses the kernel driver's claim on the address.
const I2C_SLAVE_FORCE: u64 = 0x0706;

/// Fully off; the chip's idle configuration.
pub const OFF_FRAME: [u8; 10] = [0x00, 0x40, 0x3f, 0x00, 0x00, 0x00, 0x32, 0x32, 0x32, 0x01];

/// Colour name → the three channel PWM bytes at full brightness. The mapping is
/// the chip wiring, not RGB order (`dbcLedColors`). The blinker variants carry
/// a ~10 % amber tint so the indicator leans toward the amber lamp.
pub fn color_triple(color: &str) -> Option<[u8; 3]> {
    match color {
        "green" => Some([0x00, 0xff, 0x00]),
        "red" => Some([0x00, 0x00, 0xff]),
        "amber" => Some([0xff, 0x00, 0x00]),
        "blinker_green" => Some([0x1a, 0xff, 0x00]),
        "blinker_red" => Some([0x1a, 0x00, 0xff]),
        _ => None,
    }
}

/// The 10-byte frame for `color` at `brightness`. `off` or zero brightness is
/// the off frame; an unknown colour logs once and falls back to the off frame
/// so the mirror never leaves a stale colour on the chip.
pub fn frame(color: &str, brightness: u8) -> [u8; 10] {
    if color == "off" || brightness == 0 {
        return OFF_FRAME;
    }
    let Some(rgb) = color_triple(color) else {
        log::warn!("dbc_led: unknown color {color:?}; writing the off frame");
        return OFF_FRAME;
    };
    let scale = |b: u8| (u16::from(b) * u16::from(brightness) / 255) as u8;
    [
        0x00,
        0xc0,
        0x3f,
        scale(rgb[0]),
        scale(rgb[1]),
        scale(rgb[2]),
        0xaf,
        0xaf,
        0xaf,
        0x61,
    ]
}

/// One open LP5562 fd.
pub struct DbcLed {
    file: File,
}

impl DbcLed {
    /// Open the i²c adapter and claim the chip address. Missing device is an
    /// `Err`, which `BoardHardware::open` logs once and stores as `None`.
    pub fn open(path: &str) -> Result<DbcLed, HwError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| {
                log::warn!("cannot open DBC LED at {path}: {e}");
                HwError::LineFailed
            })?;
        let rc = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                I2C_SLAVE_FORCE as libc::c_ulong,
                DBC_LED_I2C_ADDR,
            )
        };
        if rc < 0 {
            log::warn!(
                "I2C_SLAVE_FORCE 0x{DBC_LED_I2C_ADDR:02x} on {path} failed: {}",
                std::io::Error::last_os_error()
            );
            return Err(HwError::LineFailed);
        }
        Ok(DbcLed { file })
    }

    pub fn set(&mut self, color: &str, brightness: u8) -> Result<(), HwError> {
        self.file.write_all(&frame(color, brightness)).map_err(|e| {
            log::warn!("DBC LED write failed: {e}");
            HwError::LineFailed
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/hw/dbc_led.rs"]
mod tests;
