//! Scripted implementations of the three hardware seams (`ModemDevice`,
//! `LinkDevice`, `NetProbe`) used by `tests/state_logic.rs`.
//!
//! Every fixture records the calls it receives and returns a caller-scripted
//! result, so the state logic under test is the real type.

use std::collections::{BTreeMap, BTreeSet};

use scootie_modem::device::{
    BearerProfile, BearerUsage, DataSession, LinkDevice, ModemDevice, ModemError, NetProbe,
    ProbeOutcome, SmsProps, Snapshot,
};

#[derive(Clone, Debug)]
pub struct FakeModem {
    pub calls: Vec<String>,
    pub profile: BearerProfile,
    pub set_profile_result: Result<(), ModemError>,
    pub pin_result: Result<(), ModemError>,
    pub enable_lock_result: Result<(), ModemError>,
    pub list_result: Result<Vec<String>, ModemError>,
    pub sms_ids: Vec<String>,
    pub sms: BTreeMap<String, SmsProps>,
    pub delete_fail: BTreeSet<String>,
    pub create_result: Result<String, ModemError>,
    pub send_result: Result<(), ModemError>,
}

impl FakeModem {
    pub fn new() -> FakeModem {
        FakeModem {
            calls: Vec::new(),
            profile: BearerProfile::default(),
            set_profile_result: Ok(()),
            pin_result: Ok(()),
            enable_lock_result: Ok(()),
            list_result: Ok(Vec::new()),
            sms_ids: Vec::new(),
            sms: BTreeMap::new(),
            delete_fail: BTreeSet::new(),
            create_result: Ok("1".to_string()),
            send_result: Ok(()),
        }
    }
}

impl ModemDevice for FakeModem {
    fn snapshot(&mut self) -> Result<Snapshot, ModemError> {
        self.calls.push("snapshot".to_string());
        Ok(Snapshot::default())
    }

    fn probe_ready(&mut self) -> Result<(), ModemError> {
        self.calls.push("probe_ready".to_string());
        Ok(())
    }

    fn power(&mut self, on: bool) -> Result<(), ModemError> {
        self.calls.push(format!("power {on}"));
        Ok(())
    }

    fn reset(&mut self) -> Result<(), ModemError> {
        self.calls.push("reset".to_string());
        Ok(())
    }

    fn set_bearer_profile(&mut self, p: &BearerProfile) -> Result<(), ModemError> {
        self.calls.push(format!("set_bearer_profile {}", p.apn));
        self.set_profile_result.clone()?;
        self.profile = p.clone();
        Ok(())
    }

    fn get_bearer_profile(&mut self) -> Result<BearerProfile, ModemError> {
        self.calls.push("get_bearer_profile".to_string());
        Ok(self.profile.clone())
    }

    fn reattach(&mut self) -> Result<(), ModemError> {
        self.calls.push("reattach".to_string());
        Ok(())
    }

    fn bearer_usage(&mut self) -> Result<Option<BearerUsage>, ModemError> {
        self.calls.push("bearer_usage".to_string());
        Ok(None)
    }

    fn send_pin(&mut self, pin: &str) -> Result<(), ModemError> {
        self.calls.push(format!("send_pin {pin}"));
        self.pin_result.clone()
    }

    fn enable_pin_lock(&mut self, pin: &str) -> Result<(), ModemError> {
        self.calls.push(format!("enable_pin_lock {pin}"));
        self.enable_lock_result.clone()
    }

    fn list_sms(&mut self) -> Result<Vec<String>, ModemError> {
        self.calls.push("list_sms".to_string());
        match &self.list_result {
            Ok(_) => Ok(self.sms_ids.clone()),
            Err(e) => Err(e.clone()),
        }
    }

    fn sms_props(&mut self, id: &str) -> Result<SmsProps, ModemError> {
        self.calls.push(format!("sms_props {id}"));
        self.sms
            .get(id)
            .cloned()
            .ok_or_else(|| ModemError::Io(format!("no sms {id}")))
    }

    fn delete_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.calls.push(format!("delete_sms {id}"));
        if self.delete_fail.contains(id) {
            return Err(ModemError::Io(format!("delete sms {id}")));
        }
        Ok(())
    }

    fn create_sms(&mut self, to: &str, text: &str) -> Result<String, ModemError> {
        self.calls.push(format!("create_sms {to}|{text}"));
        self.create_result.clone()
    }

    fn send_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.calls.push(format!("send_sms {id}"));
        self.send_result.clone()
    }
}

#[derive(Clone, Debug)]
pub struct FakeLink {
    pub calls: Vec<String>,
    pub up: bool,
}

impl FakeLink {
    pub fn new() -> FakeLink {
        FakeLink {
            calls: Vec::new(),
            up: false,
        }
    }
}

impl LinkDevice for FakeLink {
    fn is_up(&mut self, iface: &str) -> bool {
        self.calls.push(format!("is_up {iface}"));
        self.up
    }

    fn bring_up_session(&mut self, iface: &str, _session: &DataSession) -> Result<(), ModemError> {
        self.calls.push(format!("bring_up_session {iface}"));
        Ok(())
    }

    fn teardown(&mut self, iface: &str) -> Result<(), ModemError> {
        self.calls.push(format!("teardown {iface}"));
        Ok(())
    }

    fn set_dns(&mut self, iface: &str, servers: &[String]) -> Result<(), ModemError> {
        self.calls
            .push(format!("set_dns {iface} {}", servers.join(",")));
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct FakeProbe {
    pub calls: Vec<Vec<String>>,
    pub outcome: ProbeOutcome,
}

impl FakeProbe {
    pub fn new() -> FakeProbe {
        FakeProbe {
            calls: Vec::new(),
            outcome: ProbeOutcome::ok(),
        }
    }
}

impl NetProbe for FakeProbe {
    fn probe(&mut self, resolvers: &[String]) -> ProbeOutcome {
        self.calls.push(resolvers.to_vec());
        self.outcome.clone()
    }
}
