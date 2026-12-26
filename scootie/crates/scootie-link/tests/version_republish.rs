//! Version republish: `manage` publishes `version:<board>` on
//! every bus session start when the key is absent, any required field
//! (`version_id`, `kernel_release`, `kernel_check`) is missing/empty, or any
//! fresh field differs from the stored key. A bus restart that loses the state
//! — or leaves a half-written or stale key — is therefore repaired by the
//! running link, not by the next boot.
//!
//! The broker is real (`scootie_bus::settings::Schema` + `broker::serve`); the
//! test fronts it with a small in-process relay so it can replace the broker —
//! as a bus restart does — on the same socket path the `manage` child uses.

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use scootie_bus::broker::{self, Broker};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "scootie-link-republish-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn stub(dir: &Path, name: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn start_broker(path: &Path, settings: PathBuf) {
    let broker = Arc::new(Broker::new(Schema::load(), settings));
    broker.seed_settings().expect("seed settings");
    let listener = broker::bind(path).expect("bind bus socket");
    std::thread::spawn(move || {
        let _ = broker::serve(broker, listener);
    });
}

/// A test-only relay in front of the brokers. Its target can be switched and
/// its live connections dropped, which is exactly what a bus restart looks
/// like to the child: EOF, then a new connection on the same socket path.
struct Relay {
    target: Arc<AtomicUsize>,
    restart: Arc<AtomicBool>,
    accepted: Arc<AtomicUsize>,
}

impl Relay {
    /// `targets` are the broker sockets a connection may be pointed at;
    /// [`Relay::aim`] selects one by index.
    fn start(path: &Path, targets: [PathBuf; 2]) -> Relay {
        let target = Arc::new(AtomicUsize::new(0));
        let restart = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(path).expect("bind relay socket");
        listener.set_nonblocking(true).expect("nonblocking relay");
        let (t, r, a) = (
            Arc::clone(&target),
            Arc::clone(&restart),
            Arc::clone(&accepted),
        );
        std::thread::spawn(move || {
            // This thread owns the accepted client ends, so dropping the live
            // connections on a restart needs no shared lock.
            let mut held: Vec<UnixStream> = Vec::new();
            loop {
                if r.swap(false, Ordering::SeqCst) {
                    for s in held.drain(..) {
                        let _ = s.shutdown(std::net::Shutdown::Both);
                    }
                }
                match listener.accept() {
                    Ok((client, _)) => {
                        a.fetch_add(1, Ordering::SeqCst);
                        held.push(client.try_clone().expect("clone client"));
                        let target = targets[t.load(Ordering::SeqCst)].clone();
                        let down = client.try_clone().expect("clone client");
                        std::thread::spawn(move || relay(client, down, target));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Relay {
            target,
            restart,
            accepted,
        }
    }

    fn aim(&self, index: usize) {
        self.target.store(index, Ordering::SeqCst);
    }

    /// Drop every live connection: the child sees the bus go away and starts a
    /// new session on the same socket path.
    fn reconnect(&self) {
        self.restart.store(true, Ordering::SeqCst);
    }

    fn accepts(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

/// Copy bytes both ways between one relayed client and one broker.
fn relay(client: UnixStream, down: UnixStream, target: PathBuf) {
    let Ok(broker) = UnixStream::connect(&target) else {
        return;
    };
    let (mut br, mut bw) = (broker.try_clone().expect("clone broker"), broker);
    let (mut cr, mut cw) = (client, down);
    let up = std::thread::spawn(move || {
        let _ = io::copy(&mut cr, &mut bw);
    });
    let _ = io::copy(&mut br, &mut cw);
    let _ = up.join();
}

fn wait_until(mut f: impl FnMut() -> bool, deadline: Duration) -> bool {
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    f()
}

/// The `version_id` the broker on `sock` currently holds, read over a fresh
/// connection (`None` = key absent/empty/unreadable).
fn version_id(sock: &Path) -> Option<String> {
    read_key(sock).get("version_id").cloned()
}

/// The whole `version:mdb` hash as text; missing/unreadable → empty.
fn read_key(sock: &Path) -> std::collections::HashMap<String, String> {
    let Ok(mut client) = Client::connect(sock) else {
        return Default::default();
    };
    let Ok(hash) = client.state_get(StateKey::VersionMdb) else {
        return Default::default();
    };
    hash.iter()
        .map(|(k, v)| {
            let text = match v {
                scootie_bus::broker::Val::Text(s) => s.clone(),
                other => format!("{other:?}"),
            };
            (k.clone(), text)
        })
        .collect()
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn manage_publishes_an_absent_key_and_repairs_an_empty_broker() {
    let dir = temp_dir("session");
    let tools = dir.join("tools");
    stub(&tools, "ip");
    stub(&tools, "pppd");

    let sysroot = dir.join("sysroot");
    std::fs::create_dir_all(sysroot.join("etc")).unwrap();
    let os_release = sysroot.join("etc/os-release");
    std::fs::write(&os_release, "ID=scootie\nVERSION_ID=\"2026.10\"\n").unwrap();
    // A matching module tree makes the published key complete: `kernel_check`
    // `ok` and an intentionally empty `kernel_check_detail`.
    std::fs::create_dir_all(sysroot.join("proc/sys/kernel")).unwrap();
    std::fs::write(sysroot.join("proc/sys/kernel/osrelease"), "6.6.1-scootie\n").unwrap();
    std::fs::create_dir_all(sysroot.join("lib/modules/6.6.1-scootie")).unwrap();

    let bus1 = dir.join("bus1.sock");
    let bus2 = dir.join("bus2.sock");
    start_broker(&bus1, dir.join("settings1.toml"));
    let service_sock = dir.join("bus.sock");
    let relay = Relay::start(&service_sock, [bus1.clone(), bus2.clone()]);

    let child = Command::new(env!("CARGO_BIN_EXE_scootie-link"))
        .args([
            "manage",
            "--role",
            "mdb",
            "--socket",
            service_sock.to_str().unwrap(),
            "--sysroot",
            sysroot.to_str().unwrap(),
            "--tools",
            tools.to_str().unwrap(),
            "--interval-ms",
            "100",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn scootie-link manage");
    let _running = KillOnDrop(child);

    // 1. An absent `version:mdb` is published at session start.
    assert!(
        wait_until(
            || version_id(&bus1).as_deref() == Some("2026.10"),
            Duration::from_secs(10)
        ),
        "version:mdb was never published on session start: {:?}",
        version_id(&bus1)
    );

    // 2. A complete key carrying an older release is refreshed: change the
    //    release and force a reconnect. The fresh map updates `version_id`
    //    while the rest of the key stays intact.
    std::fs::write(&os_release, "ID=scootie\nVERSION_ID=\"2026.10-next\"\n").unwrap();
    let before = relay.accepts();
    relay.reconnect();
    assert!(
        wait_until(|| relay.accepts() > before, Duration::from_secs(10)),
        "manage did not reconnect after the bus went away"
    );
    assert!(
        wait_until(
            || version_id(&bus1).as_deref() == Some("2026.10-next"),
            Duration::from_secs(10)
        ),
        "a stale version:mdb was not refreshed: {:?}",
        version_id(&bus1)
    );
    let populated = read_key(&bus1);
    // The refreshed key is complete: required fields present,
    // `kernel_check_detail` intentionally empty.
    assert_eq!(
        populated.get("kernel_release").map(String::as_str),
        Some("6.6.1-scootie")
    );
    assert_eq!(
        populated.get("kernel_check").map(String::as_str),
        Some("ok")
    );
    assert_eq!(
        populated.get("kernel_check_detail").map(String::as_str),
        Some("")
    );

    // 3. A broker replaced by an empty one on the same socket path: the next
    //    session republishes, now with the new release.
    start_broker(&bus2, dir.join("settings2.toml"));
    let before = relay.accepts();
    relay.aim(1);
    relay.reconnect();
    assert!(
        wait_until(|| relay.accepts() > before, Duration::from_secs(10)),
        "manage did not reconnect to the replaced broker"
    );
    assert!(
        wait_until(
            || version_id(&bus2).as_deref() == Some("2026.10-next"),
            Duration::from_secs(10)
        ),
        "the key did not reappear after the bus restart: {:?}",
        version_id(&bus2)
    );

    // 4. A half-written key — `version_id` alone — is incomplete, so the next
    //    session republishes and the kernel fields come back.
    let mut client = Client::connect(&bus2).expect("connect to the replaced broker");
    client
        .state_push(
            StateKey::VersionMdb,
            &[
                (
                    "kernel_release".to_string(),
                    scootie_bus::broker::Val::Text(String::new()),
                ),
                (
                    "kernel_check".to_string(),
                    scootie_bus::broker::Val::Text(String::new()),
                ),
            ],
        )
        .expect("blank the kernel fields");
    let partial = read_key(&bus2);
    assert_eq!(
        partial.get("version_id").map(String::as_str),
        Some("2026.10-next"),
        "the partial key lost its version_id"
    );
    assert_eq!(partial.get("kernel_release").map(String::as_str), Some(""));
    assert_eq!(partial.get("kernel_check").map(String::as_str), Some(""));

    let before = relay.accepts();
    relay.reconnect();
    assert!(
        wait_until(|| relay.accepts() > before, Duration::from_secs(10)),
        "manage did not reconnect for the partial-key repair"
    );
    assert!(
        wait_until(
            || {
                let key = read_key(&bus2);
                key.get("kernel_release").map(String::as_str) == Some("6.6.1-scootie")
                    && key.get("kernel_check").map(String::as_str) == Some("ok")
                    && key.get("kernel_check_detail").map(String::as_str) == Some("")
            },
            Duration::from_secs(10)
        ),
        "the half-written key was not repaired: {:?}",
        read_key(&bus2)
    );
}
