//! The board hardware backend: GPIO outputs, PWM LEDs, usb0 and the physical
//! input reader, behind [`crate::device::VehicleHardware`].
//!
//! Missing devices are retried without reopening healthy GPIO handles. Drive
//! readiness remains false until inputs, lights and required outputs work.

pub mod dbc_led;
pub mod gpio;
pub mod input;
pub mod pwm;
pub mod usb0;

use crate::device::{HwError, VehicleHardware};

pub use gpio::GpioOutputs;
pub use input::InputReader;
pub use pwm::Pwm;
pub use usb0::{SystemUsb0Link, Usb0Link};

/// The real board backend.
pub struct BoardHardware {
    outputs: GpioOutputs,
    pwm: Option<Pwm>,
    usb0: Box<dyn Usb0Link>,
    inputs: Option<InputReader>,
    /// The LP5562 ring/blinker LED driver on `/dev/i2c-2`, owned exclusively
    /// by `scootie-vehicle` (keycard cues arrive via `Q_LED_RING`); absent on
    /// hosts without the chip.
    dbc: Option<dbc_led::DbcLed>,
    /// Edges produced by an explicit `resync_inputs` (which returns `()` on the
    /// trait), drained by the next `poll_inputs`.
    pending: Vec<(&'static str, bool)>,
    retry_at_ms: u64,
}

impl BoardHardware {
    /// Open every device, logging and tolerating each absence.
    pub fn open() -> BoardHardware {
        let mut outputs = GpioOutputs::init(Box::new(gpio::LinuxLineWriter::new()));
        // Claim momentary outputs low immediately, before any slower setup.
        // Rail levels remain lazy so restoration never glitches healthy power.
        for line in [
            "seatbox_lock",
            "horn",
            "handlebar_lock_close",
            "handlebar_lock_open",
        ] {
            let _ = outputs.write(line, false);
        }
        let _ = outputs.write("engine_brake", true);
        let pwm = match Pwm::open() {
            Ok(pwm) => {
                log::info!("PWM lighting initialized");
                Some(pwm)
            }
            Err(e) => {
                log::warn!("PWM LED unavailable: {e:?}");
                None
            }
        };
        let inputs = match InputReader::open(input::GPIOKEYS_DEVICE) {
            Ok(reader) => {
                log::info!("vehicle input device initialized");
                Some(reader)
            }
            Err(e) => {
                log::warn!("input device unavailable: {e:?}");
                None
            }
        };
        BoardHardware {
            outputs,
            pwm,
            usb0: Box::new(usb0::SystemUsb0Link),
            inputs,
            dbc: dbc_led::DbcLed::open(dbc_led::DBC_LED_I2C_DEVICE).ok(),
            pending: Vec::new(),
            retry_at_ms: 0,
        }
    }

    /// Drain queued key events and fire debounce deadlines up to `now_ms`.
    /// Returns edges in occurrence order, ready to feed `Service::input`.
    pub fn poll_inputs(&mut self, now_ms: u64) -> Vec<(&'static str, bool)> {
        let mut edges = std::mem::take(&mut self.pending);
        if let Some(inputs) = self.inputs.as_mut() {
            edges.extend(inputs.poll_at(now_ms));
        }
        edges
    }

    fn needs_recovery(&self) -> bool {
        self.outputs.has_failed()
            || self.inputs.as_ref().is_none_or(|r| !r.healthy())
            || self.pwm.is_none()
    }

    /// Retry missing devices at most once a second. The caller suppresses
    /// potentially slow PWM setup while riding or an actuator pulse is live.
    pub fn recover(&mut self, now_ms: u64, allow_setup: bool) {
        if !self.needs_recovery() || now_ms < self.retry_at_ms {
            return;
        }
        self.retry_at_ms = now_ms.saturating_add(1000);
        self.outputs.recover();
        if self.inputs.as_ref().is_some_and(|r| !r.healthy()) {
            self.inputs = None;
        }
        if self.inputs.is_none() {
            if let Ok(mut reader) = InputReader::open(input::GPIOKEYS_DEVICE) {
                // Seed physical levels after recovery, not just future edges.
                for (_, name, delivered) in input::KEY_MAP {
                    if delivered {
                        if let Ok(value) = reader.read(name) {
                            self.pending.push((name, value));
                        }
                    }
                }
                log::info!("vehicle input device recovered");
                self.inputs = Some(reader);
            }
        }
        if allow_setup && self.pwm.is_none() && pwm::devices_ready() {
            self.pwm = Pwm::open().ok();
            if self.pwm.is_some() {
                log::info!("PWM lighting recovered");
            }
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        let retry = self.needs_recovery().then_some(self.retry_at_ms);
        [
            retry,
            self.inputs.as_ref().and_then(InputReader::next_deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Kernel input readiness wakes immediately; pending debounce deadlines
    /// participate in the caller's timeout. EINTR returns to the signal check.
    pub fn wait(&mut self, timeout_ms: u64) {
        self.wait_with_wake(timeout_ms, None);
    }

    /// Like [`BoardHardware::wait`], also waking immediately when `wake_fd`
    /// becomes readable (e.g., on push-based `StateMirror` notifications).
    pub fn wait_with_wake(&mut self, timeout_ms: u64, wake_fd: Option<libc::c_int>) {
        self.wait_with_wake_and_stop(timeout_ms, wake_fd, None);
    }

    /// Like [`BoardHardware::wait_with_wake`], also waking immediately when
    /// `stop_fd` (a [`scootie_bus::StopHandle`] `eventfd`) becomes readable.
    pub fn wait_with_wake_and_stop(
        &mut self,
        timeout_ms: u64,
        wake_fd: Option<libc::c_int>,
        stop_fd: Option<libc::c_int>,
    ) {
        self.wait_with_fds(timeout_ms, wake_fd, stop_fd, None);
    }

    /// Like [`BoardHardware::wait_with_wake_and_stop`], also waking immediately
    /// when `extra_fd` (e.g. a broker command socket awaiting routed RPC
    /// invocations) becomes readable.
    pub fn wait_with_fds(
        &mut self,
        timeout_ms: u64,
        wake_fd: Option<libc::c_int>,
        stop_fd: Option<libc::c_int>,
        extra_fd: Option<libc::c_int>,
    ) {
        let input_fd = self
            .inputs
            .as_ref()
            .and_then(InputReader::raw_fd)
            .unwrap_or(-1);
        let wake_fd = wake_fd.unwrap_or(-1);
        let stop_fd = stop_fd.unwrap_or(-1);
        let extra_fd = extra_fd.unwrap_or(-1);
        let mut pollfds = [
            libc::pollfd {
                fd: input_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: extra_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                timeout_ms.min(i32::MAX as u64) as i32,
            );
        }
        if pollfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            self.inputs = None;
        }
    }

    #[cfg(test)]
    pub fn has_inputs(&self) -> bool {
        self.inputs.is_some()
    }

    #[cfg(test)]
    pub fn has_pwm(&self) -> bool {
        self.pwm.is_some()
    }
}

impl VehicleHardware for BoardHardware {
    fn ready(&self) -> bool {
        // Propulsion readiness depends on physical inputs and safety GPIO
        // outputs; decorative PWM LED cues must never lock the parking brake
        // on or block ReadyToDrive.
        self.inputs.as_ref().is_some_and(InputReader::healthy) && self.outputs.healthy()
    }
    fn read_input(&mut self, line: &str) -> Result<bool, HwError> {
        match self.inputs.as_mut() {
            Some(inputs) => inputs.read(line),
            None => Err(HwError::LineFailed),
        }
    }

    fn write_output(&mut self, line: &str, value: bool) -> Result<(), HwError> {
        self.outputs.write(line, value)
    }

    fn play_cue(&mut self, cue: u8) -> Result<(), HwError> {
        // Do not tear down `self.pwm` on a single ioctl error (e.g. EBUSY
        // while a previous fade is active): dropping all 8 handles forces a
        // 1 s `Pwm::open()` + `cue 0` reset loop that flickers the blinkers.
        match self.pwm.as_mut() {
            Some(pwm) => pwm.play_cue(cue),
            None => Err(HwError::LineFailed),
        }
    }

    fn play_fade(&mut self, channel: u8, fade: u8) -> Result<(), HwError> {
        match self.pwm.as_mut() {
            Some(pwm) => pwm.play_fade(channel, fade),
            None => Err(HwError::LineFailed),
        }
    }

    fn set_dbc_led(&mut self, color: &str, brightness: u8) -> Result<(), HwError> {
        match self.dbc.as_mut() {
            Some(led) => led.set(color, brightness),
            None => Err(HwError::LineFailed),
        }
    }

    fn set_usb0(&mut self, enabled: bool) -> Result<(), HwError> {
        usb0::set_usb0(self.usb0.as_ref(), enabled)
    }

    fn resync_inputs(&mut self) {
        if let Some(inputs) = self.inputs.as_mut() {
            self.pending.extend(inputs.resync());
        }
    }

    fn leds_off(&mut self) {
        if let Some(pwm) = self.pwm.as_mut() {
            pwm.deactivate_all();
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/hw/mod.rs"]
mod tests;
