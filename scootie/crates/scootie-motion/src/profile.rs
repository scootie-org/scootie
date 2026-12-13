//! Chip profile mapping from `(alarm.status, power-manager.state)` to BMX055
//! register settings, and the derivation function that selects them.
//!
//! Note that the `waiting` profile routes slow-motion detection to INT1 with
//! the interrupt enabled so the poller can observe latched events during the
//! waiting window.

/// The accelerometer interrupt engine a profile selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptMode {
    AnyMotion,
    SlowMotion,
}

/// The physical INT pin(s) a profile routes the engine to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptPin {
    None,
    Int1,
    Both,
}

impl InterruptPin {
    pub fn as_str(self) -> &'static str {
        match self {
            InterruptPin::None => "none",
            InterruptPin::Int1 => "int1",
            InterruptPin::Both => "both",
        }
    }
}

/// A derived chip configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    pub mode: InterruptMode,
    pub bandwidth: u8,
    pub threshold: u8,
    pub duration: u8,
    pub pin: InterruptPin,
    /// `false` configures the engine but must not assert a physical interrupt.
    pub enable_interrupt: bool,
}

/// The five steady-state profiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Idle,
    ArmedAwake,
    /// Stricter than awake so ambient vibration cannot wake a powered-down MDB.
    ArmedHibernation,
    Level1,
    Waiting,
}

impl Profile {
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Idle => "idle",
            Profile::ArmedAwake => "armed-awake",
            Profile::ArmedHibernation => "armed-hibernation",
            Profile::Level1 => "level1",
            Profile::Waiting => "waiting",
        }
    }
}

/// `profile.Configs` — the register values and their physical contract.
pub fn configs(p: Profile) -> Spec {
    use crate::consts::{ACCEL_BW_15_63HZ, ACCEL_BW_31_25HZ, ACCEL_BW_7_81HZ};
    match p {
        Profile::Idle => Spec {
            mode: InterruptMode::SlowMotion,
            bandwidth: ACCEL_BW_7_81HZ,
            threshold: 0x14,
            duration: 0x02,
            pin: InterruptPin::None,
            enable_interrupt: false,
        },
        Profile::ArmedAwake => Spec {
            // Any-motion: 31.25 Hz, ≈23 mg, four samples (~64 ms).
            mode: InterruptMode::AnyMotion,
            bandwidth: ACCEL_BW_31_25HZ,
            threshold: 0x06,
            duration: 0x03,
            pin: InterruptPin::Both,
            enable_interrupt: true,
        },
        Profile::ArmedHibernation => Spec {
            // Same cadence, ≈31 mg to reject urban vibration.
            mode: InterruptMode::AnyMotion,
            bandwidth: ACCEL_BW_31_25HZ,
            threshold: 0x08,
            duration: 0x03,
            pin: InterruptPin::Both,
            enable_interrupt: true,
        },
        Profile::Level1 => Spec {
            mode: InterruptMode::SlowMotion,
            bandwidth: ACCEL_BW_15_63HZ,
            threshold: 0x08,
            duration: 0x03,
            pin: InterruptPin::Both,
            enable_interrupt: true,
        },
        Profile::Waiting => Spec {
            // INT1 latches slow motion for the poller during the L2 window.
            mode: InterruptMode::SlowMotion,
            bandwidth: ACCEL_BW_7_81HZ,
            threshold: 0x06,
            duration: 0x03,
            pin: InterruptPin::Int1,
            enable_interrupt: true,
        },
    }
}

/// `profile.Derive` — armed mode is switched before hibernation, so the profile
/// reaches the registers before power-manager completes the transition.
pub fn derive(alarm_status: &str, pm_state: &str) -> Profile {
    match alarm_status {
        "armed" => {
            if is_hibernation_imminent(pm_state) {
                Profile::ArmedHibernation
            } else {
                Profile::ArmedAwake
            }
        }
        "level-1-triggered" => Profile::Level1,
        "level-2-triggered" => Profile::Waiting,
        _ => Profile::Idle,
    }
}

/// Whether the power-manager state indicates hibernation is imminent or active.
pub fn is_hibernation_imminent(pm_state: &str) -> bool {
    matches!(
        pm_state,
        "hibernating-imminent"
            | "hibernating-manual-imminent"
            | "hibernating-timer-imminent"
            | "hibernating"
            | "hibernating-manual"
            | "hibernating-timer"
            | "hibernating-for-imminent"
            | "hibernating-for"
            | "suspending-imminent"
            | "suspending"
    )
}
