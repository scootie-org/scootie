use super::*;
use std::sync::mpsc;

struct SlowStore {
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
    saved: Arc<Mutex<Vec<i64>>>,
}
impl Store for SlowStore {
    fn load(&mut self) -> Result<Option<CounterState>, String> {
        Ok(None)
    }
    fn save(&mut self, state: &CounterState) -> Result<(), String> {
        self.entered.send(()).unwrap();
        self.release.recv().unwrap();
        self.saved.lock().unwrap().push(state.distance_m);
        Ok(())
    }
}

#[test]
fn stalled_checkpoint_does_not_block_updates_and_pending_work_is_coalesced() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let saved = Arc::new(Mutex::new(Vec::new()));
    let mut store = AsyncStore::with_store(Box::new(SlowStore {
        entered: entered_tx,
        release: release_rx,
        saved: saved.clone(),
    }));
    store.save(&CounterState::default()).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let start = Instant::now();
    for distance_m in 1..=1000 {
        store
            .save(&CounterState {
                distance_m,
                ..CounterState::default()
            })
            .unwrap();
    }
    assert!(start.elapsed() < Duration::from_millis(100));
    assert_eq!(
        store
            .shared
            .0
            .lock()
            .unwrap()
            .state
            .as_ref()
            .unwrap()
            .distance_m,
        1000
    );
    assert!(!store.flush(Duration::from_millis(5)));
    release_tx.send(()).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    release_tx.send(()).unwrap();
    assert!(store.flush(Duration::from_secs(1)));
    assert_eq!(*saved.lock().unwrap(), [0, 1000]);
}

struct SlowLoad {
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}
impl Store for SlowLoad {
    fn load(&mut self) -> Result<Option<CounterState>, String> {
        self.entered.send(()).unwrap();
        self.release.recv().unwrap();
        Ok(Some(CounterState {
            distance_m: 1234,
            ..CounterState::default()
        }))
    }
    fn save(&mut self, _: &CounterState) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn hydration_never_blocks_vehicle_initialization_or_returns_empty_while_pending() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let start = Instant::now();
    let mut store = AsyncStore::with_store(Box::new(SlowLoad {
        entered: entered_tx,
        release: release_rx,
    }));
    assert!(start.elapsed() < Duration::from_millis(100));
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(!store.loaded());
    assert!(store.load().is_err());
    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !store.loaded() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(store.load().unwrap().unwrap().distance_m, 1234);
}

struct RetryStore {
    loads: usize,
    writes: mpsc::Sender<bool>,
    allow_save: Arc<std::sync::atomic::AtomicBool>,
}
impl Store for RetryStore {
    fn load(&mut self) -> Result<Option<CounterState>, String> {
        self.loads += 1;
        if self.loads == 1 {
            return Err("broker unavailable".into());
        }
        Ok(Some(CounterState {
            distance_m: 456,
            ..CounterState::default()
        }))
    }
    fn save(&mut self, _: &CounterState) -> Result<(), String> {
        let allowed = self.allow_save.load(std::sync::atomic::Ordering::SeqCst);
        self.writes.send(allowed).unwrap();
        if allowed {
            Ok(())
        } else {
            Err("durable ACK failed".into())
        }
    }
}

#[test]
fn hydration_retries_and_reset_is_not_durable_until_broker_acknowledges() {
    let (writes_tx, writes_rx) = mpsc::channel();
    let allow_save = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut store = AsyncStore::with_store(Box::new(RetryStore {
        loads: 0,
        writes: writes_tx,
        allow_save: allow_save.clone(),
    }));
    let deadline = Instant::now() + Duration::from_secs(3);
    while !store.loaded() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut state = store.load().unwrap().unwrap();
    assert_eq!(state.distance_m, 456);
    assert!(
        writes_rx.try_recv().is_err(),
        "failed hydration must never write defaults"
    );
    state.commands.insert(
        "reset".into(),
        super::super::counter::StoredCommand::default(),
    );
    store.save(&state).unwrap();
    assert!(!writes_rx.recv_timeout(Duration::from_secs(1)).unwrap());
    assert!(!store.command_durable("reset"));
    allow_save.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(store.flush(Duration::from_secs(3)));
    assert!(store.command_durable("reset"));
}
