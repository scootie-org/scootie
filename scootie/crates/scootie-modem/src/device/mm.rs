//! Persistent ModemManager D-Bus adapter. MM exclusively owns QMI and AT ports.
//! Uses ModemManager's documented D-Bus interfaces directly without any private
//! modem-protocol fallback.
use super::{
    BearerProfile, BearerUsage, DataSession, IpMethod, ModemDevice, ModemError, SmsProps, Snapshot,
};
use dbus::arg::{AppendAll, IterAppend, PropMap, ReadAll, RefArg, Variant};
use dbus::blocking::Connection;
use dbus::channel::Channel;
use dbus::strings::{BusName, Interface, Member};
use dbus::{Message, Path};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEST: &str = "org.freedesktop.ModemManager1";
const ROOT: &str = "/org/freedesktop/ModemManager1";
const MODEM: &str = "org.freedesktop.ModemManager1.Modem";
const GPP: &str = "org.freedesktop.ModemManager1.Modem.Modem3gpp";
const SIMPLE: &str = "org.freedesktop.ModemManager1.Modem.Simple";
const BEARER: &str = "org.freedesktop.ModemManager1.Bearer";
const SIM: &str = "org.freedesktop.ModemManager1.Sim";
const MESSAGING: &str = "org.freedesktop.ModemManager1.Modem.Messaging";
const SMS: &str = "org.freedesktop.ModemManager1.Sms";
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
const CANCEL_POLL: Duration = Duration::from_millis(100);
type Objects = HashMap<Path<'static>, HashMap<String, PropMap>>;

pub struct MmControl {
    connection: Option<Connection>,
    address: Option<String>,
    owner: String,
    modem: Option<String>,
    bearer: Option<String>,
    desired: Option<BearerProfile>,
    roaming: bool,
    wanted_on: bool,
    cancel: Option<Arc<AtomicBool>>,
}

impl MmControl {
    pub fn new() -> Self {
        Self {
            connection: None,
            address: None,
            owner: String::new(),
            modem: None,
            bearer: None,
            desired: None,
            roaming: false,
            wanted_on: false,
            cancel: None,
        }
    }
    /// Attach an external cancellation flag (checked every 100 ms while
    /// waiting on D-Bus replies so `disable` / `SIGTERM` can preempt long
    /// ModemManager calls).
    pub fn set_cancel(&mut self, cancel: Option<Arc<AtomicBool>>) {
        self.cancel = cancel;
    }
    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }
    /// Explicit bus address for isolated integration tests, never a shell.
    pub fn with_bus_address(address: &str) -> Self {
        Self {
            address: Some(address.into()),
            ..Self::new()
        }
    }
    fn invalidate(&mut self) {
        self.modem = None;
        self.bearer = None;
        self.desired = None;
    }
    fn bus(&mut self) -> Result<(), ModemError> {
        if self.is_cancelled() {
            return Err(ModemError::Unavailable);
        }
        if self.connection.is_none() {
            let connected = match &self.address {
                Some(address) => {
                    dbus::channel::Channel::open_private(address).and_then(|mut channel| {
                        channel.register()?;
                        Ok(Connection::from(channel))
                    })
                }
                None => Connection::new_system(),
            };
            self.connection = Some(connected.map_err(|_| ModemError::Unavailable)?);
        }
        // A replacement daemon can reuse object path numbers. Associate every
        // cached path with the unique bus owner, not merely its well-known name.
        let channel = self
            .connection
            .as_ref()
            .ok_or(ModemError::Unavailable)?
            .channel();
        let result: Result<(String,), CallErr> = send_cancellable(
            channel,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            (DEST,),
            READ_TIMEOUT,
            self.cancel.as_deref(),
        );
        match result {
            Ok((owner,)) => {
                if self.owner != owner {
                    self.invalidate();
                    self.owner = owner;
                }
                Ok(())
            }
            Err(CallErr::Cancelled) => Err(ModemError::Unavailable),
            Err(CallErr::Dbus(error)) => {
                self.invalidate();
                self.owner.clear();
                self.connection = None;
                Err(map_error(error))
            }
        }
    }
    fn call<R: ReadAll, A: AppendAll>(
        &mut self,
        path: &str,
        interface: &str,
        method: &str,
        args: A,
        timeout: Duration,
    ) -> Result<R, ModemError> {
        let previous_owner = self.owner.clone();
        self.bus()?;
        if path != ROOT && !previous_owner.is_empty() && previous_owner != self.owner {
            return Err(ModemError::Unavailable);
        }
        // Bind the call to the verified unique owner. A daemon replacement
        // between discovery and transmission must not receive stale commands.
        let channel = self
            .connection
            .as_ref()
            .ok_or(ModemError::Unavailable)?
            .channel();
        let result = send_cancellable(
            channel,
            self.owner.as_str(),
            path,
            interface,
            method,
            args,
            timeout,
            self.cancel.as_deref(),
        );
        match result {
            Ok(value) => Ok(value),
            Err(CallErr::Cancelled) => Err(ModemError::Unavailable),
            Err(CallErr::Dbus(error)) => {
                let name = error.name().unwrap_or("");
                if matches!(
                    name,
                    "org.freedesktop.DBus.Error.UnknownObject"
                        | "org.freedesktop.DBus.Error.ServiceUnknown"
                        | "org.freedesktop.DBus.Error.NameHasNoOwner"
                ) {
                    self.invalidate();
                }
                if name == "org.freedesktop.DBus.Error.Disconnected" {
                    self.connection = None;
                    self.invalidate();
                }
                Err(map_error(error))
            }
        }
    }
    fn objects(&mut self) -> Result<Objects, ModemError> {
        let (objects,): (Objects,) = self.call(
            ROOT,
            "org.freedesktop.DBus.ObjectManager",
            "GetManagedObjects",
            (),
            READ_TIMEOUT,
        )?;
        let selected = self
            .modem
            .as_ref()
            .filter(|path| {
                objects.iter().any(|(p, interfaces)| {
                    p.to_string() == path.to_string() && interfaces.contains_key(MODEM)
                })
            })
            .cloned()
            .or_else(|| {
                objects
                    .iter()
                    .filter(|(_, i)| i.contains_key(MODEM))
                    .map(|(p, _)| p.to_string())
                    .min()
            });
        if selected != self.modem {
            self.bearer = None;
            self.desired = None;
        }
        self.modem = selected;
        Ok(objects)
    }
    fn modem_path(&mut self) -> Result<String, ModemError> {
        self.bus()?;
        if self.modem.is_none() {
            self.objects()?;
        }
        self.modem.clone().ok_or(ModemError::Unavailable)
    }
    fn props(&mut self, path: &str, interface: &str) -> Result<PropMap, ModemError> {
        let (props,) = self.call(
            path,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            (interface,),
            READ_TIMEOUT,
        )?;
        Ok(props)
    }
    fn sim_path(&mut self) -> Result<String, ModemError> {
        let modem = self.modem_path()?;
        let properties = self.props(&modem, MODEM)?;
        let path = text(&properties, "Sim");
        if path.is_empty() || path == "/" {
            Err(ModemError::Unavailable)
        } else {
            Ok(path)
        }
    }
    pub fn command(&mut self, command: &str, timeout: Duration) -> Result<String, ModemError> {
        if command.contains(['\r', '\n', '\0']) {
            return Err(ModemError::Io("invalid AT command".into()));
        }
        let path = self.modem_path()?;
        // Do not automatically retry a timed-out command: its effect may have
        // happened. Unknown-object invalidation lets the next call rediscover.
        let (response,): (String,) = self.call(
            &path,
            MODEM,
            "Command",
            (
                command,
                timeout.as_secs().max(1).min(u32::MAX as u64) as u32,
            ),
            timeout + Duration::from_secs(2),
        )?;
        Ok(response)
    }
    fn bearer_info(&mut self) -> Result<Option<(String, PropMap)>, ModemError> {
        let objects = self.objects()?;
        let Some(modem) = self.modem.as_ref() else {
            return Err(ModemError::Unavailable);
        };
        let modem_properties = objects
            .iter()
            .find(|(p, _)| p.to_string() == *modem)
            .and_then(|(_, i)| i.get(MODEM))
            .ok_or(ModemError::Unavailable)?;
        let mut paths = strings(modem_properties, "Bearers");
        // MM exports bearer interfaces directly, outside ObjectManager.
        // Follow only this modem's Bearers property and prefer our live bearer.
        paths.sort_by_key(|path| (self.bearer.as_ref() != Some(path), path.clone()));
        for path in paths {
            let properties = self.props(&path, BEARER)?;
            if text(&properties, "Interface").is_empty() {
                continue;
            }
            match boolean(&properties, "Connected") {
                Some(true) => {
                    self.bearer = Some(path.clone());
                    return Ok(Some((path, properties)));
                }
                Some(false) => {}
                None => {
                    return Err(ModemError::Io(
                        "MM bearer connection state unavailable".into(),
                    ))
                }
            }
        }
        // Only a complete successful observation proves no data bearer is up.
        self.bearer = None;
        Ok(None)
    }
}

impl Default for MmControl {
    fn default() -> Self {
        Self::new()
    }
}

impl ModemDevice for MmControl {
    fn snapshot(&mut self) -> Result<Snapshot, ModemError> {
        let objects = self.objects()?;
        let Some(path) = self.modem.clone() else {
            return Ok(Snapshot {
                power: "on".into(),
                sim_lock_known: false,
                pin_lock_known: false,
                ..Snapshot::default()
            });
        };
        let interfaces = objects
            .iter()
            .find(|(p, _)| p.to_string() == path)
            .map(|(_, i)| i)
            .ok_or(ModemError::Unavailable)?;
        let modem = interfaces.get(MODEM).ok_or(ModemError::Unavailable)?;
        let empty = PropMap::new();
        let gpp = interfaces.get(GPP).unwrap_or(&empty);
        let sim_path = text(modem, "Sim");
        // SIMs, like bearers, are separately exported interfaces and are not
        // children in MM's GetManagedObjects result. A failed read remains an
        // error; it must not fabricate a physically absent SIM.
        let sim = if sim_path.is_empty() || sim_path == "/" {
            None
        } else {
            Some(self.props(&sim_path, SIM)?)
        };
        let mut snapshot = parse_snapshot(modem, gpp, sim.as_ref());
        if self.wanted_on
            && signed(modem, "State") == Some(3)
            && matches!(number(modem, "UnlockRequired"), Some(1 | 3 | 5))
        {
            let path = path.clone();
            self.call::<(), _>(&path, MODEM, "Enable", (true,), CONTROL_TIMEOUT)?;
        }
        self.roaming = snapshot.is_roaming();
        if let Some((_, bearer)) = self.bearer_info()? {
            let session = parse_session(&bearer)?;
            snapshot.bearer_up = boolean(&bearer, "Connected") == Some(true);
            snapshot.bearer_ip = session.addr;
            snapshot.bearer_prefix = session.prefix;
            snapshot.bearer_gateway = session.gateway;
            snapshot.bearer_if = session.iface;
            snapshot.bearer_method = session.method;
            snapshot.bearer_mtu = session.mtu;
            snapshot.dns_servers = session.dns;
        }
        Ok(snapshot)
    }
    fn probe_ready(&mut self) -> Result<(), ModemError> {
        let path = self.modem_path()?;
        let props = self.props(&path, MODEM)?;
        if signed(&props, "State").is_some_and(|state| state != 0 && state != 1) {
            Ok(())
        } else {
            Err(ModemError::Unavailable)
        }
    }
    fn power(&mut self, on: bool) -> Result<(), ModemError> {
        self.wanted_on = on;
        let path = self.modem_path()?;
        if on {
            let props = self.props(&path, MODEM)?;
            if number(&props, "PowerState") != Some(3) {
                self.call::<(), _>(&path, MODEM, "SetPowerState", (3u32,), CONTROL_TIMEOUT)?;
            }
            // MM treats PIN2/PUK2 as operational; they protect auxiliary SIM
            // features, not registration/data. Primary locks await PIN policy.
            if number(&props, "UnlockRequired")
                .is_some_and(|lock| lock > 1 && lock != 3 && lock != 5)
            {
                return Ok(());
            }
            self.call(&path, MODEM, "Enable", (true,), CONTROL_TIMEOUT)
        } else {
            self.disconnect()?;
            self.call::<(), _>(&path, MODEM, "Enable", (false,), CONTROL_TIMEOUT)?;
            self.call(&path, MODEM, "SetPowerState", (2u32,), CONTROL_TIMEOUT)
        }
    }
    fn reset(&mut self) -> Result<(), ModemError> {
        let path = self.modem_path()?;
        let result = self.call(&path, MODEM, "Reset", (), CONTROL_TIMEOUT);
        self.invalidate();
        result
    }
    fn set_bearer_profile(&mut self, profile: &BearerProfile) -> Result<(), ModemError> {
        validate_profile(profile)?;
        self.disconnect()?;
        let path = self.modem_path()?;
        // SIM7100E's LTE attach context is CID1. Write it through MM Command
        // because generic InitialEpsBearerSettings uses CID0 on this firmware.
        // MM remains the only serial-port owner.
        if self
            .call::<(), _>(
                &path,
                GPP,
                "SetInitialEpsBearerSettings",
                (profile_properties(profile)?,),
                CONTROL_TIMEOUT,
            )
            .is_err()
        {
            log::debug!("MM initial EPS settings unavailable; applying SIM7100E CID1 through MM");
        }
        self.command(
            &format!(
                "AT+CGDCONT=1,\"{}\",\"{}\"",
                if profile.apn.is_empty() {
                    "IPV4V6"
                } else {
                    "IP"
                },
                profile.apn
            ),
            Duration::from_secs(10),
        )?;
        let auth = match profile.auth.as_str() {
            "" | "none" => 0,
            "pap" => 1,
            "chap" => 2,
            _ => unreachable!(),
        };
        let command = if auth == 0 {
            "AT+CGAUTH=1,0".into()
        } else {
            format!(
                "AT+CGAUTH=1,{auth},\"{}\",\"{}\"",
                profile.username, profile.password
            )
        };
        // Never report credentials applied if the modem rejected them.
        if let Err(error) = self.command(&command, Duration::from_secs(10)) {
            if auth != 0 {
                return Err(error);
            }
            // SIM7100E may reject CGAUTH before activation.
            // The data bearer still receives explicit MM auth=none below.
            log::debug!("MM no-auth attach command unavailable before activation");
        }
        self.desired = Some(profile.clone());
        Ok(())
    }
    fn get_bearer_profile(&mut self) -> Result<BearerProfile, ModemError> {
        self.bus()?;
        if let Some(profile) = &self.desired {
            return Ok(profile.clone());
        }
        if let Some((_, bearer)) = self.bearer_info()? {
            return Ok(parse_profile(&dictionary(&bearer, "Properties")));
        }
        let path = self.modem_path()?;
        let props = self.props(&path, GPP)?;
        if !props.contains_key("InitialEpsBearerSettings") {
            return Err(ModemError::NotSupported);
        }
        Ok(parse_profile(&dictionary(
            &props,
            "InitialEpsBearerSettings",
        )))
    }
    fn reattach(&mut self) -> Result<(), ModemError> {
        self.disconnect()?;
        self.command("AT+COPS=2", Duration::from_secs(30))?;
        self.command("AT+COPS=0", Duration::from_secs(120))?;
        Ok(())
    }
    fn connect(&mut self) -> Result<Option<DataSession>, ModemError> {
        if let Some((_, properties)) = self.bearer_info()? {
            return parse_session(&properties).map(Some);
        }
        let path = self.modem_path()?;
        let profile = match self.desired.clone() {
            Some(profile) => profile,
            None => self.get_bearer_profile().unwrap_or_default(),
        };
        let (bearer,): (Path<'static>,) = self.call(
            &path,
            SIMPLE,
            "Connect",
            (profile_properties(&profile)?,),
            CONNECT_TIMEOUT,
        )?;
        self.bearer = Some(bearer.to_string());
        let properties = self.props(&bearer, BEARER)?;
        if boolean(&properties, "Connected") != Some(true) {
            return Ok(None);
        }
        parse_session(&properties).map(Some)
    }
    fn disconnect(&mut self) -> Result<(), ModemError> {
        // Only tear down this modem's active data bearer, not a guessed index.
        if let Some((path, _)) = self.bearer_info()? {
            self.call::<(), _>(&path, BEARER, "Disconnect", (), CONTROL_TIMEOUT)?;
        }
        self.bearer = None;
        Ok(())
    }
    fn bearer_usage(&mut self) -> Result<Option<BearerUsage>, ModemError> {
        let Some((path, props)) = self.bearer_info()? else {
            return Ok(None);
        };
        Ok(parse_usage(
            &format!("{}:{path}", self.owner),
            &dictionary(&props, "Stats"),
            self.roaming,
        ))
    }
    fn send_pin(&mut self, pin: &str) -> Result<(), ModemError> {
        let path = self.sim_path()?;
        self.call(&path, SIM, "SendPin", (pin,), CONTROL_TIMEOUT)
    }
    fn enable_pin_lock(&mut self, pin: &str) -> Result<(), ModemError> {
        let path = self.sim_path()?;
        self.call(&path, SIM, "EnablePin", (pin, true), CONTROL_TIMEOUT)
    }
    fn list_sms(&mut self) -> Result<Vec<String>, ModemError> {
        let path = self.modem_path()?;
        let (messages,): (Vec<Path<'static>>,) =
            self.call(&path, MESSAGING, "List", (), READ_TIMEOUT)?;
        Ok(messages.into_iter().map(|p| p.to_string()).collect())
    }
    fn sms_props(&mut self, id: &str) -> Result<SmsProps, ModemError> {
        validate_sms_path(id)?;
        let props = self.props(id, SMS)?;
        Ok(SmsProps {
            number: text(&props, "Number"),
            text: text(&props, "Text"),
            timestamp: text(&props, "Timestamp"),
            kind: if number(&props, "PduType") == Some(3) {
                "status-report"
            } else {
                match number(&props, "State") {
                    Some(1) => "stored",
                    Some(2) => "receiving",
                    Some(3) => "received",
                    Some(4) => "sending",
                    Some(5) => "sent",
                    _ => "unknown",
                }
            }
            .into(),
        })
    }
    fn delete_sms(&mut self, id: &str) -> Result<(), ModemError> {
        validate_sms_path(id)?;
        let path = self.modem_path()?;
        self.call(
            &path,
            MESSAGING,
            "Delete",
            (Path::new(id).map_err(|_| ModemError::Io("invalid SMS path".into()))?,),
            CONTROL_TIMEOUT,
        )
    }
    fn create_sms(&mut self, to: &str, text: &str) -> Result<String, ModemError> {
        let path = self.modem_path()?;
        let mut properties = PropMap::new();
        put(&mut properties, "number", to.to_owned());
        put(&mut properties, "text", text.to_owned());
        let (sms,): (Path<'static>,) =
            self.call(&path, MESSAGING, "Create", (properties,), CONTROL_TIMEOUT)?;
        Ok(sms.to_string())
    }
    fn send_sms(&mut self, id: &str) -> Result<(), ModemError> {
        validate_sms_path(id)?;
        self.call(id, SMS, "Send", (), CONTROL_TIMEOUT)
    }
}

enum CallErr {
    Cancelled,
    Dbus(dbus::Error),
}

#[allow(clippy::too_many_arguments)]
fn send_cancellable<R: ReadAll, A: AppendAll>(
    channel: &Channel,
    dest: &str,
    path: &str,
    interface: &str,
    method: &str,
    args: A,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<R, CallErr> {
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err(CallErr::Cancelled);
    }
    let mut msg = Message::method_call(
        &BusName::from(dest),
        &Path::from(path),
        &Interface::from(interface),
        &Member::from(method),
    );
    args.append(&mut IterAppend::new(&mut msg));
    let serial = channel
        .send(msg)
        .map_err(|()| CallErr::Dbus(dbus::Error::new_failed("D-Bus send failed")))?;
    channel.flush();
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            return Err(CallErr::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(CallErr::Dbus(dbus::Error::new_custom(
                "org.freedesktop.DBus.Error.NoReply",
                "Method call timed out",
            )));
        }
        let slice = (deadline - now).min(CANCEL_POLL);
        match channel.blocking_pop_message(slice) {
            Ok(Some(mut reply)) => {
                if reply.get_reply_serial() != Some(serial) {
                    // Unrelated signal or late reply from an earlier cancelled call.
                    continue;
                }
                let ok = reply.as_result().map_err(CallErr::Dbus)?;
                return R::read(&mut ok.iter_init())
                    .map_err(|e| CallErr::Dbus(dbus::Error::new_failed(&e.to_string())));
            }
            Ok(None) => {}
            Err(error) => return Err(CallErr::Dbus(error)),
        }
    }
}

fn map_error(error: dbus::Error) -> ModemError {
    let name = error.name().unwrap_or("D-Bus failure");
    match name {
        "org.freedesktop.ModemManager1.Error.MobileEquipment.IncorrectPassword" => {
            ModemError::WrongPin
        }
        "org.freedesktop.ModemManager1.Error.MobileEquipment.SimPuk"
        | "org.freedesktop.ModemManager1.Error.MobileEquipment.SimPuk2" => ModemError::Puk,
        "org.freedesktop.ModemManager1.Error.Core.Unsupported"
        | "org.freedesktop.DBus.Error.UnknownMethod" => ModemError::NotSupported,
        "org.freedesktop.DBus.Error.ServiceUnknown"
        | "org.freedesktop.DBus.Error.NameHasNoOwner"
        | "org.freedesktop.DBus.Error.Disconnected" => ModemError::Unavailable,
        // Error messages can echo PINs/AT credentials. Expose only typed names.
        _ => ModemError::Io(format!("ModemManager {name}")),
    }
}
fn unvariant(mut value: &dyn RefArg) -> &dyn RefArg {
    while value.arg_type() == dbus::arg::ArgType::Variant {
        let Some(inner) = value.as_iter().and_then(|mut i| i.next()) else {
            break;
        };
        value = inner;
    }
    value
}
fn dictionary(properties: &PropMap, name: &str) -> PropMap {
    let mut result = PropMap::new();
    if let Some(mut values) = properties
        .get(name)
        .and_then(|v| unvariant(&*v.0).as_iter())
    {
        while let (Some(key), Some(value)) = (values.next(), values.next()) {
            if let Some(key) = key.as_str() {
                result.insert(key.into(), Variant(unvariant(value).box_clone()));
            }
        }
    }
    result
}
fn number(p: &PropMap, k: &str) -> Option<u64> {
    p.get(k).and_then(|v| unvariant(&*v.0).as_u64())
}
fn signed(p: &PropMap, k: &str) -> Option<i64> {
    p.get(k).and_then(|v| unvariant(&*v.0).as_i64())
}
fn boolean(p: &PropMap, k: &str) -> Option<bool> {
    number(p, k).filter(|v| *v <= 1).map(|v| v == 1)
}
fn text(p: &PropMap, k: &str) -> String {
    p.get(k)
        .and_then(|v| unvariant(&*v.0).as_str())
        .unwrap_or_default()
        .into()
}
fn strings(p: &PropMap, k: &str) -> Vec<String> {
    p.get(k)
        .and_then(|v| unvariant(&*v.0).as_iter())
        .map(|i| i.filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}
fn put<T: RefArg + 'static>(map: &mut PropMap, key: &str, value: T) {
    map.insert(key.into(), Variant(Box::new(value)));
}
fn profile_properties(profile: &BearerProfile) -> Result<PropMap, ModemError> {
    validate_profile(profile)?;
    let mut map = PropMap::new();
    put(&mut map, "apn", profile.apn.clone());
    put(&mut map, "user", profile.username.clone());
    put(&mut map, "password", profile.password.clone());
    put(&mut map, "ip-type", 1u32);
    put(
        &mut map,
        "allowed-auth",
        match profile.auth.as_str() {
            "pap" => 2u32,
            "chap" => 4,
            _ => 1,
        },
    );
    Ok(map)
}
fn validate_profile(profile: &BearerProfile) -> Result<(), ModemError> {
    if !matches!(profile.auth.as_str(), "" | "none" | "pap" | "chap")
        || [&profile.apn, &profile.username, &profile.password]
            .iter()
            .any(|v| v.chars().any(|c| c.is_control() || c == '"' || c == '\\'))
    {
        Err(ModemError::Io("invalid APN profile".into()))
    } else {
        Ok(())
    }
}
fn parse_profile(p: &PropMap) -> BearerProfile {
    BearerProfile {
        apn: text(p, "apn"),
        username: text(p, "user"),
        password: text(p, "password"),
        auth: match number(p, "allowed-auth") {
            Some(v) if v & 2 != 0 => "pap",
            Some(v) if v & 4 != 0 => "chap",
            _ => "none",
        }
        .into(),
    }
}
fn validate_sms_path(path: &str) -> Result<(), ModemError> {
    if path
        .strip_prefix("/org/freedesktop/ModemManager1/SMS/")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    {
        Ok(())
    } else {
        Err(ModemError::Io("invalid MM SMS object".into()))
    }
}
fn parse_session(p: &PropMap) -> Result<DataSession, ModemError> {
    let iface = text(p, "Interface");
    if iface.is_empty()
        || iface.len() > 15
        || !iface
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(ModemError::Io("invalid MM bearer interface".into()));
    }
    let ip = dictionary(p, "Ip4Config");
    let method = match number(&ip, "method") {
        Some(2) => IpMethod::Static,
        Some(3) => IpMethod::Dhcp,
        _ => IpMethod::Unknown,
    };
    let prefix = number(&ip, "prefix").filter(|v| *v <= 32).unwrap_or(32) as u8;
    let dns = ["dns1", "dns2", "dns3"]
        .iter()
        .map(|k| text(&ip, k))
        .filter(|v| !v.is_empty())
        .collect();
    Ok(DataSession {
        method,
        iface,
        mtu: number(&ip, "mtu")
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 0),
        addr: text(&ip, "address"),
        prefix,
        gateway: text(&ip, "gateway"),
        dns,
    })
}
fn parse_usage(path: &str, stats: &PropMap, roaming: bool) -> Option<BearerUsage> {
    let total = number(stats, "total-rx-bytes").zip(number(stats, "total-tx-bytes"));
    let (rx_bytes, tx_bytes) =
        total.or_else(|| number(stats, "rx-bytes").zip(number(stats, "tx-bytes")))?;
    let session = if total.is_some() {
        path.to_owned()
    } else {
        format!("{path}:{}", number(stats, "attempts").unwrap_or(0))
    };
    Some(BearerUsage {
        session,
        rx_bytes,
        tx_bytes,
        roaming,
    })
}
fn parse_snapshot(modem: &PropMap, gpp: &PropMap, sim: Option<&PropMap>) -> Snapshot {
    let lock = number(modem, "UnlockRequired");
    let power = number(modem, "PowerState");
    let mut out = Snapshot {
        present: true,
        power: match power {
            Some(1) => "off",
            Some(2) => "low-power",
            Some(3) => "on",
            _ => "unknown",
        }
        .into(),
        imei: text(modem, "EquipmentIdentifier"),
        sim_lock_known: lock.is_some_and(|v| v > 0),
        sim_lock: match lock {
            Some(1) => "",
            Some(2) => "sim-pin",
            Some(3) => "sim-pin2",
            Some(4) => "sim-puk",
            Some(5) => "sim-puk2",
            Some(6..=14) => "personalization-lock",
            _ => "unknown",
        }
        .into(),
        pin_lock_known: number(gpp, "EnabledFacilityLocks").is_some(),
        pin_lock_enabled: number(gpp, "EnabledFacilityLocks").is_some_and(|v| v & 1 != 0),
        registration: match number(gpp, "RegistrationState") {
            Some(0) => "idle",
            Some(1) => "home",
            Some(2) => "searching",
            Some(3) => "denied",
            Some(5) => "roaming",
            _ => "unknown",
        }
        .into(),
        operator: text(gpp, "OperatorName"),
        operator_code: text(gpp, "OperatorCode"),
        packet_service: match number(gpp, "PacketServiceState") {
            Some(1) => "detached",
            Some(2) => "attached",
            _ => "",
        }
        .into(),
        access_tech: access_tech(number(modem, "AccessTechnologies").unwrap_or(0)).into(),
        ..Snapshot::default()
    };
    out.sim = if sim.is_some() {
        if lock.is_some_and(|v| v > 1 && v != 3 && v != 5) {
            "locked"
        } else {
            "present"
        }
    } else if number(modem, "StateFailedReason") == Some(2) {
        "missing"
    } else {
        "unknown"
    }
    .into();
    if let Some(sim) = sim {
        out.iccid = text(sim, "SimIdentifier");
        out.imsi = text(sim, "Imsi");
    }
    if let Some(mut signal) = modem.get("SignalQuality").and_then(|v| v.0.as_iter()) {
        out.signal_quality = signal
            .next()
            .and_then(RefArg::as_u64)
            .filter(|v| *v <= 100)
            .map(|v| v as u8)
            .unwrap_or(255);
    }
    if let Some(mut retries) = modem.get("UnlockRetries").and_then(|v| v.0.as_iter()) {
        while let (Some(kind), Some(count)) = (retries.next(), retries.next()) {
            if kind.as_u64() == lock {
                out.unlock_retries = count.as_u64().unwrap_or(0).min(u32::MAX as u64) as u32;
            }
        }
    }
    out
}
fn access_tech(bits: u64) -> &'static str {
    if bits & (1 << 15) != 0 {
        "5G"
    } else if bits & (1 << 14) != 0 {
        "4G"
    } else if bits & (1 << 9) != 0 {
        "HSPA+"
    } else if bits & (1 << 8) != 0 {
        "HSPA"
    } else if bits & ((1 << 6) | (1 << 7)) != 0 {
        "3G"
    } else if bits & (1 << 5) != 0 {
        "UMTS"
    } else if bits & ((1 << 3) | (1 << 4)) != 0 {
        "EDGE"
    } else if bits & (1 << 1) != 0 {
        "GSM"
    } else {
        "unknown"
    }
}

#[cfg(test)]
#[path = "../../tests/unit/device/mm.rs"]
mod tests;
