use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use super::*;

#[derive(Default)]
struct State {
    open_results: VecDeque<io::Result<()>>,
    read_results: VecDeque<io::Result<Option<Frame>>>,
    write_results: VecDeque<io::Result<()>>,
    written: Vec<Frame>,
    opens: u32,
    reads: u32,
    closes: u32,
}

#[derive(Clone, Default)]
struct FakeTransport(Rc<RefCell<State>>);

impl FakeTransport {
    fn new() -> FakeTransport {
        FakeTransport::default()
    }

    fn push_read(&self, result: io::Result<Option<Frame>>) {
        self.0.borrow_mut().read_results.push_back(result);
    }

    fn push_write(&self, result: io::Result<()>) {
        self.0.borrow_mut().write_results.push_back(result);
    }

    fn fail_opens(&self, count: usize) {
        let mut state = self.0.borrow_mut();
        for _ in 0..count {
            state
                .open_results
                .push_back(Err(io::Error::from(io::ErrorKind::NotFound)));
        }
    }

    fn opens(&self) -> u32 {
        self.0.borrow().opens
    }

    fn reads(&self) -> u32 {
        self.0.borrow().reads
    }

    fn closes(&self) -> u32 {
        self.0.borrow().closes
    }

    fn written(&self) -> Vec<Frame> {
        self.0.borrow().written.clone()
    }
}

impl CanTransport for FakeTransport {
    fn open(&mut self) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.opens += 1;
        state.open_results.pop_front().unwrap_or(Ok(()))
    }

    fn read(&mut self) -> io::Result<Option<Frame>> {
        let mut state = self.0.borrow_mut();
        state.reads += 1;
        state.read_results.pop_front().unwrap_or(Ok(None))
    }

    fn write(&mut self, frame: &Frame) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        match state.write_results.pop_front().unwrap_or(Ok(())) {
            Ok(()) => {
                state.written.push(*frame);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn close(&mut self) -> io::Result<()> {
        self.0.borrow_mut().closes += 1;
        Ok(())
    }
}

fn status1() -> Frame {
    Frame::new(crate::can::ID_STATUS1, &[0; 8])
}

/// A clock the test advances by hand, in milliseconds.
fn fake_clock() -> (Rc<Cell<u64>>, impl Fn() -> u64 + 'static) {
    let now = Rc::new(Cell::new(0));
    let handle = now.clone();
    (now, move || handle.get())
}

fn accepted(transport: &FakeTransport) -> ReconnectingCanDevice<FakeTransport> {
    let (_, clock) = fake_clock();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);
    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some(), "the initial receive opens and reads");
    dev.note_frame_accepted();
    assert_eq!(dev.unavailable(), None);
    dev
}

#[test]
fn reconnect_on_any_transport_failure() {
    let (now, clock) = fake_clock();
    let transport = FakeTransport::new();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);
    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some());
    dev.note_frame_accepted();
    assert_eq!(dev.unavailable(), None);

    // A failed read is a transport failure: close, latch, schedule.
    transport.push_read(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    assert_eq!(dev.recv(), None);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    assert_eq!(transport.closes(), 1);
    assert_eq!(dev.retry_at_ms(), Some(500));
    assert_eq!(dev.link_sample(), None, "no sample while unavailable");

    // Nothing is reopened before the deadline.
    now.set(499);
    let opens = transport.opens();
    assert_eq!(dev.recv(), None);
    assert_eq!(transport.opens(), opens);

    // At the deadline it reopens; the latch survives until a frame is
    // accepted, so the reopened socket is not trusted on its own.
    now.set(500);
    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some());
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    dev.note_frame_accepted();
    assert_eq!(dev.unavailable(), None);

    // A failed write is the same class of event.
    transport.push_write(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    dev.send(&status1());
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    assert_eq!(transport.closes(), 2);
    assert_eq!(dev.retry_at_ms(), Some(1_000));
    assert!(transport.written().is_empty());
}

#[test]
fn failed_reopen_keeps_unavailable_and_reschedules() {
    let (now, clock) = fake_clock();
    let transport = FakeTransport::new();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);
    transport.push_read(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    assert_eq!(dev.recv(), None);
    assert_eq!(dev.retry_at_ms(), Some(500));

    now.set(500);
    transport.fail_opens(1);
    assert_eq!(dev.recv(), None);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    assert_eq!(dev.retry_at_ms(), Some(1_500));
    assert_eq!(dev.link_sample(), None, "a closed socket has no sample");
}

#[test]
fn retryable_errno_does_not_reconnect() {
    let transport = FakeTransport::new();
    let mut dev = accepted(&transport);
    let opens = transport.opens();

    transport.push_read(Err(io::Error::from(io::ErrorKind::WouldBlock)));
    transport.push_read(Err(io::Error::from(io::ErrorKind::Interrupted)));
    assert_eq!(dev.recv(), None);
    assert_eq!(dev.recv(), None);

    assert_eq!(dev.unavailable(), None);
    assert_eq!(transport.closes(), 0);
    assert_eq!(transport.opens(), opens);
    assert_eq!(dev.retry_at_ms(), None);
    // The empty-queue signal is consumed as a read, not a failure.
    assert_eq!(transport.reads(), 3);
}

#[test]
fn transient_tx_errors_do_not_reconnect() {
    let transport = FakeTransport::new();
    let mut dev = accepted(&transport);
    let opens = transport.opens();

    transport.push_write(Err(io::Error::from_raw_os_error(libc::ENOBUFS)));
    transport.push_write(Err(io::Error::from(io::ErrorKind::WouldBlock)));
    transport.push_write(Err(io::Error::from(io::ErrorKind::Interrupted)));
    dev.send(&status1());
    dev.send(&status1());
    dev.send(&status1());

    assert_eq!(dev.unavailable(), None);
    assert_eq!(transport.closes(), 0);
    assert_eq!(transport.opens(), opens);
    assert_eq!(dev.retry_at_ms(), None);
}

#[test]
fn backoff_doubles_and_caps() {
    let (now, clock) = fake_clock();
    let transport = FakeTransport::new();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);

    transport.push_read(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    assert_eq!(dev.recv(), None);
    assert_eq!(
        dev.retry_at_ms(),
        Some(500),
        "the first outage waits 500 ms"
    );

    // Each due attempt fails: the waits after it are 1000, 2000, 4000,
    // 8000 and then the 10 s cap.
    let mut waits = Vec::new();
    for _ in 0..6 {
        let at = dev.retry_at_ms().expect("a reopen is scheduled");
        now.set(at);
        transport.fail_opens(1);
        assert_eq!(dev.recv(), None);
        waits.push(dev.retry_at_ms().expect("still scheduled") - at);
    }
    assert_eq!(waits, vec![1_000, 2_000, 4_000, 8_000, 10_000, 10_000]);

    // A successful open resets the schedule.
    let at = dev.retry_at_ms().unwrap();
    now.set(at);
    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some());
    dev.note_frame_accepted();
    assert_eq!(dev.retry_at_ms(), None);

    transport.push_read(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    assert_eq!(dev.recv(), None);
    assert_eq!(dev.retry_at_ms(), Some(at + 500));
}

#[test]
fn one_reconnected_log_per_successful_open() {
    let (now, clock) = fake_clock();
    let transport = FakeTransport::new();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);
    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some());
    dev.note_frame_accepted();

    transport.push_read(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    assert_eq!(dev.recv(), None);
    now.set(500);
    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some());
    // Repeated polls of the open socket must not repeat the line.
    assert_eq!(dev.recv(), None);
    assert_eq!(dev.recv(), None);

    let logs = dev.drain_logs();
    let reconnected = logs
        .iter()
        .filter(|l| l.line.contains("reconnected"))
        .count();
    assert_eq!(reconnected, 1);
    assert_eq!(
        logs.iter().filter(|l| l.level == LinkLevel::Info).count(),
        2,
        "one connect and one reconnect line"
    );
}

#[test]
fn unavailable_is_clear_from_construction() {
    let transport = FakeTransport::new();
    let (_now, clock) = fake_clock();
    let dev = ReconnectingCanDevice::new(transport.clone(), clock);
    assert_eq!(dev.unavailable(), None, "no transport has failed yet");
    assert_eq!(
        transport.opens(),
        0,
        "construction must not touch the socket"
    );
}

/// A transport whose socket can never be opened, so the very first attempt
/// exercises the initial-open failure path.
struct DeadTransport;

impl CanTransport for DeadTransport {
    fn open(&mut self) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::NotFound))
    }
    fn read(&mut self) -> io::Result<Option<Frame>> {
        panic!("read on a socket that never opened");
    }
    fn write(&mut self, _frame: &Frame) -> io::Result<()> {
        panic!("write on a socket that never opened");
    }
    fn close(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn first_open_failure_latches_unavailable() {
    let (now, clock) = fake_clock();
    let mut dev = ReconnectingCanDevice::new(DeadTransport, clock);

    // The initial open fails: unlike a silent controller, a socket that
    // will not open is a failed transport and must be reported as one.
    assert_eq!(dev.recv(), None);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    assert_eq!(dev.retry_at_ms(), Some(500));

    // The retries keep failing; the latch stays set and TX stays blocked.
    now.set(500);
    dev.send(&status1());
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    assert_eq!(dev.link_sample(), None);
}

#[test]
fn send_before_any_frame_reaches_a_healthy_transport() {
    let transport = FakeTransport::new();
    let (_now, clock) = fake_clock();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);
    // A boot-silent controller: the watchdog's first probe must be able to
    // leave before any frame has been heard.
    dev.send(&status1());
    assert_eq!(transport.opens(), 1, "the first send opens the socket");
    assert_eq!(
        transport.written(),
        vec![status1()],
        "the probe reached the wire"
    );
    assert_eq!(dev.unavailable(), None);
}

#[test]
fn first_read_failure_latches_and_blocks_send_until_accepted() {
    let (now, clock) = fake_clock();
    let transport = FakeTransport::new();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);

    transport.push_read(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    assert_eq!(dev.recv(), None);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    dev.send(&status1());
    assert!(
        transport.written().is_empty(),
        "a failed read must block send"
    );

    // The deadline reopens the socket, but an open is not acceptance.
    now.set(500);
    dev.send(&status1());
    assert!(
        transport.written().is_empty(),
        "reopen alone must not authorise TX"
    );

    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some());
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    dev.note_frame_accepted();
    dev.send(&status1());
    assert_eq!(transport.written(), vec![status1()]);
    assert_eq!(dev.unavailable(), None);
}

#[test]
fn first_write_failure_latches_and_blocks_send_until_accepted() {
    let (now, clock) = fake_clock();
    let transport = FakeTransport::new();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);

    dev.send(&status1());
    assert_eq!(transport.written().len(), 1);
    transport.push_write(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    dev.send(&status1());
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    assert_eq!(transport.closes(), 1);

    dev.send(&status1());
    assert_eq!(
        transport.written().len(),
        1,
        "a failed write must block send"
    );
    now.set(500);
    dev.send(&status1());
    assert_eq!(transport.written().len(), 1, "a reopen is not acceptance");

    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some());
    dev.note_frame_accepted();
    dev.send(&status1());
    assert_eq!(transport.written().len(), 2);
    assert_eq!(dev.unavailable(), None);
}

#[test]
fn failed_reopen_keeps_send_blocked_until_a_frame_is_accepted() {
    let (now, clock) = fake_clock();
    let transport = FakeTransport::new();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);

    transport.push_read(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    assert_eq!(dev.recv(), None);
    assert_eq!(dev.retry_at_ms(), Some(500));

    // The due reopen fails: the latch survives and TX stays blocked.
    now.set(500);
    transport.fail_opens(1);
    dev.send(&status1());
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    assert!(transport.written().is_empty());

    // A later reopen succeeds; acceptance is still required.
    now.set(1_500);
    dev.send(&status1());
    assert!(
        transport.written().is_empty(),
        "reopen alone must not authorise TX"
    );
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));

    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some());
    dev.note_frame_accepted();
    dev.send(&status1());
    assert_eq!(transport.written(), vec![status1()]);
    assert_eq!(dev.unavailable(), None);
}

#[test]
fn send_is_a_noop_while_unavailable() {
    let (now, clock) = fake_clock();
    let transport = FakeTransport::new();
    let mut dev = ReconnectingCanDevice::new(transport.clone(), clock);
    transport.push_read(Ok(Some(status1())));
    assert!(dev.recv().is_some());
    dev.note_frame_accepted();
    dev.send(&status1());
    assert_eq!(transport.written().len(), 1);

    transport.push_write(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    dev.send(&status1());
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    // Still a no-op while the outage lasts, even after the deadline passes.
    now.set(1_000);
    dev.send(&status1());
    assert_eq!(transport.written().len(), 1);
}

/// Graceful shutdown on SIGTERM: the socket is closed, the reopen deadline is
/// dropped, and a late tick cannot revive it.
#[test]
fn shutdown_closes_the_socket_and_stays_closed() {
    let (now, _clock) = fake_clock();
    let transport = FakeTransport::new();
    let mut dev = accepted(&transport);
    let closes = transport.closes();
    let opens = transport.opens();

    dev.shutdown();
    assert_eq!(
        transport.closes(),
        closes + 1,
        "shutdown must close the socket"
    );
    assert_eq!(dev.retry_at_ms(), None, "no reopen may be scheduled");
    assert_eq!(
        dev.unavailable(),
        None,
        "a stopped device reports no outage"
    );

    now.set(1_000_000);
    assert_eq!(dev.recv(), None);
    dev.send(&status1());
    assert_eq!(
        transport.opens(),
        opens,
        "a stopped device must never reopen the CAN socket"
    );
    assert!(transport.written().is_empty());
}
