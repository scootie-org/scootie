//! Bounded broker stream reader. Socket waits and reconnects never run on the
//! cloud/poll loop. Retained broker events are replayed after reconnect (at least
//! once); the memory queue is deliberately bounded and reports overflow.
use scootie_bus::client::{Client, Notification};
use scootie_bus::mirror::WakeCallback;
use scootie_bus::StopHandle;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{self, Receiver, TrySendError},
    Arc,
};
use std::thread::JoinHandle;
use std::time::Duration;

const TOPICS: [&str; 2] = ["events:faults", "ota:errors"];
const QUEUE_LIMIT: usize = 256;
const PAYLOAD_LIMIT: usize = 8192;
const RECONNECT_BACKOFF: Duration = Duration::from_millis(100);

pub struct TopicEvent {
    pub topic: String,
    pub payload: Vec<u8>,
}

pub struct TopicReader {
    events: Receiver<TopicEvent>,
    stop: Option<StopHandle>,
    dropped: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl TopicReader {
    pub fn start(socket: PathBuf) -> Self {
        Self::start_with_wake(socket, None)
    }

    pub fn try_start_with_wake(
        socket: PathBuf,
        notify: Option<WakeCallback>,
    ) -> std::io::Result<Self> {
        let (tx, events) = mpsc::sync_channel(QUEUE_LIMIT);
        let stop = StopHandle::new()?;
        let dropped = Arc::new(AtomicU64::new(0));
        let stop_thread = stop.clone();
        let dropped_thread = dropped.clone();
        let worker = std::thread::Builder::new()
            .name("telemetry-topics".into())
            .spawn(move || {
                let stop_fd = stop_thread.raw_fd();
                while !stop_thread.is_stopped() {
                    let session = (|| -> Result<(), String> {
                        let mut bus = Client::connect(&socket).map_err(|e| e.to_string())?;
                        for topic in TOPICS {
                            bus.topic_subscribe(topic, 0)?;
                        }
                        while !stop_thread.is_stopped() {
                            match bus.next_notification_interruptible(stop_fd) {
                                Ok(Some(Notification::TopicEntry { topic, payload, .. })) => {
                                    if payload.len() > PAYLOAD_LIMIT {
                                        dropped_thread.fetch_add(1, Ordering::Relaxed);
                                        if let Some(cb) = &notify {
                                            cb();
                                        }
                                        continue;
                                    }
                                    match tx.try_send(TopicEvent { topic, payload }) {
                                        Ok(()) => {
                                            if let Some(cb) = &notify {
                                                cb();
                                            }
                                        }
                                        Err(TrySendError::Full(_)) => {
                                            dropped_thread.fetch_add(1, Ordering::Relaxed);
                                            if let Some(cb) = &notify {
                                                cb();
                                            }
                                        }
                                        Err(TrySendError::Disconnected(_)) => return Ok(()),
                                    }
                                }
                                Ok(Some(_)) => {}
                                Ok(None) => return Ok(()),
                                Err(e) => return Err(e.to_string()),
                            }
                        }
                        Ok(())
                    })();
                    if session.is_err() && !stop_thread.is_stopped() {
                        let _ = stop_thread.wait_timeout(RECONNECT_BACKOFF);
                    }
                }
            })?;
        Ok(Self {
            events,
            stop: Some(stop),
            dropped,
            worker: Some(worker),
        })
    }

    pub fn start_with_wake(socket: PathBuf, notify: Option<WakeCallback>) -> Self {
        match Self::try_start_with_wake(socket, notify) {
            Ok(reader) => reader,
            Err(e) => {
                log::error!("TopicReader: failed to start background reader: {e}");
                let (_tx, events) = mpsc::sync_channel(1);
                Self {
                    events,
                    stop: None,
                    dropped: Arc::new(AtomicU64::new(0)),
                    worker: None,
                }
            }
        }
    }

    /// A bounded batch prevents a hot topic from starving cloud work.
    pub fn drain(&self) -> Vec<TopicEvent> {
        self.events.try_iter().take(QUEUE_LIMIT).collect()
    }

    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::Relaxed)
    }

    /// Signal the background topic reader to exit immediately and wait for it
    /// to join. Safe to call more than once.
    pub fn stop(&mut self) {
        if let Some(stop) = &self.stop {
            stop.stop();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for TopicReader {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
#[path = "../tests/unit/topics.rs"]
mod tests;
