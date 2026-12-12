//! Bounded broker stream reader. Socket waits and reconnects never run on the
//! cloud/poll loop. Retained broker events are replayed after reconnect (at least
//! once); the memory queue is deliberately bounded and reports overflow.
use scootie_bus::client::{Client, Notification};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, TrySendError},
    Arc,
};
use std::thread::JoinHandle;
use std::time::Duration;

const TOPICS: [&str; 2] = ["events:faults", "ota:errors"];
const QUEUE_LIMIT: usize = 256;
const PAYLOAD_LIMIT: usize = 8192;

pub struct TopicEvent {
    pub topic: String,
    pub payload: Vec<u8>,
}
pub struct TopicReader {
    events: Receiver<TopicEvent>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}
impl TopicReader {
    pub fn start(socket: PathBuf) -> Self {
        let (tx, events) = mpsc::sync_channel(QUEUE_LIMIT);
        let stop = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let stop_thread = stop.clone();
        let dropped_thread = dropped.clone();
        let worker = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                let session = (|| -> Result<(), String> {
                    let mut bus = Client::connect(&socket).map_err(|e| e.to_string())?;
                    for topic in TOPICS {
                        bus.topic_subscribe(topic, 0)?;
                    }
                    while !stop_thread.load(Ordering::Relaxed) {
                        match bus.next_notification() {
                            Ok(Notification::TopicEntry { topic, payload, .. }) => {
                                if payload.len() > PAYLOAD_LIMIT {
                                    dropped_thread.fetch_add(1, Ordering::Relaxed);
                                    continue;
                                }
                                match tx.try_send(TopicEvent { topic, payload }) {
                                    Ok(()) => {}
                                    Err(TrySendError::Full(_)) => {
                                        dropped_thread.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                                }
                            }
                            Ok(_) => {}
                            Err(scootie_bus::BusError::Idle) => {}
                            Err(e) => return Err(e.to_string()),
                        }
                    }
                    Ok(())
                })();
                if session.is_err() && !stop_thread.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        Self {
            events,
            stop,
            dropped,
            worker: Some(worker),
        }
    }
    /// A bounded batch prevents a hot topic from starving cloud work.
    pub fn drain(&self) -> Vec<TopicEvent> {
        self.events.try_iter().take(QUEUE_LIMIT).collect()
    }
    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::Relaxed)
    }
}
impl Drop for TopicReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/topics.rs"]
mod tests;
