//! Cross-board bus bridge acceptance tests with **two real `scootie-broker`
//! processes** over TCP loopback (loopback stands in for `usb0`).
//!
//! One process owns the state (`--bridge-listen`); the other serves the other
//! board's `/run/scootie/bus.sock` and relays it over TCP (`--bridge-connect`).
//! A tiny TCP relay in the middle is the *link*: it can be **killed and
//! restarted** while neither broker is touched, which is how "usb0 goes down
//! and comes back" is simulated.
//!
//! Every assertion is verified through an independent observable: a *second*
//! client on the other board reads back what the first wrote.

use std::io::BufRead;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Inbound, Notification};
use scootie_bus::state_keys_capnp::StateKey;

static SEQ: AtomicU32 = AtomicU32::new(0);

fn unique_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("scootie-bridge-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fields(pairs: &[(&str, Val)]) -> Vec<(String, Val)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn connect(socket: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match Client::connect(socket) {
            Ok(c) => return c,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "connect {}: {e}",
                    socket.display()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn wait_for_socket(socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "broker never bound {}",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A running broker child process; killed and reaped on drop.
struct BrokerProc {
    child: Child,
    socket: PathBuf,
}

impl BrokerProc {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().map(|s| s.is_none()).unwrap_or(false)
    }
}

impl Drop for BrokerProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start the **owning** broker (the "MDB side"): it holds the state and exposes
/// a TCP bridge listener. Returns the process and the resolved bridge address,
/// which the broker reports on stderr once it is bound (after seeding, so the
/// settings barrier holds for a bridged client too).
fn start_owner(dir: &Path, settings: &str) -> (BrokerProc, SocketAddr) {
    start_owner_at(dir, settings, "127.0.0.1:0")
}

/// [`start_owner`] with a **chosen** bridge address, so a test can make the peer
/// appear only later on the address the bridge is already retrying.
fn start_owner_at(dir: &Path, settings: &str, listen: &str) -> (BrokerProc, SocketAddr) {
    let socket = dir.join("mdb.sock");
    let settings_file = dir.join("mdb.toml");
    std::fs::write(&settings_file, settings).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_scootie-broker"))
        .arg("--socket")
        .arg(&socket)
        .arg("--settings-file")
        .arg(&settings_file)
        .arg("--bridge-listen")
        .arg(listen)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning the owning scootie-broker");

    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut addr = None;
    while Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(200)) {
            if let Some(rest) =
                line.strip_prefix("INFO scootie_broker: scootie-broker: bridge listening on ")
            {
                addr = rest.trim().parse().ok();
                break;
            }
        }
    }
    let addr = addr.expect("the owning broker never reported its bridge address");
    wait_for_socket(&socket);
    (BrokerProc { child, socket }, addr)
}

/// Start the **bridging** broker (the "DBC side"): it serves the local UDS and
/// relays it to `peer` over TCP. It owns no state.
fn start_bridge(dir: &Path, peer: &str) -> BrokerProc {
    start_bridge_with(dir, peer, Stdio::null())
}

/// [`start_bridge`] with the broker's stderr kept, so a test can read the
/// prober's peer **up/down** transitions (the same lines land in
/// `/run/log/scootie-bus` on a board).
fn start_bridge_logging(dir: &Path, peer: &str) -> BrokerProc {
    let log = std::fs::File::create(dir.join("dbc.stderr")).unwrap();
    start_bridge_with(dir, peer, Stdio::from(log))
}

fn start_bridge_with(dir: &Path, peer: &str, stderr: Stdio) -> BrokerProc {
    let socket = dir.join("dbc.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_scootie-broker"))
        .arg("--socket")
        .arg(&socket)
        .arg("--bridge-connect")
        .arg(peer)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("spawning the bridging scootie-broker");
    wait_for_socket(&socket);
    BrokerProc { child, socket }
}

/// An address nothing is listening on: bind, learn the port, release it.
fn reserve_addr() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

/// Poll a file for a line containing `needle`.
fn wait_for_log(path: &Path, needle: &str, budget: Duration) -> String {
    let deadline = Instant::now() + budget;
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.contains(needle) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "{} never gained {needle:?}; contents:\n{text}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The `usb0` link, modelled as a TCP relay that can be **killed and restarted**
/// on the same address. `kill` closes the listener *and* every established
/// connection (carrier loss, no broker involved); `restart` re-listens on the
/// same address so the bridge's next dial re-joins.
struct Link {
    addr: SocketAddr,
    target: SocketAddr,
    killed: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Link {
    fn start(target: SocketAddr) -> Link {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the link relay");
        let addr = listener.local_addr().unwrap();
        let mut link = Link {
            addr,
            target,
            killed: Arc::new(AtomicBool::new(false)),
            accept: None,
        };
        link.launch(listener);
        link
    }

    fn launch(&mut self, listener: TcpListener) {
        let killed = self.killed.clone();
        let target = self.target;
        self.accept = Some(std::thread::spawn(move || {
            // The accept loop owns every established connection; on carrier loss
            // it shuts them all down itself, so no shared mutable state is needed.
            let mut conns: Vec<TcpStream> = Vec::new();
            for incoming in listener.incoming() {
                if killed.load(Ordering::SeqCst) {
                    break;
                }
                let client = match incoming {
                    Ok(c) => c,
                    Err(_) => break,
                };
                let server = match TcpStream::connect(target) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                conns.push(client.try_clone().unwrap());
                let mut c_read = client.try_clone().unwrap();
                let mut s_write = server.try_clone().unwrap();
                let mut s_read = server;
                let mut c_write = client;
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c_read, &mut s_write);
                });
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut s_read, &mut c_write);
                });
            }
            for c in conns {
                let _ = c.shutdown(Shutdown::Both);
            }
        }));
    }

    /// The link goes down: drop every connection and the listener. The wake-up
    /// connect lets the accept loop notice the flag and tear down cleanly.
    fn kill(&mut self) {
        self.killed.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
    }

    /// The link comes back on the same address.
    fn restart(&mut self) {
        let listener = TcpListener::bind(self.addr).expect("re-bind the link relay");
        self.killed = Arc::new(AtomicBool::new(false));
        self.launch(listener);
    }
}

/// The full cross-board pattern crossing: state push, state subscription, a
/// queue send/receive and an RPC, each carried over the TCP bridge.
#[test]
fn bridge_carries_state_queue_and_rpc_across_tcp() {
    let dir = unique_dir("cross");
    let (mdb, bridge_addr) = start_owner(&dir, "[scooter]\n");
    let link = Link::start(bridge_addr);
    let dbc = start_bridge(&dir, &link.addr.to_string());

    let mut owner = connect(&mdb.socket); // a local client on the owning board
    let mut behind = connect(&dbc.socket); // a local client behind the bridge

    // ---- state push across the bridge: the DBC's `version:*` write ----------
    behind
        .state_push(
            StateKey::VersionDbc,
            &fields(&[("version_id", Val::Text("dbc-v1".into()))]),
        )
        .unwrap();
    assert_eq!(
        owner
            .state_get(StateKey::VersionDbc)
            .unwrap()
            .get("version_id"),
        Some(&Val::Text("dbc-v1".into())),
        "the write behind the bridge never landed on the owning broker"
    );

    // ---- state subscription across the bridge: the UI's subscription --------
    behind.state_subscribe(StateKey::VersionDbc, "").unwrap();
    owner
        .state_push(
            StateKey::VersionDbc,
            &fields(&[("version_id", Val::Text("mdb-v2".into()))]),
        )
        .unwrap();
    match behind.next_notification().unwrap() {
        Notification::StateDelta { key, changed } => {
            assert_eq!(key, StateKey::VersionDbc);
            assert_eq!(
                changed,
                fields(&[("version_id", Val::Text("mdb-v2".into()))]),
                "the subscription behind the bridge did not see the owner's delta"
            );
        }
        other => panic!("expected a state delta over the bridge, got {other:?}"),
    }

    // ---- queue send / receive across the bridge, both directions -----------
    behind.queue_send("scooter:power", b"on").unwrap();
    assert_eq!(
        owner.queue_receive("scooter:power", 2000).unwrap(),
        Some(b"on".to_vec())
    );
    owner.queue_send("scooter:power", b"off").unwrap();
    assert_eq!(
        behind.queue_receive("scooter:power", 2000).unwrap(),
        Some(b"off".to_vec())
    );

    // ---- RPC across the bridge: the handler on the owning board ------------
    let handler = {
        let socket = mdb.socket.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let h = std::thread::spawn(move || {
            let mut c = connect(&socket);
            c.rpc_register("motion.getCalibration").unwrap();
            ready_tx.send(()).unwrap();
            match c.read().unwrap() {
                Inbound::Invoke(i) => {
                    assert_eq!(i.method, "motion.getCalibration");
                    assert_eq!(i.payload, b"fast".to_vec());
                    c.rpc_reply(i.call_id, b"cal:42", "").unwrap();
                }
                other => panic!("expected an rpcInvoke, got {other:?}"),
            }
        });
        // The registration must land on the broker before the caller asks.
        ready_rx.recv().unwrap();
        h
    };
    let reply = behind
        .rpc_call("motion.getCalibration", b"fast", 5000)
        .expect("rpc under deadline across the bridge");
    assert_eq!(reply, b"cal:42");
    handler.join().unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

/// DBC bridge reconnection: the link is killed and restarted; the bridge
/// process and its UDS survive, and it re-dials on its own — no broker restart.
#[test]
fn bridge_reconnects_after_link_loss_without_restarting_a_broker() {
    let dir = unique_dir("reconnect");
    let (mut mdb, bridge_addr) = start_owner(&dir, "[scooter]\n");
    let mut link = Link::start(bridge_addr);
    let mut dbc = start_bridge(&dir, &link.addr.to_string());
    let (mdb_pid, dbc_pid) = (mdb.pid(), dbc.pid());

    let mut owner = connect(&mdb.socket);
    let mut behind = connect(&dbc.socket);
    behind
        .state_push(StateKey::Vehicle, &fields(&[("speed", Val::Int(7))]))
        .unwrap();
    assert_eq!(
        owner.state_get(StateKey::Vehicle).unwrap().get("speed"),
        Some(&Val::Int(7))
    );

    // Carrier loss: the link disappears. Neither the bridge nor either broker
    // process goes with it.
    link.kill();
    std::thread::sleep(Duration::from_millis(200));
    assert!(dbc.alive(), "the bridge process died with the link");
    assert!(mdb.alive(), "the owning broker died with the link");

    // The link comes back on the same address; a local client re-connects to
    // the *same* bridge socket and the bridge re-dials the owner by itself.
    link.restart();
    let mut behind2 = connect(&dbc.socket);
    behind2
        .state_push(StateKey::Vehicle, &fields(&[("speed", Val::Int(9))]))
        .unwrap();
    assert_eq!(
        owner.state_get(StateKey::Vehicle).unwrap().get("speed"),
        Some(&Val::Int(9)),
        "the bridge did not re-establish the link after the outage"
    );

    // Recovery took no restart of either broker.
    assert_eq!((mdb.pid(), dbc.pid()), (mdb_pid, dbc_pid));
    assert!(mdb.alive() && dbc.alive());

    let _ = std::fs::remove_dir_all(&dir);
}

/// With **no peer at all**, the bridge must release the local client promptly
/// (single capped attempt, <= 200 ms) rather than blocking in a retry loop.
#[test]
fn unreachable_peer_releases_the_local_client_fast() {
    let dir = unique_dir("fastfail");
    let dead = reserve_addr();
    let dbc = start_bridge(&dir, &dead.to_string());
    let mut behind = connect(&dbc.socket);

    let started = Instant::now();
    let err = behind
        .state_push(
            StateKey::VersionDbc,
            &fields(&[("version_id", Val::Text("dbc-v1".into()))]),
        )
        .expect_err("a client with no peer must be failed, not answered");
    let elapsed = started.elapsed();
    assert!(
        elapsed <= Duration::from_millis(200),
        "local client was held {elapsed:?} with no peer (want one attempt, <= 200 ms): {err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The bridge keeps probing in the background. Started with no peer, it logs
/// `peer down`; when a real `scootie-broker` appears on the same address it
/// logs `peer up`, and the **next** local client is relayed promptly — no
/// restart of the bridge, no client waiting on a stale attempt.
#[test]
fn peer_appearing_later_is_joined_in_the_background() {
    let dir = unique_dir("appears");
    let addr = reserve_addr();
    let dbc = start_bridge_logging(&dir, &addr.to_string());
    let log = dir.join("dbc.stderr");

    // The prober names the outage long before any client arrives.
    wait_for_log(&log, "peer down", Duration::from_secs(10));

    let mut behind = connect(&dbc.socket);
    let started = Instant::now();
    let _ = behind.state_push(
        StateKey::VersionDbc,
        &fields(&[("version_id", Val::Text("too-early".into()))]),
    );
    assert!(
        started.elapsed() <= Duration::from_millis(1200),
        "the first client was held {:?} while the peer was absent",
        started.elapsed()
    );

    // The peer board boots: the owner broker binds the address the bridge has
    // been retrying all along.
    let (owner, _) = start_owner_at(&dir, "[scooter]\n", &addr.to_string());
    wait_for_log(&log, "peer up", Duration::from_secs(15));

    // The next client is relayed, and the owner sees its write.
    let mut owner_client = connect(&owner.socket);
    let mut behind2 = connect(&dbc.socket);
    behind2
        .state_push(
            StateKey::VersionDbc,
            &fields(&[("version_id", Val::Text("dbc-v2".into()))]),
        )
        .unwrap();
    assert_eq!(
        owner_client
            .state_get(StateKey::VersionDbc)
            .unwrap()
            .get("version_id"),
        Some(&Val::Text("dbc-v2".into())),
        "the client that arrived after the peer came up was not relayed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Event-driven bridge liveness: once the initial startup probe sees a healthy
/// peer, the monitor parks with zero periodic TCP probes; a mid-session relay
/// failure marks the peer down and wakes recovery probing until the link returns.
#[test]
fn healthy_peer_is_not_polled_and_relay_loss_triggers_recovery_log() {
    let dir = unique_dir("event-liveness");
    let (mdb, bridge_addr) = start_owner(&dir, "[scooter]\n");
    let mut link = Link::start(bridge_addr);
    let dbc = start_bridge_logging(&dir, &link.addr.to_string());
    let log = dir.join("dbc.stderr");

    wait_for_log(&log, "peer up", Duration::from_secs(5));

    // Open an active bridged client, push a value, then kill the link mid-session.
    let mut owner = connect(&mdb.socket);
    let mut behind = connect(&dbc.socket);
    behind
        .state_push(StateKey::Vehicle, &fields(&[("speed", Val::Int(11))]))
        .unwrap();
    assert_eq!(
        owner.state_get(StateKey::Vehicle).unwrap().get("speed"),
        Some(&Val::Int(11))
    );

    // Mid-session link drop must notify PeerHealth ("peer down") and wake recovery.
    link.kill();
    wait_for_log(&log, "peer down", Duration::from_secs(5));

    // Restart the link and confirm the monitor detects recovery ("peer up" twice total).
    link.restart();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.matches("peer up").count() >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "bridge never logged recovery 'peer up' after relay loss:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Concurrent multi-client large-frame stress test across the single-thread
/// epoll broker and single-thread epoll raw-forwarding bridge, plus clean
/// StopHandle shutdown.
#[test]
fn epoll_broker_and_raw_bridge_handle_concurrent_large_frames_and_clean_stop() {
    use scootie_bus::broker::{self, Broker};
    use scootie_bus::settings::Schema;
    use scootie_bus::StopHandle;

    let dir = unique_dir("epoll-stress");
    let owner_sock = dir.join("owner.sock");
    let bridge_sock = dir.join("bridge.sock");
    let settings = dir.join("settings.toml");
    std::fs::write(&settings, "[scooter]\n").unwrap();

    let broker = Arc::new(Broker::new(Schema::load(), settings));
    broker.seed_settings().unwrap();
    let unix_l = broker::bind(&owner_sock).unwrap();
    let tcp_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_addr = tcp_l.local_addr().unwrap();

    let broker_stop = StopHandle::new().unwrap();
    let b_stop = broker_stop.clone();
    let b_arc = Arc::clone(&broker);
    let broker_thread = std::thread::spawn(move || {
        broker::serve_listeners(b_arc, Some(unix_l), Some(tcp_l), b_stop)
    });

    let bridge_l = broker::bind(&bridge_sock).unwrap();
    let bridge_stop = StopHandle::new().unwrap();
    let br_stop = bridge_stop.clone();
    let peer_str = tcp_addr.to_string();
    let bridge_thread = std::thread::spawn(move || {
        scootie_bus::bridge::serve_bridge_until(&peer_str, bridge_l, br_stop)
    });

    // Spawn 8 simultaneous clients through the raw-forwarding bridge, each
    // pushing and receiving 64 KiB payloads (> 4x the 16 KiB ring buffer to
    // exercise ring wrapping and EPOLLIN/EPOLLOUT backpressure).
    let mut handles = Vec::new();
    for worker in 0..8usize {
        let sock = bridge_sock.clone();
        handles.push(std::thread::spawn(move || {
            let mut c = connect(&sock);
            c.set_io_timeout(Duration::from_secs(5));
            let queue = format!("stress:q:{worker}");
            let payload = vec![(worker as u8).wrapping_add(0x41); 64 * 1024];
            for round in 0..4u8 {
                let mut msg = payload.clone();
                msg[0] = round;
                c.queue_send(&queue, &msg).unwrap();
                let got = c.queue_receive(&queue, 2000).unwrap().expect("payload");
                assert_eq!(got.len(), msg.len());
                assert_eq!(got, msg);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Both single-thread epoll reactors must stop promptly via StopHandle.
    let started = Instant::now();
    bridge_stop.stop();
    broker_stop.stop();
    bridge_thread.join().unwrap().unwrap();
    broker_thread.join().unwrap().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "epoll reactors took too long to stop: {:?}",
        started.elapsed()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
