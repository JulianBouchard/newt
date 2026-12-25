//! Where sessions live: their inbox, leases, turn journal, history,
//! checkpoints and live feed. The runner and the HTTP API reach them through
//! [`Store`], a handle on any [`Storage`]: [`postgres::PgStore`], or with
//! the `redb` or `sled` feature an embedded store in `kv`.

pub mod cancel;
pub mod checkpoints;
pub mod database;
mod events;
pub mod fork;
pub mod journal;
pub mod kv;
pub mod postgres;
pub mod retention;
pub mod timers;
pub mod turn_start;

pub use events::{
    AcceptError, Accepted, DEFAULT_MAX_PENDING_EVENTS, InboundEvent, InboundKind, Policy, Priority,
};

use std::collections::HashMap;
use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use newt_core::checkpoint::Checkpoint;
use newt_core::journal::JournalEntry;
use newt_core::message::Message;
use newt_core::notes::Notes;
use newt_core::prompt::Lane;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sessions::{CommitError, Lease, Owned, PendingEvent, TurnCommit, TurnEnd};
use cancel::CancelRequest;
use checkpoints::CompactionState;
use fork::{Fork, ForkError, HistoryEntry};
use retention::{Deleted, Pruned, Retention};
use timers::{DueTimer, SetTimerError, Timer};
use turn_start::{Begun, NextTurn};

/// The longest a session waits after failed turns, in seconds.
pub(crate) const MAX_BACKOFF_SECONDS: f64 = 300.0;
/// How long a claimed turn end is held before another claim may retry it.
pub(crate) const TURN_END_LEASE_SECONDS: f64 = 30.0;
/// The longest a turn end waits between retries, in seconds.
pub(crate) const TURN_END_MAX_BACKOFF_SECONDS: f64 = 300.0;
/// The longest a session waits after failed compactions: a day.
pub(crate) const MAX_COMPACTION_BACKOFF_SECONDS: f64 = 86_400.0;

/// newt's estimate of the tokens in a text: one per four bytes.
pub(crate) const fn estimate_tokens(text: &str) -> usize {
    text.len() / 4
}

/// A storage backend failed. What failed is in the message; callers log it
/// and fail the request or retry the work.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct StoreError(Box<dyn std::error::Error + Send + Sync>);

impl StoreError {
    pub fn new(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self(error.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub lease_owner: Option<String>,
    pub lease_epoch: i64,
    pub pending_events: i64,
    pub history_entries: i64,
    pub live_seq: i64,
}

/// What an accepted event's `received` live frame carries besides its ids: the event's
/// `meta` (`live_meta`) and its text (`live_stream`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveDetail {
    pub meta: bool,
    pub text: bool,
}

impl From<bool> for LiveDetail {
    fn from(meta: bool) -> Self {
        Self { meta, text: false }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveEvent {
    pub seq: i64,
    pub event: Value,
}

/// One notification from any instance sharing the storage: a live feed
/// payload (see [`live_payload`]), or the topic of a session with new inbox
/// events or a cancel request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notified {
    Live(String),
    Inbox(String),
    Cancel(String),
}

/// A subscription to [`Notified`] messages. An error means the subscription
/// is lost; the caller subscribes again.
pub trait Notifications: Send {
    fn next(&mut self) -> Pin<Box<dyn Future<Output = Result<Notified, StoreError>> + Send + '_>>;
}

/// Whether a commit waits for the disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Durability {
    /// Every commit is on disk before it returns.
    #[default]
    Full,
    /// Commits return without waiting for the disk, and the store stays
    /// consistent. Postgres loses at most its last commits (well under a
    /// second) on an OS crash or power cut and nothing when newt alone
    /// crashes; redb and sled keep the newest commits in newt's own memory
    /// until their next flush, half a second at most, so they lose those on
    /// any crash of newt too. A clean shutdown loses nothing, and neither
    /// does any crash lose what a turn waits on before a durable or outward
    /// call: the runner flushes the store first.
    Relaxed,
    /// The least protection newt has, for the most speed: `relaxed`, no turn
    /// journal, and newt's own Postgres without `fsync`. A crash runs an
    /// unfinished turn again from its events, so its writes and sends happen
    /// again, and an OS crash or power cut can corrupt `embedded` Postgres.
    Glass,
}

/// The backend's connection pool, for the runner's samples. A backend
/// without one reports zeros.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Connections {
    pub size: u32,
    pub idle: usize,
}

/// Per-agent caps on a session's unconsumed events; an agent not listed
/// gets [`DEFAULT_MAX_PENDING_EVENTS`].
#[derive(Debug, Clone, Default)]
pub struct PendingCaps(Arc<HashMap<String, usize>>);

impl PendingCaps {
    pub fn new(caps: HashMap<String, usize>) -> Self {
        Self(Arc::new(caps))
    }

    pub fn cap(&self, agent: &str) -> i64 {
        let cap = self
            .0
            .get(agent)
            .copied()
            .unwrap_or(DEFAULT_MAX_PENDING_EVENTS);
        i64::try_from(cap).unwrap_or(i64::MAX)
    }
}

/// Everything newt stores. Every method returns a future that owns its
/// arguments, so a backend is used as `dyn Storage` and the runner can spawn
/// its calls. A write that names a [`Lease`] happens only while the lease is
/// still held at that epoch.
pub trait Storage: std::fmt::Debug + Send + Sync + 'static {
    /// Whether the backend answers.
    fn ping(&self) -> Owned<()>;

    fn connections(&self) -> Connections {
        Connections::default()
    }

    /// Makes every commit so far survive newt's process ending, however it
    /// ends: a store that can go down with newt (embedded Postgres, redb,
    /// sled) puts them on disk; a Postgres server of its own already has
    /// them. The runner calls it before it confirms a journal entry a turn
    /// waits on, and at shutdown.
    fn flush(&self) -> Owned<()> {
        Box::pin(async { Ok(()) })
    }

    /// Subscribes to notifications from every instance sharing the storage.
    fn listen(&self) -> Owned<Box<dyn Notifications>>;

    fn session_status(&self, agent: &str, key: &str) -> Owned<Option<SessionStatus>>;

    /// Adds an event to the session's inbox (creating the session), with a
    /// `received` frame on its live feed, and notifies listeners. Accepting
    /// the same id with the same content again is a duplicate, not an error.
    fn accept_event(
        &self,
        agent: &str,
        key: &str,
        event: &InboundEvent,
        detail: LiveDetail,
    ) -> Owned<Accepted, AcceptError>;

    /// Flags the session's running turn for cancellation and notifies every
    /// instance. `turn`, when given, must be the running one.
    fn request_cancel(&self, agent: &str, key: &str, turn: Option<&str>) -> Owned<CancelRequest>;

    /// The turn a cancel was requested for, when `owner` still holds the
    /// session.
    fn requested_cancel(&self, owner: &str, agent: &str, key: &str) -> Owned<Option<String>>;

    /// Takes the session's lease, counting a failed attempt when it takes
    /// over an expired one, with the milliseconds spent waiting for a
    /// connection. `None` when another owner holds it or the session is
    /// backing off. The work is read by a later call, so it includes anything
    /// a previous owner committed while the claim waited.
    fn claim(
        &self,
        agent: &str,
        key: &str,
        owner: &str,
        ttl: Duration,
    ) -> Owned<(Option<Lease>, u64)>;

    /// What the session's next turn answers: an interrupted turn to resume,
    /// or the waiting events. When there is nothing, releases the lease in
    /// the same step.
    fn next_turn_or_release(&self, lease: &Lease) -> Owned<NextTurn>;

    /// Writes a new turn's start (when `fresh`) and reads the history, with
    /// the milliseconds spent waiting for a connection. `None` when the lease
    /// moved before the start could be written.
    fn begin_turn(
        &self,
        lease: &Lease,
        turn_id: &str,
        inbox_ids: &[i64],
        fresh: bool,
    ) -> Owned<Option<Begun>>;

    /// Appends entries to the open turn's journal from `first_seq`. False when
    /// the lease moved and nothing was written. Without `durable` the write
    /// survives newt stopping, not the storage.
    fn append_journal_batch(
        &self,
        lease: &Lease,
        turn_id: &str,
        first_seq: i32,
        entries: Vec<JournalEntry>,
        durable: bool,
    ) -> Owned<bool>;

    /// The session's unconsumed events, oldest first.
    fn pending_events(&self, lease: &Lease) -> Owned<Vec<PendingEvent>>;

    /// Commits a turn while `lease` holds the session, all or nothing:
    /// appends its messages to history, consumes its events, saves the
    /// provider state when it has one, queues its turn-end callback, drops
    /// its journal, clears failed attempts and cancel requests, and renews
    /// the lease for `ttl`. A reset turn starts a new conversation at its
    /// first message. [`CommitError::Fenced`] when the lease moved.
    fn commit_turn(&self, lease: &Lease, turn: TurnCommit, ttl: Duration)
    -> Owned<(), CommitError>;

    /// The session's conversation since its latest checkpoint, starting with
    /// the checkpoint's summary.
    fn history(&self, lease: &Lease) -> Owned<Vec<Message>>;

    fn compaction_state(&self, lease: &Lease) -> Owned<CompactionState>;

    /// Appends `flushed` to history and writes a checkpoint through
    /// `through_seq`, clearing compaction failures; all or nothing, while
    /// `lease` holds the session.
    fn commit_compaction(
        &self,
        lease: &Lease,
        turn_id: String,
        flushed: Vec<Message>,
        through_seq: i64,
        checkpoint: Checkpoint,
    ) -> Owned<(), CommitError>;

    /// The session's notes; empty when it has none.
    fn notes(&self, agent: &str, key: &str) -> Owned<Notes>;

    /// Replaces the session's notes, while `lease` holds it.
    fn set_notes(&self, lease: &Lease, notes: Notes) -> Owned<(), CommitError>;

    /// Keeps a timer for the session, creating the session, in place of the
    /// one with the same id. [`SetTimerError::Full`] when it would be one more
    /// than [`timers::MAX_TIMERS`].
    fn set_timer(&self, agent: &str, key: &str, timer: Timer) -> Owned<(), SetTimerError>;

    /// The session's timers, soonest first.
    fn timers(&self, agent: &str, key: &str) -> Owned<Vec<Timer>>;

    /// Deletes one timer; false when there was none.
    fn delete_timer(&self, agent: &str, key: &str, id: &str) -> Owned<bool>;

    /// The first due timer of up to `limit` sessions, longest due first: one
    /// each, so a session that cannot take its timers holds up no other.
    fn due_timers(&self, limit: i64) -> Owned<Vec<DueTimer>>;

    /// Accepts a due timer's event and deletes the timer, or keeps what
    /// [`Timer::after`] makes of it, both or neither.
    /// `None` when the timer was deleted or set to something else since it
    /// was listed.
    fn fire_timer(&self, due: DueTimer, detail: LiveDetail)
    -> Owned<Option<Accepted>, AcceptError>;

    /// Adds to what the session has spent on `day` (days since 1970, UTC), in
    /// millionths of a dollar. A new day starts from 0.
    fn add_spend(&self, agent: &str, key: &str, day: i32, micros: i64) -> Owned<()>;

    /// What the session has spent on `day`; 0 when it does not exist.
    fn spent(&self, agent: &str, key: &str, day: i32) -> Owned<i64>;

    /// Counts a failed compaction and backs the next one off exponentially
    /// from `base_seconds`, at most a day; returns the failures so far.
    fn record_compaction_failure(&self, lease: &Lease, base_seconds: f64) -> Owned<i32>;

    /// The lane a woken session's turn will run in: interactive when any of
    /// its unconsumed events is, or when it has none.
    fn pending_lane(&self, agent: &str, key: &str) -> Owned<Lane>;

    fn release(&self, lease: &Lease) -> Owned<()>;

    /// Releases the session and keeps it unclaimed for `pause`, whatever
    /// arrives. Not counted as a failed attempt.
    fn release_for(&self, lease: &Lease, pause: Duration) -> Owned<()>;

    /// The session's failed attempts so far, while `lease` holds it; 0 when
    /// it no longer does.
    fn failed_attempts(&self, lease: &Lease) -> Owned<i32>;

    /// Releases the lease, counts a failed attempt and backs the session off
    /// exponentially from `base_seconds`, at most five minutes; returns the
    /// failed attempts, 0 when the lease had moved.
    fn release_with_backoff(&self, lease: &Lease, base_seconds: f64) -> Owned<i32>;

    /// Renews `owner`'s leases on the `running` sessions for `ttl` and
    /// returns the ones with a cancel requested: their agent, key and the
    /// turn it names.
    fn heartbeat(
        &self,
        owner: &str,
        ttl: Duration,
        running: Vec<(String, String)>,
    ) -> Owned<Vec<(String, String, String)>>;

    /// Sessions with unconsumed events whose lease is free or expired and
    /// that are not backing off, oldest waiting event first.
    fn sessions_needing_work(&self, limit: i64) -> Owned<Vec<(String, String)>>;

    /// Takes up to `limit` turn-end callbacks that are due and pushes their
    /// next attempt out, so another runner does not deliver them at the
    /// same time.
    fn claim_turn_ends(&self, limit: i64) -> Owned<Vec<TurnEnd>>;

    fn delete_turn_end(&self, id: i64) -> Owned<()>;

    /// Gives up on events no turn could answer: consumes `inbox_ids` as dead
    /// letters, queues the `turn_end` payload when the provider wants one,
    /// drops the session's journal and releases the session, all while
    /// `lease` still holds it. False when another owner holds the session by
    /// now: then nothing changes.
    fn dead_letter(
        &self,
        lease: &Lease,
        inbox_ids: Vec<i64>,
        reason: String,
        turn_end: Option<Value>,
    ) -> Owned<bool>;

    /// Appends frames to a session's live feed and returns the sequence number
    /// of the last one, or `None` when there was nothing to append.
    /// `notify_remote` tells other instances.
    fn append_live_batch(
        &self,
        agent: &str,
        key: &str,
        events: Vec<Value>,
        notify_remote: bool,
    ) -> Owned<Option<i64>>;

    /// Tells other instances that a session's live feed has frames up to `seq`.
    fn notify_live(&self, agent: &str, key: &str, seq: i64) -> Owned<()>;

    /// Live frames after `cursor`, oldest first.
    fn live_since(&self, agent: &str, key: &str, cursor: i64, limit: i64) -> Owned<Vec<LiveEvent>>;

    /// The frames a client resuming after `cursor` can no longer get because
    /// retention deleted them, as the first and last missing sequence numbers.
    fn live_gap(&self, agent: &str, key: &str, cursor: i64) -> Owned<Option<(i64, i64)>>;

    /// The sequence number of the event's newest `received` frame.
    fn received_seq(&self, agent: &str, key: &str, event_id: &str) -> Owned<Option<i64>>;

    /// The session's history in order, `None` when there is no such session.
    fn read_history(&self, agent: &str, key: &str) -> Owned<Option<Vec<HistoryEntry>>>;

    /// Every message since the session last started over, also those a
    /// checkpoint has replaced.
    fn conversation(&self, agent: &str, key: &str) -> Owned<Vec<Message>>;

    /// Creates the target session with the source's history and checkpoints up
    /// to the cut and its notes as they are now, and returns how many history
    /// entries it copied. Nothing else is copied: no pending events, journal
    /// or live feed.
    fn fork(&self, fork: Fork<'_>) -> Owned<i64, ForkError>;

    /// Deletes consumed events and live feed rows older than `retention`.
    fn prune(&self, retention: Retention) -> Owned<Pruned>;

    /// Deletes a session and everything stored for it, unless a runner holds its lease.
    fn delete_session(&self, agent: &str, key: &str) -> Owned<Deleted>;
}

/// A handle on the storage newt runs on. Cloning it shares the backend.
#[derive(Debug, Clone)]
pub struct Store(Arc<dyn Storage>);

impl Store {
    pub fn new(storage: impl Storage) -> Self {
        Self(Arc::new(storage))
    }
}

impl Deref for Store {
    type Target = dyn Storage;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

pub fn live_topic(agent: &str, key: &str) -> String {
    format!("{agent}/{key}")
}

/// A live notification's payload: the session's topic and the sequence number
/// of its newest frame, so an instance can tell its own frames from others'.
/// Session keys never contain `/`, so the last segment is always the number.
pub fn live_payload(agent: &str, key: &str, seq: i64) -> String {
    format!("{agent}/{key}/{seq}")
}
