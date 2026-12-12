//! Executable scheduling seams: real monotonic time and blocking device calls,
//! with a real broker. These tests deliberately cannot be proven by virtual
//! timer replay alone.
use scootie_battery::{
    admission::{Admission, SharedAdmission},
    config::{Role, ServiceConfig},
    consts::{BmsCommand, BmsState},
    data::BmsData,
    device::{NfcDevice, NfcError, Tag},
    Reader, Service, VehicleState,
};
use scootie_bus::{
    broker::{self, Broker, Val},
    client::Client,
    settings::Schema,
    state_keys_capnp::StateKey,
};
use std::{
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

struct Bus {
    directory: PathBuf,
    socket: PathBuf,
}
impl Bus {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "battery-realtime-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let socket = directory.join("bus.sock");
        let broker = Broker::new(Schema::load(), directory.join("settings.toml"));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(Arc::new(broker), listener);
        });
        let mut client = Client::connect(&socket).unwrap();
        client
            .state_push(
                StateKey::Vehicle,
                &[
                    ("state".into(), Val::Text("parked".into())),
                    ("seatbox:lock".into(), Val::Text("closed".into())),
                ],
            )
            .unwrap();
        Self { directory, socket }
    }
}
impl Drop for Bus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
#[derive(Clone, Debug)]
struct Write {
    command: u32,
    start: Instant,
    end: Instant,
}
struct Device {
    writes: Arc<Mutex<Vec<Write>>>,
    closed_delay: Duration,
    block_init: Option<mpsc::Receiver<()>>,
    state: BmsState,
    status_reads: u64,
    probe_socket: Option<PathBuf>,
}
impl Device {
    fn new(writes: Arc<Mutex<Vec<Write>>>) -> Self {
        Self {
            writes,
            closed_delay: Duration::ZERO,
            block_init: None,
            state: BmsState::Active,
            status_reads: 0,
            probe_socket: None,
        }
    }
}
impl NfcDevice for Device {
    fn initialize(&mut self, _: usize) -> Result<(), NfcError> {
        if let Some(rx) = self.block_init.take() {
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        Ok(())
    }
    fn deinitialize(&mut self, _: usize) -> Result<(), NfcError> {
        Ok(())
    }
    fn start_discovery(&mut self, _: usize, _: u32) -> Result<(), NfcError> {
        Ok(())
    }
    fn stop_discovery(&mut self, _: usize) -> Result<(), NfcError> {
        Ok(())
    }
    fn select_tag(&mut self, _: usize, _: u32) -> Result<(), NfcError> {
        Ok(())
    }
    fn detect_tags(&mut self, index: usize) -> Result<Vec<Tag>, NfcError> {
        Ok(vec![Tag {
            uid: vec![index as u8 + 1],
            t2t: true,
        }])
    }
    fn wait_event(&mut self, _: usize, timeout_ms: u32) -> Result<bool, NfcError> {
        // A scripted controller always has its verdict pending; the wait is a
        // real block so the worker's scheduling is exercised.
        if timeout_ms > 0 {
            std::thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(1))));
        }
        Ok(true)
    }
    fn read_binary(&mut self, _: usize, address: u16) -> Result<Vec<u8>, NfcError> {
        let mut bytes = vec![0; 16];
        match address {
            scootie_battery::consts::ADDR_STATUS0 => {
                bytes[0..2].copy_from_slice(&51_000u16.to_le_bytes());
                bytes[2..4].copy_from_slice(&((self.status_reads / 2 % 10) as i16).to_le_bytes());
                self.status_reads += 1;
                bytes[6..8].copy_from_slice(&70u16.to_le_bytes());
                bytes[8..10].copy_from_slice(&100u16.to_le_bytes());
                bytes[12..16].copy_from_slice(&[25, 25, 100, 0]);
            }
            scootie_battery::consts::ADDR_STATUS1 => {
                let word: u32 = if self.state == BmsState::Active {
                    0xC658_3518
                } else {
                    0xB916_4828
                };
                bytes[0..4].copy_from_slice(&word.to_le_bytes());
                bytes[4..16].copy_from_slice(b"UNU-TEST-010");
            }
            _ => {
                bytes[14] = 25;
                bytes[15] = 25;
            }
        }
        Ok(bytes)
    }
    fn write_binary(&mut self, index: usize, _: u16, bytes: &[u8]) -> Result<(), NfcError> {
        let command = u32::from_le_bytes(bytes.try_into().unwrap());
        let start = Instant::now();
        if command == BmsCommand::On.word() {
            if let Some(socket) = &self.probe_socket {
                let mut observer = Client::connect(socket).unwrap();
                let state = observer
                    .state_get(if index == 0 {
                        StateKey::Battery0
                    } else {
                        StateKey::Battery1
                    })
                    .unwrap();
                assert!(
                    matches!(state.get("power-confirmed-off"), Some(Val::Bool(false)))
                        || matches!(state.get("power-confirmed-off"), Some(Val::Text(v)) if v == "false"),
                    "possible supply must be published before ON reaches the wire: {state:?}"
                );
            }
        }
        if command == BmsCommand::SeatboxClosed.word() {
            std::thread::sleep(self.closed_delay);
        }
        if command == BmsCommand::On.word() {
            self.state = BmsState::Active;
        }
        if command == BmsCommand::Off.word() {
            self.state = BmsState::Idle;
        }
        self.writes.lock().unwrap().push(Write {
            command,
            start,
            end: Instant::now(),
        });
        Ok(())
    }
}
fn worker(
    socket: PathBuf,
    index: usize,
    admission: SharedAdmission,
    origin: Instant,
    mut device: Device,
    duration: Duration,
    heartbeat: u64,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        device.probe_socket = Some(socket.clone());
        let mut reader = Reader::new(index, Role::Active, true, 0);
        reader.use_realtime(origin);
        let mut service = Service::with_readers(
            ServiceConfig {
                heartbeat_timeout_ms: heartbeat,
                update_on_ms: heartbeat,
                ..Default::default()
            },
            vec![reader],
        );
        service.share_admission(admission);
        let mut bus = Client::connect(&socket).unwrap();
        service.start(&mut bus, &mut device);
        while origin.elapsed() < duration {
            service.pump(&mut bus, &mut device);
            service.advance_to(origin.elapsed().as_millis() as u64, &mut bus, &mut device);
            std::thread::sleep(Duration::from_millis(5));
        }
        service.stop(&mut bus, &mut device);
    })
}
#[test]
fn slow_write_gets_full_physical_settle_after_completion() {
    let bus = Bus::new();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let mut device = Device::new(writes.clone());
    device.closed_delay = Duration::from_millis(600);
    worker(
        bus.socket.clone(),
        0,
        Admission::new(),
        Instant::now(),
        device,
        Duration::from_millis(2_500),
        40_000,
    )
    .join()
    .unwrap();
    let writes = writes.lock().unwrap();
    let closed = writes
        .iter()
        .find(|w| w.command == BmsCommand::SeatboxClosed.word())
        .expect("closed command");
    let on = writes
        .iter()
        .find(|w| w.command == BmsCommand::On.word())
        .expect("ON command");
    assert!(
        on.start.duration_since(closed.end) >= Duration::from_millis(395),
        "settling interval collapsed: {writes:?}"
    );
}
#[test]
fn blocked_reader_cannot_starve_other_packs_heartbeat() {
    let bus = Bus::new();
    let shared = Admission::new();
    {
        let mut a = shared.lock().unwrap();
        a.configure(0, true);
        a.configure(1, true);
        a.vehicle(VehicleState::Parked, 0);
        for (time, current) in [(0, 0), (1, 1)] {
            a.observe(
                1,
                BmsData {
                    present: true,
                    voltage: 51_000,
                    current,
                    state: BmsState::Active,
                    ..Default::default()
                },
                time,
                time,
                time,
                None,
            );
        }
    }
    // Slot 1 is eligible at boot, as on a dual-enabled target.
    let mut client = Client::connect(&bus.socket).unwrap();
    client
        .state_push(
            StateKey::Settings,
            &[("scooter.dual-battery".into(), Val::Bool(true))],
        )
        .unwrap();
    let (release, blocked) = mpsc::channel();
    let mut dead = Device::new(Arc::new(Mutex::new(Vec::new())));
    dead.block_init = Some(blocked);
    let writes = Arc::new(Mutex::new(Vec::new()));
    let origin = Instant::now();
    let first = worker(
        bus.socket.clone(),
        0,
        shared.clone(),
        origin,
        dead,
        Duration::from_millis(4_000),
        1_200,
    );
    let second = worker(
        bus.socket.clone(),
        1,
        shared,
        origin,
        Device::new(writes.clone()),
        Duration::from_millis(4_000),
        1_200,
    );
    second.join().unwrap();
    let commands: Vec<_> = writes
        .lock()
        .unwrap()
        .iter()
        .filter(|w| w.command == BmsCommand::On.word())
        .cloned()
        .collect();
    release.send(()).unwrap();
    first.join().unwrap();
    assert!(
        commands.len() >= 3,
        "healthy reader lost heartbeats while its peer was blocked: {commands:?}"
    );
    for pair in commands.windows(2) {
        assert!(pair[1].start.duration_since(pair[0].end) < Duration::from_millis(2_000));
    }
}

#[test]
fn paired_workers_eventually_admit_the_second_pack_after_stability_window() {
    let bus = Bus::new();
    let mut client = Client::connect(&bus.socket).unwrap();
    client
        .state_push(
            StateKey::Settings,
            &[("scooter.dual-battery".into(), Val::Bool(true))],
        )
        .unwrap();
    let shared = Admission::new();
    {
        let mut a = shared.lock().unwrap();
        a.configure(0, true);
        a.configure(1, true);
    }
    let first_writes = Arc::new(Mutex::new(Vec::new()));
    let second_writes = Arc::new(Mutex::new(Vec::new()));
    let mut second_device = Device::new(second_writes.clone());
    second_device.state = BmsState::Idle;
    let origin = Instant::now();
    let first = worker(
        bus.socket.clone(),
        0,
        shared.clone(),
        origin,
        Device::new(first_writes.clone()),
        Duration::from_millis(10_500),
        40_000,
    );
    let second = worker(
        bus.socket.clone(),
        1,
        shared,
        origin,
        second_device,
        Duration::from_millis(10_500),
        40_000,
    );
    first.join().unwrap();
    second.join().unwrap();
    let writes = second_writes.lock().unwrap();
    let on = writes
        .iter()
        .find(|w| w.command == BmsCommand::On.word())
        .expect("paired acquisition must eventually admit a compatible second pack");
    assert!(on.start.duration_since(origin) >= Duration::from_secs(6));
    assert!(
        !first_writes
            .lock()
            .unwrap()
            .iter()
            .any(|w| w.command == BmsCommand::Off.word()),
        "admission must preserve existing supply"
    );
}

struct QuietEmptyDevice {
    waits: u32,
}

impl NfcDevice for QuietEmptyDevice {
    fn initialize(&mut self, _: usize) -> Result<(), NfcError> {
        Ok(())
    }
    fn deinitialize(&mut self, _: usize) -> Result<(), NfcError> {
        Ok(())
    }
    fn start_discovery(&mut self, _: usize, _: u32) -> Result<(), NfcError> {
        Ok(())
    }
    fn stop_discovery(&mut self, _: usize) -> Result<(), NfcError> {
        Ok(())
    }
    fn select_tag(&mut self, _: usize, _: u32) -> Result<(), NfcError> {
        Ok(())
    }
    fn detect_tags(&mut self, _: usize) -> Result<Vec<Tag>, NfcError> {
        Ok(Vec::new())
    }
    fn wait_event(&mut self, _: usize, timeout_ms: u32) -> Result<bool, NfcError> {
        self.waits += 1;
        // Simulate a real blocking wait that consumes the full budget (capped
        // so the test stays fast while still advancing past the original `now`).
        std::thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(120))));
        Ok(false)
    }
    fn read_binary(&mut self, _: usize, _: u16) -> Result<Vec<u8>, NfcError> {
        Err(NfcError::TagDeparted)
    }
    fn write_binary(&mut self, _: usize, _: u16, _: &[u8]) -> Result<(), NfcError> {
        Err(NfcError::TagDeparted)
    }
}

#[test]
fn empty_slot_absent_poll_does_not_loop_inside_advance_to() {
    let bus = Bus::new();
    let mut client = Client::connect(&bus.socket).unwrap();
    let mut reader = Reader::new(1, Role::Inactive, false, 0);
    let origin = Instant::now();
    reader.use_realtime(origin);
    let mut service = Service::with_readers(ServiceConfig::default(), vec![reader]);
    let mut dev = QuietEmptyDevice { waits: 0 };
    service.start(&mut client, &mut dev);
    service.pump(&mut client, &mut dev);
    // Advance until `WaitArrival` arms its fast `AbsentPoll` (100 ms), then wait
    // past the first deadline and run one `advance_to` pass.
    let deadline = service.next_deadline().expect("absent poll armed");
    let wait_until = origin + Duration::from_millis(deadline + 20);
    if let Some(rem) = wait_until.checked_duration_since(Instant::now()) {
        std::thread::sleep(rem);
    }
    dev.waits = 0;
    service.advance_to(origin.elapsed().as_millis() as u64, &mut client, &mut dev);
    assert_eq!(
        dev.waits, 1,
        "a single advance_to pass must not re-fire absent_poll in a tight loop"
    );
}
