//! Command origin framing through a real broker: untagged commands stay
//! byte-identical on the wire, remote commands carry the documented tag, and
//! the local seal exists only for a client whose connect was accepted.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use scootie_bus::client::{BusError, Client};
use scootie_bus::Origin;

const SCOPE_RIDE: u16 = 0x0002;

struct Rig {
    dir: PathBuf,
    child: Option<Child>,
}

impl Rig {
    fn new() -> Self {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "bus-origin-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir, child: None }
    }

    fn path(&self) -> PathBuf {
        self.dir.join("bus.sock")
    }

    fn start(&mut self) {
        let _ = std::fs::remove_file(self.path());
        self.child = Some(
            Command::new(env!("CARGO_BIN_EXE_scootie-broker"))
                .args([
                    "--socket",
                    self.path().to_str().unwrap(),
                    "--settings-file",
                    self.dir.join("settings.toml").to_str().unwrap(),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            if Client::connect(&self.path()).is_ok() {
                break;
            }
            assert!(Instant::now() < limit, "broker did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn an_untagged_command_round_trips_as_local_with_unchanged_bytes() {
    let mut rig = Rig::new();
    rig.start();
    let mut sender = Client::connect(&rig.path()).unwrap();
    let mut reader = Client::connect(&rig.path()).unwrap();

    sender.queue_send("scooter:horn", b"on").unwrap();
    // The wire bytes are exactly what a plain `queue send` always wrote.
    assert_eq!(
        reader.queue_receive("scooter:horn", 5).unwrap(),
        Some(b"on".to_vec())
    );

    sender
        .queue_send_tagged("scooter:horn", Origin::Local, b"on")
        .unwrap();
    assert_eq!(
        reader.queue_receive("scooter:horn", 5).unwrap(),
        Some(b"on".to_vec())
    );
    sender
        .queue_send_tagged("scooter:horn", Origin::Local, b"on")
        .unwrap();
    assert_eq!(
        reader.queue_receive_tagged("scooter:horn", 5).unwrap(),
        Some((Origin::Local, b"on".to_vec()))
    );
}

#[test]
fn a_tagged_remote_command_round_trips_to_its_verb() {
    let mut rig = Rig::new();
    rig.start();
    let mut sender = Client::connect(&rig.path()).unwrap();
    let mut reader = Client::connect(&rig.path()).unwrap();

    sender
        .queue_send_tagged(
            "scooter:state",
            Origin::Remote {
                role: 2,
                scopes: SCOPE_RIDE,
            },
            b"unlock",
        )
        .unwrap();
    // `[tag][scopes: u16 LE][verb]` — guest is tag 2.
    assert_eq!(
        reader.queue_receive("scooter:state", 5).unwrap(),
        Some(vec![2, 0x02, 0x00, b'u', b'n', b'l', b'o', b'c', b'k'])
    );
    sender
        .queue_send_tagged(
            "scooter:state",
            Origin::Remote {
                role: 2,
                scopes: SCOPE_RIDE,
            },
            b"unlock",
        )
        .unwrap();
    assert_eq!(
        reader.queue_receive_tagged("scooter:state", 5).unwrap(),
        Some((
            Origin::Remote {
                role: 2,
                scopes: SCOPE_RIDE
            },
            b"unlock".to_vec()
        ))
    );
}

#[test]
fn a_printable_first_byte_is_never_a_tag() {
    let mut rig = Rig::new();
    rig.start();
    let mut sender = Client::connect(&rig.path()).unwrap();
    let mut reader = Client::connect(&rig.path()).unwrap();

    // 0x20 and above are command verbs, even with tag-looking bytes behind them.
    sender.queue_send("scooter:horn", b" on").unwrap();
    assert_eq!(
        reader.queue_receive_tagged("scooter:horn", 5).unwrap(),
        Some((Origin::Local, b" on".to_vec()))
    );
    sender
        .queue_send_tagged("scooter:horn", Origin::Local, b" 2 0")
        .unwrap();
    assert_eq!(
        reader.queue_receive_tagged("scooter:horn", 5).unwrap(),
        Some((Origin::Local, b" 2 0".to_vec()))
    );
}

#[test]
fn a_truncated_tag_is_read_as_local_with_untouched_bytes() {
    let mut rig = Rig::new();
    rig.start();
    let mut sender = Client::connect(&rig.path()).unwrap();
    let mut reader = Client::connect(&rig.path()).unwrap();

    // Two bytes cannot hold the `[tag][scopes][verb]` header, so no tag is
    // claimed and the payload comes back verbatim.
    sender.queue_send("scooter:horn", &[0x01, 0x2a]).unwrap();
    assert_eq!(
        reader.queue_receive_tagged("scooter:horn", 5).unwrap(),
        Some((Origin::Local, vec![0x01, 0x2a]))
    );
    // Header with no verb is equally not a command.
    sender
        .queue_send("scooter:horn", &[0x03, 0x00, 0x00])
        .unwrap();
    assert_eq!(
        reader.queue_receive_tagged("scooter:horn", 5).unwrap(),
        Some((Origin::Local, vec![0x03, 0x00, 0x00]))
    );
}

#[test]
fn a_remote_tag_that_cannot_be_decoded_is_not_emitted() {
    let mut rig = Rig::new();
    rig.start();
    let mut sender = Client::connect(&rig.path()).unwrap();

    // Role 0 and role 4 have no on-wire tag; an empty verb could never decode.
    assert!(matches!(
        sender.queue_send_tagged(
            "scooter:state",
            Origin::Remote { role: 0, scopes: 0 },
            b"unlock"
        ),
        Err(BusError::Protocol(_))
    ));
    assert!(matches!(
        sender.queue_send_tagged(
            "scooter:state",
            Origin::Remote { role: 4, scopes: 0 },
            b"unlock"
        ),
        Err(BusError::Protocol(_))
    ));
    assert!(matches!(
        sender.queue_send_tagged("scooter:state", Origin::Remote { role: 1, scopes: 0 }, b""),
        Err(BusError::Protocol(_))
    ));
}

#[test]
fn queue_try_receive_tagged_returns_none_immediately_when_empty() {
    let mut rig = Rig::new();
    rig.start();
    let mut sender = Client::connect(&rig.path()).unwrap();
    let mut reader = Client::connect(&rig.path()).unwrap();

    let started = Instant::now();
    assert_eq!(
        reader.queue_try_receive_tagged("scooter:horn").unwrap(),
        None
    );
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "queue_try_receive_tagged blocked for {:?}",
        started.elapsed()
    );

    sender
        .queue_send_tagged(
            "scooter:horn",
            Origin::Remote {
                role: 2,
                scopes: SCOPE_RIDE,
            },
            b"beep",
        )
        .unwrap();
    assert_eq!(
        reader.queue_try_receive_tagged("scooter:horn").unwrap(),
        Some((
            Origin::Remote {
                role: 2,
                scopes: SCOPE_RIDE
            },
            b"beep".to_vec()
        ))
    );
    assert_eq!(
        reader.queue_try_receive_tagged("scooter:horn").unwrap(),
        None
    );
}
