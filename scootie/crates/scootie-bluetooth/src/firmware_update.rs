//! nRF52 DFU flashing: bootloader-dependent staged plan, subprocess timeouts,
//! retries, reboot wait and reconnect, with power-inhibitor and fault reporting.
//!
//! Every side effect lives behind a seam so the state machine is host-testable:
//! [`Runner`] executes DFU tools, [`Clock`] owns all waits, [`LinkControl`]
//! suspends/reopens the UART and probes the bootloader, and [`DfuBus`] carries
//! status, the `power:inhibits` member and the `ble` fault. The real serial
//! flash is hardware-gated; tests drive the seams with fakes.

use std::cell::RefCell;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::dfu::{self, DfuStage, ZipPair};

// ------------------------------------------------------------------ constants

/// The DFU bootloader and the tooling only speak this rate.
pub const DFU_BAUD: u32 = 115_200;

pub const STATUS_IDLE: &str = "idle";
pub const STATUS_CHECKING: &str = "checking";
pub const STATUS_UPDATING: &str = "updating";
pub const STATUS_RECOVERING: &str = "recovering";
pub const STATUS_SUCCESS: &str = "success";
pub const STATUS_ERROR: &str = "error";
pub const STATUS_FAILED_MANIFEST: &str = "failed:manifest";
pub const STATUS_FAILED_NRFUPDATE: &str = "failed:nrfupdate";
pub const STATUS_FAILED_DFU: &str = "failed:dfu";
pub const STATUS_FAILED_RECONNECT: &str = "failed:reconnect";
/// A `firmware-update-file:` path that is missing, not a regular file or
/// unreadable: the request is refused before the DFU tool runs.
pub const STATUS_FAILED_FILE: &str = "failed:file";

pub const FAULT_GROUP: &str = "ble";
pub const FAULT_FIRMWARE_UPDATE: u16 = 3;

pub const INHIBIT_ID: &str = "ble-dfu";
pub const POWER_STATE_RUNNING: &str = "running";

/// Bounds on the external tools: backstops against a hung subprocess, not
/// expected durations.
pub const DFU_ENTER_TIMEOUT_MS: u64 = 180_000;
pub const DFU_FLASH_TIMEOUT_MS: u64 = 600_000;
pub const BOOTLOADER_PROBE_TIMEOUT_MS: u64 = 2_000;
pub const REBOOT_WAIT_MS: u64 = 20_000;
pub const RECONNECT_DELAY_MS: u64 = 2_000;
pub const DATA_STREAM_SETTLE_MS: u64 = 200;
pub const CLOSE_SETTLE_MS: u64 = 500;

// ------------------------------------------------------------------ seams

/// One subprocess invocation. The program is separate from its arguments so a
/// fake can assert the exact argv a real `Command` would receive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessCommand {
    pub program: String,
    pub args: Vec<String>,
}

impl ProcessCommand {
    pub fn new(program: &str, args: &[&str]) -> Self {
        ProcessCommand {
            program: program.to_string(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Success { output: String },
    Failed { code: Option<i32>, output: String },
    TimedOut { output: String },
}

/// Executes a DFU tool with a hard deadline. Implementations must kill the
/// child on timeout; a `TimedOut` outcome reports that the deadline fired.
pub trait Runner {
    fn run(&mut self, command: &ProcessCommand, timeout_ms: u64) -> RunOutcome;
}

/// All waits in the state machine. Tests advance a virtual clock instead of
/// sleeping.
pub trait Clock {
    fn sleep_ms(&mut self, ms: u64);
    fn now_unix(&self) -> u64;
}

/// Typed error for DFU link control, bus queries, and external tool execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FirmwareUpdateError {
    Link(String),
    Bus(String),
    ToolTimedOut {
        tool: &'static str,
        timeout_s: u64,
        output: String,
    },
    ToolFailed {
        tool: &'static str,
        code: Option<i32>,
        output: String,
    },
}

impl fmt::Display for FirmwareUpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Link(msg) | Self::Bus(msg) => f.write_str(msg),
            Self::ToolTimedOut {
                tool,
                timeout_s,
                output,
            } => write!(f, "{tool} timed out after {timeout_s}s: {output}"),
            Self::ToolFailed { tool, code, output } => {
                write!(f, "{tool} exited with {code:?}: {output}")
            }
        }
    }
}

impl std::error::Error for FirmwareUpdateError {}

/// The UART state machine: exclusive ownership during DFU, bootloader probe,
/// and the reconnection that returns ownership to normal link management.
pub trait LinkControl {
    fn suspend(&mut self);
    fn ensure_baud(&mut self, baud: u32) -> Result<(), FirmwareUpdateError>;
    fn stop_data_stream(&mut self) -> Result<(), FirmwareUpdateError>;
    fn stop_subscriptions(&mut self);
    fn close(&mut self) -> Result<(), FirmwareUpdateError>;
    fn reconnect(&mut self) -> Result<(), FirmwareUpdateError>;
    fn subscribe(&mut self);
    /// `GET_FIRMWARE_VERSION` for the bootloader image over the serial port.
    fn probe_bootloader_version(&mut self, timeout_ms: u64) -> Result<u32, FirmwareUpdateError>;
}

/// The `power:inhibits` entry pm-service watches while a flash is running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InhibitRecord {
    pub id: String,
    pub who: String,
    pub what: String,
    pub why: String,
    pub kind: String,
    pub duration: i64,
    pub created: u64,
}

impl InhibitRecord {
    pub fn for_firmware(version: &str, created: u64) -> Self {
        InhibitRecord::with_why(format!("flashing nRF52 firmware to {version}"), created)
    }

    /// Single-zip path: name the file, not a parsed version.
    pub fn for_firmware_file(file_name: &str, created: u64) -> Self {
        InhibitRecord::with_why(format!("flashing nRF52 firmware from {file_name}"), created)
    }

    fn with_why(why: String, created: u64) -> Self {
        InhibitRecord {
            id: INHIBIT_ID.to_string(),
            who: "bluetooth-service".to_string(),
            what: "nrf52-firmware-update".to_string(),
            why,
            kind: "block".to_string(),
            duration: 0,
            created,
        }
    }
}

/// External bus effects: the visible update status, the power inhibitor, the
/// power-manager state gate and the firmware-update fault.
pub trait DfuBus {
    fn set_status(&mut self, status: &str);
    fn set_inhibitor(&mut self, record: &InhibitRecord);
    fn clear_inhibitor(&mut self);
    fn power_state(&mut self) -> Result<String, FirmwareUpdateError>;
    fn raise_fault(&mut self, message: &str);
    fn clear_fault(&mut self);
}

// ------------------------------------------------------------------ real seams

/// Real subprocess runner. Output is redirected to a temp file so polling for
/// the deadline cannot deadlock on a full pipe, and a timed-out child is killed
/// before its output is collected.
#[derive(Debug, Default)]
pub struct ProcessRunner;

static LOG_SEQ: AtomicU64 = AtomicU64::new(0);

impl Runner for ProcessRunner {
    fn run(&mut self, command: &ProcessCommand, timeout_ms: u64) -> RunOutcome {
        let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
        let log_path =
            std::env::temp_dir().join(format!("scootie-dfu-{}-{seq}.log", std::process::id()));
        let log = match fs::File::create(&log_path) {
            Ok(f) => f,
            Err(e) => {
                return RunOutcome::Failed {
                    code: None,
                    output: format!("cannot create log file: {e}"),
                }
            }
        };
        let stderr = match log.try_clone() {
            Ok(f) => f,
            Err(e) => {
                return RunOutcome::Failed {
                    code: None,
                    output: format!("cannot duplicate log file: {e}"),
                }
            }
        };

        let mut child = match Command::new(&command.program)
            .args(&command.args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr))
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let _ = fs::remove_file(&log_path);
                return RunOutcome::Failed {
                    code: None,
                    output: format!("failed to spawn {}: {e}", command.program),
                };
            }
        };

        let started = Instant::now();
        let deadline = Duration::from_millis(timeout_ms);
        let outcome = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    break if status.success() {
                        RunOutcome::Success {
                            output: read_log(&log_path),
                        }
                    } else {
                        RunOutcome::Failed {
                            code: status.code(),
                            output: read_log(&log_path),
                        }
                    };
                }
                Ok(None) if started.elapsed() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break RunOutcome::TimedOut {
                        output: read_log(&log_path),
                    };
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break RunOutcome::Failed {
                        code: None,
                        output: format!("wait failed: {e}"),
                    };
                }
            }
        };
        let _ = fs::remove_file(&log_path);
        outcome
    }
}

fn read_log(path: &Path) -> String {
    let mut out = String::new();
    if let Ok(mut f) = fs::File::open(path) {
        let _ = f.read_to_string(&mut out);
    }
    out
}

#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    fn now_unix(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

// ------------------------------------------------------------------ config

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareUpdateConfig {
    pub firmware_dir: PathBuf,
    pub nrfupdate_script: PathBuf,
    pub serial_device: String,
    pub max_stage_attempts: u32,
    pub dfu_cooldown_s: u32,
    pub enter_timeout_ms: u64,
    pub flash_timeout_ms: u64,
    pub probe_timeout_ms: u64,
    pub reboot_wait_ms: u64,
    pub reconnect_delay_ms: u64,
    pub data_stream_settle_ms: u64,
    pub close_settle_ms: u64,
}

impl Default for FirmwareUpdateConfig {
    fn default() -> Self {
        FirmwareUpdateConfig {
            firmware_dir: PathBuf::from("/usr/share/nrf-fw"),
            nrfupdate_script: PathBuf::from("/usr/share/nrf-fw/nrfupdate.py"),
            serial_device: "/dev/ttymxc1".to_string(),
            max_stage_attempts: 3,
            dfu_cooldown_s: 5,
            enter_timeout_ms: DFU_ENTER_TIMEOUT_MS,
            flash_timeout_ms: DFU_FLASH_TIMEOUT_MS,
            probe_timeout_ms: BOOTLOADER_PROBE_TIMEOUT_MS,
            reboot_wait_ms: REBOOT_WAIT_MS,
            reconnect_delay_ms: RECONNECT_DELAY_MS,
            data_stream_settle_ms: DATA_STREAM_SETTLE_MS,
            close_settle_ms: CLOSE_SETTLE_MS,
        }
    }
}

// ------------------------------------------------------------------ failures

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DfuFailure {
    /// Status to publish for this failure; `idle` means the flash never started.
    pub status: &'static str,
    pub message: String,
}

impl DfuFailure {
    fn new(status: &'static str, message: impl Into<String>) -> Self {
        DfuFailure {
            status,
            message: message.into(),
        }
    }
}

impl fmt::Display for DfuFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.status, self.message)
    }
}

impl std::error::Error for DfuFailure {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The installed version is current.
    UpToDate,
    Updated,
    /// No pair on disk, a check already running, or a convergence guard fired.
    Skipped,
}

// ------------------------------------------------------------------ updater

pub struct FirmwareUpdater {
    config: FirmwareUpdateConfig,
    last_flashed_version: RefCell<Option<String>>,
    /// Single-flight guard for the version-triggered check. Atomic so a check
    /// started from inside a running update observes it.
    in_progress: AtomicBool,
}

impl FirmwareUpdater {
    pub fn new(config: FirmwareUpdateConfig) -> Self {
        let config = FirmwareUpdateConfig {
            max_stage_attempts: config.max_stage_attempts.max(1),
            ..config
        };
        FirmwareUpdater {
            config,
            last_flashed_version: RefCell::new(None),
            in_progress: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> &FirmwareUpdateConfig {
        &self.config
    }

    /// Compare the running application version against the newest shipped pair
    /// and flash it when newer (including migrating unsuffixed/`-ls` firmware
    /// to `-sct`). Reflashing the same pair is refused once the nRF still
    /// reports an older or non-`-sct` version to avoid an endless loop.
    pub fn check_and_update(
        &self,
        current_version: &str,
        runner: &mut dyn Runner,
        clock: &mut dyn Clock,
        link: &mut dyn LinkControl,
        bus: &mut dyn DfuBus,
    ) -> Result<CheckOutcome, DfuFailure> {
        if self.in_progress.swap(true, Ordering::SeqCst) {
            return Ok(CheckOutcome::Skipped);
        }
        let result = self.check_and_update_inner(current_version, runner, clock, link, bus);
        self.in_progress.store(false, Ordering::SeqCst);
        result
    }

    fn check_and_update_inner(
        &self,
        current_version: &str,
        runner: &mut dyn Runner,
        clock: &mut dyn Clock,
        link: &mut dyn LinkControl,
        bus: &mut dyn DfuBus,
    ) -> Result<CheckOutcome, DfuFailure> {
        bus.set_status(STATUS_CHECKING);

        let current = dfu::FirmwareVersion::parse(current_version).map_err(|e| {
            bus.set_status(STATUS_IDLE);
            DfuFailure::new(STATUS_IDLE, format!("failed to parse current version: {e}"))
        })?;

        let pair = match dfu::find_latest_zip_pair(&self.config.firmware_dir) {
            Some(pair) => pair,
            None => {
                bus.set_status(STATUS_IDLE);
                return Ok(CheckOutcome::Skipped);
            }
        };
        let latest = dfu::FirmwareVersion::parse(&pair.version).map_err(|e| {
            bus.set_status(STATUS_IDLE);
            DfuFailure::new(
                STATUS_IDLE,
                format!("parsing zip pair version {:?}: {e}", pair.version),
            )
        })?;

        if !latest.is_newer_than(&current) {
            *self.last_flashed_version.borrow_mut() = None;
            bus.set_status(STATUS_IDLE);
            return Ok(CheckOutcome::UpToDate);
        }

        if self.last_flashed_version.borrow().as_deref() == Some(pair.version.as_str()) {
            bus.set_status(STATUS_ERROR);
            return Ok(CheckOutcome::Skipped);
        }

        *self.last_flashed_version.borrow_mut() = Some(pair.version.clone());
        self.run_staged_update(&pair, STATUS_UPDATING, runner, clock, link, bus)?;
        Ok(CheckOutcome::Updated)
    }

    /// Flash the newest zip on disk without a version comparison. The caller
    /// has already decided that the device must be reprogrammed. A complete
    /// pair takes the staged flow, anything else (a `-full-` package or an
    /// orphan half) is flashed one shot. With nothing on disk the status is
    /// left alone.
    pub fn force_update(
        &self,
        runner: &mut dyn Runner,
        clock: &mut dyn Clock,
        link: &mut dyn LinkControl,
        bus: &mut dyn DfuBus,
    ) -> Result<(), DfuFailure> {
        let Some(path) = latest_firmware_path(&self.config.firmware_dir) else {
            return Ok(());
        };
        self.perform_update(&path, runner, clock, link, bus)
    }

    /// Flash one zip by path. A path that names one half of a shipped pair
    /// flashes the pair through the staged flow; any other zip (a `-full-`
    /// package, or a half whose sibling is missing) is flashed as one shot
    /// with no version decisions.
    pub fn perform_update(
        &self,
        firmware_path: &Path,
        runner: &mut dyn Runner,
        clock: &mut dyn Clock,
        link: &mut dyn LinkControl,
        bus: &mut dyn DfuBus,
    ) -> Result<(), DfuFailure> {
        if let Some(pair) = pair_beside(firmware_path) {
            return self.run_staged_update(&pair, STATUS_UPDATING, runner, clock, link, bus);
        }
        self.run_single_zip_update(firmware_path, runner, clock, link, bus)
    }

    /// Startup recovery for a device stuck in the bootloader: flash the newest
    /// pair and bring the service back up through the reconnect path.
    pub fn recover_from_dfu(
        &self,
        runner: &mut dyn Runner,
        clock: &mut dyn Clock,
        link: &mut dyn LinkControl,
        bus: &mut dyn DfuBus,
    ) -> Result<(), DfuFailure> {
        let pair = dfu::find_latest_zip_pair(&self.config.firmware_dir).ok_or_else(|| {
            bus.set_status(STATUS_IDLE);
            DfuFailure::new(STATUS_IDLE, "no firmware zip pair found for recovery")
        })?;
        self.run_staged_update(&pair, STATUS_RECOVERING, runner, clock, link, bus)
    }

    fn run_staged_update(
        &self,
        pair: &ZipPair,
        initial_status: &'static str,
        runner: &mut dyn Runner,
        clock: &mut dyn Clock,
        link: &mut dyn LinkControl,
        bus: &mut dyn DfuBus,
    ) -> Result<(), DfuFailure> {
        bus.set_status(initial_status);
        let inhibit = InhibitRecord::for_firmware(&pair.version, clock.now_unix());
        bus.set_inhibitor(&inhibit);
        let result = self.run_staged_update_inner(pair, runner, clock, link, bus);
        bus.clear_inhibitor();
        result
    }

    fn run_staged_update_inner(
        &self,
        pair: &ZipPair,
        runner: &mut dyn Runner,
        clock: &mut dyn Clock,
        link: &mut dyn LinkControl,
        bus: &mut dyn DfuBus,
    ) -> Result<(), DfuFailure> {
        // The inhibitor blocks transitions evaluated from now on; it cannot
        // recall one already committed. Read the state after setting it and
        // bail before the UART is taken over if a transition is in flight.
        if let Ok(state) = bus.power_state() {
            if !state.is_empty() && state != POWER_STATE_RUNNING {
                bus.set_status(STATUS_IDLE);
                return Err(DfuFailure::new(
                    STATUS_IDLE,
                    format!("aborting DFU: power transition already in progress (power-manager state={state:?})"),
                ));
            }
        }

        let bl_info = dfu::parse_zip_dfu_info(&pair.bl_path).map_err(|e| {
            bus.set_status(STATUS_FAILED_MANIFEST);
            DfuFailure::new(
                STATUS_FAILED_MANIFEST,
                format!("parsing {}: {e}", pair.bl_path.display()),
            )
        })?;
        let bl_target = bl_info.bootloader().ok_or_else(|| {
            bus.set_status(STATUS_FAILED_MANIFEST);
            DfuFailure::new(
                STATUS_FAILED_MANIFEST,
                format!("no bootloader image in {}", pair.bl_path.display()),
            )
        })?;

        let app_info = dfu::parse_zip_dfu_info(&pair.app_path).map_err(|e| {
            bus.set_status(STATUS_FAILED_MANIFEST);
            DfuFailure::new(
                STATUS_FAILED_MANIFEST,
                format!("parsing {}: {e}", pair.app_path.display()),
            )
        })?;
        let app_target = app_info.application().ok_or_else(|| {
            bus.set_status(STATUS_FAILED_MANIFEST);
            DfuFailure::new(
                STATUS_FAILED_MANIFEST,
                format!("no application image in {}", pair.app_path.display()),
            )
        })?;

        // Take exclusive ownership of the line before handing it to the tools.
        link.suspend();
        if link.ensure_baud(DFU_BAUD).is_err() {
            // A stuck high baud only slows DFU entry down; the tools still try.
        }
        let _ = link.stop_data_stream();
        clock.sleep_ms(self.config.data_stream_settle_ms);

        link.stop_subscriptions();
        let _ = link.close();
        clock.sleep_ms(self.config.close_settle_ms);

        if let Err(message) = self.enter_dfu(runner) {
            bus.set_status(STATUS_FAILED_NRFUPDATE);
            bus.raise_fault(&format!("DFU mode entry failed: {message}"));
            self.attempt_reconnect(clock, link);
            return Err(DfuFailure::new(
                STATUS_FAILED_NRFUPDATE,
                format!("failed to enter DFU mode: {message}"),
            ));
        }

        // Probe failure is not fatal: queue the bootloader stage and treat
        // Nordic Extended Error 0x05 (already current) as a clean skip.
        let current_bl = match link.probe_bootloader_version(self.config.probe_timeout_ms) {
            Ok(v) => {
                log::info!(
                    "nRF52 bootloader version probed: {v} (target BL={})",
                    bl_target.fw_version
                );
                v
            }
            Err(e) => {
                log::warn!("nRF52 bootloader version probe failed ({e}); queuing bootloader stage");
                0
            }
        };

        let plan = dfu::build_dfu_plan(
            pair,
            current_bl,
            bl_target.fw_version,
            app_target.fw_version,
        );
        log::info!("nRF52 DFU plan: {}", plan.summary());
        for (idx, stage) in plan.stages.iter().enumerate() {
            if let Err(failure) = self.run_stage_with_retry(stage, idx, runner) {
                let status = match failure.phase {
                    StagePhase::Enter => STATUS_FAILED_NRFUPDATE,
                    StagePhase::Flash => STATUS_FAILED_DFU,
                };
                bus.set_status(status);
                bus.raise_fault(&format!(
                    "DFU stage {}/{} ({}) failed: {}",
                    idx + 1,
                    plan.stages.len(),
                    stage.label,
                    failure.message
                ));
                self.attempt_reconnect(clock, link);
                return Err(DfuFailure::new(status, failure.message));
            }
        }

        clock.sleep_ms(self.config.reboot_wait_ms);
        if let Err(e) = link.reconnect() {
            bus.set_status(STATUS_FAILED_RECONNECT);
            bus.raise_fault(&format!("reconnect after update failed: {e}"));
            return Err(DfuFailure::new(
                STATUS_FAILED_RECONNECT,
                format!("failed to reconnect after update: {e}"),
            ));
        }
        link.subscribe();
        bus.clear_fault();
        bus.set_status(STATUS_SUCCESS);
        Ok(())
    }

    fn enter_dfu(&self, runner: &mut dyn Runner) -> Result<(), FirmwareUpdateError> {
        let script = self.config.nrfupdate_script.to_string_lossy().into_owned();
        let device = self.config.serial_device.as_str();
        let command = ProcessCommand::new(
            "python3",
            &[script.as_str(), "-p", device, "--dfu", "usock"],
        );
        map_run(
            runner.run(&command, self.config.enter_timeout_ms),
            "nrfupdate.py",
            self.config.enter_timeout_ms,
        )
    }

    fn run_nordic_dfu(
        &self,
        path: &Path,
        runner: &mut dyn Runner,
    ) -> Result<(), FirmwareUpdateError> {
        let path = path.to_string_lossy().into_owned();
        let device = self.config.serial_device.as_str();
        let cooldown = self.config.dfu_cooldown_s.to_string();
        let command = ProcessCommand::new(
            "python3",
            &[
                "-m",
                "nordicsemi",
                "dfu",
                "serial",
                "-p",
                device,
                "-pkg",
                path.as_str(),
                "-cd",
                cooldown.as_str(),
            ],
        );
        map_run(
            runner.run(&command, self.config.flash_timeout_ms),
            "nordic DFU",
            self.config.flash_timeout_ms,
        )
    }

    fn run_stage_with_retry(
        &self,
        stage: &DfuStage,
        stage_idx: usize,
        runner: &mut dyn Runner,
    ) -> Result<(), StageFailure> {
        let attempts = self.config.max_stage_attempts.max(1);
        let mut last = StageFailure {
            phase: StagePhase::Enter,
            message: "no attempt ran".to_string(),
        };

        for attempt in 1..=attempts {
            // The first stage inherits the DFU entry performed before the plan.
            // Every other (stage, attempt) pair re-enters: a failed flash can
            // leave the bootloader in an unknown state.
            if !(stage_idx == 0 && attempt == 1) {
                if let Err(err) = self.enter_dfu(runner) {
                    last = StageFailure {
                        phase: StagePhase::Enter,
                        message: err.to_string(),
                    };
                    continue;
                }
            }
            match self.run_nordic_dfu(&stage.path, runner) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if stage.label == "bootloader+softdevice" && is_version_too_low_error(&err) {
                        log::info!(
                            "nRF52 bootloader already current (Extended Error 0x05); continuing with application"
                        );
                        return Ok(());
                    }
                    last = StageFailure {
                        phase: StagePhase::Flash,
                        message: err.to_string(),
                    };
                }
            }
        }
        Err(last)
    }

    /// Single-zip flow: one zip, entered and flashed once, no plan and no
    /// bootloader probe. Only reachable through [`Self::perform_update`].
    fn run_single_zip_update(
        &self,
        firmware_path: &Path,
        runner: &mut dyn Runner,
        clock: &mut dyn Clock,
        link: &mut dyn LinkControl,
        bus: &mut dyn DfuBus,
    ) -> Result<(), DfuFailure> {
        let file_name = firmware_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        bus.set_status(STATUS_UPDATING);
        bus.set_inhibitor(&InhibitRecord::for_firmware_file(
            &file_name,
            clock.now_unix(),
        ));
        let result = self.run_single_zip_update_inner(firmware_path, runner, clock, link, bus);
        bus.clear_inhibitor();
        result
    }

    fn run_single_zip_update_inner(
        &self,
        firmware_path: &Path,
        runner: &mut dyn Runner,
        clock: &mut dyn Clock,
        link: &mut dyn LinkControl,
        bus: &mut dyn DfuBus,
    ) -> Result<(), DfuFailure> {
        link.suspend();
        if link.ensure_baud(DFU_BAUD).is_err() {
            // A stuck high baud only slows DFU entry down; the tools still try.
        }
        let _ = link.stop_data_stream();
        clock.sleep_ms(self.config.data_stream_settle_ms);

        link.stop_subscriptions();
        let _ = link.close();
        clock.sleep_ms(self.config.close_settle_ms);

        if let Err(message) = self.enter_dfu(runner) {
            bus.set_status(STATUS_FAILED_NRFUPDATE);
            bus.raise_fault(&format!("DFU mode entry failed: {message}"));
            self.attempt_reconnect(clock, link);
            return Err(DfuFailure::new(
                STATUS_FAILED_NRFUPDATE,
                format!("failed to enter DFU mode: {message}"),
            ));
        }

        if let Err(message) = self.run_nordic_dfu(firmware_path, runner) {
            bus.set_status(STATUS_FAILED_DFU);
            bus.raise_fault(&format!("Nordic DFU failed: {message}"));
            self.attempt_reconnect(clock, link);
            return Err(DfuFailure::new(
                STATUS_FAILED_DFU,
                format!("DFU failed: {message}"),
            ));
        }
        clock.sleep_ms(self.config.reboot_wait_ms);
        if let Err(e) = link.reconnect() {
            bus.set_status(STATUS_FAILED_RECONNECT);
            bus.raise_fault(&format!("reconnect after update failed: {e}"));
            return Err(DfuFailure::new(
                STATUS_FAILED_RECONNECT,
                format!("failed to reconnect after update: {e}"),
            ));
        }
        link.subscribe();
        bus.clear_fault();
        bus.set_status(STATUS_SUCCESS);
        Ok(())
    }

    fn attempt_reconnect(&self, clock: &mut dyn Clock, link: &mut dyn LinkControl) {
        clock.sleep_ms(self.config.reconnect_delay_ms);
        if link.reconnect().is_ok() {
            link.subscribe();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StagePhase {
    Enter,
    Flash,
}

/// The zip to force-flash: the newest version among *all* `.zip` files, then
/// the first zip name carrying it.
fn latest_firmware_path(dir: &Path) -> Option<PathBuf> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".zip"))
        .collect();
    names.sort();

    let mut best: Option<(dfu::FirmwareVersion, String)> = None;
    for name in &names {
        let Some(raw) = version_from_filename(name) else {
            continue;
        };
        let Ok(parsed) = dfu::FirmwareVersion::parse(&raw) else {
            continue;
        };
        if best
            .as_ref()
            .is_none_or(|(b, _)| parsed.compare_release(b) == std::cmp::Ordering::Greater)
        {
            best = Some((parsed, raw));
        }
    }
    let (_, raw) = best?;
    let bare = raw.strip_prefix('v').unwrap_or(&raw);
    names
        .iter()
        .find(|n| n.contains(&raw) || n.contains(bare))
        .map(|n| dir.join(n))
}

/// The version embedded in a firmware filename: the first `-`-separated field
/// starting with `v`, plus every field after it (`nrf-fw-app-v2.0.0-1-ls.zip`
/// → `v2.0.0-1-ls`).
fn version_from_filename(name: &str) -> Option<String> {
    let stem = name.strip_suffix(".zip")?;
    let parts: Vec<&str> = stem.split('-').collect();
    let start = parts
        .iter()
        .position(|p| p.starts_with('v') && p.len() > 1)?;
    Some(parts[start..].join("-"))
}

/// The sibling pair for a `-bl-`/`-app-` zip, when both halves are on disk.
fn pair_beside(path: &Path) -> Option<ZipPair> {
    let name = path.file_name()?.to_string_lossy();
    let (prefix, version) = split_pair_name(&name)?;
    let dir = path.parent().unwrap_or_else(|| Path::new(""));
    let bl_path = dir.join(format!("{prefix}-bl-{version}.zip"));
    let app_path = dir.join(format!("{prefix}-app-{version}.zip"));
    if bl_path.is_file() && app_path.is_file() {
        Some(ZipPair {
            version,
            bl_path,
            app_path,
        })
    } else {
        None
    }
}

/// `<prefix>-(bl|app)-<version>.zip` → `(prefix, version)`, taking the
/// rightmost separator whose tail is a `v…` version. Note: mirrors the
/// private `dfu::split_dfu_name`; expose that one when another caller needs it.
fn split_pair_name(name: &str) -> Option<(String, String)> {
    let stem = name.strip_suffix(".zip")?;
    let mut best: Option<(usize, &str)> = None;
    for sep in ["-bl-", "-app-"] {
        let mut from = 0;
        while let Some(rel) = stem[from..].find(sep) {
            let idx = from + rel;
            let version = &stem[idx + sep.len()..];
            if idx > 0
                && version.len() > 1
                && version.starts_with('v')
                && best.is_none_or(|(b, _)| idx > b)
            {
                best = Some((idx, version));
            }
            from = idx + 1;
        }
    }
    best.map(|(idx, version)| (stem[..idx].to_string(), version.to_string()))
}

#[derive(Debug)]
struct StageFailure {
    phase: StagePhase,
    message: String,
}

fn is_version_too_low_error(err: &FirmwareUpdateError) -> bool {
    match err {
        FirmwareUpdateError::ToolFailed { output, .. } => {
            output.contains("Extended Error 0x05")
                || output.contains("The firmware version is too low")
        }
        _ => false,
    }
}

fn map_run(
    outcome: RunOutcome,
    tool: &'static str,
    timeout_ms: u64,
) -> Result<(), FirmwareUpdateError> {
    match outcome {
        RunOutcome::Success { .. } => Ok(()),
        RunOutcome::TimedOut { output } => Err(FirmwareUpdateError::ToolTimedOut {
            tool,
            timeout_s: timeout_ms / 1000,
            output: output.trim().to_string(),
        }),
        RunOutcome::Failed { code, output } => Err(FirmwareUpdateError::ToolFailed {
            tool,
            code,
            output: output.trim().to_string(),
        }),
    }
}
