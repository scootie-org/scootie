//! `scootie-bluetooth` — the Bluetooth service.
//!
//! Owns the nRF52 USOCK link, the 2-minute check-in that keeps the board alive,
//! vehicle/battery/power state mirroring onto the nRF, and the muxed BLE tunnel
//! (`0xB6`/`0xB7`/`0xB8`/`0xB9`: CBOR CTRL RPCs, TELEM deltas, BULK file
//! transfers, and OTA) over the typed bus. The service runs as one explicit,
//! virtual-clock-driven state machine with no hidden background timers:
//!
//! ```text
//! let mut svc = Service::new(Config::default());
//! svc.start(0, &mut bus, &mut link)?;          // bus first, then UART + check-in
//! svc.pump(&mut bus, &mut link)?;              // drain the link, forward state
//! svc.advance_to(120_000, &mut bus, &mut link); // drive deadlines and tunnel ticks
//! ```

mod calendar;

pub mod ble_cbor;
pub mod bulk;
pub mod cbor;
pub mod consts;
pub mod dfu;
pub mod firmware_update;
pub mod link;
pub mod mux;
pub mod ota;
pub mod root_password;
pub mod rpc;
pub mod service;
pub mod shares;
pub mod signal_registry;
pub mod staging;
pub mod telemetry;
pub mod usock;

pub use service::{Config, Service};

// ---------------------------------------------------------------------------
// Applet entry point
// ---------------------------------------------------------------------------
//
// `scootie-bluetooth` — the shipped service entry point.
//
// Connects to the scootie broker **first** (with no bus connection the service
// exits FATAL before ever opening the UART, allowing the board to power-cycle
// on the nRF's 2-minute timer), then opens the nRF52 USOCK port, runs the init
// sequence — which carries the check-in — and pumps the link.
//
// The real `/dev/ttymxc1` USOCK framing is the hardware-in-the-loop seam, so
// the on-target backend opens the board's UART and the harness replaces only
// the wire with its scripted peer.

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use scootie_bus::args::{Arg, ArgError, Parser};
use scootie_bus::{poll_wait, sleep_budget, StopHandle, WakePipe};

use crate::firmware_update::DFU_BAUD;
use crate::link::{LinkError, NrfLink};

/// Set from the handler; the run loop performs the shutdown.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Idle cap: the service polls forwarded bus fields every pass. Link
/// keepalive/negotiation deadlines pull it lower.
const IDLE_CAP_MS: u64 = 500;

/// The on-target UART backend: `/dev/ttymxc1`, 8N1 raw, no flow control.
///
/// Opening first clears the attributes at 9600, then reopens at the link rate.
/// The read side is non-blocking (`poll` with a zero timeout) because
/// [`Service::pump`] calls it on every [`Service::advance_to`] pass (bounded by
/// [`IDLE_CAP_MS`] and armed protocol deadlines).
struct Ttymxc1 {
    device: String,
    baud: u32,
    fd: Option<RawFd>,
}

impl Ttymxc1 {
    fn speed(baud: u32) -> Result<libc::speed_t, LinkError> {
        match baud {
            9_600 => Ok(libc::B9600),
            115_200 => Ok(libc::B115200),
            1_000_000 => Ok(libc::B1000000),
            other => Err(LinkError(format!("unsupported USOCK baud rate {other}"))),
        }
    }

    fn configure(&self, fd: RawFd, baud: u32) -> Result<(), LinkError> {
        let mut tio: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut tio) } != 0 {
            return Err(LinkError(format!(
                "tcgetattr {}: {}",
                self.device,
                io::Error::last_os_error()
            )));
        }
        unsafe { libc::cfmakeraw(&mut tio) };
        tio.c_cflag |= libc::CLOCAL | libc::CREAD;
        tio.c_cflag &= !libc::CRTSCTS;
        tio.c_cflag &= !libc::CSTOPB;
        tio.c_cflag &= !libc::PARENB;
        tio.c_cflag = (tio.c_cflag & !libc::CSIZE) | libc::CS8;
        tio.c_cc[libc::VMIN] = 0;
        tio.c_cc[libc::VTIME] = 0;
        let speed = Self::speed(baud)?;
        if unsafe { libc::cfsetispeed(&mut tio, speed) } != 0
            || unsafe { libc::cfsetospeed(&mut tio, speed) } != 0
        {
            return Err(LinkError(format!(
                "cfset*speed {}: {}",
                self.device,
                io::Error::last_os_error()
            )));
        }
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &tio) } != 0 {
            return Err(LinkError(format!(
                "tcsetattr {}: {}",
                self.device,
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn open_fd(&self, baud: u32) -> Result<RawFd, LinkError> {
        let path = CString::new(self.device.as_str())
            .map_err(|_| LinkError("serial device path contains NUL".into()))?;
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(LinkError(format!(
                "open {}: {}",
                self.device,
                io::Error::last_os_error()
            )));
        }
        if let Err(e) = self.configure(fd, baud) {
            unsafe { libc::close(fd) };
            return Err(e);
        }
        Ok(fd)
    }

    /// Clear the port's UART attributes: open at 9600, close, settle, reopen.
    fn clear_attributes(&self) -> Result<(), LinkError> {
        let fd = self.open_fd(9_600)?;
        unsafe { libc::close(fd) };
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    }

    fn open_at(&mut self, baud: u32) -> Result<(), LinkError> {
        self.close();
        self.clear_attributes()?;
        self.fd = Some(self.open_fd(baud)?);
        Ok(())
    }

    fn raw_fd(&self) -> Option<RawFd> {
        self.fd
    }
}

/// A one-byte reader bounded by a deadline, for the SLIP probe.
struct DeadlineReader {
    fd: RawFd,
    deadline: Instant,
}

impl io::Read for DeadlineReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(0);
            }
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            let r = unsafe { libc::poll(&mut pfd, 1, timeout) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if r == 0 {
                continue;
            }
            if usock::poll_link_failure(pfd.revents) {
                return Ok(0);
            }
            let n =
                unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    continue;
                }
                return Err(e);
            }
            return Ok(n as usize);
        }
    }
}

/// The UART fd as a non-blocking writer for [`usock::write_all_bounded`].
struct FdWriter(RawFd);

impl usock::RawWriter for FdWriter {
    fn write_some(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            let n =
                unsafe { libc::write(self.0, bytes.as_ptr() as *const libc::c_void, bytes.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            return Ok(n as usize);
        }
    }

    fn wait_writable(&mut self, timeout_ms: i32) -> io::Result<bool> {
        let deadline =
            (timeout_ms > 0).then(|| Instant::now() + Duration::from_millis(timeout_ms as u64));
        loop {
            let wait_ms = match deadline {
                Some(dl) => {
                    let left = dl.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(false);
                    }
                    left.as_millis().clamp(1, i32::MAX as u128) as i32
                }
                None => timeout_ms,
            };
            let mut pfd = libc::pollfd {
                fd: self.0,
                events: libc::POLLOUT,
                revents: 0,
            };
            let r = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if r == 0 {
                return Ok(false);
            }
            if usock::poll_link_failure(pfd.revents) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "USOCK port hung up",
                ));
            }
            return Ok(true);
        }
    }
}

impl NrfLink for Ttymxc1 {
    fn open(&mut self) -> Result<(), LinkError> {
        self.open_at(self.baud)
    }
    fn close(&mut self) {
        if let Some(fd) = self.fd.take() {
            unsafe { libc::close(fd) };
        }
    }
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        let fd = self
            .fd
            .ok_or_else(|| LinkError("USOCK port not open".into()))?;
        usock::write_all_bounded(&mut FdWriter(fd), bytes).map_err(|e| LinkError(e.to_string()))
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        let fd = self
            .fd
            .ok_or_else(|| LinkError("USOCK port not open".into()))?;
        usock::read_nonblocking(fd).map_err(|e| LinkError(e.to_string()))
    }
    fn reopen_at_baud(&mut self, baud: u32) -> Result<(), LinkError> {
        self.baud = baud;
        self.open_at(baud)
    }
    fn probe_bootloader_version(&mut self, timeout_ms: u64) -> Result<u32, String> {
        // A bootloader speaks SLIP at 115200 and cannot answer USOCK. Use a
        // private descriptor so a stale partial frame on the service port is
        // not consumed by the probe.
        let fd = self
            .open_fd(DFU_BAUD)
            .map_err(|e| format!("opening the DFU probe port: {e}"))?;
        let result = (|| {
            let overall_deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100));
            let mut request = vec![dfu::SLIP_END];
            request.extend_from_slice(&dfu::slip_encode(&[
                dfu::NRF_DFU_OP_FIRMWARE_VERSION,
                dfu::NRF_DFU_IMAGE_IDX_BOOTLOADER,
            ]));
            let mut last_err = String::from("no response from bootloader");
            for attempt in 0..3 {
                let now = Instant::now();
                if now >= overall_deadline {
                    break;
                }
                let remaining = overall_deadline.saturating_duration_since(now);
                let slice = remaining / (3 - attempt);
                let attempt_deadline = now + slice.max(Duration::from_millis(150)).min(remaining);
                unsafe { libc::tcflush(fd, libc::TCIOFLUSH) };
                let mut writer = FdWriter(fd);
                if let Err(e) = usock::write_all_bounded(&mut writer, &request) {
                    last_err = format!("writing the bootloader probe: {e}");
                    continue;
                }
                let mut reader = DeadlineReader {
                    fd,
                    deadline: attempt_deadline,
                };
                match dfu::slip_read_packet(&mut reader, 64) {
                    Ok(packet) => match dfu::parse_firmware_version_response(&packet) {
                        Ok(info) => return Ok(info.version),
                        Err(e) => last_err = e.to_string(),
                    },
                    Err(e) => last_err = format!("reading the bootloader probe: {e}"),
                }
            }
            Err(last_err)
        })();
        unsafe { libc::close(fd) };
        result
    }
}

const USAGE: &str = "\
usage: scootie-bluetooth [flags]

  --socket <path>           scootie bus socket (default: the platform default)
  --serial <device>         USOCK serial device (default /dev/ttymxc1)
  --baud <rate>             serial baud rate (default 115200)
  --firmware-dir <dir>      nRF DFU zip directory (default /usr/share/nrf-fw)
  --ota-staging-dir <dir>   BLE OTA staging directory (default /data/ota)
  --log-bundles-dir <dir>   file-transfer log store (default /data/log-bundles)
  --ble-inbox-dir <dir>     file-transfer upload inbox (default /data/ble-files/inbox)
  --nrfupdate <path>        DFU tool the updater execs (default /usr/share/nrf-fw/nrfupdate.py)
  --data-dir <dir>          tunnel state directory (default /data/ble)
  --grants-file <path>      share grants (default <data-dir>/grants.json)
  --auto-update[=bool]      check the shipped nRF firmware on start (default true)
  --no-auto-update          same as --auto-update=false
  --log-level <level>       log verbosity (error, warn, info, debug, trace)
  --version                 print the version and exit
  --help                    print this help and exit
";

fn usage_error(msg: &str) -> ! {
    eprintln!("scootie-bluetooth: {msg}");
    eprint!("{USAGE}");
    std::process::exit(2);
}

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Run(Box<BluetoothArgs>),
    Version,
    Help,
}

#[derive(Debug, PartialEq, Eq)]
struct BluetoothArgs {
    socket: String,
    device: String,
    baud: u32,
    auto_update: bool,
    firmware_dir: String,
    staging_dir: String,
    log_bundles_dir: String,
    ble_inbox_dir: String,
    nrfupdate: String,
    data_dir: String,
    grants_file: Option<String>,
}

fn parse_args(args: &[String]) -> Result<CliAction, ArgError> {
    let mut parsed = BluetoothArgs {
        socket: scootie_bus::DEFAULT_SOCKET.to_string(),
        device: "/dev/ttymxc1".to_string(),
        baud: 115200,
        auto_update: true,
        firmware_dir: crate::consts::DEFAULT_FIRMWARE_DIR.to_string(),
        staging_dir: crate::consts::DEFAULT_STAGING_DIR.to_string(),
        log_bundles_dir: crate::consts::DEFAULT_LOG_BUNDLES_DIR.to_string(),
        ble_inbox_dir: crate::consts::DEFAULT_BLE_INBOX_DIR.to_string(),
        nrfupdate: crate::consts::DEFAULT_NRFUPDATE_SCRIPT.to_string(),
        data_dir: crate::consts::DEFAULT_DATA_DIR.to_string(),
        grants_file: None,
    };
    let mut parser = Parser::from_argv(args).allow_single_dash(true);
    loop {
        match parser.next_arg() {
            Ok(None) => return Ok(CliAction::Run(Box::new(parsed))),
            Err(ArgError::Help) => return Ok(CliAction::Help),
            Err(err) => return Err(err),
            Ok(Some(Arg::Positional(socket))) => {
                // The port's positional form names the bus socket.
                parsed.socket = socket.to_string();
            }
            Ok(Some(Arg::Flag(flag))) => match flag.as_ref() {
                "--socket" => parsed.socket = parser.take_value("--socket")?,
                "--serial" => parsed.device = parser.take_value("--serial")?,
                "--baud" => parsed.baud = parser.take_parsed("--baud")?,
                "--firmware-dir" => parsed.firmware_dir = parser.take_value("--firmware-dir")?,
                "--ota-staging-dir" => {
                    parsed.staging_dir = parser.take_value("--ota-staging-dir")?;
                }
                "--log-bundles-dir" => {
                    parsed.log_bundles_dir = parser.take_value("--log-bundles-dir")?;
                }
                "--ble-inbox-dir" => parsed.ble_inbox_dir = parser.take_value("--ble-inbox-dir")?,
                "--nrfupdate" => parsed.nrfupdate = parser.take_value("--nrfupdate")?,
                "--data-dir" => parsed.data_dir = parser.take_value("--data-dir")?,
                "--grants-file" => parsed.grants_file = Some(parser.take_value("--grants-file")?),
                "--auto-update" => parsed.auto_update = parser.take_bool("--auto-update")?,
                "--no-auto-update" => parsed.auto_update = false,
                "--version" => return Ok(CliAction::Version),
                other => return Err(parser.unknown_flag(other)),
            },
        }
    }
}

/// Run the `bluetooth` applet. `args` is the full argv, `args[0]` being the
/// applet name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    log::info!("starting bluetooth service");
    let BluetoothArgs {
        socket,
        device,
        baud,
        auto_update,
        firmware_dir,
        staging_dir,
        log_bundles_dir,
        ble_inbox_dir,
        nrfupdate,
        data_dir,
        grants_file,
    } = match parse_args(&args) {
        Ok(CliAction::Run(parsed)) => *parsed,
        Ok(CliAction::Version) => {
            println!("scootie-bluetooth {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        Ok(CliAction::Help) => {
            print!("{USAGE}");
            return 0;
        }
        Err(ArgError::UnknownFlag(flag)) => {
            usage_error(&format!("flag provided but not defined: {flag}"))
        }
        Err(err) => usage_error(&err.to_string()),
    };

    let cfg = Config {
        auto_update,
        firmware_dir: firmware_dir.into(),
        staging_dir: staging_dir.into(),
        log_bundles_dir: log_bundles_dir.into(),
        ble_inbox_dir: ble_inbox_dir.into(),
        nrfupdate_script: nrfupdate.into(),
        serial_device: device.clone(),
        data_dir: data_dir.into(),
        grants_file: grants_file.map(Into::into),
        root_password: crate::root_password::RootPasswordPaths::default(),
    };
    // Declared before `service` so any attached mirror thread drops before the
    // wake pipe's read end closes.
    let wake_pipe = match WakePipe::new() {
        Ok(p) => p,
        Err(e) => {
            log::error!("FATAL: failed to create wake pipe: {e}");
            std::process::exit(1);
        }
    };
    let mirror_stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("FATAL: failed to create stop handle: {e}");
            std::process::exit(1);
        }
    };

    let mut service = Service::new(cfg);
    let mut link = Ttymxc1 {
        device: device.clone(),
        baud,
        fd: None,
    };

    // Connect to the bus before anything else. An unreachable bus exits 1.
    let socket_path = std::path::Path::new(&socket);
    let mut bus = match scootie_bus::client::Client::connect(socket_path) {
        Ok(c) => c,
        Err(e) => {
            log::error!("FATAL: cannot reach the bus at {socket}: {e}");
            std::process::exit(1);
        }
    };

    // Push-based state mirror: serves watched state keys, sets, and Q_BLUETOOTH
    // readiness in memory so the event loop makes zero polling broker RPCs.
    let mirror = scootie_bus::StateMirror::start(
        socket_path,
        crate::service::mirror_spec().with_wake(wake_pipe.wake_callback()),
        mirror_stop.clone(),
    );
    let _ = mirror.wait_connected(Duration::from_secs(2));
    service.attach_mirror(mirror);
    service.set_wake_callback(wake_pipe.wake_callback());

    // SIGINT and SIGTERM run the shutdown sequence; s6's `s6-svc -d` sends
    // SIGTERM. The handler records the signal and pokes `mirror_stop`'s
    // eventfd so `poll_wait` wakes immediately while UART teardown stays in
    // normal (non-async-signal) context.
    let (sig_ok, _shutdown_guard) =
        scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &mirror_stop);
    if !sig_ok {
        log::warn!("failed to install SIGTERM/SIGINT shutdown handlers");
    }

    let start = Instant::now();
    if let Err(e) = service.start(0, &mut bus, &mut link) {
        log::error!("FATAL: {e}");
        mirror_stop.stop();
        service.detach_mirror();
        std::process::exit(1);
    }
    log::info!("USOCK open on {device}; running");

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            log::info!("shutting down; disabling nRF data stream");
            service.shutdown(&mut bus, &mut link);
            break;
        }
        wake_pipe.drain();
        let now = start.elapsed().as_millis() as u64;
        service.advance_to(now, &mut bus, &mut link);
        if SHUTDOWN.load(Ordering::SeqCst) {
            continue;
        }
        let sleep = sleep_budget(
            service.next_deadline(),
            start.elapsed().as_millis() as u64,
            IDLE_CAP_MS,
        );
        let uart_fd = link.raw_fd();
        let _ = poll_wait(
            uart_fd.as_slice(),
            wake_pipe.raw_fd(),
            mirror_stop.raw_fd(),
            sleep,
        );
    }
    mirror_stop.stop();
    service.detach_mirror();
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-bluetooth.rs"]
mod bin_tests;
