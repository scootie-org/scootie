//! The observable scenario trace.
//!
//! Line protocol (one event per line, tab-separated, no escaping — fixtures are
//! ASCII by construction):
//!
//! ```text
//! state_set\t<key>\t<field>\t<value>
//! publish\t<channel>\t<payload>
//! queue_push\t<queue>\t<payload>
//! ```

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceEvent {
    StateSet {
        key: String,
        field: String,
        value: String,
    },
    Publish {
        channel: String,
        payload: String,
    },
    QueuePush {
        queue: String,
        payload: String,
    },
}

impl TraceEvent {
    pub fn to_line(&self) -> String {
        match self {
            TraceEvent::StateSet { key, field, value } => {
                format!("state_set\t{key}\t{field}\t{value}")
            }
            TraceEvent::Publish { channel, payload } => format!("publish\t{channel}\t{payload}"),
            TraceEvent::QueuePush { queue, payload } => format!("queue_push\t{queue}\t{payload}"),
        }
    }

    pub fn parse(line: &str) -> Result<TraceEvent, String> {
        let f: Vec<&str> = line.split('\t').collect();
        match f.as_slice() {
            ["state_set", key, field, value] => Ok(TraceEvent::StateSet {
                key: key.to_string(),
                field: field.to_string(),
                value: value.to_string(),
            }),
            ["publish", channel, payload] => Ok(TraceEvent::Publish {
                channel: channel.to_string(),
                payload: payload.to_string(),
            }),
            ["queue_push", queue, payload] => Ok(TraceEvent::QueuePush {
                queue: queue.to_string(),
                payload: payload.to_string(),
            }),
            _ => Err(format!("unparseable trace line: {line:?}")),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trace(pub Vec<TraceEvent>);

impl Trace {
    pub fn new() -> Trace {
        Trace(Vec::new())
    }

    pub fn push(&mut self, e: TraceEvent) {
        self.0.push(e);
    }

    pub fn state_set(&mut self, key: &str, field: &str, value: &str) {
        self.push(TraceEvent::StateSet {
            key: key.to_string(),
            field: field.to_string(),
            value: value.to_string(),
        });
    }

    pub fn publish(&mut self, channel: &str, payload: &str) {
        self.push(TraceEvent::Publish {
            channel: channel.to_string(),
            payload: payload.to_string(),
        });
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn parse_lines(text: &str) -> Result<Trace, String> {
        let mut t = Trace::new();
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            t.push(TraceEvent::parse(line)?);
        }
        Ok(t)
    }

    pub fn to_text(&self) -> String {
        self.0
            .iter()
            .map(|e| e.to_line())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_text())
    }
}
