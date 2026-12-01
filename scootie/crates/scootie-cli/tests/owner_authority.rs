//! The CLI's unlock path is a plain local bus send, and that is the contract:
//! the guarantee that it acts with owner authority lives at the vehicle
//! consumer (`scootie-vehicle/src/service.rs::command`), not here. These tests
//! pin the CLI half — the bytes it enqueues and its exit behaviour — so the
//! consumer tests can rely on them.

use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};

use scootie_bus::{
    broker::{self, Broker},
    client::Client,
    settings::Schema,
    Origin,
};

struct Rig {
    _broker: Arc<Broker>,
    client: Client,
    dir: PathBuf,
}

impl Rig {
    fn new() -> Rig {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cli-owner-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&path).unwrap();
        let serving = Arc::clone(&broker);
        std::thread::spawn(move || {
            let _ = broker::serve(serving, listener);
        });
        let client = Client::connect(&path).unwrap();
        Rig {
            _broker: broker,
            client,
            dir,
        }
    }

    fn applet(&self, args: &[&str]) -> i32 {
        let mut argv = vec!["scootie-cli".to_string()];
        argv.push("--socket".into());
        argv.push(self.dir.join("bus.sock").display().to_string());
        argv.extend(args.iter().map(|a| a.to_string()));
        scootie_cli::applet_main(argv)
    }

    /// The next command on `queue` and its origin.
    fn recv(&mut self, queue: &str) -> (Origin, String) {
        let (origin, payload) = self
            .client
            .queue_receive_tagged(queue, 1)
            .expect("queue_receive")
            .expect("a command was queued");
        (origin, String::from_utf8(payload).expect("utf-8 verb"))
    }
}

/// `scootie-cli unlock` enqueues the bare verb, untagged — i.e. `Origin::Local`
/// — on the vehicle's state queue. The consumer, not the CLI, authorizes it.
#[test]
fn unlock_enqueues_the_untagged_verb() {
    let mut rig = Rig::new();
    assert_eq!(rig.applet(&["unlock"]), 0);
    assert_eq!(rig.recv("scooter:state"), (Origin::Local, "unlock".into()));
}

/// `queue send` enqueues the raw payload bytes exactly as typed, with no
/// origin tag prepended.
#[test]
fn queue_send_enqueues_the_exact_bytes() {
    let mut rig = Rig::new();
    assert_eq!(rig.applet(&["queue", "send", "scooter:state", "unlock"]), 0);
    assert_eq!(rig.recv("scooter:state"), (Origin::Local, "unlock".into()));

    assert_eq!(
        rig.applet(&["queue", "send", "scooter:seatbox", "open"]),
        0
    );
    assert_eq!(
        rig.recv("scooter:seatbox"),
        (Origin::Local, "open".into())
    );
}

/// A missing socket is a clean non-zero exit: nothing is queued and the caller's
/// process survives (the applet returns, it does not `exit`).
#[test]
fn a_missing_socket_exits_nonzero_without_queueing() {
    let dir = std::env::temp_dir().join(format!(
        "cli-owner-absent-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let code = scootie_cli::applet_main(vec![
        "scootie-cli".into(),
        "--socket".into(),
        dir.join("bus.sock").display().to_string(),
        "unlock".into(),
    ]);
    assert_eq!(code, 1, "a missing socket must exit non-zero");
    assert!(!dir.exists(), "the CLI must not create anything on failure");
}
