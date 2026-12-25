//! Timers: events that arrive in a session's inbox later. A timer that is
//! due becomes an ordinary event, so what follows (one turn at a time,
//! retries, dead letters) is what follows any event.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

use super::{InboundEvent, InboundKind, Policy, Priority, StoreError};

/// How many timers a session may hold.
pub const MAX_TIMERS: usize = 100;

/// An event to accept at `due_at`. A session holds one timer per id: setting
/// it again replaces it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timer {
    pub id: String,
    #[serde(with = "time::serde::rfc3339")]
    pub due_at: OffsetDateTime,
    #[serde(default)]
    pub kind: InboundKind,
    #[serde(default)]
    pub policy: Policy,
    #[serde(default)]
    pub priority: Priority,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// A due timer and the session it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct DueTimer {
    pub agent: String,
    pub key: String,
    pub timer: Timer,
}

#[derive(Debug, thiserror::Error)]
pub enum SetTimerError {
    #[error("the session already holds {MAX_TIMERS} timers")]
    Full,
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl Timer {
    /// The event this timer becomes. Its id names the timer, when it was due
    /// and what it says, so firing it twice is accepted once, and the same
    /// timer set again for another time is a new event.
    #[must_use]
    pub fn event(&self) -> InboundEvent {
        let mut event = InboundEvent {
            id: String::new(),
            kind: self.kind,
            policy: self.policy,
            priority: self.priority,
            text: self.text.clone(),
            images: self.images.clone(),
            meta: self.meta.clone(),
        };
        let hash = event.content_hash();
        event.id = format!("timer/{}/{}/{}", self.id, self.due_ms(), &hash[..8]);
        event
    }

    /// When it is due, in milliseconds since the Unix epoch: what stores
    /// keep and compare.
    #[must_use]
    pub fn due_ms(&self) -> i64 {
        i64::try_from(self.due_at.unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX)
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use serde_json::json;

    use super::*;

    fn timer(body: Value) -> Timer {
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn the_event_id_changes_with_the_timer_the_time_and_the_text() {
        let base = json!({ "id": "a", "due_at": "2027-01-04T09:00:00Z", "text": "hi" });
        let mut ids = vec![timer(base.clone()).event().id];
        for (field, value) in [
            ("id", "b"),
            ("due_at", "2027-01-04T09:00:01Z"),
            ("text", "ho"),
        ] {
            let mut changed = base.clone();
            changed[field] = json!(value);
            ids.push(timer(changed).event().id);
        }
        assert_eq!(timer(base).event().id, ids[0]);
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 4);
    }

    #[test]
    fn the_same_moment_in_another_offset_is_the_same_event() {
        let utc = json!({ "id": "a", "due_at": "2027-01-04T09:00:00Z", "text": "hi" });
        let lisbon = json!({ "id": "a", "due_at": "2027-01-04T10:00:00+01:00", "text": "hi" });
        assert_eq!(timer(utc).event().id, timer(lisbon).event().id);
    }
}
