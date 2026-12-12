//! SMS send/receive through ModemManager.
//!
//! Uses the [`ModemDevice`] messaging calls. Outbound objects are always
//! deleted after the send (a sent message left in storage counts against the
//! module's small slot limit just like a received one), inbound messages are
//! delivered **before** they are deleted so a failed delivery leaves the modem
//! copy as the retry buffer, and a message already delivered but not yet
//! deleted is never delivered twice.

use std::collections::BTreeMap;

use crate::device::{ModemDevice, ModemError};

/// The payload accepted on the `scooter:sms` command queue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SendRequest {
    pub id: String,
    pub to: String,
    pub text: String,
}

impl SendRequest {
    /// Build the `sms:sent` event payload. The caller's [`SendRequest::id`] is
    /// echoed as `request-id` so a sender can correlate outcomes with its own
    /// requests; `timestamp` is the RFC3339 UTC instant of the result.
    pub fn sent_payload(&self, outcome: Outcome, err: &str, timestamp: &str) -> String {
        serde_json::json!({
            "request-id": self.id,
            "to": self.to,
            "text": self.text,
            "outcome": outcome.wire(),
            "error": err,
            "timestamp": timestamp,
        })
        .to_string()
    }
}

/// One parsed inbound message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub number: String,
    pub text: String,
    pub timestamp: String,
}

/// The result of a send; the service maps it to `sms.state` and the sent stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Error,
    NoModem,
}

impl Outcome {
    /// Terminal `sms:sent` outcome.
    pub fn wire(self) -> &'static str {
        match self {
            Outcome::Ok => "sent",
            Outcome::Error => "error",
            Outcome::NoModem => "error",
        }
    }

    /// Terminal `sms.state` value. The service publishes `sending` before it
    /// calls [`SmsManager::send`]; after the call this is the value to publish.
    pub fn state(self) -> &'static str {
        match self {
            Outcome::Ok => "idle",
            Outcome::Error | Outcome::NoModem => "error",
        }
    }
}

/// One inbound message drained from the module store and awaiting the caller's
/// bus commit. [`SmsManager::commit_delivered`] deletes it only after the commit
/// succeeded; until then the module copy is the retry buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    /// Module store object id (`delete_sms`/`sms_props` key).
    pub id: String,
    pub message: Message,
}

/// Performs SMS send/receive against a [`ModemDevice`].
#[derive(Clone, Debug, Default)]
pub struct SmsManager {
    /// Inbound messages handed over but whose delete failed. Later drains only
    /// retry the delete instead of re-publishing. Keyed by object id with the
    /// message identity as the value, so a reused id still delivers.
    delivered_undeleted: BTreeMap<String, Message>,
}

impl SmsManager {
    pub fn new() -> SmsManager {
        SmsManager::default()
    }

    /// Create, transmit, and delete one outbound message.
    pub fn send(&mut self, dev: &mut dyn ModemDevice, req: &SendRequest) -> (Outcome, String) {
        if req.to.is_empty() {
            return (Outcome::Error, "missing recipient".to_string());
        }
        let id = match dev.create_sms(&req.to, &req.text) {
            Ok(id) => id,
            Err(ModemError::Unavailable) => {
                return (Outcome::NoModem, "no modem available".to_string())
            }
            Err(e) => return (Outcome::Error, format!("create sms: {e}")),
        };

        let result = dev.send_sms(&id);

        // Always clean up the created object, whether or not the send succeeded.
        let _ = dev.delete_sms(&id);

        match result {
            Ok(()) => (Outcome::Ok, String::new()),
            Err(ModemError::Unavailable) => (Outcome::NoModem, "no modem available".to_string()),
            Err(e) => (Outcome::Error, format!("send sms: {e}")),
        }
    }

    /// Collect the inbound messages that still need a bus commit. Nothing is
    /// deleted here: the module copy remains the retry buffer until the caller
    /// confirms the commit with [`SmsManager::commit_delivered`]. Status reports
    /// and stale outbound objects are deleted; `receiving` is left for later.
    pub fn drain_pending(&mut self, dev: &mut dyn ModemDevice) -> Result<Vec<Pending>, ModemError> {
        let paths = dev.list_sms()?;
        let mut pending = Vec::new();
        for id in paths {
            if let Some(p) = self.pending_one(dev, &id) {
                pending.push(p);
            }
        }
        Ok(pending)
    }

    /// Finish a staged delivery: `committed == false` is a failed bus publish,
    /// which leaves the module copy so the next drain redelivers. On success the
    /// object is deleted; a failed delete is remembered by id and identity so the
    /// next drain retries only the delete and never republishes the message.
    pub fn commit_delivered(&mut self, dev: &mut dyn ModemDevice, p: &Pending, committed: bool) {
        if !committed {
            return;
        }
        if dev.delete_sms(&p.id).is_ok() {
            self.delivered_undeleted.remove(&p.id);
        } else {
            self.delivered_undeleted
                .insert(p.id.clone(), p.message.clone());
        }
    }

    /// Classify one store object without handing it over. `Some` means a fresh
    /// inbound message that must be committed first; anything already handled is
    /// deleted (or retried) here and yields `None`.
    fn pending_one(&mut self, dev: &mut dyn ModemDevice, id: &str) -> Option<Pending> {
        let props = dev.sms_props(id).ok()?;

        match props.kind.as_str() {
            // Still assembling; leave for a later drain.
            "receiving" => None,
            // Status reports and stale outbound objects are just cleaned up.
            "status-report" | "sending" | "sent" => {
                let _ = dev.delete_sms(id);
                None
            }
            _ => {
                let msg = Message {
                    number: props.number.clone(),
                    text: props.text.clone(),
                    timestamp: props.timestamp.clone(),
                };
                if self.delivered_undeleted.get(id) == Some(&msg) {
                    // Already committed in an earlier round; the object just
                    // wouldn't delete. Retry the delete, never re-publish.
                    if dev.delete_sms(id).is_ok() {
                        self.delivered_undeleted.remove(id);
                    }
                    return None;
                }
                Some(Pending {
                    id: id.to_string(),
                    message: msg,
                })
            }
        }
    }
}

/// Parse a complete command object, using empty-string defaults for absent
/// or non-string fields. Malformed JSON is rejected at this trust boundary.
pub fn parse_send_request(payload: &str) -> Option<SendRequest> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    let fields = value.as_object()?;
    let field = |key: &str| {
        fields
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let req = SendRequest {
        id: field("id"),
        to: field("to"),
        text: field("text"),
    };
    if req.to.is_empty() && req.text.is_empty() && req.id.is_empty() {
        return None;
    }
    Some(req)
}

#[cfg(test)]
#[path = "../tests/unit/sms.rs"]
mod tests;
