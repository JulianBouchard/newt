//! The rows the key-value store keeps, stored as JSON, and the helpers that
//! read and write them inside a transaction.

use newt_core::message::Message;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Read, Write, keys};
use crate::sessions::Lease;
use crate::store::StoreError;

/// Milliseconds since the Unix epoch.
pub(super) fn now_ms() -> i64 {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    millis(elapsed)
}

pub(super) fn millis(duration: std::time::Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

pub(super) fn after_seconds(now: i64, seconds: f64) -> i64 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a lease or backoff of more than 2^63 ms is not a real input"
    )]
    let millis = (seconds * 1000.0) as i64;
    now.saturating_add(millis)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct SessionRow {
    pub lease_owner: Option<String>,
    pub lease_epoch: i64,
    pub lease_expires_at: Option<i64>,
    pub next_history_seq: i64,
    pub next_live_seq: i64,
    pub failed_attempts: i32,
    pub retry_after: Option<i64>,
    pub compaction_failures: i32,
    pub compaction_retry_after: Option<i64>,
    pub provider_state: Option<Value>,
    pub cancel_turn: Option<String>,
    pub cancel_requested_at: Option<i64>,
    /// Unconsumed inbox rows, so a sweep need not read every inbox.
    pub pending: i64,
    pub created_at: i64,
    /// The day of `spent_micros`, in days since 1970.
    #[serde(default)]
    pub spent_day: i32,
    #[serde(default)]
    pub spent_micros: i64,
}

impl SessionRow {
    /// What the session has spent on `day`.
    pub fn spent(&self, day: i32) -> i64 {
        if self.spent_day == day {
            self.spent_micros
        } else {
            0
        }
    }

    pub fn lease_free(&self, now: i64) -> bool {
        self.lease_owner.is_none() || self.lease_expires_at.is_some_and(|at| at < now)
    }

    pub fn lease_live(&self, now: i64) -> bool {
        self.lease_owner.is_some() && self.lease_expires_at.is_some_and(|at| at > now)
    }

    pub fn holds(&self, lease: &Lease) -> bool {
        self.lease_owner.as_deref() == Some(lease.owner.as_str()) && self.lease_epoch == lease.epoch
    }

    pub fn backing_off(&self, now: i64) -> bool {
        self.retry_after.is_some_and(|at| at > now)
    }

    pub fn release(&mut self) {
        self.lease_owner = None;
        self.lease_expires_at = None;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct InboxRow {
    pub id: i64,
    pub event_id: String,
    pub kind: String,
    pub policy: String,
    pub priority: i16,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    pub meta: Option<Value>,
    pub payload_hash: Option<String>,
    pub received_at: i64,
    pub consumed_at: Option<i64>,
    pub dead_letter: Option<String>,
    /// The seq of the event's `received` live frame.
    pub live_seq: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct HistoryRow {
    pub seq: i64,
    pub turn_id: String,
    pub kind: String,
    pub entry: Value,
    pub tokens: i32,
    pub created_at: i64,
}

/// A [`HistoryRow`] to write, borrowing its message instead of holding it as
/// a [`Value`].
#[derive(Serialize)]
pub(super) struct NewHistoryRow<'a> {
    pub seq: i64,
    pub turn_id: &'a str,
    pub kind: &'a str,
    pub entry: &'a Message,
    pub tokens: i32,
    pub created_at: i64,
}

/// A [`HistoryRow`] without its entry.
#[derive(Debug, Deserialize)]
pub(super) struct HistoryMeta {
    pub seq: i64,
    pub turn_id: String,
    pub kind: String,
    pub tokens: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CheckpointRow {
    pub through_seq: i64,
    pub snapshot: Value,
    pub summary: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct JournalRow {
    pub turn_id: String,
    pub seq: i32,
    pub kind: String,
    pub payload: Value,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct LiveRow {
    pub seq: i64,
    pub event: Value,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TurnEndRow {
    pub id: i64,
    pub agent: String,
    pub key: String,
    pub turn_id: String,
    pub payload: Value,
    pub attempts: i32,
    pub next_attempt_at: i64,
}

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
    serde_json::from_slice(bytes).map_err(StoreError::new)
}

pub(super) fn encode<T: Serialize>(row: &T) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(row).map_err(StoreError::new)
}

pub(super) fn get<T: DeserializeOwned>(
    read: &dyn Read,
    key: &[u8],
) -> Result<Option<T>, StoreError> {
    read.get(key)?.map(|bytes| decode(&bytes)).transpose()
}

pub(super) fn put<T: Serialize>(
    write: &mut dyn Write,
    key: &[u8],
    row: &T,
) -> Result<(), StoreError> {
    write.put(key, &encode(row)?)
}

/// Every row under `prefix`, in key order.
pub(super) fn scan<T: DeserializeOwned>(
    read: &dyn Read,
    prefix: &[u8],
) -> Result<Vec<T>, StoreError> {
    read.scan(prefix)?
        .iter()
        .map(|(_, bytes)| decode(bytes))
        .collect()
}

/// Up to `limit` rows under `prefix` from `start` on, in key order.
pub(super) fn range<T: DeserializeOwned>(
    read: &dyn Read,
    prefix: &[u8],
    start: &[u8],
    limit: usize,
) -> Result<Vec<T>, StoreError> {
    read.range(prefix, start, limit)?
        .iter()
        .map(|(_, bytes)| decode(bytes))
        .collect()
}

/// The last row under `prefix`.
pub(super) fn last<T: DeserializeOwned>(
    read: &dyn Read,
    prefix: &[u8],
) -> Result<Option<T>, StoreError> {
    read.last(prefix)?
        .map(|(_, bytes)| decode(&bytes))
        .transpose()
}

/// A session's history rows after `seq`, in order, without their entries.
pub(super) fn history_after(
    read: &dyn Read,
    agent: &str,
    key: &str,
    seq: i64,
) -> Result<Vec<HistoryMeta>, StoreError> {
    range(
        read,
        &keys::session(keys::HISTORY, agent, key),
        &keys::numbered(keys::HISTORY, agent, key, seq.saturating_add(1)),
        usize::MAX,
    )
}

/// The messages of a session's history after `seq`, in order. Each row is
/// parsed once, straight into its [`Message`].
pub(super) fn messages_after(
    read: &dyn Read,
    agent: &str,
    key: &str,
    seq: i64,
) -> Result<Vec<Message>, StoreError> {
    #[derive(Deserialize)]
    struct Row {
        kind: String,
        entry: Message,
    }
    #[derive(Deserialize)]
    struct Kind {
        kind: String,
    }
    let entries = read.range(
        &keys::session(keys::HISTORY, agent, key),
        &keys::numbered(keys::HISTORY, agent, key, seq.saturating_add(1)),
        usize::MAX,
    )?;
    let mut messages = Vec::with_capacity(entries.len());
    for (_, bytes) in entries {
        match serde_json::from_slice::<Row>(&bytes) {
            Ok(row) if row.kind == "message" => messages.push(row.entry),
            Err(error) if decode::<Kind>(&bytes)?.kind == "message" => {
                return Err(StoreError::new(error));
            }
            Ok(_) | Err(_) => {}
        }
    }
    Ok(messages)
}

/// Every row under `prefix` with its key, in key order.
pub(super) fn scan_keyed<T: DeserializeOwned>(
    read: &dyn Read,
    prefix: &[u8],
) -> Result<Vec<(Vec<u8>, T)>, StoreError> {
    read.scan(prefix)?
        .into_iter()
        .map(|(key, bytes)| Ok((key, decode(&bytes)?)))
        .collect()
}

pub(super) fn session(
    read: &dyn Read,
    agent: &str,
    key: &str,
) -> Result<Option<SessionRow>, StoreError> {
    get(read, &keys::session(keys::SESSION, agent, key))
}

pub(super) fn put_session(
    write: &mut dyn Write,
    agent: &str,
    key: &str,
    row: &SessionRow,
) -> Result<(), StoreError> {
    put(write, &keys::session(keys::SESSION, agent, key), row)
}

/// The next value of a counter, starting at 1.
pub(super) fn next_id(write: &mut dyn Write, counter: &[u8]) -> Result<i64, StoreError> {
    let next = get::<i64>(&*write, counter)?.unwrap_or(0) + 1;
    put(write, counter, &next)?;
    Ok(next)
}

pub(super) fn inbox_row(
    read: &dyn Read,
    agent: &str,
    key: &str,
    id: i64,
) -> Result<Option<InboxRow>, StoreError> {
    get(read, &keys::numbered(keys::INBOX, agent, key, id))
}

/// The session's unconsumed inbox rows, oldest first.
pub(super) fn pending(
    read: &dyn Read,
    agent: &str,
    key: &str,
) -> Result<Vec<InboxRow>, StoreError> {
    let mut rows = Vec::new();
    for (_, id) in scan_keyed::<i64>(read, &keys::session(keys::PENDING, agent, key))? {
        rows.extend(inbox_row(read, agent, key, id)?);
    }
    Ok(rows)
}

/// The id of the session's oldest unconsumed inbox row.
pub(super) fn oldest_pending(
    read: &dyn Read,
    agent: &str,
    key: &str,
) -> Result<Option<i64>, StoreError> {
    let prefix = keys::session(keys::PENDING, agent, key);
    read.range(&prefix, &prefix, 1)?
        .first()
        .map(|(_, bytes)| decode(bytes))
        .transpose()
}

/// Adds an unconsumed inbox row.
pub(super) fn add_inbox(
    write: &mut dyn Write,
    agent: &str,
    key: &str,
    row: &InboxRow,
) -> Result<(), StoreError> {
    put(write, &keys::numbered(keys::INBOX, agent, key, row.id), row)?;
    put(
        write,
        &keys::numbered(keys::PENDING, agent, key, row.id),
        &row.id,
    )
}

pub(super) fn journal(
    read: &dyn Read,
    agent: &str,
    key: &str,
) -> Result<Vec<JournalRow>, StoreError> {
    let mut rows: Vec<JournalRow> = scan(read, &keys::session(keys::JOURNAL, agent, key))?;
    rows.sort_by(|a, b| a.turn_id.cmp(&b.turn_id).then(a.seq.cmp(&b.seq)));
    Ok(rows)
}

/// Deletes every row of `table` that belongs to the session.
pub(super) fn delete_all(
    write: &mut dyn Write,
    table: u8,
    agent: &str,
    key: &str,
) -> Result<(), StoreError> {
    delete_prefix(write, &keys::session(table, agent, key))
}

/// Deletes every row under `prefix`.
pub(super) fn delete_prefix(write: &mut dyn Write, prefix: &[u8]) -> Result<(), StoreError> {
    for (row_key, _) in write.scan(prefix)? {
        write.delete(&row_key)?;
    }
    Ok(())
}

/// Marks inbox rows consumed, keeping the session's pending count right.
/// Rows of other sessions and unknown ids are skipped.
pub(super) fn consume(
    write: &mut dyn Write,
    agent: &str,
    key: &str,
    session: &mut SessionRow,
    ids: &[i64],
    now: i64,
    dead_letter: Option<&str>,
) -> Result<Vec<InboxRow>, StoreError> {
    let mut consumed = Vec::with_capacity(ids.len());
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    for id in sorted {
        let row_key = keys::numbered(keys::INBOX, agent, key, id);
        let Some(mut row) = get::<InboxRow>(&*write, &row_key)? else {
            continue;
        };
        if row.consumed_at.is_none() {
            session.pending -= 1;
            write.delete(&keys::numbered(keys::PENDING, agent, key, id))?;
        }
        row.consumed_at = Some(now);
        if let Some(reason) = dead_letter {
            row.dead_letter = Some(reason.to_owned());
        }
        put(write, &row_key, &row)?;
        consumed.push(row);
    }
    Ok(consumed)
}

/// A turn-end payload with the `events` it answered: their ids and meta, in
/// inbox order.
pub(super) fn turn_end_payload(payload: &Value, events: &[InboxRow]) -> Value {
    let mut payload = payload.clone();
    let events: Vec<Value> = events
        .iter()
        .map(|row| serde_json::json!({ "id": row.event_id, "meta": row.meta }))
        .collect();
    if let Value::Object(fields) = &mut payload {
        fields.insert("events".to_owned(), Value::Array(events));
    }
    payload
}

pub(super) fn queue_turn_end(
    write: &mut dyn Write,
    agent: &str,
    key: &str,
    turn_id: &str,
    payload: Value,
    now: i64,
) -> Result<(), StoreError> {
    let id = next_id(write, keys::TURN_END_IDS)?;
    put(
        write,
        &keys::turn_end(id),
        &TurnEndRow {
            id,
            agent: agent.to_owned(),
            key: key.to_owned(),
            turn_id: turn_id.to_owned(),
            payload,
            attempts: 0,
            next_attempt_at: now,
        },
    )
}
