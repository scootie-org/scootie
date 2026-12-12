//! Minimal i2c-dev + SMBus transport for the BMX055.
//!
//! Opens one `/dev/i2c-*` descriptor per chip address, binds it once with
//! `I2C_SLAVE`, and performs byte-data reads/writes and
//! `I2C_SMBUS_I2C_BLOCK_DATA` bursts directly via `libc::ioctl`.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use libc::{c_int, c_void};

/// `include/uapi/linux/i2c-dev.h`.
const I2C_SLAVE: libc::c_ulong = 0x0703;
const I2C_SMBUS: libc::c_ulong = 0x0720;
const I2C_SMBUS_READ: u8 = 1;
const I2C_SMBUS_WRITE: u8 = 0;
const I2C_SMBUS_BYTE_DATA: u32 = 2;
const I2C_SMBUS_I2C_BLOCK_DATA: u32 = 8;
/// Linux's `i2c_smbus_data` union is 34 bytes (`block[0]` is the length).
const SMBUS_BLOCK_MAX: usize = 32;

/// `struct i2c_smbus_ioctl_data` — `u8 read_write; u8 command; u32 size; union *data`.
#[repr(C)]
struct SmbusIoctlData {
    read_write: u8,
    command: u8,
    size: u32,
    data: *mut [u8; 34],
}

/// An i2c-dev open, bind, or SMBus ioctl error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct I2cError;

impl std::fmt::Display for I2cError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("i2c transfer failed")
    }
}

impl std::error::Error for I2cError {}

/// One bound i2c slave address on a bus.
pub struct I2cDevice {
    fd: c_int,
}

impl I2cDevice {
    /// Open `path` and bind `addr`.
    pub fn open(path: &str, addr: u8) -> Result<I2cDevice, I2cError> {
        let c_path = CString::new(Path::new(path).as_os_str().as_bytes()).map_err(|_| I2cError)?;
        // SAFETY: `c_path` is a valid NUL-terminated path; the fd is closed by Drop.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(I2cError);
        }
        let dev = I2cDevice { fd };
        let rc = unsafe { libc::ioctl(dev.fd, I2C_SLAVE, addr as libc::c_ulong) };
        if rc < 0 {
            return Err(I2cError);
        }
        Ok(dev)
    }

    fn ioctl(&self, mut data: SmbusIoctlData) -> Result<(), I2cError> {
        // SAFETY: the kernel copies the struct and points `data` at the union
        // buffer owned by the caller for the duration of the ioctl.
        let rc = unsafe {
            libc::ioctl(
                self.fd,
                I2C_SMBUS,
                &mut data as *mut SmbusIoctlData as *mut c_void,
            )
        };
        if rc < 0 {
            Err(I2cError)
        } else {
            Ok(())
        }
    }

    /// Read a single register byte via `I2C_SMBUS_BYTE_DATA`.
    pub fn read_byte_data(&self, reg: u8) -> Result<u8, I2cError> {
        let mut block = [0u8; 34];
        self.ioctl(SmbusIoctlData {
            read_write: I2C_SMBUS_READ,
            command: reg,
            size: I2C_SMBUS_BYTE_DATA,
            data: &mut block,
        })?;
        Ok(block[0])
    }

    /// Write a single register byte via `I2C_SMBUS_BYTE_DATA`.
    pub fn write_byte_data(&self, reg: u8, value: u8) -> Result<(), I2cError> {
        let mut block = [0u8; 34];
        block[0] = value;
        self.ioctl(SmbusIoctlData {
            read_write: I2C_SMBUS_WRITE,
            command: reg,
            size: I2C_SMBUS_BYTE_DATA,
            data: &mut block,
        })
    }

    /// Read a register block via `I2C_SMBUS_I2C_BLOCK_DATA`.
    pub fn read_i2c_block_data(&self, reg: u8, count: usize) -> Result<Vec<u8>, I2cError> {
        if count == 0 || count > SMBUS_BLOCK_MAX {
            return Err(I2cError);
        }
        let mut block = [0u8; 34];
        block[0] = count as u8;
        self.ioctl(SmbusIoctlData {
            read_write: I2C_SMBUS_READ,
            command: reg,
            size: I2C_SMBUS_I2C_BLOCK_DATA,
            data: &mut block,
        })?;
        let got = (block[0] as usize).min(count);
        Ok(block[1..1 + got].to_vec())
    }
}

impl Drop for I2cDevice {
    fn drop(&mut self) {
        // SAFETY: `fd` was returned by `open` and is closed exactly once.
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/i2c.rs"]
mod tests;
