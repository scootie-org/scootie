use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

#[derive(Clone)]
struct FakeState(Rc<RefCell<[u8; input::KEY_STATE_LEN]>>);

impl Default for FakeState {
    fn default() -> FakeState {
        FakeState(Rc::new(RefCell::new([0u8; input::KEY_STATE_LEN])))
    }
}

impl FakeState {
    fn set(&self, code: u16, pressed: bool) {
        let mut state = self.0.borrow_mut();
        let bit = 1u8 << (code % 8);
        if pressed {
            state[usize::from(code / 8)] |= bit;
        } else {
            state[usize::from(code / 8)] &= !bit;
        }
    }
}

struct FakeSource {
    events: VecDeque<[u8; 16]>,
    state: FakeState,
}

impl input::KeySource for FakeSource {
    fn read_event(&mut self) -> Result<Option<[u8; 16]>, HwError> {
        Ok(self.events.pop_front())
    }
    fn key_state(&mut self) -> Result<[u8; input::KEY_STATE_LEN], HwError> {
        Ok(*self.state.0.borrow())
    }
}

fn fake_inputs(events: Vec<[u8; 16]>, pressed: &[u16]) -> (InputReader, FakeState) {
    let state = FakeState::default();
    for &code in pressed {
        state.set(code, true);
    }
    let reader = InputReader::from_source(
        Box::new(FakeSource {
            events: events.into(),
            state: state.clone(),
        }),
        0,
    );
    (reader, state)
}

struct FakeUsb0Link;
impl Usb0Link for FakeUsb0Link {
    fn set_up(&self, _up: bool) -> std::io::Result<()> {
        Ok(())
    }
}

fn board(inputs: Option<InputReader>) -> BoardHardware {
    BoardHardware {
        outputs: GpioOutputs::unavailable(),
        pwm: None,
        usb0: Box::new(FakeUsb0Link),
        inputs,
        dbc: None,
        pending: Vec::new(),
        retry_at_ms: 0,
    }
}

fn board_with_pwm(inputs: Option<InputReader>) -> BoardHardware {
    BoardHardware {
        outputs: GpioOutputs::unavailable(),
        pwm: Some(pwm::test_instance()),
        usb0: Box::new(FakeUsb0Link),
        inputs,
        dbc: None,
        pending: Vec::new(),
        retry_at_ms: 0,
    }
}

#[test]
fn kernel_input_readiness_interrupts_idle_wait() {
    use std::os::fd::{AsRawFd, FromRawFd};
    struct WakeSource(std::fs::File);
    impl input::KeySource for WakeSource {
        fn read_event(&mut self) -> Result<Option<[u8; 16]>, HwError> {
            Ok(None)
        }
        fn key_state(&mut self) -> Result<[u8; input::KEY_STATE_LEN], HwError> {
            Ok([0; input::KEY_STATE_LEN])
        }
        fn raw_fd(&self) -> Option<libc::c_int> {
            Some(self.0.as_raw_fd())
        }
    }
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let read = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let mut write = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let mut hw = board(Some(InputReader::from_source(
        Box::new(WakeSource(read)),
        0,
    )));
    let sender = std::thread::spawn(move || {
        use std::io::Write;
        std::thread::sleep(std::time::Duration::from_millis(20));
        write.write_all(&[1]).unwrap();
    });
    let before = std::time::Instant::now();
    hw.wait(500);
    assert!(before.elapsed() < std::time::Duration::from_millis(400));
    sender.join().unwrap();
}

#[test]
fn host_without_devices_never_panics_and_reports_failures() {
    let mut hw = BoardHardware::open();
    assert_eq!(hw.read_input("kickstand"), Err(HwError::LineFailed));
    // On a host with real gpiochips this may succeed; it must never panic.
    let _ = hw.write_output("horn", true);
    assert_eq!(
        hw.write_output("not_a_name", true),
        Err(HwError::UnknownChannel)
    );
    assert_eq!(hw.play_cue(0), Err(HwError::LineFailed));
    assert_eq!(hw.play_fade(0, 0), Err(HwError::LineFailed));
    hw.resync_inputs();
    let _ = hw.poll_inputs(0);
}

#[test]
fn pwm_paths_are_reached_when_a_backend_exists() {
    let (reader, state) = fake_inputs(Vec::new(), &[46]);
    let mut hw = board_with_pwm(Some(reader));
    assert!(hw.has_pwm());
    assert!(hw.has_inputs());
    assert_eq!(hw.read_input("horn_button"), Ok(true));
    // /dev/null-backed fake devices reject ioctls, so the call still maps
    // to LineFailed — but through the PWM path, and without tearing down
    // the PWM subsystem into a 1 s re-open reset loop.
    assert_eq!(hw.play_cue(0), Err(HwError::LineFailed));
    assert!(
        hw.has_pwm(),
        "a single cue error must not drop the PWM backend"
    );
    assert_eq!(hw.play_fade(0, 0), Err(HwError::LineFailed));
    state.set(46, false);
    hw.resync_inputs();
    assert_eq!(hw.poll_inputs(0), [("horn_button", false)]);
}

#[test]
fn poll_inputs_returns_device_edges_in_occurrence_order() {
    let events = vec![
        input::event(1, 34, 1), // blinker_left press (immediate)
        input::event(1, 16, 1), // 48v_detect press (immediate)
        input::event(1, 34, 0), // blinker_left release
    ];
    let (reader, _) = fake_inputs(events, &[]);
    let mut hw = board(Some(reader));
    assert_eq!(
        hw.poll_inputs(0),
        [
            ("blinker_left", true),
            ("48v_detect", true),
            ("blinker_left", false),
        ]
    );
    assert!(hw.poll_inputs(20).is_empty());
}

#[test]
fn poll_inputs_fires_debounce_deadlines_and_dedupes() {
    let events = vec![
        input::event(1, 38, 1), // handlebar_position press
        input::event(1, 38, 1), // duplicate, gen-cancelled
    ];
    let (reader, _) = fake_inputs(events, &[]);
    let mut hw = board(Some(reader));
    assert!(hw.poll_inputs(0).is_empty());
    assert!(hw.poll_inputs(249).is_empty());
    assert_eq!(hw.poll_inputs(250), [("handlebar_position", true)]);
}

#[test]
fn resync_edges_are_queued_for_the_next_poll() {
    let (reader, state) = fake_inputs(Vec::new(), &[]);
    let mut hw = board(Some(reader));
    assert!(hw.poll_inputs(0).is_empty());
    // The kernel state changes while we were not reading.
    state.set(16, true); // 48v_detect
    hw.resync_inputs();
    assert_eq!(hw.poll_inputs(1), [("48v_detect", true)]);
    assert!(hw.poll_inputs(2).is_empty());
}

#[test]
fn usb0_goes_through_the_runner_seam() {
    let mut hw = board(None);
    assert_eq!(hw.set_usb0(true), Ok(()));
    assert_eq!(hw.set_usb0(false), Ok(()));
}

#[test]
fn input_reader_less_backend_reports_line_failed() {
    let mut hw = board(None);
    assert_eq!(hw.read_input("kickstand"), Err(HwError::LineFailed));
    hw.resync_inputs();
    assert!(hw.poll_inputs(0).is_empty());
}

#[test]
fn next_deadline_is_none_when_healthy_and_armed_only_when_recovery_needed() {
    let (reader, _) = fake_inputs(Vec::new(), &[]);
    let mut healthy = board_with_pwm(Some(reader));
    assert_eq!(
        healthy.next_deadline(),
        None,
        "healthy hardware must not schedule 1 Hz recovery wakeups"
    );
    // Calling recover when healthy must not arm retry_at_ms.
    healthy.recover(500, true);
    assert_eq!(healthy.next_deadline(), None);

    // Missing PWM schedules recovery.
    let (reader2, _) = fake_inputs(Vec::new(), &[]);
    let mut missing_pwm = board(Some(reader2));
    assert_eq!(missing_pwm.next_deadline(), Some(0));
    missing_pwm.recover(500, false);
    assert_eq!(missing_pwm.next_deadline(), Some(1_500));

    // Missing inputs also schedules recovery.
    let missing_inputs = board_with_pwm(None);
    assert_eq!(missing_inputs.next_deadline(), Some(0));
}
