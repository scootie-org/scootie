//! Unit tests for the binary runtime: the glued code paths that do not need a
//! broker (argument parsing, adapters). The loop and
//! the shutdown sequence are driven against a real broker from
//! `service::tests`, where the fixture broker already lives.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use super::*;
use crate::recovery::Clock as RecoveryClock;
use crate::recovery::UsbFs;
use scootie_bus::client::Client;

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn parse_args_defaults_and_positional_socket() {
    let o = parse_args(&argv(&["scootie-modem"]));
    assert_eq!(o.socket, scootie_bus::DEFAULT_SOCKET);
    assert_eq!(o.usage_path, ServiceConfig::default().usage_path);

    let o = parse_args(&argv(&["scootie-modem", "/tmp/bus.sock"]));
    assert_eq!(o.socket, "/tmp/bus.sock");

    let o = parse_args(&argv(&["scootie-modem", "--socket", "/x.sock"]));
    assert_eq!(o.socket, "/x.sock");

    // A dangling flag value leaves the default in place; unknown flags are
    // ignored rather than fatal.
    let o = parse_args(&argv(&["scootie-modem", "--socket"]));
    assert_eq!(o.socket, scootie_bus::DEFAULT_SOCKET);
    let o = parse_args(&argv(&["scootie-modem", "--frobnicate", "-v"]));
    assert_eq!(o.socket, scootie_bus::DEFAULT_SOCKET);
}

#[test]
fn parse_args_reads_usage_path() {
    let o = parse_args(&argv(&["scootie-modem", "--usage-path", "/u.txt"]));
    assert_eq!(o.usage_path, PathBuf::from("/u.txt"));
}

fn temp_node(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("target/test-tmp");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("runner-{tag}-{}", std::process::id()))
}

#[test]
fn absent_node_is_reported_as_no_modem_and_every_call_is_unavailable() {
    let mut dev = BoardModem::with_bus_address(
        "/nonexistent/scootie-cdc-wdm0",
        "unix:path=/nonexistent/scootie-test-dbus",
    );
    let snap = dev.snapshot().unwrap();
    assert!(!snap.present);
    assert_eq!(snap.power, "on");

    // With no node the transport cannot open, so each delegation reports the
    // recovery trigger instead of fabricating a result.
    assert_eq!(dev.probe_ready(), Err(ModemError::Unavailable));
    assert_eq!(dev.power(true), Err(ModemError::Unavailable));
    assert_eq!(dev.reset(), Err(ModemError::Unavailable));
    assert_eq!(
        dev.set_bearer_profile(&BearerProfile::default()),
        Err(ModemError::Unavailable)
    );
    assert_eq!(dev.get_bearer_profile(), Err(ModemError::Unavailable));
    assert_eq!(dev.reattach(), Err(ModemError::Unavailable));
    assert_eq!(dev.bearer_usage(), Err(ModemError::Unavailable));
    assert_eq!(dev.send_pin("1"), Err(ModemError::Unavailable));
    assert_eq!(dev.enable_pin_lock("1"), Err(ModemError::Unavailable));
    assert_eq!(dev.list_sms(), Err(ModemError::Unavailable));
    assert_eq!(
        dev.sms_props("/org/freedesktop/ModemManager1/SMS/1"),
        Err(ModemError::Unavailable)
    );
    assert_eq!(
        dev.delete_sms("/org/freedesktop/ModemManager1/SMS/1"),
        Err(ModemError::Unavailable)
    );
    assert_eq!(dev.create_sms("1", "x"), Err(ModemError::Unavailable));
    assert_eq!(
        dev.send_sms("/org/freedesktop/ModemManager1/SMS/1"),
        Err(ModemError::Unavailable)
    );
}

#[test]
fn a_present_node_requires_modemmanager() {
    let node = temp_node("modem");
    std::fs::write(&node, b"").unwrap();
    let mut dev = BoardModem::with_bus_address(
        node.to_str().unwrap(),
        "unix:path=/nonexistent/scootie-test-dbus",
    );
    // Physical enumeration alone is not modem readiness: MM must also
    // expose the device on its D-Bus interface.
    assert_eq!(dev.snapshot(), Err(ModemError::Unavailable));
    let _ = std::fs::remove_file(&node);
}

#[derive(Default)]
struct FakeRecoveryClock(Rc<Cell<u64>>);

impl RecoveryClock for FakeRecoveryClock {
    fn now_ms(&self) -> u64 {
        self.0.get()
    }
    fn sleep_ms(&mut self, ms: u64) {
        self.0.set(self.0.get() + ms);
    }
}

#[derive(Default)]
struct FakeUsbFs {
    present: Rc<Cell<bool>>,
    writes: Rc<Cell<u32>>,
}

impl UsbFs for FakeUsbFs {
    fn exists(&self, _path: &str) -> bool {
        self.present.get()
    }
    fn write(&mut self, _path: &str, _value: &str) -> Result<(), String> {
        self.writes.set(self.writes.get() + 1);
        Ok(())
    }
}

#[test]
fn recovery_reports_absence_and_delegates_the_easy_rungs() {
    let clock = FakeRecoveryClock::default();
    let fs = FakeUsbFs::default();
    let dev = BoardModem::new("/nonexistent/scootie-cdc-wdm0");
    let mut rec = BoardRecovery::with(&dev, clock, fs);
    assert!(!rec.find());
    assert!(!rec.wait_ready(0));
    assert_eq!(rec.reset(), Err(ModemError::Unavailable));
    // No USB device: the rebind rung reports NotPresent instead of failing.
    assert_eq!(rec.usb_rebind(), UsbRebind::NotPresent);
    // Power cycle fails on the first MM call, before the 2 s wait.
    assert_eq!(rec.power_cycle(), Err(ModemError::Unavailable));
}

#[test]
fn recovery_rebinds_a_present_usb_device() {
    let clock = FakeRecoveryClock::default();
    let fs = FakeUsbFs {
        present: Rc::new(Cell::new(true)),
        writes: Rc::new(Cell::new(0)),
    };
    let dev = BoardModem::new("/nonexistent/scootie-cdc-wdm0");
    let mut rec = BoardRecovery::with(&dev, clock, fs);
    assert_eq!(rec.usb_rebind(), UsbRebind::Rebound);
}

#[test]
fn recovery_wait_ready_times_out_when_the_node_does_not_answer() {
    let clock = FakeRecoveryClock::default();
    let fs = FakeUsbFs::default();
    let node = temp_node("ready");
    std::fs::write(&node, b"").unwrap();
    let dev = BoardModem::new(node.to_str().unwrap());
    let mut rec = BoardRecovery::with(&dev, clock, fs);
    assert!(rec.find());
    assert!(!rec.wait_ready(0));
    let _ = std::fs::remove_file(&node);
}

#[test]
fn real_clock_advances() {
    let c = RealClock::new();
    let before = c.elapsed_ms();
    c.sleep(1);
    assert!(c.elapsed_ms() >= before);
}

#[test]
fn main_exits_one_when_the_broker_is_unreachable() {
    assert_eq!(
        main(&argv(&[
            "scootie-modem",
            "--socket",
            "/nonexistent/scootie-bus.sock"
        ])),
        1
    );
}

#[test]
fn recovery_shares_the_modemmanager_connection() {
    let modem = BoardModem::new("/nonexistent/scootie-cdc-wdm0");
    let recovery = BoardRecovery::new(&modem);
    assert!(Rc::ptr_eq(&modem.inner, &recovery.mm));
}

#[test]
fn cancellable_clock_and_wait_ready_abort_immediately_on_cancel() {
    let cancel = Arc::new(AtomicBool::new(true));
    let mut clock = CancellableClock::new(Some(Arc::clone(&cancel)));
    let started = Instant::now();
    clock.sleep_ms(10_000);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "CancellableClock must return immediately when cancelled"
    );

    let node = temp_node("cancel-ready");
    std::fs::write(&node, b"").unwrap();
    let modem = BoardModem::new(node.to_str().unwrap());
    let mut rec = BoardRecovery::new_cancellable(&modem, Arc::clone(&cancel));
    let started = Instant::now();
    assert!(!rec.wait_ready(10_000));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "wait_ready must abort immediately when cancelled"
    );
    let _ = std::fs::remove_file(&node);
}

#[test]
fn disable_command_preempts_blocking_tick_and_releases_inhibitor() {
    use crate::bus::SET_POWER_INHIBITS;
    use crate::device::{DataSession, ProbeOutcome};
    use scootie_bus::broker::{self, Broker};
    use scootie_bus::settings::Schema;

    #[derive(Default)]
    struct NoopLink;
    impl LinkDevice for NoopLink {
        fn is_up(&mut self, _: &str) -> bool {
            false
        }
        fn bring_up_session(&mut self, _: &str, _: &DataSession) -> Result<(), ModemError> {
            Ok(())
        }
        fn teardown(&mut self, _: &str) -> Result<(), ModemError> {
            Ok(())
        }
        fn set_dns(&mut self, _: &str, _: &[String]) -> Result<(), ModemError> {
            Ok(())
        }
    }
    #[derive(Default)]
    struct NoopProbe;
    impl NetProbe for NoopProbe {
        fn probe(&mut self, _: &[String]) -> ProbeOutcome {
            ProbeOutcome::ok()
        }
    }

    struct BlockingModem {
        cancel: Arc<AtomicBool>,
        powered_off: bool,
    }
    impl ModemDevice for BlockingModem {
        fn snapshot(&mut self) -> Result<Snapshot, ModemError> {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if self.cancel.load(Ordering::SeqCst) {
                    return Err(ModemError::Unavailable);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(Snapshot {
                present: true,
                power: "on".into(),
                ..Snapshot::default()
            })
        }
        fn probe_ready(&mut self) -> Result<(), ModemError> {
            Ok(())
        }
        fn power(&mut self, on: bool) -> Result<(), ModemError> {
            if !on {
                self.powered_off = true;
            }
            Ok(())
        }
        fn reset(&mut self) -> Result<(), ModemError> {
            Ok(())
        }
        fn set_bearer_profile(&mut self, _: &BearerProfile) -> Result<(), ModemError> {
            Ok(())
        }
        fn get_bearer_profile(&mut self) -> Result<BearerProfile, ModemError> {
            Ok(BearerProfile::default())
        }
        fn reattach(&mut self) -> Result<(), ModemError> {
            Ok(())
        }
        fn bearer_usage(&mut self) -> Result<Option<BearerUsage>, ModemError> {
            Ok(None)
        }
        fn send_pin(&mut self, _: &str) -> Result<(), ModemError> {
            Ok(())
        }
        fn enable_pin_lock(&mut self, _: &str) -> Result<(), ModemError> {
            Ok(())
        }
        fn list_sms(&mut self) -> Result<Vec<String>, ModemError> {
            Ok(Vec::new())
        }
        fn sms_props(&mut self, _: &str) -> Result<SmsProps, ModemError> {
            Err(ModemError::NotSupported)
        }
        fn delete_sms(&mut self, _: &str) -> Result<(), ModemError> {
            Ok(())
        }
        fn create_sms(&mut self, _: &str, _: &str) -> Result<String, ModemError> {
            Err(ModemError::NotSupported)
        }
        fn send_sms(&mut self, _: &str) -> Result<(), ModemError> {
            Err(ModemError::NotSupported)
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "scootie-modem-preempt-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("bus.sock");
    let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    broker.seed_settings().unwrap();
    let listener = broker::bind(&sock).unwrap();
    std::thread::spawn(move || {
        let _ = broker::serve(broker, listener);
    });

    let mut bus = Client::connect(&sock).unwrap();
    let mut obs = Client::connect(&sock).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let cfg = ServiceConfig {
        monitor_ms: 0,
        usage_path: PathBuf::new(),
        ..ServiceConfig::default()
    };
    let mut service = Service::new(cfg);
    service.set_cancel(Some(Arc::clone(&cancel)));
    service.set_external_modem_commands(true);

    let mut dev = BlockingModem {
        cancel: Arc::clone(&cancel),
        powered_off: false,
    };
    let mut link = NoopLink;
    let mut probe = NoopProbe;
    service.start(&mut bus, &mut dev).unwrap();
    assert!(obs
        .set_has(SET_POWER_INHIBITS, crate::bus::INHIBIT_MODEM)
        .unwrap());

    let (tx, rx) = mpsc::channel::<String>();
    let wake_pipe = WakePipe::new().unwrap();
    let wake_cb = wake_pipe.wake_callback();
    let stop_handle = StopHandle::new().unwrap();
    let stop_handle_bg = stop_handle.clone();
    let cancel_bg = Arc::clone(&cancel);
    let stop_bg = Arc::clone(&stop);
    let bg = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        cancel_bg.store(true, Ordering::SeqCst);
        tx.send("disable".into()).unwrap();
        wake_cb();
        // Wait for inhibitor release then stop loop.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !obs
                .set_has(SET_POWER_INHIBITS, crate::bus::INHIBIT_MODEM)
                .unwrap()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        stop_bg.store(true, Ordering::SeqCst);
        stop_handle_bg.stop();
    });

    let clock = RealClock::new();
    let started = Instant::now();
    run_with_commands(
        &mut service,
        &mut bus,
        &mut dev,
        &mut link,
        &mut probe,
        &clock,
        &stop,
        &stop_handle,
        &wake_pipe,
        &cancel,
        &rx,
    );
    bg.join().unwrap();

    assert!(
        started.elapsed() < Duration::from_secs(2),
        "disable must preempt the 10 s blocking snapshot (took {:?})",
        started.elapsed()
    );
    assert!(dev.powered_off, "disable_modem must power off the modem");
    assert!(!service.enabled(), "service must be disabled");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn q_sms_wakes_event_loop_immediately_without_polling() {
    use crate::bus::{connect_mirrored_with, Q_SMS};
    use crate::device::{DataSession, ProbeOutcome};
    use scootie_bus::broker::{self, Broker};
    use scootie_bus::settings::Schema;
    use std::sync::Mutex;

    #[derive(Default)]
    struct NoopLink;
    impl LinkDevice for NoopLink {
        fn is_up(&mut self, _: &str) -> bool {
            false
        }
        fn bring_up_session(&mut self, _: &str, _: &DataSession) -> Result<(), ModemError> {
            Ok(())
        }
        fn teardown(&mut self, _: &str) -> Result<(), ModemError> {
            Ok(())
        }
        fn set_dns(&mut self, _: &str, _: &[String]) -> Result<(), ModemError> {
            Ok(())
        }
    }
    #[derive(Default)]
    struct NoopProbe;
    impl NetProbe for NoopProbe {
        fn probe(&mut self, _: &[String]) -> ProbeOutcome {
            ProbeOutcome::ok()
        }
    }

    struct RecordingSmsModem {
        sent: Arc<Mutex<Vec<(String, String)>>>,
        stop_on_send: StopHandle,
    }
    impl ModemDevice for RecordingSmsModem {
        fn snapshot(&mut self) -> Result<Snapshot, ModemError> {
            Ok(Snapshot {
                present: true,
                power: "on".into(),
                ..Snapshot::default()
            })
        }
        fn probe_ready(&mut self) -> Result<(), ModemError> {
            Ok(())
        }
        fn power(&mut self, _: bool) -> Result<(), ModemError> {
            Ok(())
        }
        fn reset(&mut self) -> Result<(), ModemError> {
            Ok(())
        }
        fn set_bearer_profile(&mut self, _: &BearerProfile) -> Result<(), ModemError> {
            Ok(())
        }
        fn get_bearer_profile(&mut self) -> Result<BearerProfile, ModemError> {
            Ok(BearerProfile::default())
        }
        fn reattach(&mut self) -> Result<(), ModemError> {
            Ok(())
        }
        fn bearer_usage(&mut self) -> Result<Option<BearerUsage>, ModemError> {
            Ok(None)
        }
        fn send_pin(&mut self, _: &str) -> Result<(), ModemError> {
            Ok(())
        }
        fn enable_pin_lock(&mut self, _: &str) -> Result<(), ModemError> {
            Ok(())
        }
        fn list_sms(&mut self) -> Result<Vec<String>, ModemError> {
            Ok(Vec::new())
        }
        fn sms_props(&mut self, _: &str) -> Result<SmsProps, ModemError> {
            Err(ModemError::NotSupported)
        }
        fn delete_sms(&mut self, _: &str) -> Result<(), ModemError> {
            Ok(())
        }
        fn create_sms(&mut self, to: &str, text: &str) -> Result<String, ModemError> {
            self.sent
                .lock()
                .unwrap()
                .push((to.to_string(), text.to_string()));
            Ok("/sms/1".into())
        }
        fn send_sms(&mut self, _: &str) -> Result<(), ModemError> {
            self.stop_on_send.stop();
            Ok(())
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "scootie-modem-sms-wake-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("bus.sock");
    let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    broker.seed_settings().unwrap();
    let listener = broker::bind(&sock).unwrap();
    let srv_stop = StopHandle::new().unwrap();
    let srv_stop_bg = srv_stop.clone();
    let srv_handle = std::thread::spawn(move || {
        let _ = broker::serve_listeners(broker, Some(listener), None, srv_stop_bg);
    });

    let wake_pipe = WakePipe::new().unwrap();
    let stop_handle = StopHandle::new().unwrap();
    let mut bus = connect_mirrored_with(
        &sock,
        Some(wake_pipe.wake_callback()),
        Some(stop_handle.clone()),
    )
    .unwrap();
    let mut sender = Client::connect(&sock).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    // Arm a far 60 s monitor interval so the loop is parked in poll_wait and
    // can only process the SMS promptly via the push QueueReady -> WakePipe path.
    let cfg = ServiceConfig {
        monitor_ms: 60_000,
        usage_path: PathBuf::new(),
        ..ServiceConfig::default()
    };
    let mut service = Service::new(cfg);
    service.set_external_modem_commands(true);
    let sent = Arc::new(Mutex::new(Vec::new()));
    let mut dev = RecordingSmsModem {
        sent: Arc::clone(&sent),
        stop_on_send: stop_handle.clone(),
    };
    let mut link = NoopLink;
    let mut probe = NoopProbe;
    service.start(&mut bus, &mut dev).unwrap();

    let (_tx, rx) = mpsc::channel::<String>();
    let bg = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        sender
            .queue_send(Q_SMS, br#"{"to":"+49123456","text":"ping"}"#)
            .unwrap();
    });

    let clock = RealClock::new();
    let started = Instant::now();
    run_with_commands(
        &mut service,
        &mut bus,
        &mut dev,
        &mut link,
        &mut probe,
        &clock,
        &stop,
        &stop_handle,
        &wake_pipe,
        &cancel,
        &rx,
    );
    bg.join().unwrap();

    assert!(
        started.elapsed() < Duration::from_secs(2),
        "Q_SMS must wake poll_wait immediately instead of waiting 60 s (took {:?})",
        started.elapsed()
    );
    assert_eq!(
        *sent.lock().unwrap(),
        vec![("+49123456".to_string(), "ping".to_string())]
    );

    bus.stop();
    drop(bus);
    srv_stop.stop();
    let _ = srv_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}
