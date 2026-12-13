use super::*;

#[derive(Default)]
struct FakeLine {
    requested: u32,
    values: Vec<bool>,
    fail_request: bool,
    fail_set: bool,
}

impl PowerLine for FakeLine {
    fn request_output_low(&mut self) -> Result<(), PowerError> {
        if self.fail_request {
            return Err(PowerError::Line("no chip".into()));
        }
        self.requested += 1;
        Ok(())
    }

    fn set(&mut self, high: bool) -> Result<(), PowerError> {
        if self.fail_set {
            return Err(PowerError::Line("no line".into()));
        }
        self.values.push(high);
        Ok(())
    }
}

#[derive(Default)]
struct FakeClock(Vec<u64>);

impl PulseClock for FakeClock {
    fn sleep_ms(&mut self, ms: u64) {
        self.0.push(ms);
    }
}

#[test]
fn power_on_requests_once_and_pulses_500ms_high_then_low() {
    let mut p = ModemPower::new(FakeLine::default(), FakeClock::default());
    p.power_on().expect("on");
    // A second on must not request the line again (EBUSY on a real chip).
    p.power_on().expect("on again");
    assert_eq!(p.line.requested, 1);
    assert_eq!(p.line.values, [true, false, true, false]);
    assert_eq!(p.clock.0, [ON_PULSE_MS, ON_PULSE_MS]);
}

#[test]
fn power_off_pulses_3500ms_high_then_low() {
    let mut p = ModemPower::new(FakeLine::default(), FakeClock::default());
    p.power_off().expect("off");
    assert_eq!(p.line.values, [true, false]);
    assert_eq!(p.clock.0, [OFF_PULSE_MS]);
}

#[test]
fn a_missing_line_does_not_claim_a_pulse() {
    let line = FakeLine {
        fail_request: true,
        ..FakeLine::default()
    };
    let mut p = ModemPower::new(line, FakeClock::default());
    assert!(p.power_on().is_err());
    assert!(p.line.values.is_empty());
}

#[test]
fn a_set_failure_is_reported() {
    let line = FakeLine {
        fail_set: true,
        ..FakeLine::default()
    };
    let mut p = ModemPower::new(line, FakeClock::default());
    assert!(p.power_on().is_err());
}

/// The board power line: `gpiochip3` line 14, requested as an output initially
/// low, with 500 ms power-on and 3500 ms power-off pulses.
#[test]
fn the_board_line_is_gpiochip3_line14_with_expected_pulses() {
    assert_eq!((POWER_CHIP, POWER_LINE), (3, 14));
    assert_eq!((ON_PULSE_MS, OFF_PULSE_MS), (500, 3_500));
}
