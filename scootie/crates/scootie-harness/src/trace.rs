//! The observable trace and its comparison diff.
//!
//! An oracle-assisted run compares the trace of the superseded system against
//! the trace of the port on the same fixtures; the port is done when the two
//! match (§4.2). The trace is also the machine-readable half of a run record,
//! so an oracle-free run carries the same observable shape it will be diffed on
//! later.
//!
//! Line protocol (one event per line, tab-separated, no escaping — fixtures are
//! ASCII by construction):
//!
//! ```text
//! state_set\t<key>\t<field>\t<value>
//! publish\t<channel>\t<payload>
//! queue_push\t<queue>\t<payload>
//! ```
//!
//! The oracle capture command (`SCOOTIE_ORACLE_CMD`, see `oracle.rs`) prints these
//! lines on stdout; the harness parses them and diffs by position.

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceEvent {
    StateSet { key: String, field: String, value: String },
    Publish { channel: String, payload: String },
    QueuePush { queue: String, payload: String },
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

    /// Positional diff, reference first. Empty means parity. Deliberately
    /// positional, not set-based: the corpus asserts *ordering* (the
    /// GPIO-before-publish rule of VS-02), so a reordered trace must not compare
    /// equal. A named ceiling: no subsequence alignment — a port that both drops
    /// and adds an event reports two mismatches rather than one.
    pub fn diff(reference: &Trace, actual: &Trace) -> Vec<String> {
        let mut out = Vec::new();
        let n = reference.0.len().max(actual.0.len());
        for i in 0..n {
            match (reference.0.get(i), actual.0.get(i)) {
                (Some(r), Some(a)) if r == a => {}
                (Some(r), Some(a)) => out.push(format!(
                    "event {i}: reference `{}` != actual `{}`",
                    r.to_line(),
                    a.to_line()
                )),
                (Some(r), None) => out.push(format!("event {i}: missing from actual: `{}`", r.to_line())),
                (None, Some(a)) => out.push(format!("event {i}: unexpected in actual: `{}`", a.to_line())),
                (None, None) => unreachable!(),
            }
        }
        out
    }
}

impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_text())
    }
}
