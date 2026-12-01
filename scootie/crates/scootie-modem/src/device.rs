//! ModemManager owns modem protocols; this service owns policy and host networking.

use std::fmt;

pub mod mm;

/// A modem/link operation failure. Never a panic; the service carries it into
/// its health model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModemError {
    /// The module is not present / not answering (the recovery trigger).
    Unavailable,
    /// A specific operation failed.
    Io(String),
    /// The SIM rejected the PIN.
    WrongPin,
    /// The SIM requires a PUK — no automatic action may proceed.
    Puk,
    /// ModemManager or its active device plugin cannot express the operation.
    NotSupported,
}

impl fmt::Display for ModemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModemError::Unavailable => f.write_str("modem unavailable"),
            ModemError::Io(m) => write!(f, "io: {m}"),
            ModemError::WrongPin => f.write_str("wrong PIN"),
            ModemError::Puk => f.write_str("PUK required"),
            ModemError::NotSupported => f.write_str("not supported by modem"),
        }
    }
}

/// The EPS bearer profile (ModemManager bearer). Empty strings and `""`/`"none"`
/// auth represent an unset APN configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BearerProfile {
    pub apn: String,
    pub username: String,
    pub password: String,
    /// "", "none", "pap", "chap".
    pub auth: String,
}

impl BearerProfile {
    pub fn is_empty(&self) -> bool {
        self.apn.is_empty()
            && self.username.is_empty()
            && self.password.is_empty()
            && (self.auth.is_empty() || self.auth == "none")
    }

    /// Compare ignoring an unset auth == "none".
    pub fn eq_profile(&self, o: &BearerProfile) -> bool {
        let a = if self.auth.is_empty() {
            "none"
        } else {
            &self.auth
        };
        let b = if o.auth.is_empty() { "none" } else { &o.auth };
        self.apn == o.apn && self.username == o.username && self.password == o.password && a == b
    }
}

/// PIN2/PUK2 restrict secondary SIM functions, not packet data. Keep the raw
/// lock observable while matching ModemManager's operational-lock policy.
pub fn sim_lock_allows_data(lock: &str) -> bool {
    matches!(lock, "" | "none" | "sim-pin2" | "sim-puk2")
}

/// One modem/SIM/registration/bearer snapshot from ModemManager D-Bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub present: bool,
    /// "on" / "off".
    pub power: String,
    /// present / missing / inactive / locked / unknown.
    pub sim: String,
    /// "" when unlocked; otherwise e.g. "sim-pin", "sim-puk", "sim-pin2".
    pub sim_lock: String,
    pub sim_lock_known: bool,
    pub pin_lock_enabled: bool,
    pub pin_lock_known: bool,
    pub unlock_retries: u32,
    pub iccid: String,
    pub imsi: String,
    pub imei: String,
    /// home / roaming / denied / failed / unknown / "".
    pub registration: String,
    /// The network's registration reject cause, when the module reports one
    /// (empty when registration is fine or the cause is unavailable).
    pub registration_fail: String,
    pub operator: String,
    /// The PLMN identity (`MCC` + `MNC`) of the serving network.
    pub operator_code: String,
    /// attached / detached / "".
    pub packet_service: String,
    pub access_tech: String,
    pub signal_quality: u8,
    pub bearer_up: bool,
    pub bearer_ip: String,
    pub bearer_prefix: u8,
    pub bearer_gateway: String,
    pub bearer_if: String,
    pub bearer_method: IpMethod,
    pub bearer_mtu: Option<u32>,
    /// DNS servers handed out with the data session (PCO); empty when the
    /// bearer is down or the network sends none.
    pub dns_servers: Vec<String>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Snapshot {
            present: false,
            power: "off".to_string(),
            sim: "unknown".to_string(),
            sim_lock: String::new(),
            sim_lock_known: true,
            pin_lock_enabled: false,
            pin_lock_known: true,
            unlock_retries: 0,
            iccid: String::new(),
            imsi: String::new(),
            imei: String::new(),
            registration: String::new(),
            registration_fail: String::new(),
            operator: String::new(),
            operator_code: String::new(),
            packet_service: String::new(),
            access_tech: "unknown".to_string(),
            signal_quality: 255,
            bearer_up: false,
            bearer_ip: String::new(),
            bearer_prefix: 32,
            bearer_gateway: String::new(),
            bearer_if: String::new(),
            bearer_method: IpMethod::Unknown,
            bearer_mtu: None,
            dns_servers: Vec::new(),
        }
    }
}

impl Snapshot {
    pub fn sim_allows_data(&self) -> bool {
        self.sim_lock_known && sim_lock_allows_data(&self.sim_lock)
    }

    /// The "off"/unknown snapshot the service publishes while disabled.
    pub fn off() -> Snapshot {
        Snapshot {
            power: "off".to_string(),
            ..Snapshot::default()
        }
    }

    pub fn is_roaming(&self) -> bool {
        self.registration == "roaming"
    }

    /// The raw modem status string (`internet:modem-state` / `State.Status`).
    pub fn status(&self) -> &'static str {
        if self.power == "off" {
            "off"
        } else if !self.present {
            "no-modem"
        } else if self.bearer_up {
            "connected"
        } else {
            "disconnected"
        }
    }
}

/// The address/DNS half of a ModemManager bearer data session: what the netdev layer needs
/// to configure `wwan0` directly, without NetworkManager.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IpMethod {
    #[default]
    Static,
    Dhcp,
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DataSession {
    pub method: IpMethod,
    pub mtu: Option<u32>,
    pub iface: String,
    /// Dotted-quad IPv4 address; empty when the bearer handed out none.
    pub addr: String,
    /// IPv4 prefix length (0 when the network sent no subnet mask).
    pub prefix: u8,
    /// Dotted-quad default gateway; empty for a point-to-point bearer.
    pub gateway: String,
    /// DNS servers from the bearer's PCO.
    pub dns: Vec<String>,
}

/// One bearer's byte counters (ModemManager bearer). `session` identifies the
/// data session: a change means the counters restarted even if they read higher
/// (ModemManager assigns a fresh bearer path on every reset).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BearerUsage {
    pub session: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub roaming: bool,
}

/// One SMS object in the module's store (ModemManager SMS).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmsProps {
    pub number: String,
    pub text: String,
    pub timestamp: String,
    /// "received" / "sending" / "sent" / "status-report" / "receiving".
    pub kind: String,
}

/// The ModemManager control+data path.
pub trait ModemDevice {
    /// Read the current modem/SIM/registration/bearer snapshot.
    fn snapshot(&mut self) -> Result<Snapshot, ModemError>;
    /// The local readiness probe the health machine consumes.
    fn probe_ready(&mut self) -> Result<(), ModemError>;
    /// Power the module on or off (GPIO power line / ModemManager).
    fn power(&mut self, on: bool) -> Result<(), ModemError>;
    /// Reset the module (the recovery ladder's terminal rung before USB).
    fn reset(&mut self) -> Result<(), ModemError>;
    /// ModemManager bearer: write the EPS bearer profile.
    fn set_bearer_profile(&mut self, p: &BearerProfile) -> Result<(), ModemError>;
    /// ModemManager bearer: read the currently applied EPS bearer profile.
    fn get_bearer_profile(&mut self) -> Result<BearerProfile, ModemError>;
    /// ModemManager: force a reattach (deregister then register) so a new bearer profile
    /// takes effect.
    fn reattach(&mut self) -> Result<(), ModemError>;
    /// Establish the reconciled profile's owned packet-data session.
    fn connect(&mut self) -> Result<Option<DataSession>, ModemError> {
        Err(ModemError::NotSupported)
    }
    /// Stop the owned session before suspend/off/reconfiguration.
    fn disconnect(&mut self) -> Result<(), ModemError> {
        Ok(())
    }
    /// ModemManager bearer: per-session byte counters, if a session is up.
    fn bearer_usage(&mut self) -> Result<Option<BearerUsage>, ModemError>;
    /// ModemManager SIM: send the PIN to unlock the SIM.
    fn send_pin(&mut self, pin: &str) -> Result<(), ModemError>;
    /// ModemManager SIM: enable the PIN lock facility.
    fn enable_pin_lock(&mut self, pin: &str) -> Result<(), ModemError>;

    // --- SMS (ModemManager SMS) ---
    fn list_sms(&mut self) -> Result<Vec<String>, ModemError>;
    fn sms_props(&mut self, id: &str) -> Result<SmsProps, ModemError>;
    fn delete_sms(&mut self, id: &str) -> Result<(), ModemError>;
    fn create_sms(&mut self, to: &str, text: &str) -> Result<String, ModemError>;
    fn send_sms(&mut self, id: &str) -> Result<(), ModemError>;
}

/// The `wwan0` netdev half moved off NetworkManager.
pub trait LinkDevice {
    fn is_up(&mut self, iface: &str) -> bool;
    /// Bring the interface up with the bearer's address, route and DNS.
    fn bring_up_session(&mut self, iface: &str, session: &DataSession) -> Result<(), ModemError>;
    fn teardown(&mut self, iface: &str) -> Result<(), ModemError>;
    /// Apply the data session's DNS servers.
    fn set_dns(&mut self, iface: &str, servers: &[String]) -> Result<(), ModemError>;
}

/// Remote reachability probe. Remote silence never justifies modem action — a
/// restricted APN may reject every probe target — so this only moves
/// `internet:status`, never the recovery ladder.
pub trait NetProbe {
    fn probe(&mut self, resolvers: &[String]) -> ProbeOutcome;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub reachable: bool,
    pub detail: String,
}

impl ProbeOutcome {
    pub fn ok() -> ProbeOutcome {
        ProbeOutcome {
            reachable: true,
            detail: "echo-reply".to_string(),
        }
    }
    pub fn unreachable(detail: impl Into<String>) -> ProbeOutcome {
        ProbeOutcome {
            reachable: false,
            detail: detail.into(),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/device.rs"]
mod tests;
