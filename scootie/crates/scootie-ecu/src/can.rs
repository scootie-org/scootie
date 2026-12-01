//! The CAN I/O the service talks to, and the link watcher it runs on top of it.
//!
//! Two implementations exist: the shipped backend in
//! [`crate::backend::socketcan`] (raw `AF_CAN` socket, link sampling from
//! [`crate::backend::netlink`]) and the harness' scripted fake. The service is
//! never mocked — only the controller bus is.
//!
//! Ported from `ecu-service/bosch.go` (frame IDs, calibration factors) and
//! `canlink.go` (state names, counter summary, edge-triggered log lines).

/// Receive frame IDs (`bosch.go:15-27`).
pub const ID_STATUS1: u32 = 0x7E0;
pub const ID_STATUS2: u32 = 0x7E1;
pub const ID_STATUS3: u32 = 0x7E2;
pub const ID_STATUS4: u32 = 0x7E3;
pub const ID_GEAR: u32 = 0x7E4;
pub const ID_EBS_STATUS: u32 = 0x7E5;
pub const ID_STATUS5: u32 = 0x7E8;
pub const ID_MAX_VOLTAGE: u32 = 0x7E9;
pub const ID_MIN_VOLTAGE: u32 = 0x7EA;
pub const ID_SPEED_LIMIT: u32 = 0x7EB;
pub const ID_WHEEL_CIRCUMFERENCE: u32 = 0x7EC;
pub const ID_MAX_PHASE_CURRENT: u32 = 0x7EE;
pub const ID_STARTUP_PHASE_CURRENT: u32 = 0x7EF;

/// Transmit frame IDs.
pub const TX_CONTROL: u32 = 0x4E0;
pub const TX_GEAR_CONTROL: u32 = 0x4E1;
pub const TX_EBS_SET: u32 = 0x4E2;
pub const TX_STATUS_REQUEST: u32 = 0x4EF;

/// Calibration factors (empirically derived, `bosch.go:35-41`).
pub const CALIBRATION_FACTOR: f64 = 1.03;
pub const SPEED_TOLERANCE_FACTOR: f64 = 1.155556;
pub const ODOMETER_CALIBRATION: f64 = 1.07;

/// Moving-average window for the reported speed (`bosch.go:44`).
pub const SPEED_WINDOW: usize = 3;

/// Prevents energy integration across gaps, e.g. ECU off (`bosch.go:50-51`).
pub const MAX_POWER_DELTA_SECONDS: f64 = 2.0;

/// EBS regen defaults and safe voltage range (`bosch.go:53-58`).
pub const DEFAULT_KERS_VOLTAGE_MV: u16 = 56_000;
pub const DEFAULT_KERS_CURRENT_MA: u16 = 10_000;
pub const MIN_KERS_VOLTAGE_MV: u16 = 42_000;
pub const MAX_KERS_VOLTAGE_MV: u16 = 58_000;

/// One CAN frame, at most 8 data bytes (`can.Frame`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Frame {
    pub id: u32,
    pub len: u8,
    pub data: [u8; 8],
}

impl Frame {
    /// Build a frame from `bytes`; anything past 8 bytes is a caller bug and is
    /// truncated (the bus cannot carry more).
    pub fn new(id: u32, bytes: &[u8]) -> Frame {
        let mut data = [0u8; 8];
        let n = bytes.len().min(8);
        data[..n].copy_from_slice(&bytes[..n]);
        Frame { id, len: n as u8, data }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.data[..self.len as usize]
    }

    pub(crate) fn u16_be(&self, at: usize) -> u16 {
        ((self.data[at] as u16) << 8) | self.data[at + 1] as u16
    }

    pub(crate) fn u32_be(&self, at: usize) -> u32 {
        ((self.data[at] as u32) << 24)
            | ((self.data[at + 1] as u32) << 16)
            | ((self.data[at + 2] as u32) << 8)
            | self.data[at + 3] as u32
    }
}

/// Kernel CAN controller state (`can_state`), spelled as iproute2 prints it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LinkState {
    ErrorActive,
    ErrorWarning,
    ErrorPassive,
    BusOff,
    Stopped,
    Sleeping,
    Other(u32),
}

impl LinkState {
    pub fn name(self) -> String {
        match self {
            LinkState::ErrorActive => "ERROR-ACTIVE".to_string(),
            LinkState::ErrorWarning => "ERROR-WARNING".to_string(),
            LinkState::ErrorPassive => "ERROR-PASSIVE".to_string(),
            LinkState::BusOff => "BUS-OFF".to_string(),
            LinkState::Stopped => "STOPPED".to_string(),
            LinkState::Sleeping => "SLEEPING".to_string(),
            LinkState::Other(v) => format!("STATE-{v}"),
        }
    }
}

/// `struct can_device_stats`: the six cumulative controller counters reported
/// as `IFLA_INFO_XSTATS` (`canlink.go` `canDeviceStats`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceStats {
    pub bus_error: u32,
    pub error_warning: u32,
    pub error_passive: u32,
    pub bus_off: u32,
    pub arbitration_lost: u32,
    pub restarts: u32,
}

/// `struct can_berr_counter`: the controller's TX/RX error counters at sample
/// time (`canlink.go` `canBerrCounter`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BerrCounter {
    pub tx: u16,
    pub rx: u16,
}

/// Cumulative CAN link counters. `stats` and `berr` are `None` when the kernel
/// did not report them, so a line never claims zeros that were never measured;
/// the four stats64 fields default to zero when `IFLA_STATS64` is absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkCounters {
    pub stats: Option<DeviceStats>,
    pub berr: Option<BerrCounter>,
    pub rx_errors: u64,
    pub tx_errors: u64,
    pub rx_dropped: u64,
    pub tx_dropped: u64,
}

impl LinkCounters {
    /// The counter summary the transition line carries, in the Go order
    /// (`canlink.go:83-107`): xstats only when reported, stats64 always, berr
    /// only when reported.
    pub fn to_text(self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(12);
        if let Some(s) = self.stats {
            parts.push(format!("bus-error={}", s.bus_error));
            parts.push(format!("err-warn={}", s.error_warning));
            parts.push(format!("err-passive={}", s.error_passive));
            parts.push(format!("bus-off={}", s.bus_off));
            parts.push(format!("arbit-lost={}", s.arbitration_lost));
            parts.push(format!("restarts={}", s.restarts));
        }
        parts.push(format!("rx-err={}", self.rx_errors));
        parts.push(format!("tx-err={}", self.tx_errors));
        parts.push(format!("rx-drop={}", self.rx_dropped));
        parts.push(format!("tx-drop={}", self.tx_dropped));
        if let Some(b) = self.berr {
            parts.push(format!("berr-tx={}", b.tx));
            parts.push(format!("berr-rx={}", b.rx));
        }
        parts.join(" ")
    }
}

/// One reading of the link: its state, and the counters if the kernel reported
/// them (an older kernel or a driver without the callbacks reports none, and a
/// line must never claim zeros that were never measured).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LinkSample {
    pub state: LinkState,
    pub counters: Option<LinkCounters>,
}

/// The controller bus as the service sees it. The shipped implementation is
/// [`crate::backend::socketcan::SocketCanDevice`], wrapped by
/// [`crate::backend::reconnect::ReconnectingCanDevice`]; the harness substitutes
/// scripted devices.
pub trait CanDevice {
    /// The next received frame, or `None` when nothing is pending.
    fn recv(&mut self) -> Option<Frame>;
    /// Put a control frame on the wire.
    fn send(&mut self, frame: &Frame);
    /// Sample the link state and counters; `None` = the read failed.
    fn link_sample(&mut self) -> Option<LinkSample>;

    /// Transport-level cause for a missing bus, or `None` when the link is
    /// usable. The reconnect/attribution backend overrides this; a device with
    /// no transport self-knowledge keeps the default.
    fn unavailable(&self) -> Option<&'static str> {
        None
    }

    /// A recognised, well-formed frame was accepted by the decoder. The
    /// backend that overrides [`CanDevice::unavailable`] uses this to clear its
    /// transport-failure latch.
    fn note_frame_accepted(&mut self) {}

    /// Close the transport for a graceful stop (`main.go:70` SIGTERM →
    /// `app.Run`'s deferred socket close). A restarted process opens its own;
    /// a device with nothing to close keeps the no-op default.
    fn shutdown(&mut self) {}
}

/// Log level of a link transition (`canlink.go` `observe`): BUS-OFF warns,
/// every other edge is info.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LinkLevel {
    Warn,
    Info,
}

/// One edge-triggered link log line. A latched state emits nothing, so the
/// sequence is exactly the transitions (`canlink.go:325-347`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LinkEvent {
    pub level: LinkLevel,
    /// `None` for the first sample (there is no prior state).
    pub from: Option<LinkState>,
    pub to: LinkState,
    pub counters: Option<LinkCounters>,
}

/// Samples the ECU CAN link and edges the log lines. Its purpose is attribution:
/// an ECU that stops talking and a bus-off latch both starve frames, so a field
/// log needs the link's state history to tell the two apart.
#[derive(Clone, Debug)]
pub struct LinkWatcher {
    tick_ms: u64,
    next_tick_ms: u64,
    have_prev: bool,
    prev: LinkState,
    events: Vec<LinkEvent>,
    /// When the most recent successful sample was taken, for failure
    /// attribution (`canlink.go:139-151`).
    sampled_at: Option<u64>,
    interface: String,
}

/// Log buffer bound. A transition storm is bounded; the newest wins.
const LINK_EVENT_CAP: usize = 64;

impl LinkWatcher {
    pub fn new() -> LinkWatcher {
        LinkWatcher::with_interface("can0")
    }

    /// Name the interface the link logs and failure causes refer to.
    pub fn with_interface(ifname: impl Into<String>) -> LinkWatcher {
        LinkWatcher {
            tick_ms: 1_000,
            next_tick_ms: 1_000,
            have_prev: false,
            prev: LinkState::ErrorActive,
            events: Vec::new(),
            sampled_at: None,
            interface: ifname.into(),
        }
    }

    /// Every edge observed so far, oldest first.
    pub fn events(&self) -> &[LinkEvent] {
        &self.events
    }

    /// Take the edges observed so far (the caller is the log sink).
    pub fn drain(&mut self) -> Vec<LinkEvent> {
        std::mem::take(&mut self.events)
    }

    /// Sample once per elapsed tick up to `now` (`canlink.go` `Run` + `check`).
    /// A failed read is skipped and does not reset the baseline.
    pub fn poll(&mut self, dev: &mut dyn CanDevice, now: u64) {
        while self.next_tick_ms <= now {
            self.next_tick_ms += self.tick_ms;
            if let Some(sample) = dev.link_sample() {
                self.observe(sample);
                self.sampled_at = Some(now);
            }
        }
    }

    /// The transport cause of frame starvation, if the link is unusable
    /// (`canlink.go:139-151`). Only a sample at most three ticks old counts: a
    /// failed monitor must not latch E20, and a stale BUS-OFF is not evidence
    /// about the current bus.
    pub fn failure(&self, now: u64) -> Option<String> {
        let sampled = self.sampled_at?;
        if now.saturating_sub(sampled) > 3 * self.tick_ms {
            return None;
        }
        match self.prev {
            LinkState::BusOff | LinkState::Stopped | LinkState::Sleeping => {
                Some(format!("CAN link {} is {}", self.interface, self.prev.name()))
            }
            _ => None,
        }
    }

    /// Edge the log lines: a WARN on entering BUS-OFF with the prior state, an
    /// INFO on every other transition. The check runs at 1 Hz and a latched
    /// state persists, so a latched BUS-OFF must not repeat every second.
    pub fn observe(&mut self, s: LinkSample) {
        if !self.have_prev {
            self.have_prev = true;
            self.prev = s.state;
            let level = if s.state == LinkState::BusOff { LinkLevel::Warn } else { LinkLevel::Info };
            self.push(LinkEvent { level, from: None, to: s.state, counters: s.counters });
            return;
        }
        if s.state != self.prev {
            let from = self.prev;
            let level = if s.state == LinkState::BusOff { LinkLevel::Warn } else { LinkLevel::Info };
            self.prev = s.state;
            self.push(LinkEvent { level, from: Some(from), to: s.state, counters: s.counters });
        }
    }

    fn push(&mut self, ev: LinkEvent) {
        if self.events.len() == LINK_EVENT_CAP {
            self.events.remove(0);
        }
        self.events.push(ev);
    }
}

impl Default for LinkWatcher {
    fn default() -> Self {
        Self::new()
    }
}
