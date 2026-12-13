//! The BMX055 hardware backend over `/dev/i2c-3`.
//!
//! Three I²C addresses on one bus: accelerometer/BMA253 at 0x18, gyroscope/
//! BMG160 at 0x68, magnetometer/BMM150 at 0x10. The interrupt fast path uses
//! the `platform-gpio-keys-event` evdev line (keycode 0x2B), with the
//! service's 100 ms `INT_STATUS_0` poller as the watchdog fallback. Nothing
//! here fabricates a sample: an I²C failure is [`ImuError::Hal`].

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use libc::c_int;

use crate::device::{Imu, ImuError};
use crate::i2c::I2cDevice;
use crate::profile::InterruptPin;

// ---------------------------------------------------------------- addresses

pub const I2C_BUS: &str = "/dev/i2c-3";
pub const ACCEL_ADDR: u8 = 0x18;
pub const GYRO_ADDR: u8 = 0x68;
pub const MAG_ADDR: u8 = 0x10;

/// Fixed target gpio-keys device and keycode defaults (the applet CLI only
/// accepts `--socket`).
pub const EVDEV_DEVICE: &str = "/dev/input/by-path/platform-gpio-keys-event";
pub const EVDEV_KEYCODE: u16 = 0x2b;

// ------------------------------------------------------------- accel regs

const ACCEL_CHIP_ID: u8 = 0x00;
const ACCEL_ACCD_X_LSB: u8 = 0x02;
const ACCEL_INT_STATUS_0: u8 = 0x09;
const ACCEL_PMU_BW: u8 = 0x10;
const ACCEL_PMU_LPW: u8 = 0x11;
const ACCEL_BGW_SOFTRESET: u8 = 0x14;
const ACCEL_INT_EN_0: u8 = 0x16;
const ACCEL_INT_EN_2: u8 = 0x18;
const ACCEL_INT_MAP_0: u8 = 0x19;
const ACCEL_INT_MAP_2: u8 = 0x1b;
const ACCEL_INT_OUT_CTRL: u8 = 0x20;
const ACCEL_INT_LATCH: u8 = 0x21;
const ACCEL_INT_RST_LATCH: u8 = 0x21;
const ACCEL_SLO_NO_MOT_DURATION: u8 = 0x27;
const ACCEL_SLOPE_THRESHOLD: u8 = 0x28;
const ACCEL_SLO_NO_MOT_THRESHOLD: u8 = 0x29;

const ACCEL_INT_EN_SLOPE_XYZ: u8 = 0x07;
const ACCEL_INT_EN_SLOW_XYZ: u8 = 0x07;
const ACCEL_INT_EN_SLOW_NO_MOTION_SEL: u8 = 0x08;
const ACCEL_INT1_MAP_SLOW_NO_MOTION: u8 = 0x08;
const ACCEL_INT2_MAP_SLOW_NO_MOTION: u8 = 0x08;
const ACCEL_INT1_MAP_SLOPE: u8 = 0x04;
const ACCEL_INT2_MAP_SLOPE: u8 = 0x04;
const ACCEL_INT1_ACTIVE_HIGH: u8 = 0x01;
const ACCEL_INT1_OPEN_DRAIN: u8 = 0x02;
const ACCEL_INT2_ACTIVE_HIGH: u8 = 0x04;
const ACCEL_INT2_OPEN_DRAIN: u8 = 0x08;
const ACCEL_INT_NON_LATCHED: u8 = 0x00;
const ACCEL_INT_LATCHED: u8 = 0x0f;

// --------------------------------------------------------------- gyro regs

const GYRO_CHIP_ID: u8 = 0x00;
const GYRO_RATE_X_LSB: u8 = 0x02;
const GYRO_RANGE: u8 = 0x0f;
const GYRO_BW: u8 = 0x10;
const GYRO_LPM1: u8 = 0x11;
const GYRO_LPM1_DEEP_SUSPEND: u8 = 0x20;
const GYRO_BGW_SOFTRESET: u8 = 0x14;

/// `Gyroscope.Configure()` — power on, ±2000 °/s, 0x03 filter.
const GYRO_CONFIGURE: [(u8, u8); 3] = [(GYRO_LPM1, 0x00), (GYRO_RANGE, 0x02), (GYRO_BW, 0x03)];

// ---------------------------------------------------------------- mag regs

const MAG_DATAX_LSB: u8 = 0x42;
const MAG_CHIP_ID: u8 = 0x40;
const MAG_POWER_CTRL: u8 = 0x4b;
const MAG_POWER_CTRL_SUSPEND: u8 = 0x00;
const MAG_POWER_CTRL_ACTIVE: u8 = 0x01;
const MAG_OPMODE_ODR: u8 = 0x4c;
const MAG_REPXY: u8 = 0x51;
const MAG_REPZ: u8 = 0x52;
const MAG_REPXY_REGULAR: u8 = 0x04;
const MAG_REPZ_REGULAR: u8 = 0x0e;
/// `MAG_OPMODE_NORMAL | MAG_ODR_10HZ`.
const MAG_OPMODE_NORMAL_10HZ: u8 = 0x00;

/// Factory trim registers, read in this exact order.
const MAG_TRIM_REGS: [(u8, TrimKind); 16] = [
    (0x5d, TrimKind::I8),
    (0x5e, TrimKind::I8),
    (0x64, TrimKind::I8),
    (0x65, TrimKind::I8),
    (0x6a, TrimKind::U16Lo),
    (0x6b, TrimKind::U16Hi),
    (0x68, TrimKind::I16Lo),
    (0x69, TrimKind::I16Hi),
    (0x6e, TrimKind::I16Lo),
    (0x6f, TrimKind::I16Hi),
    (0x62, TrimKind::I16Lo),
    (0x63, TrimKind::I16Hi),
    (0x71, TrimKind::U8),
    (0x70, TrimKind::I8),
    (0x6c, TrimKind::U16Lo),
    (0x6d, TrimKind::U16Hi),
];

const BMM150_XYAXES_FLIP_OVERFLOW_ADCVAL: i16 = -4096;
const BMM150_ZAXIS_HALL_OVERFLOW_ADCVAL: i16 = -16384;
const BMM150_OVERFLOW_OUTPUT: i16 = -32768;

const UNBIND_SETTLE: Duration = Duration::from_secs(2);
const UNBIND_POLL: Duration = Duration::from_millis(10);
const MAG_POWER_ON_DELAY: Duration = Duration::from_millis(5);
const GYRO_WAKE_DELAY: Duration = Duration::from_millis(30);
const GYRO_RESET_ATTEMPTS: usize = 5;
const GYRO_RESET_DELAY: Duration = Duration::from_millis(10);

// ------------------------------------------------------------------- trim

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TrimKind {
    #[default]
    U8,
    I8,
    U16Lo,
    U16Hi,
    I16Lo,
    I16Hi,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrimData {
    pub dig_x1: i8,
    pub dig_y1: i8,
    pub dig_x2: i8,
    pub dig_y2: i8,
    pub dig_z1: u16,
    pub dig_z2: i16,
    pub dig_z3: i16,
    pub dig_z4: i16,
    pub dig_xy1: u8,
    pub dig_xy2: i8,
    pub dig_xyz1: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MagRaw {
    pub x: i16,
    pub y: i16,
    pub z: i16,
    pub rhall: u16,
    pub drdy: bool,
}

// ---------------------------------------------------------------- decoding

/// BMA253 12-bit axes: the low nibble of each 16-bit word is status.
pub(crate) fn decode_accel(buf: &[u8]) -> Option<[i16; 3]> {
    if buf.len() < 6 {
        return None;
    }
    Some([
        (i16::from_le_bytes([buf[0], buf[1]])) >> 4,
        (i16::from_le_bytes([buf[2], buf[3]])) >> 4,
        (i16::from_le_bytes([buf[4], buf[5]])) >> 4,
    ])
}

/// BMG160 16-bit axes (no status bits).
pub(crate) fn decode_gyro(buf: &[u8]) -> Option<[i16; 3]> {
    if buf.len() < 6 {
        return None;
    }
    Some([
        i16::from_le_bytes([buf[0], buf[1]]),
        i16::from_le_bytes([buf[2], buf[3]]),
        i16::from_le_bytes([buf[4], buf[5]]),
    ])
}

/// BMM150 burst: X/Y are 13-bit, Z 15-bit, RHALL 14-bit, DRDY in `rhallLSB` bit 0.
pub(crate) fn decode_mag_raw(buf: &[u8]) -> Option<MagRaw> {
    if buf.len() < 8 {
        return None;
    }
    let mut x_raw = (u16::from(buf[1]) << 5) | (u16::from(buf[0]) >> 3);
    let mut y_raw = (u16::from(buf[3]) << 5) | (u16::from(buf[2]) >> 3);
    if x_raw & 0x1000 != 0 {
        x_raw |= 0xe000;
    }
    if y_raw & 0x1000 != 0 {
        y_raw |= 0xe000;
    }
    let mut z_raw = (u16::from(buf[5]) << 7) | (u16::from(buf[4]) >> 1);
    if z_raw & 0x4000 != 0 {
        z_raw |= 0x8000;
    }
    let rhall = (u16::from(buf[7]) << 6) | (u16::from(buf[6]) >> 2);
    Some(MagRaw {
        x: x_raw as i16,
        y: y_raw as i16,
        z: z_raw as i16,
        rhall,
        drdy: buf[6] & 0x01 != 0,
    })
}

/// BMM150 factory trim compensation for X, in 1/16 µT units.
fn compensate_x(t: &TrimData, mag: i16, rhall: u16) -> i16 {
    if mag == BMM150_XYAXES_FLIP_OVERFLOW_ADCVAL || rhall == 0 || t.dig_xyz1 == 0 {
        return BMM150_OVERFLOW_OUTPUT;
    }
    let val = (((u32::from(t.dig_xyz1)) << 14) / u32::from(rhall)) as i64 - 0x4000;
    let mut inner =
        ((i64::from(t.dig_xy2) * ((val * val) >> 7) + val * (i64::from(t.dig_xy1) << 7)) >> 9)
            + 0x100000;
    inner = (inner * (i64::from(t.dig_x2) + 0xa0)) >> 12;
    (((i64::from(mag) * inner) >> 13) + (i64::from(t.dig_x1) << 3)) as i16
}

/// BMM150 factory trim compensation for Y, in 1/16 µT units.
fn compensate_y(t: &TrimData, mag: i16, rhall: u16) -> i16 {
    if mag == BMM150_XYAXES_FLIP_OVERFLOW_ADCVAL || rhall == 0 || t.dig_xyz1 == 0 {
        return BMM150_OVERFLOW_OUTPUT;
    }
    let val = (((u32::from(t.dig_xyz1)) << 14) / u32::from(rhall)) as i64 - 0x4000;
    let mut inner =
        ((i64::from(t.dig_xy2) * ((val * val) >> 7) + val * (i64::from(t.dig_xy1) << 7)) >> 9)
            + 0x100000;
    inner = (inner * (i64::from(t.dig_y2) + 0xa0)) >> 12;
    (((i64::from(mag) * inner) >> 13) + (i64::from(t.dig_y1) << 3)) as i16
}

/// BMM150 factory trim compensation for Z — distinct hall formula; int64 throughout, clamped to i16.
fn compensate_z(t: &TrimData, mag: i16, rhall: u16) -> i16 {
    if mag == BMM150_ZAXIS_HALL_OVERFLOW_ADCVAL
        || t.dig_z2 == 0
        || t.dig_z1 == 0
        || t.dig_xyz1 == 0
        || rhall == 0
    {
        return BMM150_OVERFLOW_OUTPUT;
    }
    let a = (i64::from(mag) - i64::from(t.dig_z4)) << 15;
    let dr = i64::from(rhall as i16) - i64::from(t.dig_xyz1 as i16);
    let b = (i64::from(t.dig_z3) * dr) >> 2;
    let num = a - b;
    let inner = (((i64::from(t.dig_z1) * i64::from(rhall as i16)) << 1) + (1 << 15)) >> 16;
    let den = i64::from(t.dig_z2) + i64::from(inner as i16);
    if den == 0 {
        return BMM150_OVERFLOW_OUTPUT;
    }
    (num / den).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
}

pub(crate) fn compensate(t: &TrimData, raw: &MagRaw) -> [i16; 3] {
    [
        compensate_x(t, raw.x, raw.rhall),
        compensate_y(t, raw.y, raw.rhall),
        compensate_z(t, raw.z, raw.rhall),
    ]
}

// --------------------------------------------------------- pure bit helpers

/// `(existing & 0x03) | (duration << 2)` — slow/no-motion duration, preserving slope bits.
pub(crate) fn slow_duration_bits(existing: u8, duration: u8) -> u8 {
    (existing & 0x03) | (duration << 2)
}

/// `(existing & !0x03) | (duration & 0x03)` — slope duration, preserving slow bits.
pub(crate) fn slope_duration_bits(existing: u8, duration: u8) -> u8 {
    (existing & !0x03) | (duration & 0x03)
}

/// Interrupt enable mask for slow/no-motion: slow mode is 0x07, no-motion is 0x0F.
pub(crate) fn slow_no_motion_int_en(slow_motion: bool) -> u8 {
    if slow_motion {
        ACCEL_INT_EN_SLOW_XYZ
    } else {
        ACCEL_INT_EN_SLOW_XYZ | ACCEL_INT_EN_SLOW_NO_MOTION_SEL
    }
}

/// One evdev `input_event`: true when it is a key-down for `keycode`.
/// `size` is 16 on 32-bit targets and 24 on 64-bit hosts.
pub(crate) fn evdev_key_down(event: &[u8], size: usize, keycode: u16) -> bool {
    if size < 8 || event.len() < size {
        return false;
    }
    let typ = u16::from_le_bytes([event[size - 8], event[size - 7]]);
    let code = u16::from_le_bytes([event[size - 6], event[size - 5]]);
    let val = i32::from_le_bytes([
        event[size - 4],
        event[size - 3],
        event[size - 2],
        event[size - 1],
    ]);
    typ == 0x01 && code == keycode && val == 1
}

// ------------------------------------------------------------------ evdev

struct Evdev {
    fd: c_int,
}

impl Evdev {
    fn open(path: &str) -> Option<Evdev> {
        let c = std::ffi::CString::new(path).ok()?;
        // SAFETY: valid NUL-terminated path; fd is owned by this struct.
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        (fd >= 0).then_some(Evdev { fd })
    }

    fn raw_fd(&self) -> RawFd {
        self.fd
    }

    fn event_size() -> usize {
        if cfg!(target_pointer_width = "64") {
            24
        } else {
            16
        }
    }

    /// Drain queued events; report whether a fresh INT edge was among them.
    fn take_edge(&mut self, keycode: u16) -> bool {
        let size = Self::event_size();
        let mut buf = [0u8; 16 * 16];
        let mut found = false;
        loop {
            // SAFETY: `buf` is writable for its whole length.
            let n =
                unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            let whole = (n as usize / size) * size;
            for event in buf[..whole].chunks_exact(size) {
                if evdev_key_down(event, size, keycode) {
                    found = true;
                }
            }
        }
        found
    }
}

impl Drop for Evdev {
    fn drop(&mut self) {
        // SAFETY: fd was returned by `open` and is closed once.
        unsafe {
            libc::close(self.fd);
        }
    }
}

// -------------------------------------------------------------- the device

pub struct Bmx055 {
    bus_path: String,
    evdev_path: String,
    keycode: u16,
    accel: Option<I2cDevice>,
    gyro: Option<I2cDevice>,
    mag: Option<I2cDevice>,
    trim: TrimData,
    /// Mean raw gyro counts (65.6 LSB/DPS; the trait returns counts, so the
    /// bias is subtracted before the service applies the scale).
    gyro_bias_counts: [f64; 3],
    evdev: Option<Evdev>,
}

impl Default for Bmx055 {
    fn default() -> Bmx055 {
        Bmx055::new()
    }
}

impl Bmx055 {
    pub fn new() -> Bmx055 {
        Bmx055::with_paths(I2C_BUS, EVDEV_DEVICE, EVDEV_KEYCODE)
    }

    /// Raw file descriptor of the gpio-keys evdev interrupt line when opened,
    /// suitable for `poll(2)` so hardware motion IRQs wake the loop immediately.
    pub fn irq_raw_fd(&self) -> Option<RawFd> {
        self.evdev.as_ref().map(Evdev::raw_fd)
    }

    fn with_paths(bus_path: &str, evdev_path: &str, keycode: u16) -> Bmx055 {
        Bmx055 {
            bus_path: bus_path.to_string(),
            evdev_path: evdev_path.to_string(),
            keycode,
            accel: None,
            gyro: None,
            mag: None,
            trim: TrimData::default(),
            gyro_bias_counts: [0.0; 3],
            evdev: None,
        }
    }

    fn accel(&self) -> Result<&I2cDevice, ImuError> {
        self.accel.as_ref().ok_or(ImuError::Hal)
    }
    fn gyro(&self) -> Result<&I2cDevice, ImuError> {
        self.gyro.as_ref().ok_or(ImuError::Hal)
    }
    fn mag(&self) -> Result<&I2cDevice, ImuError> {
        self.mag.as_ref().ok_or(ImuError::Hal)
    }

    fn open(path: &str, addr: u8) -> Result<I2cDevice, ImuError> {
        I2cDevice::open(path, addr).map_err(|_| ImuError::Hal)
    }

    fn write(dev: &I2cDevice, reg: u8, value: u8) -> Result<(), ImuError> {
        dev.write_byte_data(reg, value).map_err(|_| ImuError::Hal)
    }

    fn read(dev: &I2cDevice, reg: u8) -> Result<u8, ImuError> {
        dev.read_byte_data(reg).map_err(|_| ImuError::Hal)
    }

    fn block(dev: &I2cDevice, reg: u8, count: usize) -> Result<Vec<u8>, ImuError> {
        dev.read_i2c_block_data(reg, count)
            .map_err(|_| ImuError::Hal)
    }

    /// Initialize the accelerometer: check chip id 0xFA/0xFB, then power on.
    fn init_accel(&mut self) -> Result<(), ImuError> {
        let dev = Self::open(&self.bus_path, ACCEL_ADDR)?;
        let id = Self::read(&dev, ACCEL_CHIP_ID)?;
        if id != 0xfa && id != 0xfb {
            return Err(ImuError::Hal);
        }
        Self::write(&dev, ACCEL_PMU_LPW, 0x00)?;
        self.accel = Some(dev);
        Ok(())
    }

    /// Initialize and configure the gyroscope: chip id 0x0F, power on, range, bandwidth.
    fn init_gyro(&mut self) -> Result<(), ImuError> {
        let dev = Self::open(&self.bus_path, GYRO_ADDR)?;
        if Self::read(&dev, GYRO_CHIP_ID)? != 0x0f {
            return Err(ImuError::Hal);
        }
        let was_suspended = Self::read(&dev, GYRO_LPM1)? != 0x00;
        for (reg, value) in GYRO_CONFIGURE {
            Self::write(&dev, reg, value)?;
        }
        if was_suspended {
            // BMG160 deep-suspend → normal startup time (t_su_ds ≤ 30 ms) so
            // subsequent gyro calibration reads valid samples.
            std::thread::sleep(GYRO_WAKE_DELAY);
        }
        self.gyro = Some(dev);
        Ok(())
    }

    /// Initialize the magnetometer: power on, 5 ms settle, id 0x32, rep/ODR, trim read.
    fn init_mag(&mut self) -> Result<(), ImuError> {
        let dev = Self::open(&self.bus_path, MAG_ADDR)?;
        Self::write(&dev, MAG_POWER_CTRL, MAG_POWER_CTRL_ACTIVE)?;
        std::thread::sleep(MAG_POWER_ON_DELAY);
        if Self::read(&dev, MAG_CHIP_ID)? != 0x32 {
            return Err(ImuError::Hal);
        }
        Self::write(&dev, MAG_REPXY, MAG_REPXY_REGULAR)?;
        Self::write(&dev, MAG_REPZ, MAG_REPZ_REGULAR)?;
        Self::write(&dev, MAG_OPMODE_ODR, MAG_OPMODE_NORMAL_10HZ)?;
        self.trim = read_trim(&dev)?;
        self.mag = Some(dev);
        Ok(())
    }

    fn read_gyro_raw(&self) -> Result<[i16; 3], ImuError> {
        let buf = Self::block(self.gyro()?, GYRO_RATE_X_LSB, 6)?;
        decode_gyro(&buf).ok_or(ImuError::Hal)
    }

    fn read_mag_raw(&self) -> Result<MagRaw, ImuError> {
        let buf = Self::block(self.mag()?, MAG_DATAX_LSB, 8)?;
        decode_mag_raw(&buf).ok_or(ImuError::Hal)
    }
}

fn read_trim(dev: &I2cDevice) -> Result<TrimData, ImuError> {
    // Read each trim register in MAG_TRIM_REGS order and pair LSB/MSB.
    let mut t = TrimData::default();
    let mut z1 = (0u16, 0u16);
    let mut z2 = (0u16, 0u16);
    let mut z3 = (0u16, 0u16);
    let mut z4 = (0u16, 0u16);
    let mut xyz1 = (0u16, 0u16);
    for (reg, kind) in MAG_TRIM_REGS {
        let v = Bmx055::read(dev, reg)?;
        match kind {
            TrimKind::I8 if reg == 0x5d => t.dig_x1 = v as i8,
            TrimKind::I8 if reg == 0x5e => t.dig_y1 = v as i8,
            TrimKind::I8 if reg == 0x64 => t.dig_x2 = v as i8,
            TrimKind::I8 if reg == 0x65 => t.dig_y2 = v as i8,
            TrimKind::U16Lo if reg == 0x6a => z1.0 = u16::from(v),
            TrimKind::U16Hi if reg == 0x6b => z1.1 = u16::from(v),
            TrimKind::I16Lo if reg == 0x68 => z2.0 = u16::from(v),
            TrimKind::I16Hi if reg == 0x69 => z2.1 = u16::from(v),
            TrimKind::I16Lo if reg == 0x6e => z3.0 = u16::from(v),
            TrimKind::I16Hi if reg == 0x6f => z3.1 = u16::from(v),
            TrimKind::I16Lo if reg == 0x62 => z4.0 = u16::from(v),
            TrimKind::I16Hi if reg == 0x63 => z4.1 = u16::from(v),
            TrimKind::U8 if reg == 0x71 => t.dig_xy1 = v,
            TrimKind::I8 if reg == 0x70 => t.dig_xy2 = v as i8,
            TrimKind::U16Lo if reg == 0x6c => xyz1.0 = u16::from(v),
            TrimKind::U16Hi if reg == 0x6d => xyz1.1 = u16::from(v),
            _ => {}
        }
    }
    t.dig_z1 = (z1.1 << 8) | z1.0;
    t.dig_z2 = ((z2.1 << 8) | z2.0) as i16;
    t.dig_z3 = ((z3.1 << 8) | z3.0) as i16;
    t.dig_z4 = ((z4.1 << 8) | z4.0) as i16;
    t.dig_xyz1 = (xyz1.1 << 8) | xyz1.0;
    Ok(t)
}

// ------------------------------------------------------------ kernel unbind

const KERNEL_DRIVERS: [(&str, &str); 5] = [
    ("bmc150_accel_i2c", "3-0018"),
    ("bma2x2_i2c", "3-0018"),
    ("bmg160_i2c", "3-0068"),
    ("bmc150_magn_i2c", "3-0010"),
    ("bmm150_i2c", "3-0010"),
];

/// Initiate kernel driver unbind across all bound BMX055 entries without sleeping.
/// Returns `Ok(true)` if all entries are already unbound, `Ok(false)` if sysfs is still settling.
fn poll_unbind_kernel_driver() -> Result<bool, ImuError> {
    let mut still_bound = false;
    for (driver, device) in KERNEL_DRIVERS {
        let bound = PathBuf::from(format!("/sys/bus/i2c/drivers/{driver}/{device}"));
        if !bound.exists() {
            continue;
        }
        let unbind = PathBuf::from(format!("/sys/bus/i2c/drivers/{driver}/unbind"));
        let Ok(mut file) = OpenOptions::new().write(true).open(&unbind) else {
            if !unbind.exists() {
                continue;
            }
            return Err(ImuError::Hal);
        };
        if let Err(e) = file.write_all(device.as_bytes()) {
            if e.raw_os_error() != Some(libc::ENODEV) {
                return Err(ImuError::Hal);
            }
            continue;
        }
        if bound.exists() {
            still_bound = true;
        }
    }
    Ok(!still_bound)
}

/// Unbind any kernel BMX055 I²C drivers in parallel and wait up to `UNBIND_SETTLE`
/// total for sysfs to release them.
fn unbind_kernel_driver() -> Result<(), ImuError> {
    if poll_unbind_kernel_driver()? {
        return Ok(());
    }
    let deadline = Instant::now() + UNBIND_SETTLE;
    loop {
        let any_bound = KERNEL_DRIVERS
            .iter()
            .any(|(d, dev)| PathBuf::from(format!("/sys/bus/i2c/drivers/{d}/{dev}")).exists());
        if !any_bound {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(ImuError::Hal);
        }
        std::thread::sleep(UNBIND_POLL);
    }
}

impl Imu for Bmx055 {
    fn unbind_kernel_driver(&mut self) -> Result<(), ImuError> {
        unbind_kernel_driver()
    }

    fn poll_unbind_kernel_driver(&mut self) -> Result<bool, ImuError> {
        poll_unbind_kernel_driver()
    }

    fn init(&mut self) -> Result<(), ImuError> {
        self.init_accel()?;
        self.init_gyro()?;
        self.init_mag()?;
        // The evdev line is optional: a missing node leaves the I2C poller as
        // the fallback.
        self.evdev = Evdev::open(&self.evdev_path);
        Ok(())
    }

    fn soft_reset(&mut self) -> Result<(), ImuError> {
        Self::write(self.accel()?, ACCEL_BGW_SOFTRESET, 0xb6)?;
        let gyro = self.gyro()?;
        let write = Self::write(gyro, GYRO_BGW_SOFTRESET, 0xb6);
        for _ in 0..GYRO_RESET_ATTEMPTS {
            std::thread::sleep(GYRO_RESET_DELAY);
            if Self::read(gyro, GYRO_CHIP_ID)? == 0x0f {
                return Ok(());
            }
        }
        write?;
        Err(ImuError::Hal)
    }

    fn configure_gyro(&mut self) -> Result<(), ImuError> {
        let gyro = self.gyro()?;
        for (reg, value) in GYRO_CONFIGURE {
            Self::write(gyro, reg, value)?;
        }
        Ok(())
    }

    fn calibrate_gyro(&mut self, samples: u32) -> Result<(), ImuError> {
        let samples = if samples < 10 { 100 } else { samples };
        let mut sum = [0f64; 3];
        for _ in 0..samples {
            let raw = self.read_gyro_raw()?;
            for i in 0..3 {
                sum[i] += f64::from(raw[i]);
            }
        }
        for (bias, total) in self.gyro_bias_counts.iter_mut().zip(sum) {
            *bias = total / f64::from(samples);
        }
        Ok(())
    }

    fn suspend_aux_sensors(&mut self) -> Result<(), ImuError> {
        Self::write(self.gyro()?, GYRO_LPM1, GYRO_LPM1_DEEP_SUSPEND)?;
        Self::write(self.mag()?, MAG_POWER_CTRL, MAG_POWER_CTRL_SUSPEND)
    }

    fn resume_aux_sensors(&mut self) -> Result<(), ImuError> {
        let gyro = self.gyro()?;
        let was_suspended = Self::read(gyro, GYRO_LPM1)? != 0x00;
        for (reg, value) in GYRO_CONFIGURE {
            Self::write(gyro, reg, value)?;
        }
        if was_suspended {
            std::thread::sleep(GYRO_WAKE_DELAY);
        }
        let mag = self.mag()?;
        Self::write(mag, MAG_POWER_CTRL, MAG_POWER_CTRL_ACTIVE)?;
        std::thread::sleep(MAG_POWER_ON_DELAY);
        Self::write(mag, MAG_REPXY, MAG_REPXY_REGULAR)?;
        Self::write(mag, MAG_REPZ, MAG_REPZ_REGULAR)?;
        Self::write(mag, MAG_OPMODE_ODR, MAG_OPMODE_NORMAL_10HZ)
    }

    fn set_bandwidth(&mut self, bw: u8) -> Result<(), ImuError> {
        Self::write(self.accel()?, ACCEL_PMU_BW, bw)
    }

    fn disable_any_motion(&mut self) -> Result<(), ImuError> {
        Self::write(self.accel()?, ACCEL_INT_EN_0, 0x00)
    }

    fn enable_any_motion(&mut self, threshold: u8, duration: u8) -> Result<(), ImuError> {
        let accel = self.accel()?;
        let existing = Self::read(accel, ACCEL_SLO_NO_MOT_DURATION)?;
        Self::write(
            accel,
            ACCEL_SLO_NO_MOT_DURATION,
            slope_duration_bits(existing, duration),
        )?;
        Self::write(accel, ACCEL_SLOPE_THRESHOLD, threshold)?;
        Self::write(accel, ACCEL_INT_EN_0, ACCEL_INT_EN_SLOPE_XYZ)
    }

    fn disable_slow_no_motion(&mut self) -> Result<(), ImuError> {
        Self::write(self.accel()?, ACCEL_INT_EN_2, 0x00)
    }

    fn configure_slow_no_motion(&mut self, threshold: u8, duration: u8) -> Result<(), ImuError> {
        let accel = self.accel()?;
        Self::write(accel, ACCEL_SLO_NO_MOT_THRESHOLD, threshold)?;
        let existing = Self::read(accel, ACCEL_SLO_NO_MOT_DURATION)?;
        Self::write(
            accel,
            ACCEL_SLO_NO_MOT_DURATION,
            slow_duration_bits(existing, duration),
        )
    }

    fn enable_slow_no_motion(&mut self, on: bool) -> Result<(), ImuError> {
        Self::write(self.accel()?, ACCEL_INT_EN_2, slow_no_motion_int_en(on))
    }

    fn configure_interrupt_pins(
        &mut self,
        pin: InterruptPin,
        latched: bool,
    ) -> Result<(), ImuError> {
        let accel = self.accel()?;
        let mut out_ctrl = Self::read(accel, ACCEL_INT_OUT_CTRL)?;
        if matches!(pin, InterruptPin::Int1 | InterruptPin::Both) {
            out_ctrl |= ACCEL_INT1_ACTIVE_HIGH;
            out_ctrl &= !ACCEL_INT1_OPEN_DRAIN;
        }
        if pin == InterruptPin::Both {
            out_ctrl |= ACCEL_INT2_ACTIVE_HIGH;
            out_ctrl &= !ACCEL_INT2_OPEN_DRAIN;
        }
        Self::write(accel, ACCEL_INT_OUT_CTRL, out_ctrl)?;
        let mode = if latched {
            ACCEL_INT_LATCHED
        } else {
            ACCEL_INT_NON_LATCHED
        };
        Self::write(accel, ACCEL_INT_LATCH, mode)
    }

    fn disable_interrupt_mapping(&mut self) -> Result<(), ImuError> {
        let accel = self.accel()?;
        Self::write(accel, ACCEL_INT_MAP_0, 0x00)?;
        Self::write(accel, ACCEL_INT_MAP_2, 0x00)
    }

    fn map_any_motion_to_pins(&mut self, pin: InterruptPin) -> Result<(), ImuError> {
        let accel = self.accel()?;
        if matches!(pin, InterruptPin::Int1 | InterruptPin::Both) {
            let existing = Self::read(accel, ACCEL_INT_MAP_0)?;
            Self::write(accel, ACCEL_INT_MAP_0, existing | ACCEL_INT1_MAP_SLOPE)?;
        }
        if pin == InterruptPin::Both {
            let existing = Self::read(accel, ACCEL_INT_MAP_2)?;
            Self::write(accel, ACCEL_INT_MAP_2, existing | ACCEL_INT2_MAP_SLOPE)?;
        }
        Ok(())
    }

    fn map_slow_motion_to_pins(&mut self, pin: InterruptPin) -> Result<(), ImuError> {
        let accel = self.accel()?;
        if matches!(pin, InterruptPin::Int1 | InterruptPin::Both) {
            Self::write(accel, ACCEL_INT_MAP_0, ACCEL_INT1_MAP_SLOW_NO_MOTION)?;
        }
        if pin == InterruptPin::Both {
            Self::write(accel, ACCEL_INT_MAP_2, ACCEL_INT2_MAP_SLOW_NO_MOTION)?;
        }
        Ok(())
    }

    fn clear_latched_interrupt(&mut self) -> Result<(), ImuError> {
        // Reset comes with the latch mode so future edges stay latched.
        Self::write(self.accel()?, ACCEL_INT_RST_LATCH, 0x80 | ACCEL_INT_LATCHED)
    }

    fn read_int_status_0(&mut self) -> Result<u8, ImuError> {
        Self::read(self.accel()?, ACCEL_INT_STATUS_0)
    }

    fn int_edge_pending(&mut self) -> bool {
        // Only the gpio-keys fast path: without the node the service's 100 ms
        // INT_STATUS_0 poller is the fallback.
        match self.evdev.as_mut() {
            Some(ev) => ev.take_edge(self.keycode),
            None => false,
        }
    }

    fn read_accel(&mut self) -> Result<[i16; 3], ImuError> {
        let buf = Self::block(self.accel()?, ACCEL_ACCD_X_LSB, 6)?;
        decode_accel(&buf).ok_or(ImuError::Hal)
    }

    fn read_gyro(&mut self) -> Result<[i16; 3], ImuError> {
        let raw = self.read_gyro_raw()?;
        let mut out = [0i16; 3];
        for i in 0..3 {
            out[i] = (f64::from(raw[i]) - self.gyro_bias_counts[i])
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        }
        Ok(out)
    }

    fn read_mag(&mut self) -> Result<[i16; 3], ImuError> {
        let raw = self.read_mag_raw()?;
        Ok(compensate(&self.trim, &raw))
    }
}

impl std::fmt::Debug for Bmx055 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bmx055")
            .field("bus", &self.bus_path)
            .field("evdev", &self.evdev_path)
            .finish()
    }
}

#[cfg(test)]
#[path = "../tests/unit/bmx055.rs"]
mod tests;
