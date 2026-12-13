//! Integration: nRF52 DFU auto-update, forced/file-triggered flashing,
//! firmware version compatibility gating, fatal parking, and bootloader
//! bootstrap recovery running through the real [`Service`] over one wire
//! double and a real in-process broker.
//!
//! No service module is mocked: USOCK frames are encoded as the nRF relays
//! them and replies are decoded from the service's own writes. Firmware roots
//! are temp directories; flashing uses a scripted process runner (the tool
//! itself is hardware-gated).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use scootie_bluetooth::consts::*;
use scootie_bluetooth::firmware_update::{ProcessCommand, RunOutcome, Runner};
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::usock::{self, Decoder};
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{self, Broker};
use scootie_bus::client::{Client, Notification};
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

// ------------------------------------------------------------------ fixtures

fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    // The bus socket shares the 108-byte Unix path limit, and
    // CARGO_TARGET_TMPDIR grows with the target dir. Hash the tag into a short
    // name under TMPDIR so the fixture fits regardless of target-path length.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in tag.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    let dir = std::env::temp_dir().join(format!(
        "sbw-{hash:016x}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TestBus {
    dir: PathBuf,
    client: Client,
}

impl TestBus {
    fn new(tag: &str) -> TestBus {
        let dir = temp_dir(tag);
        let socket = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(broker, listener);
        });
        TestBus {
            client: Client::connect(&socket).unwrap(),
            dir,
        }
    }

    fn faults(&mut self) -> Vec<String> {
        self.client.set_all("ble:fault").unwrap()
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[derive(Default)]
struct WireLink {
    frames: Vec<(u8, Vec<u8>)>,
    rx: VecDeque<Vec<u8>>,
}

impl NrfLink for WireLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        let mut decoder = Decoder::new();
        let mut frames = Vec::new();
        decoder.push(bytes, &mut frames);
        for frame in frames {
            self.frames.push((frame.id, frame.payload));
        }
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(self.rx.pop_front())
    }
    fn reopen_at_baud(&mut self, _baud: u32) -> Result<(), LinkError> {
        Ok(())
    }
    fn pace(&mut self, _ms: u64) {}
}

impl WireLink {
    fn feed(&mut self, id: u8, payload: &[u8]) {
        self.rx.push_back(usock::encode_frame(id, payload).unwrap());
    }

    fn of(&self, id: u8) -> Vec<Vec<u8>> {
        self.frames
            .iter()
            .filter(|(f, _)| *f == id)
            .map(|(_, p)| p.clone())
            .collect()
    }
}

/// Drive the manager through a complete 115200 -> 1 Mbaud upshift so the
/// keepalive (and therefore the fallback path) exists.
fn complete_upshift(svc: &mut Service, link: &mut WireLink, now_ms: u64) {
    {
        let lm = svc.link_manager_mut();
        lm.on_link_message(
            now_ms + 10,
            T_LINK + S_LINK_CAPS,
            &scootie_bluetooth::cbor::Value::U64(LINK_CAP_BAUD_1M as u64),
            link,
        );
        lm.on_link_message(
            now_ms + 20,
            T_LINK + S_LINK_BAUD_SET,
            &scootie_bluetooth::cbor::Value::U64(LINK_BAUD_FAST as u64),
            link,
        );
    }
    let nonce = link
        .of(T_LINK as u8)
        .into_iter()
        .rev()
        .find_map(|payload| {
            let entries = scootie_bluetooth::cbor::decode(&payload).ok()?;
            entries.into_iter().find_map(|e| {
                (e.msg_type == T_LINK && e.subtype == T_LINK + S_LINK_PING)
                    .then(|| e.value.as_u64())
                    .flatten()
            })
        })
        .expect("a PING follows the upshift");
    svc.link_manager_mut().on_link_message(
        now_ms + 30,
        T_LINK + S_LINK_PING,
        &scootie_bluetooth::cbor::Value::U64(nonce),
        link,
    );
}

// ------------------------------------------------------------------ firmware

#[derive(Default)]
struct RecordingRunner {
    calls: Rc<RefCell<Vec<ProcessCommand>>>,
    outcomes: Rc<RefCell<VecDeque<RunOutcome>>>,
}

impl RecordingRunner {
    fn calls(&self) -> usize {
        self.calls.borrow().len()
    }
}

impl Runner for RecordingRunner {
    fn run(&mut self, command: &ProcessCommand, _timeout_ms: u64) -> RunOutcome {
        self.calls.borrow_mut().push(command.clone());
        self.outcomes
            .borrow_mut()
            .pop_front()
            .unwrap_or(RunOutcome::Success {
                output: String::new(),
            })
    }
}

fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut count = 0u16;
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
        count += 1;
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            return out;
        }
    }
}

fn len_field(field: u32, body: &[u8]) -> Vec<u8> {
    let mut out = varint(((field as u64) << 3) | 2);
    out.extend_from_slice(&varint(body.len() as u64));
    out.extend_from_slice(body);
    out
}

fn var_field(field: u32, v: u64) -> Vec<u8> {
    let mut out = varint((field as u64) << 3);
    out.extend_from_slice(&varint(v));
    out
}

fn init_packet(fw_version: u64, fw_type: u64) -> Vec<u8> {
    let mut init = var_field(1, fw_version);
    init.extend_from_slice(&var_field(2, 52));
    init.extend_from_slice(&var_field(4, fw_type));
    let mut command = var_field(1, 1);
    command.extend_from_slice(&len_field(2, &init));
    let mut signed = len_field(1, &command);
    signed.extend_from_slice(&len_field(3, &[0xAA; 64]));
    len_field(2, &signed)
}

fn write_pair(dir: &Path, version: &str, bl: u32, app: u32) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join(format!("nrf-fw-bl-{version}.zip")),
        stored_zip(&[("sd_bl.dat", &init_packet(bl as u64, 3))]),
    )
    .unwrap();
    fs::write(
        dir.join(format!("nrf-fw-app-{version}.zip")),
        stored_zip(&[("app.dat", &init_packet(app as u64, 0))]),
    )
    .unwrap();
}

fn firmware_service(tag: &str) -> (TestBus, Service, WireLink, RecordingRunner, PathBuf) {
    let bus = TestBus::new(tag);
    let dir = temp_dir(&format!("{tag}-fw"));
    write_pair(&dir.join("nrf-fw"), "v2.1.0", 4, 2);
    let mut svc = Service::new(Config {
        firmware_dir: dir.join("nrf-fw"),
        staging_dir: dir.join("ota"),
        log_bundles_dir: dir.join("logs"),
        ble_inbox_dir: dir.join("inbox"),
        ..Config::default()
    });
    let runner = RecordingRunner::default();
    svc.set_firmware_runner(Box::new(RecordingRunner {
        calls: runner.calls.clone(),
        outcomes: runner.outcomes.clone(),
    }));
    svc.set_virtual_firmware_sleeps();
    (bus, svc, WireLink::default(), runner, dir)
}

#[test]
fn version_check_plans_and_the_tick_runs_the_updater() {
    let (mut bus, mut svc, mut link, runner, _dir) = firmware_service("dispatch");
    svc.start(0, &mut bus.client, &mut link).unwrap();

    // An older application version arrives from the nRF.
    let payload = scootie_bluetooth::cbor::encode(
        T_BLE_VERSION,
        S_BLE_VERSION_STRING,
        &scootie_bluetooth::cbor::Value::Text("v2.0.0-ls".into()),
    );
    link.feed(T_BLE_VERSION as u8, &payload);
    svc.pump(&mut bus.client, &mut link).unwrap();

    // The handler only plans; the flash is the tick's job.
    assert_eq!(runner.calls(), 0, "handler ran the tool");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("updating".into())
    );
    assert!(svc.dfu_plan().is_some());

    svc.advance_to(1_000, &mut bus.client, &mut link);
    // Entry, bootloader flash, re-entry for the second stage, application.
    assert_eq!(runner.calls(), 4);
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("success".into())
    );
    assert!(!bus.client.set_has("power:inhibits", "ble-dfu").unwrap());
    assert!(bus.faults().is_empty());
}

#[test]
fn firmware_command_runs_the_updater_and_failures_surface_status_and_fault() {
    let (mut bus, mut svc, mut link, runner, _dir) = firmware_service("command");
    *runner.outcomes.borrow_mut() = VecDeque::from(vec![RunOutcome::Failed {
        code: Some(127),
        output: "python3: script not found".into(),
    }]);
    svc.start(0, &mut bus.client, &mut link).unwrap();

    bus.client
        .state_push(
            StateKey::System,
            &[(
                "nrf-fw-version".into(),
                scootie_bus::broker::Val::Text("v2.0.0-ls".into()),
            )],
        )
        .unwrap();
    bus.client
        .queue_send(Q_BLUETOOTH, b"firmware-update")
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert_eq!(runner.calls(), 0);

    svc.advance_to(1_000, &mut bus.client, &mut link);
    assert_eq!(runner.calls(), 1, "the entry attempt reached the tool");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("failed:nrfupdate".into())
    );
    assert_eq!(bus.faults(), vec!["3".to_string()]);
    // A failure never panics the service: the normal init path still runs.
    assert!(svc.checkin_sent());
}

#[test]
fn firmware_command_force_flashes_even_when_the_version_matches() {
    let (mut bus, mut svc, mut link, runner, _dir) = firmware_service("force-equal");
    svc.start(0, &mut bus.client, &mut link).unwrap();
    bus.client
        .state_push(
            StateKey::System,
            &[(
                "nrf-fw-version".into(),
                scootie_bus::broker::Val::Text("v2.1.0".into()),
            )],
        )
        .unwrap();
    bus.client
        .queue_send(Q_BLUETOOTH, b"firmware-update")
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert_eq!(runner.calls(), 0, "the handler must not block on the tool");

    svc.advance_to(1_000, &mut bus.client, &mut link);
    assert_eq!(
        runner.calls(),
        4,
        "equal version must still be force-flashed"
    );
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("success".into())
    );
    assert!(!bus.client.set_has("power:inhibits", "ble-dfu").unwrap());
}

#[test]
fn firmware_command_force_flashes_without_a_reported_version() {
    let (mut bus, mut svc, mut link, runner, _dir) = firmware_service("force-unknown");
    svc.start(0, &mut bus.client, &mut link).unwrap();
    bus.client
        .queue_send(Q_BLUETOOTH, b"firmware-update")
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert_eq!(runner.calls(), 0);

    svc.advance_to(1_000, &mut bus.client, &mut link);
    assert_eq!(runner.calls(), 4, "unknown version must still force-flash");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("success".into())
    );
}

#[test]
fn file_dfu_refuses_an_unusable_path_without_running_the_tool() {
    let (mut bus, mut svc, mut link, runner, dir) = firmware_service("file-bad");
    svc.start(0, &mut bus.client, &mut link).unwrap();

    for path in [dir.join("missing.zip"), dir.clone()] {
        bus.client
            .queue_send(
                Q_BLUETOOTH,
                format!("firmware-update-file:{}", path.display()).as_bytes(),
            )
            .unwrap();
        svc.pump(&mut bus.client, &mut link).unwrap();
        assert_eq!(runner.calls(), 0, "the handler must not block on the tool");

        svc.advance_to(1_000, &mut bus.client, &mut link);
        assert_eq!(runner.calls(), 0, "a refused path must not reach the tool");
        let ble = bus.client.state_get(StateKey::Ble).unwrap();
        assert_eq!(
            ble.get("firmware-update-status").map(|v| v.to_string()),
            Some("failed:file".into()),
            "refusal for {}",
            path.display()
        );
        assert!(
            !bus.client.set_has("power:inhibits", "ble-dfu").unwrap(),
            "no flash, no inhibitor"
        );
    }
    assert!(bus.faults().is_empty());
}

#[test]
fn file_dfu_flashes_exactly_the_named_zip() {
    let (mut bus, mut svc, mut link, runner, dir) = firmware_service("file-good");
    svc.start(0, &mut bus.client, &mut link).unwrap();
    // A single zip (no sibling half): the tool receives this exact path.
    let zip = dir.join("named-image.zip");
    fs::write(&zip, stored_zip(&[("app.dat", &init_packet(2, 0))])).unwrap();

    bus.client
        .queue_send(
            Q_BLUETOOTH,
            format!("firmware-update-file:{}", zip.display()).as_bytes(),
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert_eq!(runner.calls(), 0, "the handler must not block on the tool");

    svc.advance_to(1_000, &mut bus.client, &mut link);
    assert_eq!(runner.calls(), 2, "DFU entry and one flash");
    let expected = zip.display().to_string();
    let calls = runner.calls.borrow();
    let pkg_paths: Vec<&String> = calls
        .iter()
        .flat_map(|call| call.args.iter())
        .filter(|arg| **arg == expected)
        .collect();
    assert_eq!(pkg_paths.len(), 1, "the exact named path reached the tool");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("success".into())
    );
    assert!(!bus.client.set_has("power:inhibits", "ble-dfu").unwrap());
}

#[test]
fn version_check_with_an_equal_version_still_skips() {
    let (mut bus, mut svc, mut link, runner, _dir) = firmware_service("version-equal");
    svc.start(0, &mut bus.client, &mut link).unwrap();
    let payload = scootie_bluetooth::cbor::encode(
        T_BLE_VERSION,
        S_BLE_VERSION_STRING,
        &scootie_bluetooth::cbor::Value::Text("v2.1.0".into()),
    );
    link.feed(T_BLE_VERSION as u8, &payload);
    svc.pump(&mut bus.client, &mut link).unwrap();
    svc.advance_to(1_000, &mut bus.client, &mut link);

    assert_eq!(runner.calls(), 0, "an equal version is up to date");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("idle".into())
    );
}

fn feed_version(svc: &mut Service, bus: &mut Client, link: &mut WireLink, version: &str) {
    let payload = scootie_bluetooth::cbor::encode(
        T_BLE_VERSION,
        S_BLE_VERSION_STRING,
        &scootie_bluetooth::cbor::Value::Text(version.into()),
    );
    link.feed(T_BLE_VERSION as u8, &payload);
    svc.pump(bus, link).unwrap();
}

#[test]
fn incompatible_firmware_reports_the_fatal_status_and_does_not_flash() {
    let mut bus = TestBus::new("incompat");
    let dir = temp_dir("incompat-fw");
    // No shipped pair: there is nothing to upgrade to, so the version check is
    // fatal, exactly as the version handler's fall-through is.
    let mut svc = Service::new(Config {
        firmware_dir: dir.join("nrf-fw"),
        staging_dir: dir.join("ota"),
        log_bundles_dir: dir.join("logs"),
        ble_inbox_dir: dir.join("inbox"),
        ..Config::default()
    });
    let runner = RecordingRunner::default();
    svc.set_firmware_runner(Box::new(RecordingRunner {
        calls: runner.calls.clone(),
        outcomes: runner.outcomes.clone(),
    }));
    svc.set_virtual_firmware_sleeps();
    let mut link = WireLink::default();
    svc.start(0, &mut bus.client, &mut link).unwrap();

    feed_version(&mut svc, &mut bus.client, &mut link, "v0.9.0");
    svc.advance_to(1_000, &mut bus.client, &mut link);

    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("service-health").map(|v| v.to_string()),
        Some("error".into())
    );
    assert_eq!(
        ble.get("service-error").map(|v| v.to_string()),
        Some(
            "Firmware version v0.9.0 not supported. Minimum required: v1.0.0. Please upgrade firmware."
                .into()
        )
    );
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("idle".into())
    );
    assert_eq!(runner.calls(), 0, "an incompatible version must not flash");
    assert!(!bus.client.set_has("power:inhibits", "ble-dfu").unwrap());
    assert!(bus.faults().is_empty());
}

#[test]
fn compatible_firmware_takes_the_normal_update_path() {
    let (mut bus, mut svc, mut link, runner, _dir) = firmware_service("compat");
    svc.start(0, &mut bus.client, &mut link).unwrap();

    // The minimum supported version is accepted.
    feed_version(&mut svc, &mut bus.client, &mut link, "v1.0.0");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert!(!ble.contains_key("service-health"));
    assert!(!ble.contains_key("service-error"));
    assert!(
        !svc.is_fatal(),
        "a supported version must not park the service"
    );

    svc.advance_to(1_000, &mut bus.client, &mut link);
    assert_eq!(runner.calls(), 4, "the compatible path still updates");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("success".into())
    );
}

#[test]
fn incompatible_firmware_is_upgraded_before_the_fatal_report() {
    // The version handler tries a staged update before giving up on an old
    // application; only a device with nothing newer is reported fatal.
    let (mut bus, mut svc, mut link, runner, _dir) = firmware_service("rescue");
    svc.start(0, &mut bus.client, &mut link).unwrap();

    feed_version(&mut svc, &mut bus.client, &mut link, "v0.9.0");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert!(!ble.contains_key("service-health"), "an upgrade is pending");

    svc.advance_to(1_000, &mut bus.client, &mut link);
    assert_eq!(runner.calls(), 4, "the rescue flash ran");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("success".into())
    );
    assert!(!ble.contains_key("service-error"));
}

/// No shipped firmware pair: an incompatible version has nothing to upgrade
/// to, so the gate turns fatal instead of scheduling a flash.
fn unpairable_service(tag: &str) -> (TestBus, Service, WireLink, RecordingRunner, PathBuf) {
    let bus = TestBus::new(tag);
    let dir = temp_dir(&format!("{tag}-fatal"));
    let mut svc = Service::new(Config {
        firmware_dir: dir.join("nrf-fw"),
        staging_dir: dir.join("ota"),
        log_bundles_dir: dir.join("logs"),
        ble_inbox_dir: dir.join("inbox"),
        ..Config::default()
    });
    let runner = RecordingRunner::default();
    svc.set_firmware_runner(Box::new(RecordingRunner {
        calls: runner.calls.clone(),
        outcomes: runner.outcomes.clone(),
    }));
    svc.set_virtual_firmware_sleeps();
    (bus, svc, WireLink::default(), runner, dir)
}

/// Counts every state/set write a second connection observes. The broker
/// emits deltas in request order, so a marker written after the ticks fences
/// exactly the writes they caused.
struct WriteObserver {
    client: Client,
}

impl WriteObserver {
    fn new(dir: &Path) -> WriteObserver {
        let mut client = Client::connect(&dir.join("bus.sock")).unwrap();
        // An empty field name subscribes to every field of the key.
        for raw in 0..=27u16 {
            client
                .state_subscribe(StateKey::try_from(raw).unwrap(), "")
                .unwrap();
        }
        for set in ["power:inhibits", "ble:fault"] {
            client.set_subscribe(set).unwrap();
        }
        WriteObserver { client }
    }

    /// Push a fresh marker and return every write observed before it.
    fn writes_before_marker(&mut self, bus: &mut Client, tag: &str) -> Vec<String> {
        let field = format!("__marker-{tag}");
        bus.state_push(
            StateKey::System,
            &[(field.clone(), scootie_bus::broker::Val::Text(tag.into()))],
        )
        .unwrap();
        let mut writes = Vec::new();
        loop {
            match self.client.next_notification().unwrap() {
                Notification::StateDelta { key, changed } => {
                    if key == StateKey::System && changed.iter().any(|(name, _)| *name == field) {
                        return writes;
                    }
                    writes.push(format!("{key:?} {changed:?}"));
                }
                other => writes.push(format!("{other:?}")),
            }
        }
    }
}

#[test]
fn fatal_incompatibility_parks_the_service_for_the_rest_of_the_process() {
    let (mut bus, mut svc, mut link, runner, _dir) = unpairable_service("park");
    svc.start(0, &mut bus.client, &mut link).unwrap();
    // An upshifted link keeps a keepalive running: a parked service must not
    // PING, pace or re-forward anything.
    complete_upshift(&mut svc, &mut link, 0);

    feed_version(&mut svc, &mut bus.client, &mut link, "v0.9.0");
    assert!(
        svc.is_fatal(),
        "an unupgradable incompatible version is fatal"
    );
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("service-health").map(|v| v.to_string()),
        Some("error".into())
    );
    assert_eq!(
        ble.get("service-error").map(|v| v.to_string()),
        Some(
            "Firmware version v0.9.0 not supported. Minimum required: v1.0.0. Please upgrade firmware."
                .into()
        )
    );

    // A watched field change would normally be forwarded on the next tick;
    // published before the observer so only the service's writes count.
    bus.client
        .state_push(
            StateKey::Vehicle,
            &[(
                "state".into(),
                scootie_bus::broker::Val::Text("parked".into()),
            )],
        )
        .unwrap();
    let frames = link.frames.len();
    let mut observer = WriteObserver::new(&bus.dir);

    // Every path that used to keep the process busy: a repeated version
    // report, an nRF reset (re-init) and a queued command.
    feed_version_inputs(&mut link);
    bus.client
        .queue_send(Q_BLUETOOTH, b"firmware-update")
        .unwrap();
    for tick in 1..=5u64 {
        svc.pump(&mut bus.client, &mut link).unwrap();
        svc.advance_to(tick * 1_000, &mut bus.client, &mut link);
    }

    assert_eq!(link.frames.len(), frames, "the parked service wrote frames");
    let writes = observer.writes_before_marker(&mut bus.client, "parked");
    assert!(
        writes.is_empty(),
        "the parked service wrote to the bus: {writes:?}"
    );
    assert_eq!(runner.calls(), 0, "the parked service ran the updater");
    // The published status is still the one the fatal gate wrote.
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("service-health").map(|v| v.to_string()),
        Some("error".into())
    );
}

/// Re-report the fatal version and reset the nRF, as the firmware would.
fn feed_version_inputs(link: &mut WireLink) {
    let version = scootie_bluetooth::cbor::encode(
        T_BLE_VERSION,
        S_BLE_VERSION_STRING,
        &scootie_bluetooth::cbor::Value::Text("v1.11.9".into()),
    );
    link.feed(T_BLE_VERSION as u8, &version);
    let reset = scootie_bluetooth::cbor::encode(
        T_BLE_DEBUG,
        S_DEBUG_RESET_INFO,
        &scootie_bluetooth::cbor::Value::Array(vec![
            scootie_bluetooth::cbor::Value::U64(1),
            scootie_bluetooth::cbor::Value::U64(2),
        ]),
    );
    link.feed(T_BLE_DEBUG as u8, &reset);
}

#[test]
fn unparseable_version_is_fatal_and_skips_the_updater() {
    let (mut bus, mut svc, mut link, runner, _dir) = unpairable_service("unparseable");
    svc.start(0, &mut bus.client, &mut link).unwrap();

    feed_version(&mut svc, &mut bus.client, &mut link, "not-a-version");

    assert!(svc.is_fatal());
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("service-health").map(|v| v.to_string()),
        Some("error".into())
    );
    assert_eq!(
        ble.get("service-error").map(|v| v.to_string()),
        Some("Invalid firmware version format".into())
    );
    let frames = link.frames.len();
    svc.advance_to(5_000, &mut bus.client, &mut link);
    assert_eq!(runner.calls(), 0, "no update without a parsable version");
    assert_eq!(link.frames.len(), frames);
}

#[test]
fn fatal_state_still_shuts_down_cleanly() {
    let (mut bus, mut svc, mut link, _runner, _dir) = unpairable_service("fatal-shutdown");
    svc.start(0, &mut bus.client, &mut link).unwrap();
    feed_version(&mut svc, &mut bus.client, &mut link, "v0.9.0");
    assert!(svc.is_fatal());

    let frames = link.frames.len();
    svc.shutdown(&mut bus.client, &mut link);
    let written = &link.frames[frames..];
    assert_eq!(
        written.len(),
        1,
        "only the data-stream disable: {written:?}"
    );
    assert_eq!(written[0].0 as u16, T_DATA_STREAM);
    assert_eq!(
        written[0].1,
        scootie_bluetooth::cbor::encode(
            T_DATA_STREAM,
            S_DATA_STREAM_ENABLE,
            &scootie_bluetooth::cbor::Value::U64(0)
        )
    );
    assert!(svc.link_manager().stopped());

    // The run loop keeps ticking until the signal arrives; nothing restarts.
    svc.advance_to(9_000, &mut bus.client, &mut link);
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert_eq!(link.frames.len(), frames + 1);
    assert!(svc.link_manager().stopped());
}

#[test]
fn bootstrap_recovery_runs_when_the_bootloader_answers() {
    let (mut bus, mut svc, mut link, runner, _dir) = firmware_service("recover");
    svc.set_bootloader_probe(|_| Ok(3));
    svc.start(0, &mut bus.client, &mut link).expect("start");

    assert_eq!(runner.calls(), 4, "recovery flashed the pair");
    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("success".into())
    );
    assert!(!bus.client.set_has("power:inhibits", "ble-dfu").unwrap());
    // Startup continued into the normal init sequence afterwards.
    assert!(svc.checkin_sent());

    // A peer that does not answer is the normal case: no tool is started.
    let (mut bus2, mut svc2, mut link2, runner2, _dir2) = firmware_service("no-dfu");
    svc2.start(0, &mut bus2.client, &mut link2).expect("start");
    assert_eq!(runner2.calls(), 0);
    assert!(svc2.checkin_sent());
}

#[test]
fn bootstrap_recovery_failure_still_starts_the_service() {
    let (mut bus, mut svc, mut link, runner, _dir) = firmware_service("recover-fail");
    *runner.outcomes.borrow_mut() = VecDeque::from(vec![RunOutcome::Failed {
        code: Some(1),
        output: "no bootloader".into(),
    }]);
    svc.set_bootloader_probe(|_| Ok(3));
    svc.start(0, &mut bus.client, &mut link)
        .expect("a failed recovery must not abort startup");

    let ble = bus.client.state_get(StateKey::Ble).unwrap();
    assert_eq!(
        ble.get("firmware-update-status").map(|v| v.to_string()),
        Some("failed:nrfupdate".into())
    );
    assert_eq!(bus.faults(), vec!["3".to_string()]);
    assert!(svc.checkin_sent());
}
