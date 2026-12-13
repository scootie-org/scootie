//! Navigation and saved locations routed through `scootie-vehicle` over a real
//! broker socket.

use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use scootie_bus::broker::{self, Broker};
use scootie_bus::client::{BusError, Client};
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::StopHandle;
use scootie_vehicle::nav::{self, DEST_CHANNEL, NAV_CHANNEL};

static SEQ: AtomicU32 = AtomicU32::new(0);

fn unique_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("scootie-nav-it-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Stack {
    socket: PathBuf,
    vehicle: Child,
    broker_stop: StopHandle,
    broker_thread: Option<JoinHandle<()>>,
}

impl Drop for Stack {
    fn drop(&mut self) {
        let _ = unsafe { libc::kill(self.vehicle.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if self.vehicle.try_wait().ok().flatten().is_some() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = self.vehicle.kill();
                let _ = self.vehicle.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.broker_stop.stop();
        if let Some(handle) = self.broker_thread.take() {
            let _ = handle.join();
        }
    }
}

fn start_stack(dir: &Path) -> Stack {
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    if !settings.exists() {
        std::fs::write(&settings, "").unwrap();
    }
    let broker = Arc::new(Broker::new(Schema::load(), settings));
    broker.seed_settings().unwrap();
    let listener = broker::bind(&socket).unwrap();
    let broker_stop = StopHandle::new().unwrap();
    let stop_srv = broker_stop.clone();
    let broker_thread = std::thread::spawn(move || {
        let _ = broker::serve_listeners(broker, Some(listener), None, stop_srv);
    });

    // Spawn `scootie-vehicle --socket <sock> --notify-ready` so startup
    // (UUID healing, empty Navigation projection, and RPC registration) has
    // completed before any test RPC fires.
    let mut fds = [-1; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let mut readiness = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let write_fd = writer.as_raw_fd();
    let mut command = Command::new(env!("CARGO_BIN_EXE_scootie-vehicle"));
    command
        .arg("--socket")
        .arg(&socket)
        .arg("--notify-ready")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(write_fd, 3) == -1 || libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut vehicle = command.spawn().expect("spawning scootie-vehicle");
    drop(writer);

    let mut pollfd = libc::pollfd {
        fd: readiness.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut pollfd, 1, 10_000) } <= 0 {
        let _ = vehicle.kill();
        panic!("scootie-vehicle never notified readiness");
    }
    let mut byte = [0u8; 1];
    readiness.read_exact(&mut byte).unwrap();
    assert_eq!(&byte, b"\n");

    Stack {
        socket,
        vehicle,
        broker_stop,
        broker_thread: Some(broker_thread),
    }
}

fn connect(socket: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(5);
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

fn rpc(
    client: &mut Client,
    channel: &str,
    name: &str,
    req: &str,
) -> Result<serde_json::Value, String> {
    let method = nav::method(channel, name);
    let payload = client
        .rpc_call(&method, req.as_bytes(), 5_000)
        .map_err(|e| e.to_string())?;
    serde_json::from_slice(&payload).map_err(|e| e.to_string())
}

fn call(client: &mut Client, channel: &str, name: &str, req: &str) -> serde_json::Value {
    rpc(client, channel, name, req).unwrap_or_else(|e| panic!("{channel} {name}: {e}"))
}

fn field(client: &mut Client, key: StateKey, name: &str) -> String {
    let hash = client.state_get(key).unwrap();
    hash.get(name)
        .map(|v| match v {
            scootie_bus::broker::Val::Text(s) => s.clone(),
            other => format!("{other:?}"),
        })
        .unwrap_or_default()
}

#[test]
fn single_destination_is_atomic_and_boot_local() {
    let dir = unique_dir("navigation");
    let stack = start_stack(&dir);
    let mut c = connect(&stack.socket);
    assert_eq!(field(&mut c, StateKey::Navigation, "destination"), "");
    call(
        &mut c,
        NAV_CHANNEL,
        "destination.set",
        r#"{"lat":52.5,"lon":13.4,"label":"Home"}"#,
    );
    assert_eq!(
        field(&mut c, StateKey::Navigation, "destination"),
        "52.500000,13.400000"
    );
    assert_eq!(field(&mut c, StateKey::Navigation, "address"), "Home");
    assert!(!field(&mut c, StateKey::Navigation, "timestamp").is_empty());
    for invalid in [
        r#"{"lat":91,"lon":13}"#,
        r#"{"lat":52}"#,
        r#"{"lon":13}"#,
        r#"{"lat":null,"lon":13}"#,
    ] {
        assert!(rpc(&mut c, NAV_CHANNEL, "destination.set", invalid).is_err());
        assert_eq!(
            field(&mut c, StateKey::Navigation, "destination"),
            "52.500000,13.400000"
        );
    }
    assert!(!c
        .state_get(StateKey::Navigation)
        .unwrap()
        .contains_key("plan"));
    assert!(rpc(&mut c, "settings:route-plan", "plan.append", "{}").is_err());
    call(&mut c, NAV_CHANNEL, "destination.clear", "{}");
    for key in [
        "destination",
        "latitude",
        "longitude",
        "address",
        "timestamp",
    ] {
        assert_eq!(field(&mut c, StateKey::Navigation, key), "");
    }
    call(
        &mut c,
        NAV_CHANNEL,
        "destination.set",
        r#"{"lat":52,"lon":13}"#,
    );
    drop(c);
    drop(stack);
    let restarted = start_stack(&dir);
    let mut c = connect(&restarted.socket);
    assert_eq!(field(&mut c, StateKey::Navigation, "destination"), "");
}

#[test]
fn every_destination_method_round_trips_over_the_socket() {
    let dir = unique_dir("destinations");
    let stack = start_stack(&dir);
    let mut c = connect(&stack.socket);

    let first = call(
        &mut c,
        DEST_CHANNEL,
        "destination.save",
        r#"{"latitude":52.5,"longitude":13.4,"label":"Home"}"#,
    );
    assert_eq!(first["id"], 0);
    let uuid = first["uuid"].as_str().unwrap().to_string();
    assert!(nav::valid_uuid(&uuid));
    assert_eq!(
        field(
            &mut c,
            StateKey::Settings,
            "dashboard.saved-locations.0.latitude"
        ),
        "52.5000000"
    );

    let second = call(
        &mut c,
        DEST_CHANNEL,
        "destination.save",
        r#"{"latitude":52.6,"longitude":13.5,"label":"Work"}"#,
    );
    assert_eq!(second["id"], 1);

    let touched = call(&mut c, DEST_CHANNEL, "destination.touch", r#"{"id":0}"#);
    assert_eq!(touched, serde_json::json!({}));
    assert!(!field(
        &mut c,
        StateKey::Settings,
        "dashboard.saved-locations.0.last-used-at"
    )
    .is_empty());
    assert_eq!(
        rpc(&mut c, DEST_CHANNEL, "destination.touch", r#"{"id":7}"#).unwrap_err(),
        "location 7 not found"
    );
    assert_eq!(
        rpc(
            &mut c,
            DEST_CHANNEL,
            "destination.save",
            r#"{"id":30,"latitude":1.0,"longitude":2.0}"#
        )
        .unwrap_err(),
        "location id 30 out of range"
    );
    // Out-of-range and missing coordinates must be rejected without mutating settings.
    for bad in [
        r#"{"latitude":91.0,"longitude":13.4}"#,
        r#"{"latitude":-91.0,"longitude":13.4}"#,
        r#"{"latitude":52.5,"longitude":181.0}"#,
        r#"{"label":"missing-coords"}"#,
    ] {
        assert!(
            rpc(&mut c, DEST_CHANNEL, "destination.save", bad).is_err(),
            "expected destination.save rejection for {bad}"
        );
    }

    // A record's shortcut token is pruned with the record.
    c.state_push(
        StateKey::Settings,
        &[(
            "dashboard.shortcut-menu.items".to_string(),
            scootie_bus::broker::Val::Text(format!(
                r#"["view","destination:{uuid}:home","theme"]"#
            )),
        )],
    )
    .unwrap();
    let deleted = call(&mut c, DEST_CHANNEL, "destination.delete", r#"{"id":0}"#);
    assert_eq!(deleted, serde_json::json!({}));
    let settings = c.state_get(StateKey::Settings).unwrap();
    assert!(settings
        .keys()
        .all(|k| !k.starts_with("dashboard.saved-locations.0.")));
    assert_eq!(
        field(&mut c, StateKey::Settings, "dashboard.shortcut-menu.items"),
        r#"["view","theme"]"#
    );

    // Saved locations persist to the settings TOML, including dynamic slots.
    drop(c);
    drop(stack);
    let toml = std::fs::read_to_string(dir.join("settings.toml")).unwrap();
    assert!(toml.contains("saved-locations"), "{toml}");
    let restarted = start_stack(&dir);
    let mut c = connect(&restarted.socket);
    assert_eq!(
        field(
            &mut c,
            StateKey::Settings,
            "dashboard.saved-locations.1.uuid"
        ),
        second["uuid"].as_str().unwrap()
    );
    // The provider's textual 7-decimal form survives the TOML round-trip.
    assert_eq!(
        field(
            &mut c,
            StateKey::Settings,
            "dashboard.saved-locations.1.latitude"
        ),
        "52.6000000"
    );
    assert_eq!(
        field(
            &mut c,
            StateKey::Settings,
            "dashboard.saved-locations.1.longitude"
        ),
        "13.5000000"
    );
}

#[test]
fn startup_heals_saved_location_uuids_without_pruning_shortcuts() {
    let dir = unique_dir("heal");
    let valid = "3fa85f64-5717-4562-b3fc-2c963f66afa6";
    let malformed = "not-a-uuid";
    let coordinate_less = "0d6c21f0-0000-4000-8000-000000000002";
    let stale = "0d6c21f0-0000-4000-8000-000000000001";
    std::fs::write(
        dir.join("settings.toml"),
        format!(
            r#"[dashboard.saved-locations.0]
latitude = 52.5
longitude = 13.4
label = "Missing"
created-at = "2020-01-01T00:00:00Z"

[dashboard.saved-locations.1]
latitude = 51.5
longitude = 14.4
uuid = "{malformed}"

[dashboard.saved-locations.2]
latitude = 50.5
longitude = 15.4
uuid = "{valid}"

[dashboard.saved-locations.3]
uuid = "{coordinate_less}"

[dashboard.shortcut-menu]
items = '["view","destination:{valid}:home","destination:{stale}:work","theme"]'
"#
        ),
    )
    .unwrap();

    let stack = start_stack(&dir);
    let mut c = connect(&stack.socket);

    let healed_missing = field(
        &mut c,
        StateKey::Settings,
        "dashboard.saved-locations.0.uuid",
    );
    assert!(nav::valid_uuid(&healed_missing), "{healed_missing}");
    assert_eq!(
        field(
            &mut c,
            StateKey::Settings,
            "dashboard.saved-locations.0.created-at"
        ),
        "2020-01-01T00:00:00Z"
    );
    assert_eq!(
        field(
            &mut c,
            StateKey::Settings,
            "dashboard.saved-locations.0.label"
        ),
        "Missing"
    );
    let healed_malformed = field(
        &mut c,
        StateKey::Settings,
        "dashboard.saved-locations.1.uuid",
    );
    assert!(nav::valid_uuid(&healed_malformed), "{healed_malformed}");
    assert_ne!(healed_malformed, malformed);
    // A valid UUID and a coordinate-less leftover are left alone.
    assert_eq!(
        field(
            &mut c,
            StateKey::Settings,
            "dashboard.saved-locations.2.uuid"
        ),
        valid
    );
    assert_eq!(
        field(
            &mut c,
            StateKey::Settings,
            "dashboard.saved-locations.3.uuid"
        ),
        coordinate_less
    );
    // Startup is heal-only: not even the orphaned token is pruned.
    let all_items =
        format!(r#"["view","destination:{valid}:home","destination:{stale}:work","theme"]"#);
    assert_eq!(
        field(&mut c, StateKey::Settings, "dashboard.shortcut-menu.items"),
        all_items
    );

    // `destination.delete` prunes exactly the deleted record's UUID.
    call(&mut c, DEST_CHANNEL, "destination.delete", r#"{"id":2}"#);
    assert_eq!(
        field(&mut c, StateKey::Settings, "dashboard.shortcut-menu.items"),
        format!(r#"["view","destination:{stale}:work","theme"]"#)
    );
    // A record with no matching token leaves the list untouched.
    call(&mut c, DEST_CHANNEL, "destination.delete", r#"{"id":0}"#);
    assert_eq!(
        field(&mut c, StateKey::Settings, "dashboard.shortcut-menu.items"),
        format!(r#"["view","destination:{stale}:work","theme"]"#)
    );

    // The assignment reaches TOML, and a second boot heals nothing new.
    drop(c);
    drop(stack);
    let restarted = start_stack(&dir);
    let mut c = connect(&restarted.socket);
    assert_eq!(
        field(
            &mut c,
            StateKey::Settings,
            "dashboard.saved-locations.1.uuid"
        ),
        healed_malformed
    );
    assert_eq!(
        field(&mut c, StateKey::Settings, "dashboard.shortcut-menu.items"),
        format!(r#"["view","destination:{stale}:work","theme"]"#)
    );
}

#[test]
fn save_rejects_when_all_thirty_slots_are_full() {
    let dir = unique_dir("full");
    let stack = start_stack(&dir);
    let mut c = connect(&stack.socket);
    for i in 0..30 {
        let saved = call(
            &mut c,
            DEST_CHANNEL,
            "destination.save",
            r#"{"latitude":52.5,"longitude":13.4}"#,
        );
        assert_eq!(saved["id"], i);
    }
    assert_eq!(
        rpc(
            &mut c,
            DEST_CHANNEL,
            "destination.save",
            r#"{"latitude":52.5,"longitude":13.4}"#
        )
        .unwrap_err(),
        "all saved-location slots are full"
    );
}

#[test]
fn malformed_requests_carry_the_prefixed_decode_text() {
    let dir = unique_dir("decode");
    let stack = start_stack(&dir);
    let mut c = connect(&stack.socket);
    for (channel, name) in [
        (NAV_CHANNEL, "destination.set"),
        (NAV_CHANNEL, "destination.clear"),
        (DEST_CHANNEL, "destination.save"),
        (DEST_CHANNEL, "destination.delete"),
    ] {
        let err = rpc(&mut c, channel, name, "{not json").unwrap_err();
        assert!(
            err.starts_with("decode request: "),
            "{channel} {name}: {err}"
        );
        // Never append serde's line/column suffix to the error text.
        assert!(!err.contains(" at line "), "{channel} {name}: {err}");
    }
}

#[test]
fn unknown_channel_methods_still_reach_the_routed_path() {
    let dir = unique_dir("unknown");
    let stack = start_stack(&dir);
    let mut c = connect(&stack.socket);
    // No connection registered this name: the broker's normal routing error.
    let err = c.rpc_call("plan.get", b"{}", 1_000).unwrap_err();
    assert_eq!(err, BusError::Broker("no handler for plan.get".into()));
}
