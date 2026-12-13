//! Serial HUP/errors reach the `ble` fault surface, writes are never
//! truncated, and oversized payloads never reach the wire.
//!
//! The service is not mocked: these tests run it against a real in-process
//! broker and a wire double (a pty or a scripted link), the same seam the
//! harness uses.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{self, Broker};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;

// ------------------------------------------------------------------ test bus

struct TestBus {
    dir: PathBuf,
    broker: Arc<Broker>,
    client: Client,
}

impl TestBus {
    fn new(tag: &str) -> TestBus {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scootie-bt-serial-faults-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&dir.join("bus.sock")).unwrap();
        let serving = broker.clone();
        std::thread::spawn(move || {
            let _ = broker::serve(serving, listener);
        });
        let client = Client::connect(&dir.join("bus.sock")).unwrap();
        TestBus {
            dir,
            broker,
            client,
        }
    }

    /// The active members of the `ble` fault set (`ble:fault`).
    fn ble_faults(&mut self) -> Vec<String> {
        self.client.set_all("ble:fault").unwrap()
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        // `Broker` has no shutdown; the socket is unlinked with the temp dir.
        let _ = &self.broker;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ------------------------------------------------------------------ wire doubles

/// A link whose reads fail, able to recover.
struct ScriptedLink {
    read_error: Option<String>,
}

impl NrfLink for ScriptedLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, _bytes: &[u8]) -> Result<(), LinkError> {
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        match self.read_error.take() {
            Some(e) => Err(LinkError(e)),
            None => Ok(None),
        }
    }
}

// ------------------------------------------------------------------ tests

/// A pump error must raise `ble`/1 in `advance_to` and be cleared once the
/// link reads again. This fails against the old `let _ = self.pump`.
#[test]
fn pump_error_reaches_the_fault_surface_in_advance_to() {
    let mut bus = TestBus::new("pump-error");
    let mut service = Service::new(Config::default());
    let mut link = ScriptedLink {
        read_error: Some("serial read error: EIO".to_string()),
    };

    service.advance_to(0, &mut bus.client, &mut link);
    assert_eq!(
        bus.ble_faults(),
        vec!["1".to_string()],
        "a pump error must raise ble/1"
    );

    // The link recovers; the next clean pump clears the fault.
    service.advance_to(20, &mut bus.client, &mut link);
    assert!(
        bus.ble_faults().is_empty(),
        "a recovered link must clear ble/1"
    );
}

// ------------------------------------------------------------------ pty HUP

struct Pty {
    master: libc::c_int,
    slave: libc::c_int,
}

impl Pty {
    fn open() -> Pty {
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(
            master >= 0,
            "posix_openpt: {}",
            std::io::Error::last_os_error()
        );
        assert_eq!(unsafe { libc::grantpt(master) }, 0);
        assert_eq!(unsafe { libc::unlockpt(master) }, 0);
        let name = unsafe { libc::ptsname(master) };
        assert!(!name.is_null(), "ptsname failed");
        let slave = unsafe { libc::open(name, libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK) };
        assert!(
            slave >= 0,
            "open pty slave: {}",
            std::io::Error::last_os_error()
        );
        Pty { master, slave }
    }

    /// Hang the pty up the way a disappearing UART peer does.
    fn hang_up(&mut self) {
        unsafe { libc::close(self.master) };
        self.master = -1;
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if self.master >= 0 {
            unsafe { libc::close(self.master) };
        }
        unsafe { libc::close(self.slave) };
    }
}

/// The production read path over the pty slave fd.
struct PtyLink {
    fd: libc::c_int,
}

impl NrfLink for PtyLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, _bytes: &[u8]) -> Result<(), LinkError> {
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        scootie_bluetooth::usock::read_nonblocking(self.fd).map_err(|e| LinkError(e.to_string()))
    }
}

/// A hung-up serial peer is a link failure, not an idle read, and the service
/// raises `ble`/1 through the production path. The pty HUP is the host-level
/// check for the hardware `ttymxc1` HUP path.
#[test]
fn hup_is_a_link_failure_and_raises_ble_serial_fault() {
    assert!(scootie_bluetooth::usock::poll_link_failure(libc::POLLHUP));
    assert!(scootie_bluetooth::usock::poll_link_failure(libc::POLLERR));
    assert!(scootie_bluetooth::usock::poll_link_failure(libc::POLLNVAL));
    assert!(!scootie_bluetooth::usock::poll_link_failure(libc::POLLIN));

    let mut pty = Pty::open();
    let mut link = PtyLink { fd: pty.slave };

    // No data and no HUP yet: an idle read, not an error.
    assert!(link.read().unwrap().is_none());

    pty.hang_up();
    let err = link.read().expect_err("HUP must be a link failure");
    assert!(err.0.contains("hung up"), "unexpected HUP error: {}", err.0);

    let mut bus = TestBus::new("hup");
    let mut service = Service::new(Config::default());
    service.advance_to(0, &mut bus.client, &mut link);
    assert_eq!(
        bus.ble_faults(),
        vec!["1".to_string()],
        "a hung-up serial port must raise ble/1"
    );
}

// ------------------------------------------------------------------ writes

/// A writer that accepts short writes and reports a pending buffer once.
struct ChoppyWriter {
    written: Vec<u8>,
    calls: usize,
    polls: usize,
}

impl scootie_bluetooth::usock::RawWriter for ChoppyWriter {
    fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.calls += 1;
        if self.calls.is_multiple_of(3) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "tx buffer full",
            ));
        }
        let n = bytes.len().min(2);
        self.written.extend_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn wait_writable(&mut self, _timeout_ms: i32) -> std::io::Result<bool> {
        self.polls += 1;
        // Pending once, then ready: the write must retry, not truncate.
        Ok(self.polls > 1)
    }
}

/// A POLLOUT timeout on the unwritten remainder is retried, never returned as
/// a "successful" partial frame.
#[test]
fn write_timeout_retries_the_remainder_instead_of_truncating() {
    let frame =
        scootie_bluetooth::usock::try_encode_frame(0x20, b"hello street").expect("frame fits");
    let mut writer = ChoppyWriter {
        written: Vec::new(),
        calls: 0,
        polls: 0,
    };
    scootie_bluetooth::usock::write_all_bounded(&mut writer, &frame)
        .expect("a retried short write must complete");
    assert_eq!(writer.written, frame, "the frame must not be truncated");
    assert!(writer.polls >= 2, "the pending poll must have been retried");
}

// ------------------------------------------------------------------ payload cap

/// More than the nRF's 1024-byte payload is rejected with a typed error before
/// a frame is built.
#[test]
fn oversized_payload_is_rejected_before_encoding() {
    use scootie_bluetooth::consts::MAX_PAYLOAD;
    use scootie_bluetooth::usock::PayloadTooLarge;

    let at_limit = vec![0u8; MAX_PAYLOAD];
    assert!(scootie_bluetooth::usock::try_encode_frame(0x20, &at_limit).is_ok());

    let over = vec![0u8; MAX_PAYLOAD + 1];
    let err = scootie_bluetooth::usock::try_encode_frame(0x20, &over)
        .expect_err("oversized payload must be rejected");
    assert_eq!(err, PayloadTooLarge(MAX_PAYLOAD + 1));
}

/// Bus notifications arriving after a telemetry peer disconnects must still be
/// drained on every pump/tick so the client never overflows its 1024-frame
/// backlog or falsely raises `ble/1`.
#[test]
fn idle_subscribed_bus_notifications_are_drained_without_backlog_overflow() {
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let mut bus = TestBus::new("notif-drain");
    let mut publisher = Client::connect(&bus.dir.join("bus.sock")).unwrap();
    let mut service = Service::new(Config::default());
    let mut link = ScriptedLink { read_error: None };

    // Simulate a previous BLE session having subscribed the shared bus client.
    bus.client.state_subscribe(StateKey::Vehicle, "").unwrap();

    // Push >1024 state deltas while no BLE phone is connected, pumping
    // periodically just like the production 500 ms idle loop.
    for batch in 0..12u64 {
        for i in 0..120u64 {
            publisher
                .state_push(
                    StateKey::Vehicle,
                    &[(
                        "speed".to_string(),
                        Val::Text(format!("{}", batch * 120 + i)),
                    )],
                )
                .unwrap();
        }
        service.advance_to((batch + 1) * 500, &mut bus.client, &mut link);
    }

    // Client must still be connected and healthy with zero ble/1 faults.
    bus.client
        .state_push(
            StateKey::CbBattery,
            &[("charge".to_string(), Val::Text("88".to_string()))],
        )
        .expect("bus client must not overflow notification backlog");
    assert!(
        bus.ble_faults().is_empty(),
        "idle notification traffic must never raise ble/1, got {:?}",
        bus.ble_faults()
    );
}
