//! Cross-board bus bridge scenarios (`bridge-relay` and `bridge-reconnect`).
//!
//! The bridge lives in `scootie-bus` using the same wire envelope over TCP.
//! These two scenarios exercise **two real `scootie-broker` processes bridged
//! over TCP loopback** (loopback stands in for `usb0`).
//!
//! The **owning** board runs `--bridge-listen` (its broker holds the state);
//! the other board runs `--bridge-connect`, serving its `/run/scootie/bus.sock`
//! and relaying every local client over TCP to the owning broker. Local callers
//! use UDS only. A tiny TCP relay in the middle simulates the link; killing and
//! restarting it simulates `usb0` going down and coming back.
//!
//! Assertions use independent observables: a second client on the other board
//! reads back what the first wrote, and expected values are checked as literals
//! (`version:*`, the queue name, the calibration reply) rather than importing
//! the broker's own constants.

use std::io::BufRead;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Inbound, Notification};
use scootie_bus::state_keys_capnp::StateKey;

use crate::broker_proc::broker_binary;
use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

fn fields(pairs: &[(&str, Val)]) -> Vec<(String, Val)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn connect(socket: &Path) -> Result<Client, Fail> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match Client::connect(socket) {
            Ok(c) => return Ok(c),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(Fail::new(format!(
                        "connecting to {}: {e}",
                        socket.display()
                    )));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// A spawned process, reaped on drop so a failed scenario leaks nothing.
struct Proc {
    child: Child,
    socket: PathBuf,
}

impl Proc {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().map(|s| s.is_none()).unwrap_or(false)
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for_socket(socket: &Path) -> Result<(), Fail> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        if Instant::now() >= deadline {
            return Err(Fail::new(format!(
                "scootie-broker never bound {}",
                socket.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Start the **owning** broker with a TCP bridge listener; the address it binds
/// (reported on stderr, after seeding) is where the peer's bridge will dial.
fn spawn_owner(dir: &Path, settings: &str) -> Result<(Proc, SocketAddr), Fail> {
    let bin = broker_binary(None).map_err(Fail::new)?;
    let socket = dir.join("mdb.sock");
    let settings_file = dir.join("mdb.toml");
    std::fs::write(&settings_file, settings).map_err(|e| Fail::new(e.to_string()))?;
    let mut child = Command::new(bin)
        .arg("--socket")
        .arg(&socket)
        .arg("--settings-file")
        .arg(&settings_file)
        .arg("--bridge-listen")
        .arg("127.0.0.1:0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Fail::new(format!("spawning the owning scootie-broker: {e}")))?;

    let stderr = child.stderr.take().expect("piped stderr");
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
    let addr = addr.ok_or_else(|| {
        Fail::new("the owning broker never reported its bridge address (see broker stderr)")
    })?;
    wait_for_socket(&socket)?;
    Ok((Proc { child, socket }, addr))
}

/// Start the **bridging** broker: serves the local UDS, relays to `peer` over
/// TCP, owns no state.
fn spawn_bridge(dir: &Path, peer: &str) -> Result<Proc, Fail> {
    let bin = broker_binary(None).map_err(Fail::new)?;
    let socket = dir.join("dbc.sock");
    let child = Command::new(bin)
        .arg("--socket")
        .arg(&socket)
        .arg("--bridge-connect")
        .arg(peer)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| Fail::new(format!("spawning the bridging scootie-broker: {e}")))?;
    wait_for_socket(&socket)?;
    Ok(Proc { child, socket })
}

/// The `usb0` link as a TCP relay that can be killed and restarted on the same
/// address. The accept loop owns every established connection and tears them all
/// down on carrier loss, so no shared mutable state is needed.
struct Link {
    addr: SocketAddr,
    target: SocketAddr,
    killed: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Link {
    fn start(target: SocketAddr) -> Result<Link, Fail> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| Fail::new(format!("binding the link relay: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| Fail::new(e.to_string()))?;
        let mut link = Link {
            addr,
            target,
            killed: Arc::new(AtomicBool::new(false)),
            accept: None,
        };
        link.launch(listener);
        Ok(link)
    }

    fn launch(&mut self, listener: TcpListener) {
        let killed = self.killed.clone();
        let target = self.target;
        self.accept = Some(std::thread::spawn(move || {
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
                conns.push(client.try_clone().expect("clone the client stream"));
                let mut c_read = client.try_clone().expect("clone");
                let mut s_write = server.try_clone().expect("clone");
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

    fn kill(&mut self) -> Result<(), Fail> {
        self.killed.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr); // wake the accept loop
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
        Ok(())
    }

    fn restart(&mut self) -> Result<(), Fail> {
        let listener = TcpListener::bind(self.addr)
            .map_err(|e| Fail::new(format!("re-binding the link relay on {}: {e}", self.addr)))?;
        self.killed = Arc::new(AtomicBool::new(false));
        self.launch(listener);
        Ok(())
    }
}

/// State push/subscribe, queue send/receive, and RPC all cross the TCP bridge
/// between two real broker processes.
fn bridge_relay(ctx: &mut Ctx) -> Result<(), Fail> {
    let dir = ctx.dir.clone();
    let (mdb, bridge_addr) = spawn_owner(&dir, "")?;
    let link = Link::start(bridge_addr)?;
    let dbc = spawn_bridge(&dir, &link.addr.to_string())?;

    let mut owner = connect(&mdb.socket)?; // local client on the owning board
    let mut behind = connect(&dbc.socket)?; // local client behind the bridge

    // state push across the bridge: the DBC's `version:*` write
    ctx.step("the DBC's version:* write crosses the bridge to the owning broker");
    behind
        .state_push(
            StateKey::VersionDbc,
            &fields(&[("version_id", Val::Text("dbc-v1".into()))]),
        )
        .map_err(|e| Fail::new(format!("push behind the bridge: {e}")))?;
    let seen = owner
        .state_get(StateKey::VersionDbc)
        .map_err(|e| Fail::new(format!("owner state_get: {e}")))?;
    check!(
        seen.get("version_id") == Some(&Val::Text("dbc-v1".into())),
        "the write behind the bridge never landed on the owning broker: {seen:?}"
    );
    ctx.observe_state("version:dbc", "version_id", "dbc-v1");

    // state subscription across the bridge: the UI's subscription
    ctx.step("a subscription behind the bridge sees the owner's delta");
    behind
        .state_subscribe(StateKey::VersionDbc, "")
        .map_err(|e| Fail::new(format!("subscribe behind the bridge: {e}")))?;
    owner
        .state_push(
            StateKey::VersionDbc,
            &fields(&[("version_id", Val::Text("mdb-v2".into()))]),
        )
        .map_err(|e| Fail::new(format!("owner push: {e}")))?;
    match behind
        .next_notification()
        .map_err(|e| Fail::new(format!("awaiting the bridged delta: {e}")))?
    {
        Notification::StateDelta { key, changed } => {
            check!(
                key == StateKey::VersionDbc
                    && changed == fields(&[("version_id", Val::Text("mdb-v2".into()))]),
                "the subscription behind the bridge did not see the owner's delta: {key:?} {changed:?}"
            );
        }
        other => {
            return Err(Fail::new(format!(
                "expected a state delta over the bridge, got {other:?}"
            )))
        }
    }
    ctx.observe_state("version:dbc", "version_id", "mdb-v2");

    // queue send / receive across the bridge, both directions
    ctx.step("a queue send/receive crosses the bridge in both directions");
    behind
        .queue_send("scooter:power", b"on")
        .map_err(|e| Fail::new(format!("queue send behind: {e}")))?;
    check!(
        owner
            .queue_receive("scooter:power", 2000)
            .map_err(|e| Fail::new(format!("owner queue receive: {e}")))?
            == Some(b"on".to_vec()),
        "the queue item sent behind the bridge never reached the owner"
    );
    owner
        .queue_send("scooter:power", b"off")
        .map_err(|e| Fail::new(format!("owner queue send: {e}")))?;
    check!(
        behind
            .queue_receive("scooter:power", 2000)
            .map_err(|e| Fail::new(format!("queue receive behind: {e}")))?
            == Some(b"off".to_vec()),
        "the queue item sent by the owner never reached behind the bridge"
    );
    ctx.observe_state("queue", "scooter:power", "on/off crossed both ways");

    // RPC across the bridge: the handler runs on the owning board
    ctx.step("an RPC call behind the bridge is answered by a handler on the owner");
    let handler = {
        let socket = mdb.socket.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let h = std::thread::spawn(move || -> Result<(), String> {
            let mut c = Client::connect(&socket).map_err(|e| e.to_string())?;
            c.rpc_register("motion.getCalibration")
                .map_err(|e| e.to_string())?;
            ready_tx.send(()).map_err(|e| e.to_string())?;
            match c.read().map_err(|e| e.to_string())? {
                Inbound::Invoke(i) => {
                    c.rpc_reply(i.call_id, b"cal:42", "")
                        .map_err(|e| e.to_string())?;
                }
                other => return Err(format!("expected an rpcInvoke, got {other:?}")),
            }
            Ok(())
        });
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|e| Fail::new(format!("rpc handler never registered: {e}")))?;
        h
    };
    let reply = behind
        .rpc_call("motion.getCalibration", b"fast", 5000)
        .map_err(|e| Fail::new(format!("rpc across the bridge: {e}")))?;
    check!(
        reply == b"cal:42",
        "the RPC reply did not cross the bridge intact: {reply:?}"
    );
    handler
        .join()
        .map_err(|_| Fail::new("the rpc handler thread panicked"))?
        .map_err(Fail::new)?;
    ctx.observe_state("rpc", "motion.getCalibration", "cal:42");

    Ok(())
}

/// DBC bridge reconnection: the link is killed and restarted; the bridge
/// re-dials on its own and neither broker restarts.
fn bridge_reconnect(ctx: &mut Ctx) -> Result<(), Fail> {
    let dir = ctx.dir.clone();
    let (mut mdb, bridge_addr) = spawn_owner(&dir, "")?;
    let mut link = Link::start(bridge_addr)?;
    let mut dbc = spawn_bridge(&dir, &link.addr.to_string())?;
    let (mdb_pid, dbc_pid) = (mdb.pid(), dbc.pid());

    let mut owner = connect(&mdb.socket)?;
    let mut behind = connect(&dbc.socket)?;
    behind
        .state_push(StateKey::Vehicle, &fields(&[("speed", Val::Int(7))]))
        .map_err(|e| Fail::new(format!("pre-outage push: {e}")))?;
    check!(
        owner
            .state_get(StateKey::Vehicle)
            .map_err(|e| Fail::new(format!("owner state_get: {e}")))?
            .get("speed")
            == Some(&Val::Int(7)),
        "the pre-outage value never reached the owner"
    );

    ctx.step("the usb0 link is killed; neither broker process goes with it");
    link.kill()?;
    std::thread::sleep(Duration::from_millis(200));
    check!(dbc.alive(), "the bridge process died with the link");
    check!(mdb.alive(), "the owning broker died with the link");

    ctx.step("the link returns; the bridge re-dials on its own and local service resumes");
    link.restart()?;
    let mut behind2 = connect(&dbc.socket)?;
    behind2
        .state_push(StateKey::Vehicle, &fields(&[("speed", Val::Int(9))]))
        .map_err(|e| Fail::new(format!("post-outage push: {e}")))?;
    check!(
        owner
            .state_get(StateKey::Vehicle)
            .map_err(|e| Fail::new(format!("owner state_get: {e}")))?
            .get("speed")
            == Some(&Val::Int(9)),
        "the bridge did not re-establish the link after the outage"
    );
    check!(
        (mdb.pid(), dbc.pid()) == (mdb_pid, dbc_pid) && mdb.alive() && dbc.alive(),
        "recovery restarted a broker (pids changed), which bridge reconnection forbids"
    );
    ctx.observe_state(
        "link",
        "bridge",
        "killed + restarted; re-dialled, brokers untouched",
    );

    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "bridge-relay",
        title: "cross-board bridge: state push/subscribe, a queue send/receive and an RPC cross TCP between two real brokers",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: bridge_relay,
    },
    Scenario {
        id: "bridge-reconnect",
        title: "cross-board bridge reconnect: the link is killed and restarted, the bridge re-dials, neither broker restarts",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: bridge_reconnect,
    },
];
