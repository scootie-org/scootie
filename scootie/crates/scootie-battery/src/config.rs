//! Runtime configuration and live-reloadable settings.

#[derive(Clone, Debug)]
pub struct ServiceConfig {
    /// Standby heartbeat interval for an active-role slot.
    pub heartbeat_timeout_ms: u64,
    /// Keep-alive interval for an active-role slot outside standby. The BMS
    /// falls asleep without it, so this is the fast beat while the scooter is
    /// parked or riding.
    pub update_on_ms: u64,
    /// Update interval for an inactive-role slot.
    pub off_update_time_ms: u64,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            heartbeat_timeout_ms: crate::consts::T_DEFAULT_HEARTBEAT,
            update_on_ms: crate::consts::T_UPDATE_ON,
            off_update_time_ms: crate::consts::T_DEFAULT_OFF_UPDATE,
        }
    }
}

/// A reader slot's role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Active,
    Inactive,
}

/// Schmitt-trigger defaults for the aux-low keep-active override.
pub const AUX_LOW_ENTER_DEFAULT_MV: u64 = 11_500;
pub const AUX_LOW_EXIT_DEFAULT_MV: u64 = 12_000;
pub const MAX_VOLTAGE_DELTA_DEFAULT_MV: u64 = 1_000;

/// Live settings the service hot-reloads (`settings` hash).
#[derive(Clone, Debug)]
pub struct LiveSettings {
    pub keep_active_on_seatbox_open: bool,
    pub max_voltage_delta_mv: u64,
    pub aux_enter_mv: u64,
    pub aux_exit_mv: u64,
    pub dual_battery: bool,
    /// Latched aux-low override state.
    pub aux_low_keep_active: bool,
    /// Whether a valid aux reading has been applied since start.
    pub aux_low_evaluated: bool,
}

impl Default for LiveSettings {
    fn default() -> Self {
        LiveSettings {
            keep_active_on_seatbox_open: false,
            max_voltage_delta_mv: MAX_VOLTAGE_DELTA_DEFAULT_MV,
            aux_enter_mv: AUX_LOW_ENTER_DEFAULT_MV,
            aux_exit_mv: AUX_LOW_EXIT_DEFAULT_MV,
            dual_battery: false,
            aux_low_keep_active: false,
            aux_low_evaluated: false,
        }
    }
}

impl LiveSettings {
    /// Effective keep-active flag: user setting OR the aux-low override.
    pub fn effective_keep_active(&self) -> bool {
        self.keep_active_on_seatbox_open || self.aux_low_keep_active
    }
}

/// Aux-low keep-active latch: the first reading since start is judged against
/// exit; later readings follow standard Schmitt hysteresis.
pub fn aux_low_latch(was: bool, have_history: bool, mv: u64, enter: u64, exit: u64) -> bool {
    if was || !have_history {
        mv < exit
    } else {
        mv < enter
    }
}
