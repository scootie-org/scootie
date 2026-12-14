//! DFU flashing state machine: argv and deadlines, exit mapping, bootloader
//! probe fallback, staged retries, reboot wait, reconnect/resubscribe,
//! recovery, inhibitor lifecycle, fault reporting and the force path.
//! Drives the [`Runner`], [`Clock`], [`LinkControl`] and [`DfuBus`] seams only.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use scootie_bluetooth::dfu;
use scootie_bluetooth::firmware_update::*;

// ------------------------------------------------------------------ fixtures

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let base = std::env::temp_dir().join(format!(
            "scootie-bt-fw-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

/// Write a `-bl-`/`-app-` pair and return it as the catalogue would find it.
fn write_pair(dir: &Path, version: &str, bl: u32, app: u32) -> dfu::ZipPair {
    let bl_path = dir.join(format!("nrf-fw-bl-{version}.zip"));
    let app_path = dir.join(format!("nrf-fw-app-{version}.zip"));
    fs::write(
        &bl_path,
        stored_zip(&[("sd_bl.dat", &init_packet(bl as u64, 3))]),
    )
    .unwrap();
    fs::write(
        &app_path,
        stored_zip(&[("app.dat", &init_packet(app as u64, 0))]),
    )
    .unwrap();
    dfu::find_latest_zip_pair(dir).unwrap()
}

fn config(dir: &Path) -> FirmwareUpdateConfig {
    FirmwareUpdateConfig {
        firmware_dir: dir.to_path_buf(),
        ..Default::default()
    }
}

// ------------------------------------------------------------------ fakes

#[derive(Default)]
struct FakeRunner {
    calls: Vec<(ProcessCommand, u64)>,
    outcomes: VecDeque<RunOutcome>,
}

impl FakeRunner {
    fn scripted(outcomes: Vec<RunOutcome>) -> Self {
        FakeRunner {
            calls: Vec::new(),
            outcomes: outcomes.into(),
        }
    }
}

impl Runner for FakeRunner {
    fn run(&mut self, command: &ProcessCommand, timeout_ms: u64) -> RunOutcome {
        self.calls.push((command.clone(), timeout_ms));
        self.outcomes.pop_front().unwrap_or(RunOutcome::Success {
            output: String::new(),
        })
    }
}

fn ok() -> RunOutcome {
    RunOutcome::Success {
        output: "ok".to_string(),
    }
}

fn failed() -> RunOutcome {
    RunOutcome::Failed {
        code: Some(1),
        output: "flash error".to_string(),
    }
}

struct FakeClock {
    now: u64,
    sleeps: Vec<u64>,
}

impl FakeClock {
    fn new() -> Self {
        FakeClock {
            now: 1_700_000_000,
            sleeps: Vec::new(),
        }
    }
}

impl Clock for FakeClock {
    fn sleep_ms(&mut self, ms: u64) {
        self.sleeps.push(ms);
        self.now += ms / 1000;
    }

    fn now_unix(&self) -> u64 {
        self.now
    }
}

struct FakeLink {
    events: Vec<String>,
    probe: Result<u32, String>,
    reconnect: Result<(), String>,
}

impl FakeLink {
    fn new(probe: Result<u32, String>) -> Self {
        FakeLink {
            events: Vec::new(),
            probe,
            reconnect: Ok(()),
        }
    }
}

impl LinkControl for FakeLink {
    fn suspend(&mut self) {
        self.events.push("suspend".into());
    }

    fn ensure_baud(&mut self, baud: u32) -> Result<(), FirmwareUpdateError> {
        self.events.push(format!("baud:{baud}"));
        Ok(())
    }

    fn stop_data_stream(&mut self) -> Result<(), FirmwareUpdateError> {
        self.events.push("stop-stream".into());
        Ok(())
    }

    fn stop_subscriptions(&mut self) {
        self.events.push("stop-subs".into());
    }

    fn close(&mut self) -> Result<(), FirmwareUpdateError> {
        self.events.push("close".into());
        Ok(())
    }

    fn reconnect(&mut self) -> Result<(), FirmwareUpdateError> {
        self.events.push("reconnect".into());
        self.reconnect.clone().map_err(FirmwareUpdateError::Link)
    }

    fn subscribe(&mut self) {
        self.events.push("subscribe".into());
    }

    fn probe_bootloader_version(&mut self, timeout_ms: u64) -> Result<u32, FirmwareUpdateError> {
        self.events.push(format!("probe:{timeout_ms}"));
        self.probe.clone().map_err(FirmwareUpdateError::Link)
    }
}

struct FakeBus {
    statuses: Vec<String>,
    inhibits: Vec<Option<InhibitRecord>>,
    faults: Vec<String>,
    clears: usize,
    power: Result<String, String>,
}

impl FakeBus {
    fn new() -> Self {
        FakeBus {
            statuses: Vec::new(),
            inhibits: Vec::new(),
            faults: Vec::new(),
            clears: 0,
            power: Ok(POWER_STATE_RUNNING.to_string()),
        }
    }
}

impl DfuBus for FakeBus {
    fn set_status(&mut self, status: &str) {
        self.statuses.push(status.to_string());
    }

    fn set_inhibitor(&mut self, record: &InhibitRecord) {
        self.inhibits.push(Some(record.clone()));
    }

    fn clear_inhibitor(&mut self) {
        self.inhibits.push(None);
    }

    fn power_state(&mut self) -> Result<String, FirmwareUpdateError> {
        self.power.clone().map_err(FirmwareUpdateError::Bus)
    }

    fn raise_fault(&mut self, message: &str) {
        self.faults.push(message.to_string());
    }

    fn clear_fault(&mut self) {
        self.clears += 1;
    }
}

// ------------------------------------------------------------------ helpers

/// `enter` for a DFU-entry invocation, `flash:<file>` for a Nordic flash.
fn call_sequence(runner: &FakeRunner) -> Vec<String> {
    runner
        .calls
        .iter()
        .map(|(c, _)| {
            if c.args.iter().any(|a| a == "--dfu") {
                "enter".to_string()
            } else {
                let i = c.args.iter().position(|a| a == "-pkg").expect("-pkg");
                format!(
                    "flash:{}",
                    Path::new(&c.args[i + 1])
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                )
            }
        })
        .collect()
}

// ------------------------------------------------------------------ argv

#[test]
fn nrfupdate_argv_and_stage_timeouts_match_the_tools() {
    let dir = TempDir::new("argv");
    let pair = write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    // Installed bootloader equals the target: only the application is flashed.
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(runner.calls.len(), 2);
    let (entry, enter_timeout) = &runner.calls[0];
    assert_eq!(entry.program, "python3");
    assert_eq!(
        entry.args,
        vec![
            "/usr/share/nrf-fw/nrfupdate.py",
            "-p",
            "/dev/ttymxc1",
            "--dfu",
            "usock"
        ]
    );
    assert_eq!(*enter_timeout, DFU_ENTER_TIMEOUT_MS);

    let (flash, flash_timeout) = &runner.calls[1];
    assert_eq!(flash.program, "python3");
    assert_eq!(
        &flash.args[..5],
        &["-m", "nordicsemi", "dfu", "serial", "-p"]
    );
    assert_eq!(flash.args[5], "/dev/ttymxc1");
    assert_eq!(
        &flash.args[6..],
        &["-pkg", pair.app_path.to_str().unwrap(), "-cd", "5"]
    );
    assert_eq!(*flash_timeout, DFU_FLASH_TIMEOUT_MS);
}

// ------------------------------------------------------------------ exit map

#[test]
fn entry_timeout_maps_to_failed_nrfupdate_and_reconnects() {
    let dir = TempDir::new("timeout");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(vec![RunOutcome::TimedOut {
        output: "serial unresponsive".to_string(),
    }]);
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let err = updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap_err();

    assert_eq!(err.status, STATUS_FAILED_NRFUPDATE);
    assert_eq!(bus.statuses.last().unwrap(), STATUS_FAILED_NRFUPDATE);
    assert_eq!(bus.faults.len(), 1);
    assert!(bus.faults[0].contains("timed out after 180s"));
    assert_eq!(bus.clears, 0, "a failed update leaves the fault raised");
    assert_eq!(bus.inhibits.len(), 2, "inhibitor set then cleared");
    assert!(bus.inhibits[1].is_none());
    assert_eq!(
        link.events,
        vec![
            "suspend",
            "baud:115200",
            "stop-stream",
            "stop-subs",
            "close",
            "reconnect",
            "subscribe"
        ]
    );
    assert_eq!(clock.sleeps, vec![200, 500, 2000]);
}

#[test]
fn exhausted_flash_attempts_map_to_failed_dfu() {
    let dir = TempDir::new("flash");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(vec![ok(), failed(), ok(), failed(), ok(), failed()]);
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let err = updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap_err();

    assert_eq!(err.status, STATUS_FAILED_DFU);
    assert_eq!(bus.statuses.last().unwrap(), STATUS_FAILED_DFU);
    // Three stage attempts: the first inherits DFU entry, the other two re-enter.
    assert_eq!(runner.calls.len(), 6);
    let entry_calls = runner
        .calls
        .iter()
        .filter(|(c, _)| c.args.contains(&"--dfu".to_string()))
        .count();
    assert_eq!(entry_calls, 3);
    assert!(bus.faults[0].contains("DFU stage 1/1 (application) failed"));
    assert_eq!(bus.clears, 0, "a failed update leaves the fault raised");
    assert_eq!(clock.sleeps, vec![200, 500, 2000]);
}

#[test]
fn dfu_entry_failure_on_retry_maps_to_failed_nrfupdate() {
    let dir = TempDir::new("entry-retry");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(vec![ok(), failed(), failed(), failed()]);
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let err = updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap_err();

    assert_eq!(err.status, STATUS_FAILED_NRFUPDATE);
    assert_eq!(bus.statuses.last().unwrap(), STATUS_FAILED_NRFUPDATE);
    assert_eq!(runner.calls.len(), 4);
    assert!(bus.faults[0].contains("DFU stage 1/1 (application) failed"));
}

// ------------------------------------------------------------------ probe / skip

#[test]
fn unreadable_manifest_fails_before_the_link_is_touched() {
    let dir = TempDir::new("manifest");
    let pair = write_pair(dir.path(), "v2.1.0", 4, 2);
    fs::write(&pair.bl_path, b"not a zip").unwrap();
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let err = updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap_err();

    assert_eq!(err.status, STATUS_FAILED_MANIFEST);
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_FAILED_MANIFEST]);
    assert!(err.message.contains("parsing"), "{}", err.message);
    assert!(
        runner.calls.is_empty(),
        "no tool runs before the manifest parses"
    );
    assert!(link.events.is_empty(), "the UART is untouched");
    assert!(clock.sleeps.is_empty());
    // Manifest parse failure only sets the status here: no fault is raised.
    assert!(bus.faults.is_empty());
    assert_eq!(bus.clears, 0);
    assert_eq!(bus.inhibits.len(), 2);
    assert!(bus.inhibits[1].is_none());
}

#[test]
fn bootloader_probe_failure_flashes_the_bootloader_anyway() {
    let dir = TempDir::new("probe-fail");
    let _pair = write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    // Unknown installed bootloader: the plan queues the bootloader stage, whose
    // flash needs a fresh DFU entry before the application stage.
    let mut link = FakeLink::new(Err("no response".to_string()));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(
        call_sequence(&runner),
        vec![
            "enter",
            "flash:nrf-fw-bl-v2.1.0.zip",
            "enter",
            "flash:nrf-fw-app-v2.1.0.zip",
        ],
        "stage 0 inherits the entry; the application stage must re-enter DFU"
    );
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_SUCCESS]);
}

#[test]
fn bootloader_extended_error_0x05_skips_stage_and_flashes_application() {
    let dir = TempDir::new("bl-ext-05");
    let _pair = write_pair(dir.path(), "v1.0.6-sct", 4, 3);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(vec![
        ok(), // initial enter_dfu
        RunOutcome::Failed {
            code: Some(1),
            output: "NordicSemiException: Extended Error 0x05: The firmware version is too low."
                .into(),
        }, // bootloader+softdevice rejected because BL is already v4
        ok(), // re-enter DFU for application stage
        ok(), // application flash succeeds
    ]);
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Err("probe timeout".to_string()));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(
        call_sequence(&runner),
        vec![
            "enter",
            "flash:nrf-fw-bl-v1.0.6-sct.zip",
            "enter",
            "flash:nrf-fw-app-v1.0.6-sct.zip",
        ]
    );
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_SUCCESS]);
    assert!(bus.faults.is_empty());
}

#[test]
fn application_extended_error_0x05_still_fails() {
    let dir = TempDir::new("app-ext-05");
    let _pair = write_pair(dir.path(), "v1.0.6-sct", 4, 3);
    let mut cfg = config(dir.path());
    cfg.max_stage_attempts = 1;
    let updater = FirmwareUpdater::new(cfg);
    let mut runner = FakeRunner::scripted(vec![
        ok(), // initial enter_dfu
        RunOutcome::Failed {
            code: Some(1),
            output: "NordicSemiException: Extended Error 0x05: The firmware version is too low."
                .into(),
        }, // application rejected — must NOT be skipped
    ]);
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let err = updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap_err();
    assert_eq!(err.status, STATUS_FAILED_DFU);
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_FAILED_DFU]);
}

#[test]
fn stage_skips_bootloader_when_installed_version_is_current() {
    let dir = TempDir::new("skip-bl");
    let pair = write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    // Newer than the shipped bootloader: no bootloader stage.
    let mut link = FakeLink::new(Ok(5));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    let packages: Vec<&str> = runner
        .calls
        .iter()
        .filter(|(c, _)| c.args.iter().any(|a| a == "-pkg"))
        .map(|(c, _)| {
            let i = c.args.iter().position(|a| a == "-pkg").unwrap();
            c.args[i + 1].as_str()
        })
        .collect();
    assert_eq!(packages, vec![pair.app_path.to_str().unwrap()]);
}

// ------------------------------------------------------------------ lifecycle

#[test]
fn successful_flash_sets_and_clears_inhibitor_waits_for_reboot_and_resubscribes() {
    let dir = TempDir::new("lifecycle");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_SUCCESS]);
    assert_eq!(bus.faults, Vec::<String>::new());
    assert_eq!(bus.clears, 1);

    assert_eq!(bus.inhibits.len(), 2);
    let record = bus.inhibits[0].as_ref().unwrap();
    assert_eq!(record.id, INHIBIT_ID);
    assert_eq!(record.who, "bluetooth-service");
    assert_eq!(record.what, "nrf52-firmware-update");
    assert_eq!(record.why, "flashing nRF52 firmware to v2.1.0");
    assert_eq!(record.kind, "block");
    assert_eq!(record.created, 1_700_000_000);
    assert!(bus.inhibits[1].is_none());

    assert_eq!(
        link.events,
        vec![
            "suspend",
            "baud:115200",
            "stop-stream",
            "stop-subs",
            "close",
            "probe:2000",
            "reconnect",
            "subscribe"
        ]
    );
    // Data-stream settle, close settle, then the 20 s reboot wait.
    assert_eq!(clock.sleeps, vec![200, 500, 20_000]);
}

#[test]
fn recovery_uses_the_recovering_status_and_flashes_the_latest_pair() {
    let dir = TempDir::new("recovery");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .recover_from_dfu(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(bus.statuses, vec![STATUS_RECOVERING, STATUS_SUCCESS]);
    assert_eq!(bus.clears, 1);
    assert!(link.events.contains(&"subscribe".to_string()));
}

#[test]
fn recovery_without_a_pair_reports_idle_and_leaves_the_link_alone() {
    let dir = TempDir::new("recovery-empty");
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let err = updater
        .recover_from_dfu(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap_err();

    assert_eq!(err.status, STATUS_IDLE);
    assert_eq!(bus.statuses, vec![STATUS_IDLE]);
    assert!(runner.calls.is_empty());
    assert!(link.events.is_empty());
    assert!(clock.sleeps.is_empty());
    assert!(bus.inhibits.is_empty(), "no flash starts, no inhibitor");
    assert!(bus.faults.is_empty());
}

#[test]
fn reconnect_failure_sets_failed_reconnect_and_leaves_the_fault_raised() {
    let dir = TempDir::new("reconnect");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    link.reconnect = Err("port busy".to_string());
    let mut bus = FakeBus::new();

    let err = updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap_err();

    assert_eq!(err.status, STATUS_FAILED_RECONNECT);
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_FAILED_RECONNECT]);
    assert_eq!(bus.faults.len(), 1);
    assert!(
        bus.faults[0].contains("reconnect after update failed: port busy"),
        "{}",
        bus.faults[0]
    );
    // The failure keeps the fault visible and never resubscribes.
    assert_eq!(bus.clears, 0);
    assert_eq!(link.events.last().unwrap(), "reconnect");
    assert!(!link.events.contains(&"subscribe".to_string()));
    assert_eq!(clock.sleeps, vec![200, 500, 20_000]);
    assert_eq!(bus.inhibits.len(), 2);
    assert!(bus.inhibits[1].is_none());
}

#[test]
fn power_transition_in_flight_aborts_before_touching_the_link() {
    let dir = TempDir::new("power");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();
    bus.power = Ok("reboot-pending".to_string());

    let err = updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap_err();

    assert_eq!(err.status, STATUS_IDLE);
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_IDLE]);
    assert!(runner.calls.is_empty());
    assert!(link.events.is_empty());
    assert!(clock.sleeps.is_empty());
    // The inhibitor is still removed on the abort path.
    assert_eq!(bus.inhibits.len(), 2);
    assert!(bus.inhibits[1].is_none());
}

// ------------------------------------------------------------------ version / force

#[test]
fn check_and_update_skips_when_the_installed_version_is_current() {
    let dir = TempDir::new("uptodate");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let outcome = updater
        .check_and_update("v2.1.0", &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(outcome, CheckOutcome::UpToDate);
    assert_eq!(bus.statuses, vec![STATUS_CHECKING, STATUS_IDLE]);
    assert!(runner.calls.is_empty());
}

#[test]
fn check_and_update_flashes_newer_firmware_once_then_refuses_a_reflash_loop() {
    let dir = TempDir::new("newer");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let outcome = updater
        .check_and_update("v2.0.0", &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();
    assert_eq!(outcome, CheckOutcome::Updated);
    assert_eq!(
        bus.statuses,
        vec![STATUS_CHECKING, STATUS_UPDATING, STATUS_SUCCESS]
    );
    let flashed = runner.calls.len();
    assert_eq!(flashed, 2);

    // The nRF still reports the old version: the convergence guard stops the
    // endless reflash instead of flashing the same pair again.
    let outcome = updater
        .check_and_update("v2.0.0", &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();
    assert_eq!(outcome, CheckOutcome::Skipped);
    assert_eq!(
        bus.statuses,
        vec![
            STATUS_CHECKING,
            STATUS_UPDATING,
            STATUS_SUCCESS,
            STATUS_CHECKING,
            STATUS_ERROR
        ]
    );
    assert_eq!(runner.calls.len(), flashed);
}

#[test]
fn force_update_flashes_even_when_the_installed_version_is_newer() {
    let dir = TempDir::new("force");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let outcome = updater
        .check_and_update("v9.0.0", &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();
    assert_eq!(outcome, CheckOutcome::UpToDate);
    assert!(runner.calls.is_empty());

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();
    assert_eq!(runner.calls.len(), 2);
    assert_eq!(bus.statuses.last().unwrap(), STATUS_SUCCESS);
}

#[test]
fn force_update_without_a_pair_leaves_the_status_untouched() {
    let dir = TempDir::new("force-empty");
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    // A force command with no bundle logs and returns without writing a status.
    assert!(bus.statuses.is_empty(), "{:?}", bus.statuses);
    assert!(bus.inhibits.is_empty());
    assert!(runner.calls.is_empty());
    assert!(link.events.is_empty());
}

#[test]
fn force_update_flashes_a_lone_full_zip() {
    let dir = TempDir::new("force-full");
    let full = dir.path().join("nrf-fw-full-v2.1.0.zip");
    fs::write(&full, stored_zip(&[("app.dat", &init_packet(2, 0))])).unwrap();
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    // The newest available zip is a one-shot package: enter, flash, done.
    assert_eq!(
        call_sequence(&runner),
        vec!["enter", "flash:nrf-fw-full-v2.1.0.zip"]
    );
    assert!(!link.events.iter().any(|e| e.starts_with("probe:")));
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_SUCCESS]);
    assert!(bus.inhibits[1].is_none());
}

#[test]
fn force_update_prefers_the_pair_when_a_full_zip_shares_its_version() {
    let dir = TempDir::new("force-pair-over-full");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    fs::write(
        dir.path().join("nrf-fw-full-v2.1.0.zip"),
        stored_zip(&[("app.dat", &init_packet(2, 0))]),
    )
    .unwrap();
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    // Path lookup returns the first zip name for the version, which
    // is the `-app-` half; with its sibling present that promotes to the pair.
    assert_eq!(
        call_sequence(&runner),
        vec!["enter", "flash:nrf-fw-app-v2.1.0.zip"]
    );
    assert!(link.events.iter().any(|e| e.starts_with("probe:")));
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_SUCCESS]);
}

#[test]
fn force_update_takes_the_newest_orphan_half_over_an_older_pair() {
    let dir = TempDir::new("force-orphan-newest");
    write_pair(dir.path(), "v2.0.0", 4, 2);
    fs::write(
        dir.path().join("nrf-fw-app-v2.1.0.zip"),
        stored_zip(&[("app.dat", &init_packet(3, 0))]),
    )
    .unwrap();
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    // Selection is by version, not by completeness: the orphan half is the
    // newest and its sibling is missing, so it flashes as a single zip.
    assert_eq!(
        call_sequence(&runner),
        vec!["enter", "flash:nrf-fw-app-v2.1.0.zip"]
    );
    assert!(!link.events.iter().any(|e| e.starts_with("probe:")));
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_SUCCESS]);
}

#[test]
fn force_update_orders_versions_numerically_not_lexically() {
    let dir = TempDir::new("force-numeric");
    write_pair(dir.path(), "v2.9.0", 4, 2);
    fs::write(
        dir.path().join("nrf-fw-bl-v2.10.0.zip"),
        stored_zip(&[("sd_bl.dat", &init_packet(5, 3))]),
    )
    .unwrap();
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .force_update(&mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(
        call_sequence(&runner),
        vec!["enter", "flash:nrf-fw-bl-v2.10.0.zip"]
    );
    assert!(!link.events.iter().any(|e| e.starts_with("probe:")));
}

/// Forwards to a [`FakeBus`] and starts a second check the moment the first
/// one publishes `checking`, modelling the version response that arrives
/// mid-update.
struct ReentrantBus {
    inner: FakeBus,
    updater: Rc<FirmwareUpdater>,
    nested: Option<CheckOutcome>,
    fired: bool,
}

impl ReentrantBus {
    fn new(updater: Rc<FirmwareUpdater>) -> Self {
        ReentrantBus {
            inner: FakeBus::new(),
            updater,
            nested: None,
            fired: false,
        }
    }
}

impl DfuBus for ReentrantBus {
    fn set_status(&mut self, status: &str) {
        self.inner.set_status(status);
        if status == STATUS_CHECKING && !self.fired {
            self.fired = true;
            let mut runner = FakeRunner::scripted(Vec::new());
            let mut clock = FakeClock::new();
            let mut link = FakeLink::new(Ok(0));
            let mut bus = FakeBus::new();
            let outcome = self
                .updater
                .check_and_update("v2.0.0", &mut runner, &mut clock, &mut link, &mut bus)
                .unwrap();
            assert!(runner.calls.is_empty(), "the skipped check must not flash");
            self.nested = Some(outcome);
        }
    }

    fn set_inhibitor(&mut self, record: &InhibitRecord) {
        self.inner.set_inhibitor(record);
    }

    fn clear_inhibitor(&mut self) {
        self.inner.clear_inhibitor();
    }

    fn power_state(&mut self) -> Result<String, FirmwareUpdateError> {
        self.inner.power_state()
    }

    fn raise_fault(&mut self, message: &str) {
        self.inner.raise_fault(message);
    }

    fn clear_fault(&mut self) {
        self.inner.clear_fault();
    }
}

#[test]
fn a_check_started_during_an_update_is_skipped() {
    let dir = TempDir::new("in-progress");
    write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = Rc::new(FirmwareUpdater::new(config(dir.path())));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = ReentrantBus::new(Rc::clone(&updater));

    let outcome = updater
        .check_and_update("v2.0.0", &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(outcome, CheckOutcome::Updated);
    assert_eq!(bus.nested, Some(CheckOutcome::Skipped));
    // Only the outer call writes statuses: the nested one returned at the guard.
    assert_eq!(
        bus.inner.statuses,
        vec![STATUS_CHECKING, STATUS_UPDATING, STATUS_SUCCESS]
    );
    assert_eq!(runner.calls.len(), 2);
}

// ------------------------------------------------------------------ perform_update

#[test]
fn perform_update_promotes_a_split_zip_to_the_staged_flow() {
    let dir = TempDir::new("perform-pair");
    let pair = write_pair(dir.path(), "v2.1.0", 4, 2);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .perform_update(&pair.bl_path, &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    // The sibling app half is found from the given path, so the bootloader
    // probe and the plan run as for any staged update.
    assert_eq!(
        call_sequence(&runner),
        vec!["enter", "flash:nrf-fw-app-v2.1.0.zip"]
    );
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_SUCCESS]);
    assert_eq!(
        bus.inhibits[0].as_ref().unwrap().why,
        "flashing nRF52 firmware to v2.1.0"
    );
}

#[test]
fn perform_update_flashes_a_lone_zip_once_without_probing_the_bootloader() {
    let dir = TempDir::new("perform-single");
    let full = dir.path().join("nrf-fw-full-v2.1.0.zip");
    fs::write(&full, stored_zip(&[("app.dat", &init_packet(2, 0))])).unwrap();
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .perform_update(&full, &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(
        call_sequence(&runner),
        vec!["enter", "flash:nrf-fw-full-v2.1.0.zip"]
    );
    assert_eq!(
        link.events,
        vec![
            "suspend",
            "baud:115200",
            "stop-stream",
            "stop-subs",
            "close",
            "reconnect",
            "subscribe"
        ],
        "no bootloader probe, no retry re-entry"
    );
    assert_eq!(clock.sleeps, vec![200, 500, 20_000]);
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_SUCCESS]);
    assert_eq!(bus.clears, 1);
    assert_eq!(
        bus.inhibits[0].as_ref().unwrap().why,
        "flashing nRF52 firmware from nrf-fw-full-v2.1.0.zip"
    );
    assert!(bus.inhibits[1].is_none());
}

#[test]
fn perform_update_falls_back_when_the_pair_half_is_missing() {
    let dir = TempDir::new("perform-orphan");
    let pair = write_pair(dir.path(), "v2.1.0", 4, 2);
    fs::remove_file(&pair.app_path).unwrap();
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    updater
        .perform_update(&pair.bl_path, &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(
        call_sequence(&runner),
        vec!["enter", "flash:nrf-fw-bl-v2.1.0.zip"]
    );
    assert!(!link.events.iter().any(|e| e.starts_with("probe:")));
}

#[test]
fn single_zip_entry_failure_maps_to_failed_nrfupdate_and_reconnects() {
    let dir = TempDir::new("perform-single-fail");
    let full = dir.path().join("nrf-fw-full-v2.1.0.zip");
    fs::write(&full, stored_zip(&[("app.dat", &init_packet(2, 0))])).unwrap();
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(vec![RunOutcome::TimedOut {
        output: "serial unresponsive".to_string(),
    }]);
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let err = updater
        .perform_update(&full, &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap_err();

    assert_eq!(err.status, STATUS_FAILED_NRFUPDATE);
    assert_eq!(bus.statuses, vec![STATUS_UPDATING, STATUS_FAILED_NRFUPDATE]);
    assert_eq!(bus.faults.len(), 1);
    assert!(bus.faults[0].contains("timed out after 180s"));
    assert_eq!(bus.clears, 0);
    assert_eq!(
        link.events.last().unwrap(),
        "subscribe",
        "attempt_reconnect resubscribes after a successful reconnect"
    );
    assert_eq!(bus.inhibits.len(), 2);
    assert!(bus.inhibits[1].is_none());
}

#[test]
fn check_and_update_migrates_unsuffixed_stock_unu_with_bootloader_upgrade() {
    let dir = TempDir::new("migrate-unu");
    write_pair(dir.path(), "v1.0.2-sct", 4, 3);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    // Stock v1.12.0 carries an older bootloader (BL v3 < v4).
    let mut link = FakeLink::new(Ok(3));
    let mut bus = FakeBus::new();

    let outcome = updater
        .check_and_update("v1.12.0", &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(outcome, CheckOutcome::Updated);
    assert_eq!(
        call_sequence(&runner),
        vec![
            "enter",
            "flash:nrf-fw-bl-v1.0.2-sct.zip",
            "enter",
            "flash:nrf-fw-app-v1.0.2-sct.zip",
        ]
    );
    assert_eq!(
        bus.statuses,
        vec![STATUS_CHECKING, STATUS_UPDATING, STATUS_SUCCESS]
    );

    // Once the migrated nRF reports v1.0.2-sct, no further flash happens.
    let after = updater
        .check_and_update("v1.0.2-sct", &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();
    assert_eq!(after, CheckOutcome::UpToDate);
}

#[test]
fn check_and_update_migrates_ls_firmware_and_updates_bootloader_only_if_needed() {
    // Case 1: v2.10.0-ls already has BL v4 — skip BL stage, flash app only.
    let dir = TempDir::new("migrate-ls-same-bl");
    write_pair(dir.path(), "v1.0.2-sct", 4, 3);
    let updater = FirmwareUpdater::new(config(dir.path()));
    let mut runner = FakeRunner::scripted(Vec::new());
    let mut clock = FakeClock::new();
    let mut link = FakeLink::new(Ok(4));
    let mut bus = FakeBus::new();

    let outcome = updater
        .check_and_update("v2.10.0-ls", &mut runner, &mut clock, &mut link, &mut bus)
        .unwrap();

    assert_eq!(outcome, CheckOutcome::Updated);
    assert_eq!(
        call_sequence(&runner),
        vec!["enter", "flash:nrf-fw-app-v1.0.2-sct.zip"]
    );

    // Case 2: v2.0.0-1-ls with older BL v3 — flash BL+SD then app.
    let dir2 = TempDir::new("migrate-ls-old-bl");
    write_pair(dir2.path(), "v1.0.2-sct", 4, 3);
    let updater2 = FirmwareUpdater::new(config(dir2.path()));
    let mut runner2 = FakeRunner::scripted(Vec::new());
    let mut clock2 = FakeClock::new();
    let mut link2 = FakeLink::new(Ok(3));
    let mut bus2 = FakeBus::new();

    let outcome2 = updater2
        .check_and_update(
            "v2.0.0-1-ls",
            &mut runner2,
            &mut clock2,
            &mut link2,
            &mut bus2,
        )
        .unwrap();

    assert_eq!(outcome2, CheckOutcome::Updated);
    assert_eq!(
        call_sequence(&runner2),
        vec![
            "enter",
            "flash:nrf-fw-bl-v1.0.2-sct.zip",
            "enter",
            "flash:nrf-fw-app-v1.0.2-sct.zip",
        ]
    );
}
