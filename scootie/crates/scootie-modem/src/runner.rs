//! The shipped modem applet runtime (`scootie_modem::applet_main` and
//! `src/bin/scootie-modem.rs` delegate here).
//!
//! Everything that can be exercised without a broker or a modem board lives
//! here: argument parsing, the SIGTERM/SIGINT stop flag, the tick loop, and the
//! on-target adapters over the service's four hardware seams. The adapters keep
//! their only real seam — the device path — injectable, so a test can drive
//! every delegation with a path that does not exist (the honest "no modem"
//! case) instead of stubbing the system under test.
//!
//! On target: persistent ModemManager D-Bus control, `Netdev` over argv `ip`, the
//! resolver/TCP prober, the recovery ladder over ModemManager reset / sysfs USB rebind /
//! power cycle, and GPS over gpsd + ModemManager AT commands + `chronyc` + s6.
//! Every one of those exchanges is hardware-unverifiable in this environment;
//! with no `/dev/cdc-wdm0` the service publishes `error-state=no-modem` on the
//! first tick and keeps running.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use scootie_bus::mirror::WakeCallback;
use scootie_bus::{
    args::{Arg, Parser},
    poll_wait, sleep_budget, DisconnectPolicy, MirroredClient, StateMirror, StopHandle, WakePipe,
};

use crate::bus::{connect_mirrored_with, Bus, Q_MODEM};

use crate::device::mm::MmControl;
use crate::device::{
    BearerProfile, BearerUsage, LinkDevice, ModemDevice, ModemError, NetProbe, SmsProps, Snapshot,
};
use crate::gps::at::MmAtChannel;
use crate::gps::clock::ChronySetter;
use crate::gps::gpsd::TcpSession;
use crate::gps::{Config as GpsConfig, GpsService, S6Restarter};
use crate::health::probe::Prober;
use crate::link::netdev::{Netdev, RealFs, SystemRunner};
use crate::power::{LinuxPowerLine, ModemPower, RealSleep, ON_PULSE_MS, POWER_CHIP, POWER_LINE};
use crate::recovery::{
    Clock as RecoveryClock, RecoveryDevice, Sysfs, SystemClock, UsbFs, UsbRebind, UsbRecovery,
};
use crate::service::{Service, ServiceConfig};

/// The QMI character device the module exposes (`cdc_wdm`).
pub const QMI_NODE: &str = "/dev/cdc-wdm0";
/// gpsd's local JSON socket.
pub const GPSD_ADDR: &str = "127.0.0.1:2947";
/// Loop idle for fallback polling mode (`run_until_stopped`).
pub const IDLE_MS: u64 = 250;
/// Maximum sleep budget in event-driven mode (`run_with_commands`) when no
/// service deadline is armed.
pub const IDLE_CAP_MS: u64 = 60_000;

/// The parsed command line. Unknown flags are ignored; a bare argument is the
/// socket path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub socket: String,
    pub usage_path: PathBuf,
}

/// Parse `argv` (including the program name).
pub fn parse_args(argv: &[String]) -> Options {
    let mut socket = scootie_bus::DEFAULT_SOCKET.to_string();
    let mut usage_path = ServiceConfig::default().usage_path;
    let mut parser = Parser::from_argv(argv);
    while let Ok(Some(arg)) = parser.next_arg() {
        match arg {
            Arg::Flag(flag) => match flag.as_ref() {
                "--socket" => {
                    if let Ok(v) = parser.take_value("--socket") {
                        socket = v;
                    }
                }
                "--usage-path" => {
                    if let Ok(v) = parser.take_value("--usage-path") {
                        usage_path = PathBuf::from(v);
                    }
                }
                other => {
                    let _ = parser.unknown_flag(other);
                }
            },
            Arg::Positional(pos) => {
                socket = pos.to_string();
            }
        }
    }
    Options { socket, usage_path }
}

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the loop
/// notices at its next iteration and the service shuts down in order.
static STOP: AtomicBool = AtomicBool::new(false);

/// Install the SIGTERM/SIGINT handlers. Returns `false` if the kernel refused
/// (the loop then only stops on a fatal error), so the caller can log it.
pub fn install_stop_handlers() -> bool {
    scootie_bus::sys::install_shutdown_handlers(&STOP)
}

/// The loop's clock. Real on target; a virtual one in tests so the loop never
/// synchronises through wall time.
pub trait Clock {
    fn elapsed_ms(&self) -> u64;
    fn sleep(&self, ms: u64);
}

/// Monotonic time since the service started.
pub struct RealClock(Instant);

impl RealClock {
    pub fn new() -> RealClock {
        RealClock(Instant::now())
    }
}

impl Default for RealClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for RealClock {
    fn elapsed_ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }

    fn sleep(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// One monitor iteration: watch the inputs, then fire every due tick.
pub fn step(
    service: &mut Service,
    bus: &mut dyn Bus,
    dev: &mut dyn ModemDevice,
    link: &mut dyn LinkDevice,
    probe: &mut dyn NetProbe,
    now: u64,
) {
    service.pump(bus, dev, link, probe);
    service.advance_runtime_to(now, bus, dev, link, probe);
}

/// The monitor loop. Exits when `stop` is set; the caller owns the shutdown
/// sequence so the process can still flush and release the inhibitor.
pub fn run_until_stopped(
    service: &mut Service,
    bus: &mut dyn Bus,
    dev: &mut dyn ModemDevice,
    link: &mut dyn LinkDevice,
    probe: &mut dyn NetProbe,
    clock: &dyn Clock,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::SeqCst) {
        step(service, bus, dev, link, probe, clock.elapsed_ms());
        clock.sleep(IDLE_MS);
    }
}

/// Event-driven monitor loop: drains `scooter:modem` commands delivered by the
/// dedicated watcher thread (clearing the preempt flag before `disable_modem`
/// so cleanup D-Bus calls run to completion), wakes immediately on `WakePipe`
/// (state deltas, `Q_SMS` readiness, or `Q_MODEM` commands) or `StopHandle`,
/// and otherwise sleeps until `service.next_deadline()` (capped at `IDLE_CAP_MS`).
#[allow(clippy::too_many_arguments)]
pub fn run_with_commands(
    service: &mut Service,
    bus: &mut dyn Bus,
    dev: &mut dyn ModemDevice,
    link: &mut dyn LinkDevice,
    probe: &mut dyn NetProbe,
    clock: &dyn Clock,
    stop: &AtomicBool,
    stop_handle: &StopHandle,
    wake_pipe: &WakePipe,
    cancel: &Arc<AtomicBool>,
    cmds: &mpsc::Receiver<String>,
) {
    let mut queued: Option<String> = None;
    while !stop.load(Ordering::SeqCst) && !stop_handle.is_stopped() {
        // Drain before checking commands and bus state so any event arriving
        // mid-pass leaves a byte in the pipe for the `poll_wait` below.
        wake_pipe.drain();
        let mut pending = Vec::new();
        if let Some(cmd) = queued.take() {
            pending.push(cmd);
        }
        while let Ok(cmd) = cmds.try_recv() {
            pending.push(cmd);
        }
        if !pending.is_empty() {
            // Clear the preempt flag before running command handlers so
            // `disable_modem()`'s own cleanup D-Bus calls are not cancelled.
            cancel.store(false, Ordering::SeqCst);
            for cmd in pending {
                service.handle_modem_command(bus, dev, link, &cmd);
            }
        }
        if stop.load(Ordering::SeqCst) || stop_handle.is_stopped() {
            break;
        }
        if !cancel.load(Ordering::SeqCst) {
            step(service, bus, dev, link, probe, clock.elapsed_ms());
        }
        if stop.load(Ordering::SeqCst) || stop_handle.is_stopped() {
            break;
        }
        // If a command arrived mid-tick (preempting it), process immediately
        // without sleeping.
        match cmds.try_recv() {
            Ok(cmd) => {
                queued = Some(cmd);
                continue;
            }
            Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected) => {}
        }
        let sleep = sleep_budget(service.next_deadline(), clock.elapsed_ms(), IDLE_CAP_MS);
        let mask = poll_wait(&[], wake_pipe.raw_fd(), stop_handle.raw_fd(), sleep);
        if (mask & scootie_bus::sys::POLL_STOP) != 0 {
            break;
        }
    }
}

fn connect_cmd_watcher(
    socket: &str,
    wake_pipe: &WakePipe,
    stop: &StopHandle,
) -> Result<MirroredClient, scootie_bus::BusError> {
    let spec = StateMirror::builder().queue(Q_MODEM).build();
    MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::FallbackToClient)
        .wake(wake_pipe.wake_callback())
        .stop(stop.clone())
        .connect(Path::new(socket))
}

/// Spawn a dedicated thread that subscribes to `scooter:modem` via
/// `QueueSubscribe` + [`WakePipe`] (zero idle broker RPCs) so `disable` (and
/// `SIGTERM`) can immediately cancel in-flight D-Bus, GPS, recovery, or probe
/// work on the main thread, and poke `main_wake` whenever a command is pushed.
fn spawn_command_watcher(
    socket: String,
    cancel: Arc<AtomicBool>,
    stop: StopHandle,
    main_wake: WakeCallback,
) -> Option<(mpsc::Receiver<String>, JoinHandle<()>)> {
    let wake_pipe = match WakePipe::new() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("modem command watcher could not create wake pipe: {e}; falling back to main-loop polling");
            return None;
        }
    };
    let watch_bus = match connect_cmd_watcher(&socket, &wake_pipe, &stop) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("modem command watcher could not connect to {socket}: {e}; falling back to main-loop polling");
            return None;
        }
    };
    let (tx, rx) = mpsc::channel::<String>();
    let handle = match thread::Builder::new()
        .name("modem-cmd-watch".into())
        .spawn(move || {
            // Declared before `watch_bus` so the mirror stops before `wake_pipe` drops.
            let wake_pipe = wake_pipe;
            let mut watch_bus = watch_bus;
            let mut first = true;
            while !STOP.load(Ordering::SeqCst) && !stop.is_stopped() {
                wake_pipe.drain();
                let ready = first || watch_bus.take_dirty_queues().contains(Q_MODEM);
                first = false;
                if ready {
                    loop {
                        match watch_bus.queue_try_receive(Q_MODEM) {
                            Ok(Some(payload)) => {
                                let cmd = String::from_utf8_lossy(&payload).trim().to_string();
                                if cmd == "disable" {
                                    cancel.store(true, Ordering::SeqCst);
                                } else if cmd == "enable" {
                                    cancel.store(false, Ordering::SeqCst);
                                }
                                if tx.send(cmd).is_err() {
                                    watch_bus.stop();
                                    return;
                                }
                                main_wake();
                            }
                            Ok(None) => break,
                            Err(_) => {
                                if STOP.load(Ordering::SeqCst) || stop.is_stopped() {
                                    break;
                                }
                                if stop.wait_timeout(Duration::from_millis(250)) {
                                    break;
                                }
                                if let Ok(reconn) = connect_cmd_watcher(&socket, &wake_pipe, &stop)
                                {
                                    watch_bus.stop();
                                    watch_bus = reconn;
                                    first = true;
                                }
                                break;
                            }
                        }
                    }
                }
                if STOP.load(Ordering::SeqCst) || stop.is_stopped() {
                    break;
                }
                let mask = scootie_bus::poll_wait(&[], wake_pipe.raw_fd(), stop.raw_fd(), 60_000);
                if (mask & scootie_bus::sys::POLL_STOP) != 0 {
                    break;
                }
            }
            watch_bus.stop();
            // Propagate SIGTERM to any in-flight tick on the main thread.
            if STOP.load(Ordering::SeqCst) {
                cancel.store(true, Ordering::SeqCst);
            }
        }) {
        Ok(h) => h,
        Err(e) => {
            log::warn!("failed to spawn modem command watcher thread: {e}");
            return None;
        }
    };
    Some((rx, handle))
}

// ------------------------------------------------------------------ adapters

/// The on-target modem. Presence is probed before consulting ModemManager, so
/// an absent module is reported as `present=false` (the service's `no-modem`)
/// instead of a transport error.
pub struct BoardModem {
    inner: Rc<RefCell<MmControl>>,
    node: String,
}

impl BoardModem {
    pub fn new(node: &str) -> BoardModem {
        let inner = MmControl::new();
        BoardModem {
            inner: Rc::new(RefCell::new(inner)),
            node: node.to_string(),
        }
    }

    /// Explicit D-Bus address for isolated unit tests that must not touch the
    /// host's live system ModemManager daemon.
    pub fn with_bus_address(node: &str, address: &str) -> BoardModem {
        let inner = MmControl::with_bus_address(address);
        BoardModem {
            inner: Rc::new(RefCell::new(inner)),
            node: node.to_string(),
        }
    }

    /// Attach or clear the cancellation flag on the shared ModemManager client.
    pub fn set_cancel(&self, cancel: Option<Arc<AtomicBool>>) {
        self.inner.borrow_mut().set_cancel(cancel);
    }

    fn present(&self) -> bool {
        Path::new(&self.node).exists()
    }
}

impl ModemDevice for BoardModem {
    fn snapshot(&mut self) -> Result<Snapshot, ModemError> {
        if !self.present() {
            return Ok(Snapshot {
                present: false,
                power: "on".to_string(),
                ..Snapshot::default()
            });
        }
        self.inner.borrow_mut().snapshot()
    }

    fn connect(&mut self) -> Result<Option<crate::device::DataSession>, ModemError> {
        self.inner.borrow_mut().connect()
    }
    fn disconnect(&mut self) -> Result<(), ModemError> {
        self.inner.borrow_mut().disconnect()
    }
    fn probe_ready(&mut self) -> Result<(), ModemError> {
        self.inner.borrow_mut().probe_ready()
    }
    fn power(&mut self, on: bool) -> Result<(), ModemError> {
        self.inner.borrow_mut().power(on)
    }
    fn reset(&mut self) -> Result<(), ModemError> {
        self.inner.borrow_mut().reset()
    }
    fn set_bearer_profile(&mut self, p: &BearerProfile) -> Result<(), ModemError> {
        self.inner.borrow_mut().set_bearer_profile(p)
    }
    fn get_bearer_profile(&mut self) -> Result<BearerProfile, ModemError> {
        self.inner.borrow_mut().get_bearer_profile()
    }
    fn reattach(&mut self) -> Result<(), ModemError> {
        self.inner.borrow_mut().reattach()
    }
    fn bearer_usage(&mut self) -> Result<Option<BearerUsage>, ModemError> {
        self.inner.borrow_mut().bearer_usage()
    }
    fn send_pin(&mut self, pin: &str) -> Result<(), ModemError> {
        self.inner.borrow_mut().send_pin(pin)
    }
    fn enable_pin_lock(&mut self, pin: &str) -> Result<(), ModemError> {
        self.inner.borrow_mut().enable_pin_lock(pin)
    }
    fn list_sms(&mut self) -> Result<Vec<String>, ModemError> {
        self.inner.borrow_mut().list_sms()
    }
    fn sms_props(&mut self, id: &str) -> Result<SmsProps, ModemError> {
        self.inner.borrow_mut().sms_props(id)
    }
    fn delete_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.inner.borrow_mut().delete_sms(id)
    }
    fn create_sms(&mut self, to: &str, text: &str) -> Result<String, ModemError> {
        self.inner.borrow_mut().create_sms(to, text)
    }
    fn send_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.inner.borrow_mut().send_sms(id)
    }
}

/// Monotonic sleep that returns early when `cancel` or `STOP` is asserted.
pub struct CancellableClock {
    clock: SystemClock,
    cancel: Option<Arc<AtomicBool>>,
}

impl CancellableClock {
    pub fn new(cancel: Option<Arc<AtomicBool>>) -> Self {
        Self {
            clock: SystemClock::new(),
            cancel,
        }
    }

    fn cancelled(&self) -> bool {
        STOP.load(Ordering::SeqCst)
            || self
                .cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }
}

impl RecoveryClock for CancellableClock {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn sleep_ms(&mut self, ms: u64) {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            if self.cancelled() {
                return;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(rem.min(Duration::from_millis(100)));
        }
    }
}

/// The recovery ladder uses MM reset/disable/enable and sysfs USB rebind.
/// GPIO cold-start/shutdown pulses remain in the process lifecycle.
/// Generic over the USB filesystem and clock so tests drive it
/// without touching `/sys`.
pub struct BoardRecovery<C: RecoveryClock, F: UsbFs> {
    mm: Rc<RefCell<MmControl>>,
    usb: UsbRecovery<C, F>,
    node: String,
    cancel: Option<Arc<AtomicBool>>,
}

impl BoardRecovery<SystemClock, Sysfs> {
    pub fn new(modem: &BoardModem) -> BoardRecovery<SystemClock, Sysfs> {
        BoardRecovery::with(modem, SystemClock::new(), Sysfs)
    }
}

impl BoardRecovery<CancellableClock, Sysfs> {
    pub fn new_cancellable(
        modem: &BoardModem,
        cancel: Arc<AtomicBool>,
    ) -> BoardRecovery<CancellableClock, Sysfs> {
        let mut recovery = BoardRecovery::with(
            modem,
            CancellableClock::new(Some(Arc::clone(&cancel))),
            Sysfs,
        );
        recovery.cancel = Some(cancel);
        recovery
    }
}

impl<C: RecoveryClock, F: UsbFs> BoardRecovery<C, F> {
    pub fn with(modem: &BoardModem, clock: C, fs: F) -> BoardRecovery<C, F> {
        BoardRecovery {
            // Recovery, GPS and regular operation share one D-Bus owner and
            // modem/bearer lifecycle. Only MM opens modem control ports.
            mm: Rc::clone(&modem.inner),
            usb: UsbRecovery::new(clock, fs),
            node: modem.node.clone(),
            cancel: None,
        }
    }

    fn cancelled(&self) -> bool {
        STOP.load(Ordering::SeqCst)
            || self
                .cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }
}

impl<C: RecoveryClock, F: UsbFs> RecoveryDevice for BoardRecovery<C, F> {
    fn is_cancelled(&self) -> bool {
        self.cancelled()
    }

    fn find(&mut self) -> bool {
        Path::new(&self.node).exists()
    }

    fn wait_ready(&mut self, timeout_ms: u64) -> bool {
        if !self.find() {
            // No node on the bus: waiting cannot make it appear.
            return false;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if self.cancelled() {
                return false;
            }
            if self.mm.borrow_mut().probe_ready().is_ok() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            let poll_end = (Instant::now() + Duration::from_millis(500)).min(deadline);
            while Instant::now() < poll_end {
                if self.cancelled() {
                    return false;
                }
                let rem = poll_end.saturating_duration_since(Instant::now());
                std::thread::sleep(rem.min(Duration::from_millis(100)));
            }
        }
    }

    fn reset(&mut self) -> Result<(), ModemError> {
        self.mm.borrow_mut().reset()
    }

    fn usb_rebind(&mut self) -> UsbRebind {
        self.usb.rebind()
    }

    fn power_cycle(&mut self) -> Result<(), ModemError> {
        self.mm.borrow_mut().power(false)?;
        let pause_end = Instant::now() + Duration::from_millis(2_000);
        while Instant::now() < pause_end {
            if self.cancelled() {
                return Err(ModemError::Unavailable);
            }
            let rem = pause_end.saturating_duration_since(Instant::now());
            std::thread::sleep(rem.min(Duration::from_millis(100)));
        }
        if self.cancelled() {
            return Err(ModemError::Unavailable);
        }
        self.mm.borrow_mut().power(true)
    }

    fn probe_ready(&mut self) -> Option<bool> {
        Some(self.find() && self.mm.borrow_mut().probe_ready().is_ok())
    }

    fn usb_exists(&mut self) -> Option<bool> {
        Some(self.usb.exists())
    }

    fn usb_unbind(&mut self) -> Result<(), ModemError> {
        self.usb.unbind()
    }

    fn usb_bind(&mut self) -> Result<(), ModemError> {
        self.usb.bind()
    }

    fn power_off(&mut self) -> Option<Result<(), ModemError>> {
        Some(self.mm.borrow_mut().power(false))
    }

    fn power_on(&mut self) -> Result<(), ModemError> {
        self.mm.borrow_mut().power(true)
    }
}

// ---------------------------------------------------------------------- main

/// The whole program. Returns the process exit code: 0 after an orderly
/// shutdown, 1 when the broker cannot be used.
pub fn main(argv: &[String]) -> i32 {
    let opts = parse_args(argv);
    // Process logging is initialized by the binary before argument parsing.
    let stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("failed to create stop handle: {e}");
            return 1;
        }
    };
    let (_sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&STOP, &stop);

    // The module is cold on every boot; ModemManager needs it enumerated.
    // Pulse the GPIO power line first; without it there is no /dev/cdc-wdm0,
    // no /dev/ttyUSB*, and the GPS has no AT port either.
    let mut power = ModemPower::new(LinuxPowerLine::board(), RealSleep);
    match power.power_on() {
        Ok(()) => {
            log::info!(
                "modem power-on pulse (gpiochip{POWER_CHIP}:{POWER_LINE}, {ON_PULSE_MS} ms)"
            );
            // A cold module needs a moment to enumerate on USB. Wait boundedly
            // so the first tick does not publish "no modem" for a modem that is
            // simply still booting.
            let deadline = Instant::now() + Duration::from_millis(20_000);
            while !STOP.load(Ordering::SeqCst)
                && !Path::new(QMI_NODE).exists()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            if STOP.load(Ordering::SeqCst) {
                log::info!("stop requested during modem enumeration; powering off");
                let _ = power.power_off();
                return 0;
            }
            if Path::new(QMI_NODE).exists() {
                log::info!("modem enumerated at {QMI_NODE}");
            } else {
                log::warn!("modem did not enumerate within 20 s of the power pulse");
            }
        }
        Err(e) => log::warn!("modem power pulse failed: {e}"),
    }

    // Declared before `bus` so the mirror thread stops before `wake_pipe` drops.
    let wake_pipe = match WakePipe::new() {
        Ok(p) => p,
        Err(e) => {
            log::error!("failed to create wake pipe: {e}");
            return 1;
        }
    };
    let mut bus = match connect_mirrored_with(
        &opts.socket,
        Some(wake_pipe.wake_callback()),
        Some(stop.clone()),
    ) {
        Ok(c) => c,
        Err(e) => {
            log::error!("cannot connect to {}: {e}", opts.socket);
            return 1;
        }
    };

    let cfg = ServiceConfig {
        usage_path: opts.usage_path,
        ..ServiceConfig::default()
    };
    let iface = cfg.iface.clone();
    let op_cancel = Arc::new(AtomicBool::new(false));
    let mut service = Service::new(cfg);
    let mut dev = BoardModem::new(QMI_NODE);
    let mut link = Netdev::new(SystemRunner, RealFs::new("/"));
    let mut probe = Prober::new(Vec::new(), iface.as_str());

    service.set_cancel(Some(Arc::clone(&op_cancel)));
    dev.set_cancel(Some(Arc::clone(&op_cancel)));
    probe.set_cancel(Some(Arc::clone(&op_cancel)));

    service.attach_recovery(Box::new(BoardRecovery::new_cancellable(
        &dev,
        Arc::clone(&op_cancel),
    )));
    service.attach_gps(
        GpsService::new(GpsConfig::default()),
        Box::new(TcpSession::new(GPSD_ADDR)),
        Box::new(MmAtChannel::new(Rc::clone(&dev.inner))),
        Box::new(ChronySetter::default()),
        Box::new(S6Restarter::default()),
    );

    let clock = RealClock::new();
    if let Err(e) = service.start(&mut bus, &mut dev) {
        log::error!("start refused: {e}");
        return 1;
    }
    log::info!("connected to {}; running", opts.socket);

    let watcher = spawn_command_watcher(
        opts.socket.clone(),
        Arc::clone(&op_cancel),
        stop.clone(),
        wake_pipe.wake_callback(),
    );
    if watcher.is_some() {
        service.set_external_modem_commands(true);
    }

    // Publish the first state immediately so consumers never wait a full
    // monitor interval to learn there is no modem.
    if !STOP.load(Ordering::SeqCst) && !op_cancel.load(Ordering::SeqCst) {
        service.tick(&mut bus, &mut dev, &mut link, &mut probe);
    }

    match watcher {
        Some((cmd_rx, handle)) => {
            run_with_commands(
                &mut service,
                &mut bus,
                &mut dev,
                &mut link,
                &mut probe,
                &clock,
                &STOP,
                &stop,
                &wake_pipe,
                &op_cancel,
                &cmd_rx,
            );
            stop.stop();
            let _ = handle.join();
        }
        None => {
            run_until_stopped(
                &mut service,
                &mut bus,
                &mut dev,
                &mut link,
                &mut probe,
                &clock,
                &STOP,
            );
        }
    }

    // Detach the preempt flag before final shutdown so MM cleanup D-Bus calls
    // run cleanly (still bounded by s6 `timeout-kill`).
    op_cancel.store(false, Ordering::SeqCst);
    service.set_cancel(None);
    dev.set_cancel(None);
    probe.set_cancel(None);

    service.prepare_shutdown(&mut bus);
    if let Err(error) = dev.power(false) {
        log::warn!("MM shutdown failed: {error}");
    }
    // Hold a 3.5 s high pulse so the module powers off rather than drawing
    // standby current while the rail stays up.
    match power.power_off() {
        Ok(()) => {
            log::info!("modem power-off pulse complete");
            service.shutdown(&mut bus);
        }
        Err(e) => log::warn!("modem power-off pulse failed: {e}"),
    }
    bus.stop();
    log::info!("shutdown complete");
    0
}

#[cfg(test)]
#[path = "../tests/unit/runner.rs"]
mod tests;
