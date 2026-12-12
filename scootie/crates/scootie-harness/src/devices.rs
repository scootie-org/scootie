//! The `Devices` facade for device fixtures.
//!
//! Devices sit behind one small facade the service already needs: GPIO in/out,
//! PWM LED, CAN, I²C IMU, I²C NFC/LED, battery NFC, UART/nRF, modem. A scenario
//! drives the **scripted stub**; the on-target driver is the second impl and is
//! owned by the image/HIL work, not by this crate.
//!
//! The rule the facade exists to keep: the **service is never mocked** — we stub
//! the *hardware*, not the unit under test. So the facade has exactly two sides:
//!
//! * `inject` / `input` — what the scenario sets as a physical input the service
//!   reads (kickstand up, brake held, CAN frame, NFC card);
//! * `expect` / `record` / `verify` — what the scenario demands the service do
//!   to the hardware (solenoid pulse, LED cue, engine power line), timestamped
//!   from the harness clock so the timing claim is checked against virtual time.

use std::collections::BTreeMap;
use std::sync::Mutex;

use crate::clock::Clock;

/// One hardware action, stamped with the harness clock reading at which it was
/// observed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceAction {
    pub line: String,
    pub value: String,
    pub at_ms: u64,
}

/// Scripted hardware stub. Cheap, `Send + Sync`, no I/O.
pub struct Devices {
    clock: Clock,
    inputs: Mutex<BTreeMap<String, String>>,
    expected: Mutex<Vec<(String, String)>>,
    recorded: Mutex<Vec<DeviceAction>>,
}

impl Devices {
    pub fn scripted(clock: Clock) -> Devices {
        Devices {
            clock,
            inputs: Mutex::new(BTreeMap::new()),
            expected: Mutex::new(Vec::new()),
            recorded: Mutex::new(Vec::new()),
        }
    }

    /// Scenario → stub: a physical input the service will read.
    pub fn inject(&self, line: &str, value: &str) {
        self.inputs
            .lock()
            .expect("devices")
            .insert(line.to_string(), value.to_string());
    }

    /// Stub → service: read a physical input (`None` = the line is not driven).
    pub fn input(&self, line: &str) -> Option<String> {
        self.inputs.lock().expect("devices").get(line).cloned()
    }

    /// Scenario → stub: the service must perform this action, in order.
    pub fn expect(&self, line: &str, value: &str) {
        self.expected
            .lock()
            .expect("devices")
            .push((line.to_string(), value.to_string()));
    }

    /// Service → stub: record a hardware action it performed. Returns the
    /// virtual timestamp attached to it.
    pub fn record(&self, line: &str, value: &str) -> u64 {
        let at_ms = self.clock.now_ms();
        self.recorded.lock().expect("devices").push(DeviceAction {
            line: line.to_string(),
            value: value.to_string(),
            at_ms,
        });
        at_ms
    }

    /// Every recorded action, in order.
    pub fn recorded(&self) -> Vec<DeviceAction> {
        self.recorded.lock().expect("devices").clone()
    }

    /// The first recorded action on `line`, if any.
    pub fn last(&self, line: &str) -> Option<DeviceAction> {
        self.recorded().into_iter().rfind(|a| a.line == line)
    }

    /// Check every expectation against the recorded actions: each expected pair
    /// must appear, in declaration order, as a subsequence. Extra recorded
    /// actions are allowed (a service may drive more lines than a scenario
    /// mentions); a missing or out-of-order expectation is a failure. Returns
    /// the unmet expectations, empty when satisfied.
    pub fn verify(&self) -> Result<(), Vec<String>> {
        let expected = self.expected.lock().expect("devices").clone();
        let recorded = self.recorded();
        let mut cursor = 0usize;
        let mut unmet = Vec::new();
        for (line, value) in &expected {
            let found = recorded[cursor..]
                .iter()
                .position(|a| &a.line == line && &a.value == value);
            match found {
                Some(off) => cursor += off + 1,
                None => unmet.push(format!(
                    "expected hardware action {line}={value} was not performed"
                )),
            }
        }
        if unmet.is_empty() {
            Ok(())
        } else {
            Err(unmet)
        }
    }
}
