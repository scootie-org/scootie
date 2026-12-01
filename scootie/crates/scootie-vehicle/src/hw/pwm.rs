//! The `imx_pwm_led` PWM driver.
//!
//! Eight character devices `/dev/pwm_led0..7`, each configured for a 12000 µs
//! period, prescaler 0, no inversion and repeat 3. Channels 0/1/2/5 are
//! adaptive (not blinkers); all are activated. Cue and fade files use the
//! kernel module's raw encodings: fades are u16 LE samples, even length, at
//! most 4096 bytes; cues are u32 LE actions, a multiple of 4, at most 16 files.
//!
//! Failures are logged and the service keeps running; only "no PWM device at
//! all" is fatal to this subsystem (`Pwm::init` returns `LineFailed`, and
//! `BoardHardware` treats `play_cue` as unavailable).

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::device::HwError;
use crate::hw::usb0::{CommandRunner, SystemRunner};

pub const PWM_LED_COUNT: usize = 8;
pub const MAX_FADE_SIZE: usize = 4096;
pub const MAX_CUES: usize = 16;

pub const FADES_DIR: &str = "/usr/share/led-curves/fades";
pub const CUES_DIR: &str = "/usr/share/led-curves/cues";
const PWM_MODULE_DIR: &str = "/sys/module/imx_pwm_led";
const PWM_MODULE: &str = "imx_pwm_led";

const PWM_LED_CONFIGURE: u64 = 0x7540;
const PWM_LED_OPEN_FADE: u64 = 0x7541;
const PWM_LED_OPEN_CUE: u64 = 0x7542;
const PWM_LED_PLAY_FADE: u64 = 0x7545;
const PWM_LED_PLAY_CUE: u64 = 0x7546;
const PWM_LED_SET_ACTIVE: u64 = 0x7549;
const PWM_LED_SET_ADAPT: u64 = 0x754C;

const PWM_PERIOD: u32 = 12000;
const PWM_PRESCALER: u32 = 0;
const PWM_INVERT: u32 = 0;
const PWM_REPEAT: u32 = 3;
/// Kernel config word: period | prescaler << 16 | invert << 28 | repeat << 29.
pub const PWM_CONFIG: u32 =
    PWM_PERIOD | (PWM_PRESCALER << 16) | (PWM_INVERT << 28) | (PWM_REPEAT << 29);

/// The per-device character-device seam.
pub trait PwmFd {
    fn ioctl(&mut self, cmd: u64, arg: i32) -> std::io::Result<()>;
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()>;
}

impl PwmFd for File {
    fn ioctl(&mut self, cmd: u64, arg: i32) -> std::io::Result<()> {
        let rc = unsafe { libc::ioctl(self.as_raw_fd(), cmd as libc::c_ulong, arg) };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        Write::write_all(self, data)
    }
}

/// Everything `init` touches, so the host test can drive a complete virtual
/// device set.
pub trait PwmOps {
    fn driver_ready(&mut self) -> bool;
    fn run(&mut self, program: &str, args: &[&str]) -> Result<(), HwError>;
    fn device_exists(&mut self, index: usize) -> bool;
    fn sleep(&mut self, ms: u64);
    fn open_device(&mut self, index: usize) -> Option<Box<dyn PwmFd>>;
    fn fades_dir(&self) -> PathBuf;
    fn cues_dir(&self) -> PathBuf;
}

/// Production operations.
pub struct SystemOps {
    runner: SystemRunner,
}

fn module_loaded() -> bool {
    Path::new(PWM_MODULE_DIR).exists()
}

pub(crate) fn devices_ready() -> bool {
    use std::os::unix::fs::FileTypeExt;
    (0..PWM_LED_COUNT).all(|i| {
        std::fs::metadata(format!("/dev/pwm_led{i}"))
            .map(|m| m.file_type().is_char_device())
            .unwrap_or(false)
    })
}

impl PwmOps for SystemOps {
    fn driver_ready(&mut self) -> bool {
        module_loaded() && devices_ready()
    }

    fn run(&mut self, program: &str, args: &[&str]) -> Result<(), HwError> {
        self.runner.run(program, args)
    }

    fn device_exists(&mut self, index: usize) -> bool {
        Path::new(&format!("/dev/pwm_led{index}")).exists()
    }

    fn sleep(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    fn open_device(&mut self, index: usize) -> Option<Box<dyn PwmFd>> {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/dev/pwm_led{index}"))
        {
            Ok(file) => Some(Box::new(file)),
            Err(e) => {
                log::warn!("failed to open /dev/pwm_led{index}: {e}");
                None
            }
        }
    }

    fn fades_dir(&self) -> PathBuf {
        PathBuf::from(FADES_DIR)
    }

    fn cues_dir(&self) -> PathBuf {
        PathBuf::from(CUES_DIR)
    }
}

/// Fade data must be an even number of bytes and fit in the kernel buffer;
/// cue data must be whole 4-byte actions.
pub fn validate_fade(data: &[u8]) -> Result<(), &'static str> {
    if !data.len().is_multiple_of(2) {
        return Err("must be a multiple of 2");
    }
    if data.len() > MAX_FADE_SIZE {
        return Err("too large");
    }
    Ok(())
}

pub fn validate_cue(data: &[u8]) -> Result<(), &'static str> {
    if !data.len().is_multiple_of(4) {
        return Err("must be a multiple of 4");
    }
    Ok(())
}

/// `fmt.Sscanf(name, "fade%d", &idx)`: prefix + leading decimal digits.
fn file_index(name: &str, prefix: &str) -> Option<usize> {
    let rest = name.strip_prefix(prefix)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn sorted_entries(dir: &Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    Ok(entries)
}

/// Load every `fade<N>` file into one device. Odd-length and oversized files
/// are logged and skipped, exactly as `loadFades` did.
pub fn load_fades(device: &mut dyn PwmFd, dir: &Path) -> std::io::Result<()> {
    for path in sorted_entries(dir)? {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        let idx = match file_index(name, "fade") {
            Some(i) if i < MAX_FADE_SIZE => i,
            _ => continue,
        };
        let mut data = Vec::new();
        match File::open(&path).and_then(|mut f| f.read_to_end(&mut data)) {
            Ok(_) => {}
            Err(e) => {
                log::warn!("failed to open fade file {name}: {e}");
                continue;
            }
        }
        if let Err(reason) = validate_fade(&data) {
            log::warn!("invalid fade data size {} in {name}, {reason}", data.len());
            continue;
        }
        log::info!(
            "loading fade {idx} from {name} ({} bytes, {} samples)",
            data.len(),
            data.len() / 2
        );
        if let Err(e) = device.ioctl(PWM_LED_OPEN_FADE, idx as i32) {
            log::warn!("failed to open fade {idx}: {e}");
            continue;
        }
        if let Err(e) = device.write_all(&data) {
            log::warn!("failed to write fade data: {e}");
        }
    }
    Ok(())
}

/// Load every `cue<N>` file (N < 16) into one device. A size that is not a
/// multiple of 4 is logged and skipped.
pub fn load_cues(device: &mut dyn PwmFd, dir: &Path) -> std::io::Result<()> {
    for path in sorted_entries(dir)? {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        let idx = match file_index(name, "cue") {
            Some(i) if i < MAX_CUES => i,
            _ => continue,
        };
        let mut data = Vec::new();
        match File::open(&path).and_then(|mut f| f.read_to_end(&mut data)) {
            Ok(_) => {}
            Err(e) => {
                log::warn!("failed to open cue file {name}: {e}");
                continue;
            }
        }
        if let Err(reason) = validate_cue(&data) {
            log::warn!("invalid cue data size {} in {name}, {reason}", data.len());
            continue;
        }
        log::info!(
            "loading cue {idx} from {name} ({} bytes, {} actions)",
            data.len(),
            data.len() / 4
        );
        if let Err(e) = device.ioctl(PWM_LED_OPEN_CUE, idx as i32) {
            log::warn!("failed to open cue {idx}: {e}");
            continue;
        }
        if let Err(e) = device.write_all(&data) {
            log::warn!("failed to write cue data: {e}");
        }
    }
    Ok(())
}

/// The PWM subsystem. `enabled` is false only if no device opened.
pub struct Pwm {
    devices: [Option<Box<dyn PwmFd>>; PWM_LED_COUNT],
    enabled: bool,
}

impl Pwm {
    /// Production init: real module, nodes and curves.
    pub fn open() -> Result<Pwm, HwError> {
        let mut ops = SystemOps {
            runner: SystemRunner,
        };
        Pwm::init(&mut ops)
    }

    pub fn init(ops: &mut dyn PwmOps) -> Result<Pwm, HwError> {
        if !ops.driver_ready() {
            log::info!("imx_pwm_led not ready; reloading the module");
            // Module removal is non-fatal; a failure to load is.
            if let Err(e) = ops.run("rmmod", &[PWM_MODULE]) {
                log::info!("rmmod {PWM_MODULE} failed (continuing): {e:?}");
            }
            ops.run("modprobe", &[PWM_MODULE])
                .map_err(|_| HwError::LineFailed)?;
            // Wait up to 10 × 100 ms for the first device node to appear.
            for _ in 0..10 {
                if ops.device_exists(0) {
                    break;
                }
                ops.sleep(100);
            }
        }

        let mut devices: [Option<Box<dyn PwmFd>>; PWM_LED_COUNT] = std::array::from_fn(|_| None);
        for (index, slot) in devices.iter_mut().enumerate() {
            let Some(mut device) = ops.open_device(index) else {
                continue;
            };
            if let Err(e) = device.ioctl(PWM_LED_CONFIGURE, PWM_CONFIG as i32) {
                log::warn!("failed to configure PWM for LED {index}: {e}");
                continue;
            }
            ops.sleep(10);

            // Non-blinker channels are adaptive.
            if !matches!(index, 3 | 4 | 6 | 7) {
                log::debug!("setting LED {index} to adaptive mode");
                if let Err(e) = device.ioctl(PWM_LED_SET_ADAPT, 1) {
                    log::warn!("failed to set adaptive mode for LED {index}: {e}");
                }
                ops.sleep(5);
            }

            *slot = Some(device);
            ops.sleep(5);
            if let Err(e) = set_active(slot.as_mut().unwrap().as_mut(), true) {
                log::warn!("failed to activate LED {index}: {e}");
            }
            ops.sleep(10);
        }

        if devices[0].is_none() {
            log::warn!("failed to initialize any PWM LED device");
            return Err(HwError::LineFailed);
        }

        let mut pwm = Pwm {
            devices,
            enabled: true,
        };
        let fades = ops.fades_dir();
        if let Err(e) = load_fades(pwm.devices[0].as_mut().unwrap().as_mut(), &fades) {
            log::warn!("failed to load fades: {e}");
        }
        let cues = ops.cues_dir();
        if let Err(e) = load_cues(pwm.devices[0].as_mut().unwrap().as_mut(), &cues) {
            log::warn!("failed to load cues: {e}");
        }
        if let Err(e) = pwm.play_cue(0) {
            log::warn!("failed to play initial cue: {e:?}");
        } else {
            log::info!("initial LED cue played");
        }
        Ok(pwm)
    }

    pub fn ready(&self) -> bool { self.enabled && self.devices.iter().all(Option::is_some) }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// `ImxPwmLed.Cleanup` (`hardware/leds.go:451`): deactivate every channel so
    /// no cue keeps a duty latched after the process stops. Failures are logged
    /// only — a channel that will not deactivate is still a shutdown.
    pub fn deactivate_all(&mut self) {
        for (index, slot) in self.devices.iter_mut().enumerate() {
            let Some(device) = slot.as_mut() else { continue };
            if let Err(e) = set_active(device.as_mut(), false) {
                log::warn!("failed to deactivate LED {index} during cleanup: {e}");
            }
        }
        self.enabled = false;
    }

    pub fn play_cue(&mut self, cue: u8) -> Result<(), HwError> {
        if !self.enabled {
            return Err(HwError::LineFailed);
        }
        if cue as usize >= MAX_CUES {
            return Err(HwError::UnknownChannel);
        }
        let device = self.devices[0].as_mut().ok_or(HwError::LineFailed)?;
        device.ioctl(PWM_LED_PLAY_CUE, cue as i32).map_err(|e| {
            log::warn!("failed to play cue {cue}: {e}");
            HwError::LineFailed
        })
    }

    pub fn play_fade(&mut self, channel: u8, fade: u8) -> Result<(), HwError> {
        if channel as usize >= PWM_LED_COUNT || fade as usize >= MAX_FADE_SIZE {
            return Err(HwError::UnknownChannel);
        }
        if !self.enabled {
            return Err(HwError::LineFailed);
        }
        let device = self.devices[channel as usize]
            .as_mut()
            .ok_or(HwError::LineFailed)?;
        set_active(device.as_mut(), true).map_err(|e| {
            log::warn!("failed to activate LED {channel}: {e}");
            HwError::LineFailed
        })?;
        device.ioctl(PWM_LED_OPEN_FADE, fade as i32).map_err(|e| {
            log::warn!("failed to open fade {fade} on LED {channel}: {e}");
            HwError::LineFailed
        })?;
        device.ioctl(PWM_LED_PLAY_FADE, fade as i32).map_err(|e| {
            log::warn!("failed to play fade {fade} on LED {channel}: {e}");
            HwError::LineFailed
        })
    }
}

fn set_active(device: &mut dyn PwmFd, active: bool) -> std::io::Result<()> {
    device.ioctl(PWM_LED_SET_ACTIVE, i32::from(active))
}

#[cfg(test)]
pub(crate) fn test_instance() -> Pwm {
    let mut devices: [Option<Box<dyn PwmFd>>; PWM_LED_COUNT] = std::array::from_fn(|_| None);
    for device in devices.iter_mut() {
        *device = Some(Box::new(File::open("/dev/null").unwrap()));
    }
    Pwm {
        devices,
        enabled: true,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/hw/pwm.rs"]
mod tests;
