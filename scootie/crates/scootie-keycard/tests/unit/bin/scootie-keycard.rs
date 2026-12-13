use super::*;
use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Op;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{
    BusError, FaultBus, MirrorMeta, QueueBus, SetBus, StateBus, TopicBus, TransactionBus,
};

#[derive(Default)]
struct QueueRecorder {
    sent: Vec<(String, String)>,
}

impl StateBus for QueueRecorder {
    fn state_get(&mut self, _key: StateKey) -> Result<Hash, BusError> {
        Ok(Hash::new())
    }
    fn state_push(
        &mut self,
        _key: StateKey,
        _fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        Ok(Vec::new())
    }
}
impl QueueBus for QueueRecorder {
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        self.sent.push((
            queue.to_string(),
            String::from_utf8_lossy(payload).into_owned(),
        ));
        Ok(())
    }
    fn queue_receive(
        &mut self,
        _queue: &str,
        _deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        Ok(None)
    }
    fn queue_try_receive(&mut self, _queue: &str) -> Result<Option<Vec<u8>>, BusError> {
        Ok(None)
    }
}
impl SetBus for QueueRecorder {
    fn set_add(&mut self, _set: &str, _member: &str) -> Result<bool, BusError> {
        Ok(true)
    }
    fn set_remove(&mut self, _set: &str, _member: &str) -> Result<bool, BusError> {
        Ok(true)
    }
    fn set_has(&mut self, _set: &str, _member: &str) -> Result<bool, BusError> {
        Ok(false)
    }
    fn set_all(&mut self, _set: &str) -> Result<Vec<String>, BusError> {
        Ok(Vec::new())
    }
}
impl TopicBus for QueueRecorder {
    fn topic_publish(
        &mut self,
        _topic: &str,
        _payload: &[u8],
        _max_len: u32,
    ) -> Result<u64, BusError> {
        Ok(1)
    }
}
impl FaultBus for QueueRecorder {
    fn fault_raise(&mut self, _group: &str, _code: &str) -> Result<bool, BusError> {
        Ok(true)
    }
    fn fault_clear(&mut self, _group: &str, _code: &str) -> Result<bool, BusError> {
        Ok(true)
    }
}
impl TransactionBus for QueueRecorder {
    fn transaction(&mut self, _ops: &[Op]) -> Result<(), BusError> {
        Ok(())
    }
}
impl MirrorMeta for QueueRecorder {}

/// Blinking must emit the colour that was set before `start_blink` and turn off
/// on `stop_blink`.
#[test]
fn bus_led_blink_uses_set_colour_and_stops_cleanly() {
    let mut led = BusLed::new();
    let mut bus = QueueRecorder::default();

    led.set_rgb(Rgb::Red);
    led.start_blink(500);
    // Repeated start_blink while already blinking is ignored.
    led.start_blink(500);
    led.stop_blink();
    // Repeated stop_blink when not blinking is ignored.
    led.stop_blink();
    led.flush(&mut bus);

    assert_eq!(
        bus.sent,
        vec![
            (Q_LED_RING.to_string(), "rgb:red".to_string()),
            (Q_LED_RING.to_string(), "blink:red:500".to_string()),
            (Q_LED_RING.to_string(), "off".to_string()),
        ]
    );
}

/// Positive control: with no colour set, a blink defaults to green.
#[test]
fn bus_led_blink_defaults_to_green_before_any_colour_is_set() {
    let mut led = BusLed::new();
    let mut bus = QueueRecorder::default();

    led.start_blink(250);
    led.flush(&mut bus);

    assert_eq!(
        bus.sent,
        vec![(Q_LED_RING.to_string(), "blink:green:250".to_string())]
    );
}

/// Turn-signal learn cues route over `scooter:led:fade` as `<led>:<mode>`.
#[test]
fn bus_led_routes_patterns_to_led_fade_queue() {
    let mut led = BusLed::new();
    let mut bus = QueueRecorder::default();

    led.pattern(3, 2);
    led.pattern(7, 3);
    led.set_rgb(Rgb::Off);
    led.flush(&mut bus);

    assert_eq!(
        bus.sent,
        vec![
            (Q_LED_FADE.to_string(), "3:2".to_string()),
            (Q_LED_FADE.to_string(), "7:3".to_string()),
            (Q_LED_RING.to_string(), "off".to_string()),
        ]
    );
}

#[test]
fn idle_loop_sleeps_up_to_60s_without_tag_and_probes_at_100ms_while_present() {
    // No tag present and no deadline: sleep up to the 60 s idle cap (IRQ/wake
    // pipe/stop handle interrupt `poll(2)` immediately).
    assert_eq!(sleep_budget(None, 1_000, idle_cap(false)), 60_000);
    assert_eq!(sleep_budget(Some(120_000), 1_000, idle_cap(false)), 60_000);
    // Tag actively present: 100 ms presence probe cap for departure detection.
    assert_eq!(sleep_budget(None, 1_000, idle_cap(true)), 100);
    // LED/auth/reopen deadlines still fire on time.
    assert_eq!(sleep_budget(Some(1_030), 1_000, idle_cap(true)), 30);
    assert_eq!(sleep_budget(Some(6_000), 1_000, idle_cap(false)), 5_000);
    assert_eq!(sleep_budget(Some(900), 1_000, idle_cap(false)), 1);
}

#[test]
fn poll_wait_wakes_immediately_on_stop_handle_and_wake_pipe() {
    let wake = WakePipe::new().unwrap();
    let stop = StopHandle::new().unwrap();

    let started = Instant::now();
    stop.stop();
    poll_wait(&[], wake.raw_fd(), stop.raw_fd(), 5_000);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "poll_wait must wake immediately on StopHandle"
    );

    let stop2 = StopHandle::new().unwrap();
    let cb = wake.wake_callback();
    let started = Instant::now();
    cb();
    poll_wait(&[], wake.raw_fd(), stop2.raw_fd(), 5_000);
    wake.drain();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "poll_wait must wake immediately on WakePipe"
    );
}
