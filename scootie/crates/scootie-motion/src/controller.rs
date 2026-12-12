//! The profile controller — the sole writer of BMX055 chip configuration
//! (`motion.md` "Apply Sequence"; `profile/controller.go`).
//!
//! `Apply` is idempotent: re-applying the current profile is a no-op. On a real
//! change the sequence is: gate the interrupt sources, soft-reset, reconfigure
//! bandwidth/engine/pins, **double-clear the latch with a 100 ms settle in
//! between**, then map the engine to the pin(s) and re-arm.
//!
//! The 100 ms settle is load-bearing: the bandwidth change kicks off a
//! low-pass-filter settle whose transient slope can set the status bit, so a
//! pin mapping installed too early makes the gpio-keys edge fire on a stale
//! latch. The sequence is therefore split at that window — `begin_apply` runs
//! up to the first clear, `finish_apply` the rest — and `advance` closes it when
//! the virtual clock reaches `begin + 100 ms`. No wall-clock sleep.

use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::broker::Val;

use crate::bus::Bus;
use crate::consts::T_SETTLE_MS;
use crate::device::{Imu, ImuError};
use crate::profile::{configs, InterruptMode, InterruptPin, Profile, Spec};

/// The result of asking the controller to apply a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    /// The profile was already current; nothing was written.
    Unchanged,
    /// The sequence started and is waiting for its settle window.
    Started,
}

struct Pending {
    profile: Profile,
    spec: Spec,
    settle_deadline: u64,
}

pub struct Controller {
    current: Option<Profile>,
    pending: Option<Pending>,
    interrupt_enabled: bool,
}

impl Default for Controller {
    fn default() -> Controller {
        Controller::new()
    }
}

impl Controller {
    pub fn new() -> Controller {
        Controller {
            current: None,
            pending: None,
            interrupt_enabled: false,
        }
    }

    pub fn current(&self) -> Option<Profile> {
        self.current
    }

    /// True while the interrupt sources may publish edges (steps 1–8 completed
    /// with a profile that enables interrupts).
    pub fn interrupt_enabled(&self) -> bool {
        self.interrupt_enabled
    }

    pub fn pending_profile(&self) -> Option<Profile> {
        self.pending.as_ref().map(|p| p.profile)
    }

    /// The apply-settle deadline while a profile is in flight (idle-loop
    /// deadline; the 100 ms window is load-bearing).
    pub fn next_deadline(&self) -> Option<u64> {
        self.pending.as_ref().map(|p| p.settle_deadline)
    }

    /// Steps 1–6 of the apply sequence, up to the first latch clear. Gating
    /// happens first so reset/filter transients cannot become motion events.
    pub fn begin_apply(
        &mut self,
        p: Profile,
        dev: &mut dyn Imu,
        now: u64,
    ) -> Result<Apply, ImuError> {
        if self.pending.is_none() && self.current == Some(p) {
            return Ok(Apply::Unchanged);
        }
        if self.pending_profile() == Some(p) {
            return Ok(Apply::Started);
        }
        let spec = configs(p);
        // Any attempted reconfiguration invalidates the previous register
        // proof, including when a later I2C write fails partway through.
        log::info!("applying motion profile {}", p.as_str());
        self.current = None;
        self.pending = None;

        // 1. Gate both interrupt sources while the sequence is in flight.
        self.interrupt_enabled = false;

        // 2. Soft-reset accel + gyro (reset restores ±2000 °/s defaults).
        // In hibernation/sleep keep gyro (BMG160 deep suspend, ~5 µA vs ~5 mA)
        // and mag (BMM150 suspend, <1 µA vs ~170 µA) asleep; the BMA253 wake
        // interrupt engine does not depend on either sensor.
        dev.soft_reset()?;
        if p == Profile::ArmedHibernation {
            dev.suspend_aux_sensors()?;
        } else {
            dev.configure_gyro()?;
        }

        // 3. Bandwidth.
        dev.set_bandwidth(spec.bandwidth)?;

        // 4. Configure the active engine, disable the other.
        match spec.mode {
            InterruptMode::AnyMotion => {
                dev.disable_slow_no_motion()?;
                dev.enable_any_motion(spec.threshold, spec.duration)?;
            }
            InterruptMode::SlowMotion => {
                dev.disable_any_motion()?;
                dev.configure_slow_no_motion(spec.threshold, spec.duration)?;
            }
        }

        // 5. Interrupt pin output (active-high, latched).
        if spec.pin != InterruptPin::None {
            dev.configure_interrupt_pins(spec.pin, true)?;
        }

        // 6a. First latch clear, before the settle window.
        dev.clear_latched_interrupt()?;
        self.pending = Some(Pending {
            profile: p,
            spec,
            settle_deadline: now + T_SETTLE_MS,
        });

        Ok(Apply::Started)
    }

    /// The rest of the apply sequence (steps 6b–8): the second latch clear after
    /// the settle, the engine→pin map, and the profile publish.
    pub fn finish_apply(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu) -> Result<(), ImuError> {
        let Some(pd) = self.pending.take() else {
            return Ok(());
        };

        // 6b. Second latch clear, after the bandwidth/filter settle.
        dev.clear_latched_interrupt()?;

        // 7. Map the engine to the configured pin(s) — or clear the mapping.
        if pd.spec.enable_interrupt {
            match pd.spec.mode {
                InterruptMode::AnyMotion => dev.map_any_motion_to_pins(pd.spec.pin)?,
                InterruptMode::SlowMotion => {
                    dev.map_slow_motion_to_pins(pd.spec.pin)?;
                    dev.enable_slow_no_motion(true)?;
                }
            }
            // 8. Re-arm both interrupt sources.
            self.interrupt_enabled = true;
        } else {
            dev.disable_interrupt_mapping()?;
            self.interrupt_enabled = false;
        }

        log::info!("motion profile applied: {}", pd.profile.as_str());
        self.current = Some(pd.profile);

        // Report register reality, not stale command state.
        bus.state_push(
            StateKey::Motion,
            &[(
                "current-profile".to_string(),
                Val::Text(pd.profile.as_str().to_string()),
            )],
        )
        .map_err(|_| ImuError::Hal)?;
        Ok(())
    }

    /// Complete a pending apply once its settle deadline has passed.
    pub fn advance(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu, now: u64) -> Result<(), ImuError> {
        if let Some(pd) = &self.pending {
            if now >= pd.settle_deadline {
                return self.finish_apply(bus, dev);
            }
        }
        Ok(())
    }

}
