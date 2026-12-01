//! The scenario model: one id, one ordered function, one observable outcome.
//!
//! Deliberately a thin runner plus per-scenario functions, not a framework. A
//! scenario carries a unique catalogue id whose body is an ordinary Rust
//! function that drives the real process over the bus and asserts the
//! observable outcome; the docstring carries the id.

use std::collections::BTreeMap;
use std::path::PathBuf;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::clock::Clock;
use crate::devices::Devices;
use crate::trace::Trace;

/// A violated expectation. Carries a human-readable message; never a panic, so
/// the runner can report a clean failure instead of an abort.
#[derive(Debug)]
pub struct Fail(pub String);

impl Fail {
    pub fn new(msg: impl Into<String>) -> Fail {
        Fail(msg.into())
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// `check!(condition, "…")` → `Err(Fail)` when the condition does not hold.
#[macro_export]
macro_rules! check {
    ($cond:expr, $($arg:tt)*) => {
        if !($cond) {
            return Err($crate::scenario::Fail::new(format!($($arg)*)));
        }
    };
}

/// Verification layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    H1,
    H2,
    H3,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Layer::H1 => "H1",
            Layer::H2 => "H2",
            Layer::H3 => "H3",
        }
    }
}

/// Hardware dependency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hw {
    N,
    P,
    Y,
}

impl Hw {
    pub fn as_str(self) -> &'static str {
        match self {
            Hw::N => "N",
            Hw::P => "P",
            Hw::Y => "Y",
        }
    }
}

/// Everything a scenario touches. The runner builds it after the real broker is
/// up; the scenario never spawns or mocks the unit under test itself.
pub struct Ctx {
    /// Private scratch dir for this run (socket, settings file).
    pub dir: PathBuf,
    /// The bus socket of the running broker.
    pub socket: PathBuf,
    /// The `/data/settings.toml` the broker seeds from and persists to.
    pub settings_file: PathBuf,
    /// A connected driver: the same `scootie_bus` client a service ships.
    pub client: Client,
    /// The harness clock. Never wall time in a scenario.
    pub clock: Clock,
    /// The scripted hardware stub.
    pub devices: Devices,
    /// Events the scenario observed, for the run record and the oracle diff.
    pub trace: Trace,
    /// Human-readable step log for the record.
    pub steps: Vec<String>,
}

impl Ctx {
    pub fn step(&mut self, what: impl Into<String>) {
        let s = what.into();
        self.steps.push(s);
    }

    pub fn observe_state(&mut self, key: &str, field: &str, value: &str) {
        self.trace.state_set(key, field, value);
    }

    /// `State.get(settings)` as a flat field map.
    pub fn settings(&mut self) -> Result<BTreeMap<String, Val>, Fail> {
        self.client
            .state_get(StateKey::Settings)
            .map_err(|e| Fail::new(format!("state_get(settings): {e}")))
    }

    /// One settings field as text.
    pub fn setting(&mut self, field: &str) -> Result<Option<String>, Fail> {
        Ok(self
            .settings()?
            .get(field)
            .map(|v| v.to_string()))
    }

    /// The settings write of SET-02 (`HSET`+`PUBLISH` → `State.push`); returns
    /// the fields the broker reports as changed.
    pub fn write_setting(&mut self, field: &str, value: &str) -> Result<Vec<String>, Fail> {
        self.client
            .state_push(StateKey::Settings, &[(field.to_string(), Val::Text(value.to_string()))])
            .map_err(|e| Fail::new(format!("settings write {field}={value}: {e}")))
    }

    /// The settings write of SET-03, which must be *rejected*.
    pub fn write_setting_err(&mut self, field: &str, value: &str) -> Result<String, Fail> {
        match self.client.state_push(
            StateKey::Settings,
            &[(field.to_string(), Val::Text(value.to_string()))],
        ) {
            Ok(changed) => Err(Fail::new(format!(
                "settings write {field}={value} was accepted (changed={changed:?}); \
                 SET-03 requires rejection at the boundary"
            ))),
            Err(e) => Ok(e),
        }
    }
}

/// One executable scenario. `settings_toml` is the initial `/data/settings.toml`
/// the broker seeds from (the precondition of the catalogue row); `run` is the
/// scenario body.
#[derive(Clone)]
pub struct Scenario {
    pub id: &'static str,
    pub title: &'static str,
    pub layer: Layer,
    pub hw: Hw,
    /// True = a named behaviour-catalogue scenario; false = a harness
    /// self-test (the runner's own behaviour, not a scooter behaviour).
    pub corpus: bool,
    pub settings_toml: fn() -> String,
    pub run: fn(&mut Ctx) -> Result<(), Fail>,
}

impl Scenario {
    /// The initial `/data/settings.toml` for this scenario's run.
    pub fn initial_settings(&self) -> String {
        (self.settings_toml)()
    }
}

/// The executable batch. Non-empty ids only: a scenario whose service does not
/// exist yet is not registered as a passing stub, it is simply absent from this
/// list (the blocked rows are named in the audit notes).
pub fn scenarios() -> &'static [Scenario] {
    crate::scenarios::all()
}

pub fn find(id: &str) -> Option<&'static Scenario> {
    scenarios().iter().find(|s| s.id == id)
}
