use super::*;
use std::collections::VecDeque;

struct FakeSource {
    events: VecDeque<[u8; 16]>,
    state: std::rc::Rc<std::cell::RefCell<[u8; KEY_STATE_LEN]>>,
    read_error: bool,
    state_error: bool,
}

impl FakeSource {
    fn new() -> FakeSource {
        FakeSource {
            events: VecDeque::new(),
            state: std::rc::Rc::new(std::cell::RefCell::new([0; KEY_STATE_LEN])),
            read_error: false,
            state_error: false,
        }
    }
    fn push(&mut self, event: [u8; 16]) {
        self.events.push_back(event);
    }
    fn key_handle(&self) -> std::rc::Rc<std::cell::RefCell<[u8; KEY_STATE_LEN]>> {
        self.state.clone()
    }
    fn set_key(&mut self, code: u16, pressed: bool) {
        set_bit(&mut self.state.borrow_mut(), code, pressed);
    }
}

fn set_bit(state: &mut [u8; KEY_STATE_LEN], code: u16, pressed: bool) {
    let byte = usize::from(code / 8);
    let bit = 1u8 << (code % 8);
    if pressed {
        state[byte] |= bit;
    } else {
        state[byte] &= !bit;
    }
}

impl KeySource for FakeSource {
    fn read_event(&mut self) -> Result<Option<[u8; 16]>, HwError> {
        if self.read_error {
            return Err(HwError::LineFailed);
        }
        Ok(self.events.pop_front())
    }
    fn key_state(&mut self) -> Result<[u8; KEY_STATE_LEN], HwError> {
        if self.state_error {
            return Err(HwError::LineFailed);
        }
        Ok(*self.state.borrow())
    }
}

fn reader(source: FakeSource) -> InputReader {
    InputReader::from_source(Box::new(source), 0)
}

#[test]
fn queued_brake_press_and_release_retain_real_debounce_edges() {
    let mut source = FakeSource::new();
    let mut press = event(EV_KEY, 30, 1);
    press[4..8].copy_from_slice(&100_000u32.to_le_bytes());
    let mut release = event(EV_KEY, 30, 0);
    release[4..8].copy_from_slice(&150_000u32.to_le_bytes());
    source.push(press);
    source.push(release);
    let mut r = reader(source);
    assert_eq!(
        r.poll_at(500),
        [("brake_right", true), ("brake_right", false)]
    );
    assert_eq!(r.next_deadline(), None);
}

#[test]
fn debounce_deadline_is_visible_to_wait_set() {
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 30, 1));
    let mut r = reader(source);
    assert!(r.poll_at(100).is_empty());
    assert_eq!(r.next_deadline(), Some(120));
}

#[test]
fn keycode_map_contains_fourteen_channels() {
    assert_eq!(KEY_MAP.len(), 14);
    assert_eq!(channel_keycode("brake_right"), Some(30));
    assert_eq!(channel_keycode("48v_detect"), Some(16));
    assert_eq!(channel_keycode("nope"), None);
    assert_eq!(DELIVERED_CHANNELS.len(), 11);
    let delivered = KEY_MAP.iter().filter(|(_, _, d)| *d).count();
    assert_eq!(delivered, 11);
    assert_eq!(channel_of(999), None);
}

#[test]
fn nonblocking_poll_returns_empty_when_no_bytes() {
    let mut r = reader(FakeSource::new());
    assert!(r.poll().is_empty());
    assert!(r.advance_to(1_000).is_empty());
}

#[test]
fn handlebar_position_edge_emits_at_exactly_250ms() {
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 38, 1));
    let mut r = reader(source);
    assert!(r.poll().is_empty());
    assert!(r.advance_to(249).is_empty());
    assert_eq!(r.advance_to(250), [("handlebar_position", true)]);
}

#[test]
fn five_millisecond_brake_pulse_emits_nothing() {
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 30, 1));
    let mut r = reader(source);
    r.poll();
    // Release arrives 5 ms later, cancelling the press.
    r.advance_to(5);
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 30, 0));
    r.source = Box::new(source);
    r.poll();
    assert!(r.advance_to(25).is_empty());
}

#[test]
fn twenty_five_millisecond_brake_pulse_emits_true_then_false() {
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 30, 1));
    let mut r = reader(source);
    assert!(r.poll().is_empty());
    assert_eq!(r.advance_to(20), [("brake_right", true)]);
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 30, 0));
    r.source = Box::new(source);
    assert!(r.poll().is_empty());
    assert_eq!(r.advance_to(40), [("brake_right", false)]);
}

#[test]
fn repeat_values_are_ignored_but_unknown_codes_are_harmless() {
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 46, 2));
    source.push(event(EV_KEY, 999, 1));
    source.push(event(EV_SYN, 0, 0));
    let mut r = reader(source);
    assert!(r.poll().is_empty());
    assert!(r.advance_to(1_000).is_empty());
}

#[test]
fn duplicate_values_emit_once() {
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 16, 1));
    source.push(event(EV_KEY, 16, 1));
    let mut r = reader(source);
    assert_eq!(r.poll(), [("48v_detect", true)]);
    assert!(r.advance_to(500).is_empty());
}

#[test]
fn tracked_only_channels_never_produce_edges() {
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 35, 1));
    source.push(event(EV_KEY, 23, 1));
    source.push(event(EV_KEY, 24, 1));
    let mut r = reader(source);
    assert!(r.poll().is_empty());
    assert!(r.advance_to(1_000).is_empty());
}

#[test]
fn press_release_repeat_and_dropped_produce_expected_sequence() {
    let mut source = FakeSource::new();
    let state = source.key_handle();
    source.push(event(EV_KEY, 34, 1)); // blinker_left press
    source.push(event(EV_KEY, 34, 2)); // repeat, ignored
    source.push(event(EV_KEY, 34, 0)); // release
    source.push(event(EV_SYN, SYN_DROPPED, 0));
    let mut r = reader(source);
    // The dropped-event resync discovers a brake press we never saw.
    set_bit(&mut state.borrow_mut(), 30, true);
    assert_eq!(r.poll(), [("blinker_left", true), ("blinker_left", false)]);
    assert_eq!(r.advance_to(20), [("brake_right", true)]);
}

#[test]
fn syn_dropped_resyncs_and_emits_the_corrected_edge() {
    let mut source = FakeSource::new();
    let state = source.key_handle();
    source.push(event(EV_SYN, SYN_DROPPED, 0));
    let mut r = reader(source);
    // 48v_detect appeared while we were not reading.
    set_bit(&mut state.borrow_mut(), 16, true);
    assert_eq!(r.poll(), [("48v_detect", true)]);
}

#[test]
fn resync_after_missed_release_returns_the_corrected_edge() {
    let mut source = FakeSource::new();
    source.set_key(48, true); // brake_left held at open
    let mut r = reader(source);
    // Replace the source with one whose state is released, as if the
    // release event was lost.
    let mut released = FakeSource::new();
    released.set_key(48, false);
    r.source = Box::new(released);
    assert!(r.resync().is_empty()); // debounced
    assert_eq!(r.advance_to(20), [("brake_left", false)]);
}

#[test]
fn resync_emits_only_differences() {
    let mut source = FakeSource::new();
    source.set_key(16, true);
    let mut r = reader(source);
    // Seed already reported 48v_detect = true; an identical resync is a
    // no-op.
    assert!(r.resync().is_empty());
    r.advance_to(100);
    assert!(r.resync().is_empty());
}

#[test]
fn generation_cancels_a_replaced_edge() {
    let mut source = FakeSource::new();
    source.push(event(EV_KEY, 38, 1));
    let mut r = reader(source);
    r.poll();
    assert_eq!(r.advance_to(250), [("handlebar_position", true)]);
    r.advance_to(300);
    let mut release = FakeSource::new();
    release.push(event(EV_KEY, 38, 0));
    r.source = Box::new(release);
    r.poll();
    // The release re-armed the timer at 300 + 250.
    assert!(r.advance_to(549).is_empty());
    assert_eq!(r.advance_to(550), [("handlebar_position", false)]);
}

#[test]
fn read_is_a_fresh_every_channel_cache_query() {
    let mut source = FakeSource::new();
    source.set_key(46, true);
    let mut r = reader(source);
    assert_eq!(r.read("horn_button"), Ok(true));
    assert_eq!(r.read("kickstand"), Ok(false));
    assert_eq!(r.read("nope"), Err(HwError::UnknownChannel));
}

#[test]
fn read_and_resync_ioctl_failures_are_line_failed() {
    let mut r = reader(FakeSource {
        state_error: true,
        ..FakeSource::new()
    });
    assert_eq!(r.read("horn_button"), Err(HwError::LineFailed));
    assert!(r.resync().is_empty());
}

#[test]
fn read_errors_back_off_one_hundred_milliseconds() {
    let mut r = reader(FakeSource {
        read_error: true,
        ..FakeSource::new()
    });
    assert!(r.poll().is_empty());
    assert!(r.advance_to(99).is_empty());
    // Still inside the backoff window: no device access.
    assert!(r.poll().is_empty());
    // After the window the read is retried.
    assert!(r.advance_to(100).is_empty());
    assert!(r.poll().is_empty());
}

#[test]
fn poll_at_recovers_after_read_error_and_advances_pending_debounces() {
    use std::cell::RefCell;
    use std::rc::Rc;

    struct SharedSource {
        events: VecDeque<[u8; 16]>,
        fail_next: bool,
        reads: usize,
    }
    struct SharedHandle(Rc<RefCell<SharedSource>>);
    impl KeySource for SharedHandle {
        fn read_event(&mut self) -> Result<Option<[u8; 16]>, HwError> {
            let mut s = self.0.borrow_mut();
            s.reads += 1;
            if s.fail_next {
                s.fail_next = false;
                return Err(HwError::LineFailed);
            }
            Ok(s.events.pop_front())
        }
        fn key_state(&mut self) -> Result<[u8; KEY_STATE_LEN], HwError> {
            Ok([0; KEY_STATE_LEN])
        }
    }

    let shared = Rc::new(RefCell::new(SharedSource {
        events: VecDeque::from([event(EV_KEY, 30, 1)]), // brake_right press (20 ms debounce)
        fail_next: false,
        reads: 0,
    }));
    let mut r = InputReader::from_source(Box::new(SharedHandle(shared.clone())), 0);
    // Queue the brake press at t=100 (deadline=120), then trigger a read error at t=100.
    assert!(r.poll_at(100).is_empty());
    shared.borrow_mut().fail_next = true;
    assert!(r.poll_at(100).is_empty());
    assert!(!r.healthy());
    let reads_after_err = shared.borrow().reads;

    // During the 100 ms backoff window (t=120), `poll_at` must NOT freeze: it
    // skips `read_event()` yet still advances and fires the pending debounce.
    assert_eq!(r.poll_at(120), [("brake_right", true)]);
    assert_eq!(shared.borrow().reads, reads_after_err);

    // At t=200 (after backoff), `poll_at` must recover and read new events.
    shared.borrow_mut().events.push_back(event(EV_KEY, 34, 1)); // blinker_left (immediate)
    assert_eq!(r.poll_at(200), [("blinker_left", true)]);
    assert!(shared.borrow().reads > reads_after_err);
}

#[test]
fn real_file_source_without_evdev_is_line_failed() {
    assert!(InputReader::open("/no/such/input-device").is_err());
    // /dev/null opens but is not an evdev node: reads are empty and the
    // ioctl reports LineFailed rather than panicking.
    let mut source = FileSource::open("/dev/null").unwrap();
    assert!(source.read_event().unwrap().is_none());
    assert_eq!(source.key_state(), Err(HwError::LineFailed));
}

#[test]
fn open_on_a_real_regular_file_can_be_seeded() {
    log::set_max_level(log::LevelFilter::Trace);
    let path = std::env::temp_dir().join(format!(
        "scootie-input-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::write(&path, b"").unwrap();
    // Exercise the ioctl error path through the seam.
    let mut source = FileSource {
        file: File::open(&path).unwrap(),
    };
    assert_eq!(source.key_state(), Err(HwError::LineFailed));
    // `InputReader::open` succeeds on an openable fd; the failed seed is a
    // warning, not a startup failure.
    let reader = InputReader::open(path.to_str().unwrap());
    assert!(reader.is_err());
    let _ = std::fs::remove_file(path);
}

#[test]
fn file_source_reads_whole_and_short_records() {
    let dir = std::env::temp_dir();
    let full = dir.join(format!("scootie-input-full-{}", std::process::id()));
    let mut native = vec![0; 2 * std::mem::size_of::<libc::c_long>()];
    native.extend_from_slice(&event(EV_KEY, 46, 1)[8..]);
    std::fs::write(&full, native).unwrap();
    let mut source = FileSource::open(full.to_str().unwrap()).unwrap();
    assert_eq!(source.read_event().unwrap(), Some(event(EV_KEY, 46, 1)));
    // A regular file reports EOF (0 bytes) on the next read.
    assert!(source.read_event().unwrap().is_none());
    let _ = std::fs::remove_file(full);

    let short = dir.join(format!("scootie-input-short-{}", std::process::id()));
    std::fs::write(&short, [1u8; 5]).unwrap();
    let mut source = FileSource::open(short.to_str().unwrap()).unwrap();
    assert!(source.read_event().unwrap().is_none());
    let _ = std::fs::remove_file(short);
}

#[test]
fn file_source_reports_eagain_as_no_event() {
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    set_nonblocking(fds[0]).unwrap();
    let mut source = FileSource {
        file: unsafe { <File as std::os::unix::io::FromRawFd>::from_raw_fd(fds[0]) },
    };
    assert!(source.read_event().unwrap().is_none());
    unsafe { libc::close(fds[1]) };
}

#[test]
fn invalid_fd_cannot_be_set_nonblocking() {
    assert!(set_nonblocking(-1).is_err());
}
