//! [`Storage`] on Postgres: several instances can share one database, and
//! `pg_notify` tells each of them about new events, live frames and cancel
//! requests.

mod accept;
mod cancel;
mod checkpoints;
pub mod db;
#[cfg(feature = "embedded-postgres")]
pub(crate) mod embedded;
mod fork;
mod gather;
mod journal;
mod live_feed;
mod notes;
mod notify;
mod retention;
mod sessions;
mod spend;
mod timers;
mod turn_start;

use std::collections::HashMap;
use std::time::Duration;

use newt_core::checkpoint::Checkpoint;
use newt_core::journal::JournalEntry;
use newt_core::message::Message;
use newt_core::notes::Notes;
use newt_core::prompt::Lane;
use serde_json::Value;
use sqlx::pool::PoolConnection;
use sqlx::{PgPool, Postgres};

use super::cancel::CancelRequest;
use super::checkpoints::CompactionState;
use super::fork::{Fork, ForkError, HistoryEntry};
use super::retention::{Deleted, Pruned, Retention};
use super::timers::{DueTimer, SetTimerError, Timer};
use super::turn_start::{Begun, NextTurn};
use super::{
    AcceptError, Accepted, Connections, InboundEvent, LiveDetail, LiveEvent, Notifications,
    PendingCaps, SessionStatus, Storage, Store, StoreError,
};
use gather::{Gather, Statement};
use journal::AppendJournal;
use live_feed::AppendFrames;

use crate::sessions::{CommitError, Lease, Owned, PendingEvent, TurnCommit, TurnEnd};

pub const LIVE_CHANNEL: &str = "newt_live";
pub const INBOX_CHANNEL: &str = "newt_inbox";
pub const CANCEL_CHANNEL: &str = "newt_cancel";

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::new(error)
    }
}

impl From<sqlx::Error> for CommitError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error.into())
    }
}

impl From<sqlx::Error> for AcceptError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error.into())
    }
}

impl From<sqlx::Error> for ForkError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error.into())
    }
}

/// Statements of one kind on their way at once. More work than that shares
/// the next one instead of taking another connection from the pool.
const LANES: usize = 2;

#[derive(Debug, Clone)]
pub struct PgStore {
    pool: PgPool,
    max_pending: PendingCaps,
    embedded: bool,
    journal: Gather<AppendJournal>,
    durable_journal: Gather<AppendJournal>,
    live: Gather<AppendFrames>,
    wal: Gather<FlushWal>,
}

impl PgStore {
    /// A store on `pool`. Call it inside a tokio runtime, which runs its
    /// shared statements.
    pub fn new(pool: PgPool) -> Self {
        let journal = |durable| AppendJournal {
            pool: pool.clone(),
            durable,
        };
        Self {
            max_pending: PendingCaps::default(),
            embedded: false,
            journal: Gather::start(journal(false), LANES),
            durable_journal: Gather::start(journal(true), LANES),
            live: Gather::start(AppendFrames { pool: pool.clone() }, LANES),
            wal: Gather::start(FlushWal { pool: pool.clone() }, 1),
            pool,
        }
    }

    /// A store whose Postgres runs beside newt and can go down with it, so
    /// [`Storage::flush`] writes its WAL to disk.
    #[must_use]
    pub fn embedded(mut self) -> Self {
        self.embedded = true;
        self
    }

    /// Per-agent caps on a session's unconsumed events.
    #[must_use]
    pub fn with_max_pending(mut self, caps: HashMap<String, usize>) -> Self {
        self.max_pending = PendingCaps::new(caps);
        self
    }
}

/// Writes the WAL, with every commit made before it, to disk. Callers share
/// it: a flush that starts after they asked covers what they committed.
struct FlushWal {
    pool: PgPool,
}

impl Statement for FlushWal {
    type Work = ();
    type Answer = ();

    async fn run(&self, callers: &[()]) -> Result<Vec<()>, sqlx::Error> {
        sqlx::query("select pg_logical_emit_message(false, 'newt', '', true)")
            .execute(&self.pool)
            .await?;
        Ok(callers.to_vec())
    }
}

impl Store {
    /// A store on Postgres with no per-agent caps.
    pub fn postgres(pool: PgPool) -> Self {
        Self::new(PgStore::new(pool))
    }
}

/// A connection from `pool`, and the milliseconds spent waiting for it.
async fn timed_connection(pool: &PgPool) -> Result<(PoolConnection<Postgres>, u64), sqlx::Error> {
    let started = std::time::Instant::now();
    let connection = pool.acquire().await?;
    let waited = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok((connection, waited))
}

fn seconds(duration: Duration) -> f64 {
    duration.as_secs_f64()
}

impl Storage for PgStore {
    fn ping(&self) -> Owned<()> {
        let pool = self.pool.clone();
        Box::pin(async move {
            sqlx::query("select 1").execute(&pool).await?;
            Ok(())
        })
    }

    /// A Postgres server of its own outlives newt, so there is nothing to do;
    /// an embedded one flushes its WAL, which holds every commit so far.
    fn flush(&self) -> Owned<()> {
        if self.embedded {
            Box::pin(self.wal.submit(()))
        } else {
            Box::pin(async { Ok(()) })
        }
    }

    fn connections(&self) -> Connections {
        Connections {
            size: self.pool.size(),
            idle: self.pool.num_idle(),
        }
    }

    fn listen(&self) -> Owned<Box<dyn Notifications>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let listener = notify::Listener::connect(&pool).await?;
            Ok(Box::new(listener) as Box<dyn Notifications>)
        })
    }

    fn session_status(&self, agent: &str, key: &str) -> Owned<Option<SessionStatus>> {
        let pool = self.pool.clone();
        let (agent, key) = (agent.to_owned(), key.to_owned());
        Box::pin(async move {
            let row: Option<(Option<String>, i64, i64, i64, i64)> = sqlx::query_as(
                "select s.lease_owner, s.lease_epoch, \
                   (select count(*) from inbox i where i.agent = s.agent and i.key = s.key and i.consumed_at is null), \
                   (select count(*) from history h where h.agent = s.agent and h.key = s.key), \
                   s.next_live_seq \
                 from sessions s where s.agent = $1 and s.key = $2",
            )
            .bind(&agent)
            .bind(&key)
            .fetch_optional(&pool)
            .await?;
            Ok(row.map(
                |(lease_owner, lease_epoch, pending_events, history_entries, live_seq)| {
                    SessionStatus {
                        lease_owner,
                        lease_epoch,
                        pending_events,
                        history_entries,
                        live_seq,
                    }
                },
            ))
        })
    }

    fn accept_event(
        &self,
        agent: &str,
        key: &str,
        event: &InboundEvent,
        detail: LiveDetail,
    ) -> Owned<Accepted, AcceptError> {
        let store = self.clone();
        let (agent, key, event) = (agent.to_owned(), key.to_owned(), event.clone());
        Box::pin(async move { store.accept(&agent, &key, &event, detail).await })
    }

    fn request_cancel(&self, agent: &str, key: &str, turn: Option<&str>) -> Owned<CancelRequest> {
        let pool = self.pool.clone();
        let (agent, key, turn) = (agent.to_owned(), key.to_owned(), turn.map(str::to_owned));
        Box::pin(async move { Ok(cancel::request(&pool, &agent, &key, turn.as_deref()).await?) })
    }

    fn requested_cancel(&self, owner: &str, agent: &str, key: &str) -> Owned<Option<String>> {
        PgStore::requested_cancel(self, owner, agent, key)
    }

    fn claim(
        &self,
        agent: &str,
        key: &str,
        owner: &str,
        ttl: Duration,
    ) -> Owned<(Option<Lease>, u64)> {
        PgStore::claim(self, agent, key, owner, ttl)
    }

    fn next_turn_or_release(&self, lease: &Lease) -> Owned<NextTurn> {
        PgStore::next_turn_or_release(self, lease)
    }

    fn begin_turn(
        &self,
        lease: &Lease,
        turn_id: &str,
        inbox_ids: &[i64],
        fresh: bool,
    ) -> Owned<Option<Begun>> {
        PgStore::begin_turn(self, lease, turn_id, inbox_ids, fresh)
    }

    fn append_journal_batch(
        &self,
        lease: &Lease,
        turn_id: &str,
        first_seq: i32,
        entries: Vec<JournalEntry>,
        durable: bool,
    ) -> Owned<bool> {
        PgStore::append_journal_batch(self, lease, turn_id, first_seq, entries, durable)
    }

    fn pending_events(&self, lease: &Lease) -> Owned<Vec<PendingEvent>> {
        PgStore::pending_events(self, lease)
    }

    fn commit_turn(
        &self,
        lease: &Lease,
        turn: TurnCommit,
        ttl: Duration,
    ) -> Owned<(), CommitError> {
        PgStore::commit_turn(self, lease, turn, ttl)
    }

    fn history(&self, lease: &Lease) -> Owned<Vec<Message>> {
        PgStore::history(self, lease)
    }

    fn compaction_state(&self, lease: &Lease) -> Owned<CompactionState> {
        PgStore::compaction_state(self, lease)
    }

    fn commit_compaction(
        &self,
        lease: &Lease,
        turn_id: String,
        flushed: Vec<Message>,
        through_seq: i64,
        checkpoint: Checkpoint,
    ) -> Owned<(), CommitError> {
        PgStore::commit_compaction(self, lease, turn_id, flushed, through_seq, checkpoint)
    }

    fn record_compaction_failure(&self, lease: &Lease, base_seconds: f64) -> Owned<i32> {
        PgStore::record_compaction_failure(self, lease, base_seconds)
    }

    fn pending_lane(&self, agent: &str, key: &str) -> Owned<Lane> {
        PgStore::pending_lane(self, agent, key)
    }

    fn release(&self, lease: &Lease) -> Owned<()> {
        PgStore::release(self, lease)
    }

    fn release_for(&self, lease: &Lease, pause: Duration) -> Owned<()> {
        PgStore::release_for(self, lease, pause)
    }

    fn failed_attempts(&self, lease: &Lease) -> Owned<i32> {
        PgStore::failed_attempts(self, lease)
    }

    fn release_with_backoff(&self, lease: &Lease, base_seconds: f64) -> Owned<i32> {
        PgStore::release_with_backoff(self, lease, base_seconds)
    }

    fn heartbeat(
        &self,
        owner: &str,
        ttl: Duration,
        running: Vec<(String, String)>,
    ) -> Owned<Vec<(String, String, String)>> {
        PgStore::heartbeat(self, owner, ttl, running)
    }

    fn sessions_needing_work(&self, limit: i64) -> Owned<Vec<(String, String)>> {
        PgStore::sessions_needing_work(self, limit)
    }

    fn claim_turn_ends(&self, limit: i64) -> Owned<Vec<TurnEnd>> {
        PgStore::claim_turn_ends(self, limit)
    }

    fn delete_turn_end(&self, id: i64) -> Owned<()> {
        PgStore::delete_turn_end(self, id)
    }

    fn dead_letter(
        &self,
        lease: &Lease,
        inbox_ids: Vec<i64>,
        reason: String,
        turn_end: Option<Value>,
    ) -> Owned<bool> {
        PgStore::dead_letter(self, lease, inbox_ids, reason, turn_end)
    }

    fn append_live_batch(
        &self,
        agent: &str,
        key: &str,
        events: Vec<Value>,
        notify_remote: bool,
    ) -> Owned<Option<i64>> {
        let store = self.clone();
        let (agent, key) = (agent.to_owned(), key.to_owned());
        Box::pin(async move { store.append_live(agent, key, events, notify_remote).await })
    }

    fn notify_live(&self, agent: &str, key: &str, seq: i64) -> Owned<()> {
        let store = self.clone();
        let (agent, key) = (agent.to_owned(), key.to_owned());
        Box::pin(async move { Ok(store.notify(&agent, &key, seq).await?) })
    }

    fn live_since(&self, agent: &str, key: &str, cursor: i64, limit: i64) -> Owned<Vec<LiveEvent>> {
        let store = self.clone();
        let (agent, key) = (agent.to_owned(), key.to_owned());
        Box::pin(async move { Ok(store.since(&agent, &key, cursor, limit).await?) })
    }

    fn live_gap(&self, agent: &str, key: &str, cursor: i64) -> Owned<Option<(i64, i64)>> {
        let store = self.clone();
        let (agent, key) = (agent.to_owned(), key.to_owned());
        Box::pin(async move { Ok(store.gap(&agent, &key, cursor).await?) })
    }

    fn received_seq(&self, agent: &str, key: &str, event_id: &str) -> Owned<Option<i64>> {
        let store = self.clone();
        let (agent, key, event_id) = (agent.to_owned(), key.to_owned(), event_id.to_owned());
        Box::pin(async move { Ok(store.received(&agent, &key, &event_id).await?) })
    }

    fn conversation(&self, agent: &str, key: &str) -> Owned<Vec<Message>> {
        PgStore::conversation(self, agent, key)
    }

    fn read_history(&self, agent: &str, key: &str) -> Owned<Option<Vec<HistoryEntry>>> {
        let pool = self.pool.clone();
        let (agent, key) = (agent.to_owned(), key.to_owned());
        Box::pin(async move { Ok(fork::history(&pool, &agent, &key).await?) })
    }

    fn fork(&self, fork: Fork<'_>) -> Owned<i64, ForkError> {
        let pool = self.pool.clone();
        let (agent, key) = (fork.agent.to_owned(), fork.key.to_owned());
        let (into_agent, into_key) = (fork.into_agent.to_owned(), fork.into_key.to_owned());
        let through_turn = fork.through_turn.map(str::to_owned);
        Box::pin(async move {
            fork::fork(
                &pool,
                Fork {
                    agent: &agent,
                    key: &key,
                    into_agent: &into_agent,
                    into_key: &into_key,
                    through_turn: through_turn.as_deref(),
                },
            )
            .await
        })
    }

    fn prune(&self, retention: Retention) -> Owned<Pruned> {
        let store = self.clone();
        Box::pin(async move { Ok(store.prune_rows(retention).await?) })
    }

    fn delete_session(&self, agent: &str, key: &str) -> Owned<Deleted> {
        let store = self.clone();
        let (agent, key) = (agent.to_owned(), key.to_owned());
        Box::pin(async move { Ok(store.delete(&agent, &key).await?) })
    }

    fn notes(&self, agent: &str, key: &str) -> Owned<Notes> {
        notes::notes(self.pool.clone(), agent.to_owned(), key.to_owned())
    }

    fn set_notes(&self, lease: &Lease, notes: Notes) -> Owned<(), CommitError> {
        notes::set_notes(self.pool.clone(), lease.clone(), notes)
    }

    fn set_timer(&self, agent: &str, key: &str, timer: Timer) -> Owned<(), SetTimerError> {
        timers::set_timer(self.pool.clone(), agent.to_owned(), key.to_owned(), timer)
    }

    fn timers(&self, agent: &str, key: &str) -> Owned<Vec<Timer>> {
        timers::timers(self.pool.clone(), agent.to_owned(), key.to_owned())
    }

    fn delete_timer(&self, agent: &str, key: &str, id: &str) -> Owned<bool> {
        let (agent, key, id) = (agent.to_owned(), key.to_owned(), id.to_owned());
        timers::delete_timer(self.pool.clone(), agent, key, id)
    }

    fn due_timers(&self, limit: i64) -> Owned<Vec<DueTimer>> {
        timers::due_timers(self.pool.clone(), limit)
    }

    fn add_spend(&self, agent: &str, key: &str, day: i32, micros: i64) -> Owned<()> {
        let (agent, key) = (agent.to_owned(), key.to_owned());
        spend::add_spend(self.pool.clone(), agent, key, day, micros)
    }

    fn spent(&self, agent: &str, key: &str, day: i32) -> Owned<i64> {
        spend::spent(self.pool.clone(), agent.to_owned(), key.to_owned(), day)
    }

    fn fire_timer(
        &self,
        due: DueTimer,
        detail: LiveDetail,
    ) -> Owned<Option<Accepted>, AcceptError> {
        let store = self.clone();
        Box::pin(async move { store.fire(due, detail).await })
    }
}
