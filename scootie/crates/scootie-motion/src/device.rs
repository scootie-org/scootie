//! The BMX055 hardware boundary the service talks to (`motion.md` "Hardware").
//!
//! The on-target driver over `/dev/i2c-3` (three I²C addresses: 0x18 accel,
//! 0x68 gyro, 0x10 mag) is [`crate::bmx055::Bmx055`]; the host-side scenarios
//! drive *this* trait with a scripted stub, so the service under test is never
//! mocked — only its hardware.

use crate::profile::InterruptPin;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImuError {
    /// A transient i²c error (bus arbitration, ENXIO right after unbind).
    Transient,
    /// A HAL-level failure: the chip did not answer or returned an invalid ID.
    Hal,
}

impl std::fmt::Display for ImuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImuError::Transient => f.write_str("transient i2c error"),
            ImuError::Hal => f.write_str("i2c HAL failure"),
        }
    }
}

/// The BMX055 as one device: the register operations the service performs.
pub trait Imu {
    /// Unbind the kernel driver so the service owns `/dev/i2c-3` directly.
    fn unbind_kernel_driver(&mut self) -> Result<(), ImuError>;
    /// Non-blocking unbind step: returns `Ok(true)` once no kernel driver is bound,
    /// `Ok(false)` while sysfs unbind is still settling.
    fn poll_unbind_kernel_driver(&mut self) -> Result<bool, ImuError> {
        self.unbind_kernel_driver().map(|()| true)
    }
    /// Read both chip IDs and power the accelerometer on.
    fn init(&mut self) -> Result<(), ImuError>;

    fn soft_reset(&mut self) -> Result<(), ImuError>;
    fn configure_gyro(&mut self) -> Result<(), ImuError>;
    fn calibrate_gyro(&mut self, samples: u32) -> Result<(), ImuError>;
    /// Put gyro (BMG160 deep suspend) and magnetometer (BMM150 suspend) into
    /// low-power sleep while keeping the BMA253 accelerometer wake engine intact.
    fn suspend_aux_sensors(&mut self) -> Result<(), ImuError>;
    /// Wake gyro and magnetometer back to normal operating mode.
    fn resume_aux_sensors(&mut self) -> Result<(), ImuError>;

    fn set_bandwidth(&mut self, bw: u8) -> Result<(), ImuError>;

    fn disable_any_motion(&mut self) -> Result<(), ImuError>;
    fn enable_any_motion(&mut self, threshold: u8, duration: u8) -> Result<(), ImuError>;
    fn disable_slow_no_motion(&mut self) -> Result<(), ImuError>;
    fn configure_slow_no_motion(&mut self, threshold: u8, duration: u8) -> Result<(), ImuError>;
    fn enable_slow_no_motion(&mut self, on: bool) -> Result<(), ImuError>;

    fn configure_interrupt_pins(
        &mut self,
        pin: InterruptPin,
        latched: bool,
    ) -> Result<(), ImuError>;
    fn disable_interrupt_mapping(&mut self) -> Result<(), ImuError>;
    fn map_any_motion_to_pins(&mut self, pin: InterruptPin) -> Result<(), ImuError>;
    fn map_slow_motion_to_pins(&mut self, pin: InterruptPin) -> Result<(), ImuError>;

    fn clear_latched_interrupt(&mut self) -> Result<(), ImuError>;
    /// Read `INT_STATUS_0` (0x09); the latch state is decided *before* clearing.
    fn read_int_status_0(&mut self) -> Result<u8, ImuError>;
    /// The gpio-keys INT line: a fresh edge since the last call (the fast path).
    fn int_edge_pending(&mut self) -> bool;

    fn read_accel(&mut self) -> Result<[i16; 3], ImuError>;
    fn read_gyro(&mut self) -> Result<[i16; 3], ImuError>;
    /// BMM150 compensated counts (chip frame), or `Transient` when no sample is
    /// ready.
    fn read_mag(&mut self) -> Result<[i16; 3], ImuError>;
}
