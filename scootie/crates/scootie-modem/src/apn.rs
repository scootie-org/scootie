//! APN policy reconciled through ModemManager.
//!
//! The adapter applies initial EPS settings and the SIM7100 CID 1 workaround
//! through ModemManager, then uses the same credentials for Simple.Connect.
//! No separate NetworkManager profile is maintained.
//!
//! SIM-swap safety is preserved: the previous SIM's credentials are never
//! applied automatically to a new ICCID.

use crate::device::{BearerProfile, ModemDevice, ModemError};

/// The result of one [`ApnManager::reconcile`] call, published verbatim as
/// `modem:apn-action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    NoSim,
    Unconfigured,
    Ok,
    Applied,
    IccidChangedClear,
    Error,
}

impl Outcome {
    pub fn wire(self) -> &'static str {
        match self {
            Outcome::NoSim => "no-sim",
            Outcome::Unconfigured => "unconfigured",
            Outcome::Ok => "ok",
            Outcome::Applied => "applied",
            Outcome::IccidChangedClear => "iccid-changed-cleared",
            Outcome::Error => "error",
        }
    }
}

/// The desired APN configuration (from settings).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub apn: String,
    pub username: String,
    pub password: String,
    pub auth: String,
}

impl Config {
    pub fn is_empty(&self) -> bool {
        self.apn.is_empty()
            && self.username.is_empty()
            && self.password.is_empty()
            && (self.auth.is_empty() || self.auth == "none")
    }

    pub fn to_profile(&self) -> BearerProfile {
        BearerProfile {
            apn: self.apn.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            auth: self.auth.clone(),
        }
    }
}

/// The per-cycle snapshot.
#[derive(Clone, Debug, Default)]
pub struct Input {
    pub iccid: String,
    pub desired: Config,
}

/// Owns the reconcile state: single connection, single modem.
#[derive(Clone, Debug, Default)]
pub struct ApnManager {
    last_applied_iccid: String,
    blocked_iccid: String,
    blocked_config: Config,
    effective_apn: Option<String>,
}

impl ApnManager {
    pub fn new() -> ApnManager {
        ApnManager::default()
    }

    /// Last successfully read/applied modem profile, excluding credentials.
    pub fn effective_apn(&self) -> Option<&str> {
        self.effective_apn.as_deref()
    }

    fn read_profile(&mut self, dev: &mut dyn ModemDevice) -> BearerProfile {
        match dev.get_bearer_profile() {
            Ok(profile) => {
                self.effective_apn = Some(profile.apn.clone());
                profile
            }
            Err(_) => {
                self.effective_apn = None;
                BearerProfile::default()
            }
        }
    }

    /// Decide what (if anything) to do this cycle. At most one bearer-profile
    /// write per invocation.
    pub fn reconcile(&mut self, dev: &mut dyn ModemDevice, in_: &Input) -> Outcome {
        if in_.iccid.is_empty() {
            return Outcome::NoSim;
        }

        // Never apply the previous SIM's credentials automatically to a new ICCID.
        if !self.last_applied_iccid.is_empty() && self.last_applied_iccid != in_.iccid {
            if self.apply(dev, &Config::default()).is_err() {
                return Outcome::Error;
            }
            self.last_applied_iccid = in_.iccid.clone();
            self.blocked_iccid = in_.iccid.clone();
            self.blocked_config = in_.desired.clone();
            return Outcome::IccidChangedClear;
        }

        if self.blocked_iccid == in_.iccid {
            if self.blocked_config == in_.desired {
                return Outcome::Unconfigured;
            }
            self.blocked_iccid.clear();
        }

        if in_.desired.is_empty() {
            // Clear stale values so operator defaults apply when unconfigured.
            let cur = self.read_profile(dev);
            if cur.is_empty() {
                self.last_applied_iccid = in_.iccid.clone();
                return Outcome::Unconfigured;
            }
            if self.apply(dev, &Config::default()).is_err() {
                return Outcome::Error;
            }
            self.last_applied_iccid = in_.iccid.clone();
            return Outcome::Applied;
        }

        let cur = self.read_profile(dev);
        if cur.eq_profile(&in_.desired.to_profile()) && self.last_applied_iccid == in_.iccid {
            return Outcome::Ok;
        }

        if self.apply(dev, &in_.desired).is_err() {
            return Outcome::Error;
        }
        self.last_applied_iccid = in_.iccid.clone();
        Outcome::Applied
    }

    fn apply(&mut self, dev: &mut dyn ModemDevice, cfg: &Config) -> Result<(), ModemError> {
        let result = dev.set_bearer_profile(&cfg.to_profile());
        self.effective_apn = result.as_ref().ok().map(|_| cfg.apn.clone());
        result
    }
}

/// The `mobile-broadband-provider-info` service-provider database: maps PLMN
/// to APN so a fresh SIM works without manual APN entry. Only the `<gsm>` half
/// is read; CDMA entries do not apply to this module.
pub const PROVIDERS_XML: &str = "/usr/share/mobile-broadband-provider-info/serviceproviders.xml";

/// One provider's `<gsm>` network id and first APN.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Provider {
    mcc: String,
    mnc: String,
    cfg: Config,
}

/// The parsed database. Loaded once at service start; a missing or unreadable
/// file simply means "no database" (the service falls back to unconfigured).
#[derive(Clone, Debug, Default)]
pub struct ProviderDb {
    entries: Vec<Provider>,
}

impl ProviderDb {
    /// Read and parse the installed database; `None` when it is absent.
    pub fn load(path: &str) -> Option<ProviderDb> {
        std::fs::read_to_string(path)
            .ok()
            .map(|t| Self::from_xml(&t))
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Parse the subset of `serviceproviders.xml` this module needs. A tag
    /// scanner rather than an XML dependency: the file is generated, stable and
    /// flat, and the alternative is a parser crate for four attributes.
    pub fn from_xml(text: &str) -> ProviderDb {
        let mut db = ProviderDb::default();
        let mut in_gsm = false;
        let mut networks: Vec<(String, String)> = Vec::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let Some(open) = text[i..].find('<') else {
                break;
            };
            let start = i + open;
            // Consume the whole comment from its opening, not from after its
            // first '>' (which otherwise skips the following provider block).
            if text[start..].starts_with("<!--") {
                let Some(end) = text[start + 4..].find("-->") else {
                    break;
                };
                i = start + 4 + end + 3;
                continue;
            }
            let Some(close) = text[start..].find('>') else {
                break;
            };
            let tag = &text[start + 1..start + close];
            i = start + close + 1;

            let (name, rest) = match tag.split_once(char::is_whitespace) {
                Some((n, r)) => (n, r),
                None => (tag, ""),
            };
            match name {
                "gsm" => {
                    in_gsm = true;
                    networks.clear();
                }
                "/gsm" => {
                    in_gsm = false;
                    networks.clear();
                }
                "network-id" if in_gsm => {
                    if let (Some(mcc), Some(mnc)) = (attr(rest, "mcc"), attr(rest, "mnc")) {
                        if mcc.len() == 3
                            && (mnc.len() == 2 || mnc.len() == 3)
                            && mcc.bytes().chain(mnc.bytes()).all(|c| c.is_ascii_digit())
                            && !networks
                                .iter()
                                .any(|(country, network)| country == &mcc && network == &mnc)
                        {
                            networks.push((mcc, mnc));
                        }
                    }
                }
                "apn" if in_gsm => {
                    if let Some(apn) = attr(rest, "value").filter(|apn| !apn.is_empty()) {
                        // The first APN is the operator's primary; later ones are
                        // fallbacks we do not use, so they are not stored.
                        let cfg = Config {
                            apn,
                            username: attr(rest, "username").unwrap_or_default(),
                            password: attr(rest, "password").unwrap_or_default(),
                            auth: String::new(),
                        };
                        for (mcc, mnc) in &networks {
                            if !db.entries.iter().any(|e| &e.mcc == mcc && &e.mnc == mnc) {
                                db.entries.push(Provider {
                                    mcc: mcc.clone(),
                                    mnc: mnc.clone(),
                                    cfg: cfg.clone(),
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        db
    }

    /// Exact PLMNs retain their two/three-digit MNC width. For an IMSI whose
    /// MNC width is unknown, prefer the longest known prefix in the database.
    pub fn lookup(&self, plmn: &str) -> Option<Config> {
        let digits: String = plmn.chars().filter(|c| c.is_ascii_digit()).collect();
        let widths: &[usize] = match digits.len() {
            5 => &[2],
            6 => &[3],
            7.. => &[3, 2],
            _ => return None,
        };
        for &width in widths {
            if let Some(entry) = self
                .entries
                .iter()
                .find(|entry| entry.mcc == digits[..3] && entry.mnc == digits[3..3 + width])
            {
                return Some(entry.cfg.clone());
            }
        }
        None
    }
}

/// The APN to apply: explicit settings win, otherwise the provider database
/// answers for this SIM, otherwise unconfigured.
pub fn desired_config(settings: &Config, db: Option<&ProviderDb>, plmn: &str) -> Config {
    if !settings.is_empty() {
        return settings.clone();
    }
    db.and_then(|d| d.lookup(plmn)).unwrap_or_default()
}

/// The value of `name="..."` (or `name='...'`) in a tag's attribute text.
fn attr(rest: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(pos) = rest[from..].find(name) {
        let at = from + pos;
        let before_ok = at == 0
            || rest[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace());
        let after = &rest[at + name.len()..];
        let after_trimmed = after.trim_start();
        if before_ok && after_trimmed.starts_with('=') {
            let value = after_trimmed[1..].trim_start();
            let quote = value.chars().next()?;
            if quote == '"' || quote == '\'' {
                let end = value[1..].find(quote)?;
                return Some(value[1..1 + end].to_string());
            }
        }
        from = at + name.len();
    }
    None
}

#[cfg(test)]
#[path = "../tests/unit/apn.rs"]
mod tests;
