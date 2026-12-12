//! Bounded broker stream reader. Socket waits and reconnects never run on the
//! cloud/poll loop. Retained broker events are replayed after reconnect (at least
//! once); the memory queue is deliberately bounded and reports overflow.
use scootie_bus::client::{Client, Notification};
use scootie_bus::mirror::WakeCallback;
use scootie_bus::WakePipe;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, TrySendError},
    Arc, Condvar, Mutex,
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
    stop: Arc<AtomicBool>,
    wake: WakeCallback,
    backoff: Arc<(Mutex<bool>, Condvar)>,
    dropped: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl TopicReader {
    pub fn start(socket: PathBuf) -> Self {
        let (tx, events) = mpsc::sync_channel(QUEUE_LIMIT);
        let stop = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let wake_pipe = WakePipe::new().expect("create TopicReader wake pipe");
        let wake = wake_pipe.wake_callback();
        let backoff = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_thread = stop.clone();
        let backoff_thread = backoff.clone();
        let dropped_thread = dropped.clone();
        let worker = std::thread::spawn(move || {
            let stop_fd = wake_pipe.raw_fd();
            while !stop_thread.load(Ordering::Relaxed) {
                let session = (|| -> Result<(), String> {
                    let mut bus = Client::connect(&socket).map_err(|e| e.to_string())?;
                    for topic in TOPICS {
                        bus.topic_subscribe(topic, 0)?;
                    }
                    while !stop_thread.load(Ordering::Relaxed) {
                        match bus.next_notification_interruptible(stop_fd) {
                            Ok(Some(Notification::TopicEntry { topic, payload, .. })) => {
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
                            Ok(Some(_)) => {}
                            Ok(None) => return Ok(()),
                            Err(e) => return Err(e.to_string()),
                        }
                    }
                    Ok(())
                })();
                if session.is_err() && !stop_thread.load(Ordering::Relaxed) {
                    let (lock, cvar) = &*backoff_thread;
                    let stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !*stopped {
                        let _ = cvar.wait_timeout(stopped, RECONNECT_BACKOFF);
                    }
                }
            }
            drop(wake_pipe);
        });
        Self {
            events,
            stop,
            wake,
            backoff,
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

    /// Signal the background topic reader to exit immediately and wait for it
    /// to join. Safe to call more than once.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let (lock, cvar) = &*self.backoff;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        (self.wake)();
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
