//! [`Storage`] on an embedded ordered key-value store, for one newt process.
//!
//! [`KvStore`] holds newt's semantics once; an [`Engine`] only gets, puts,
//! deletes and scans keys in a transaction that commits all or nothing.
//! [`redb`](self::redb) and [`sled`](self::sled) are the engines. Leases
//! still fence a crashed turn's writes, but nothing is shared between
//! processes: notifications stay in this process.
//!
//! Writes commit in groups (see `group`): the writes that arrive while one
//! commit is flushing share the next transaction and its one flush, which is
//! what keeps a burst of sessions from queueing behind one flush each.
//!
//! Writes the Postgres store makes with `synchronous_commit` off (journal
//! batches that are not `durable`, live feed frames) are not forced to disk
//! here either, unless a durable write shares their group. With an embedded
//! store that means they can be lost if the process dies before the next
//! durable commit.

mod feed;
mod group;
mod keys;
mod lifecycle;
pub mod profile;
#[cfg(feature = "redb")]
pub mod redb;
mod rows;
mod sessions;
#[cfg(feature = "sled")]
pub mod sled;
mod turns;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use newt_core::checkpoint::Checkpoint;
use newt_core::journal::JournalEntry;
use newt_core::message::Message;
use newt_core::prompt::Lane;
use serde_json::Value;
use tokio::sync::broadcast;

use super::cancel::CancelRequest;
use super::checkpoints::CompactionState;
use super::fork::{Fork, ForkError, HistoryEntry};
use super::retention::{Deleted, Pruned, Retention};
use super::turn_start::{Begun, NextTurn};
use super::{
    AcceptError, Accepted, Durability, InboundEvent, LiveDetail, LiveEvent, Notifications,
    Notified, PendingCaps, SessionStatus, Storage, StoreError,
};
use crate::sessions::{CommitError, Lease, Owned, PendingEvent, TurnCommit, TurnEnd};

/// Keys and their values, in key order.
pub type Entries = Vec<(Vec<u8>, Vec<u8>)>;

/// Reads inside a transaction.
pub trait Read {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;

    /// Up to `limit` keys that start with `prefix` and are not before
    /// `start`, with their values, in key order.
    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError>;

    /// Every key starting with `prefix` and its value, in key order.
    fn scan(&self, prefix: &[u8]) -> Result<Entries, StoreError> {
        self.range(prefix, prefix, usize::MAX)
    }
}

/// Reads and writes inside a write transaction. A transaction sees its own
/// writes.
pub trait Write: Read {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError>;

    fn delete(&mut self, key: &[u8]) -> Result<(), StoreError>;
}

/// The key-value store under a [`KvStore`]. Write transactions run one at a
/// time; a read sees one consistent state.
pub trait Engine: std::fmt::Debug + Send + Sync + 'static {
    fn read(
        &self,
        body: &mut dyn FnMut(&dyn Read) -> Result<(), StoreError>,
    ) -> Result<(), StoreError>;

    /// Opens a write transaction. One is open at a time: the store commits
    /// or drops it before asking for the next.
    fn begin(&self) -> Result<Box<dyn Batch>, StoreError>;

    /// Puts every commit so far on disk. It may run beside writes; an engine
    /// that cannot flush without a write transaction opens its own.
    fn flush(&self) -> Result<(), StoreError>;
}

/// An open write transaction, which several writes may share.
pub trait Batch: Write + Send {
    /// Commits everything written. A `durable` commit is on disk when this
    /// returns; otherwise the engine persists it with a later durable one.
    fn commit(self: Box<Self>, durable: bool) -> Result<(), StoreError>;
}

const NOTIFICATION_BUFFER: usize = 4096;

#[derive(Debug, Clone)]
pub struct KvStore {
    engine: Arc<dyn Engine>,
    group: Arc<group::Group>,
    notify: broadcast::Sender<Notified>,
    max_pending: PendingCaps,
    durability: Durability,
    /// A commit since the last durable one was not flushed.
    unflushed: Arc<AtomicBool>,
    /// Store calls running on blocking threads at once.
    calls: Arc<tokio::sync::Semaphore>,
}

/// How often a store with unflushed commits puts them on disk.
const FLUSH_EVERY: Duration = Duration::from_millis(500);

/// The most store calls on blocking threads at once. Writes run one at a
/// time anyway and a waiting write holds its thread, so more calls only add
/// threads: 1,000 busy sessions held over 1,000, each with its stack. A group
/// commit still takes up to this many writes.
const MAX_CALLS: usize = 128;

impl KvStore {
    /// A store on `engine` with `relaxed` durability. Commits that did not
    /// wait for the disk are flushed every half second, for as long as any
    /// clone of the store is alive.
    pub fn new(engine: impl Engine) -> Self {
        let store = Self {
            engine: Arc::new(engine),
            group: Arc::default(),
            notify: broadcast::channel(NOTIFICATION_BUFFER).0,
            max_pending: PendingCaps::default(),
            durability: Durability::Relaxed,
            unflushed: Arc::default(),
            calls: Arc::new(tokio::sync::Semaphore::new(MAX_CALLS)),
        };
        spawn_flusher(Arc::downgrade(&store.engine), Arc::clone(&store.unflushed));
        store
    }

    #[must_use]
    pub fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// Per-agent caps on a session's unconsumed events.
    #[must_use]
    pub fn with_max_pending(mut self, caps: HashMap<String, usize>) -> Self {
        self.max_pending = PendingCaps::new(caps);
        self
    }

    fn read<T>(
        &self,
        body: impl FnOnce(&dyn Read) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut body = Some(body);
        let mut out = None;
        self.engine.read(&mut |read| {
            if let Some(body) = body.take() {
                out = Some(body(read)?);
            }
            Ok(())
        })?;
        out.ok_or_else(|| StoreError::new("the engine never ran the read"))
    }

    /// Runs `body` in a write transaction. An `Err` from `body` discards
    /// everything it wrote.
    fn write<T>(
        &self,
        durable: bool,
        body: impl FnOnce(&mut dyn Write) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.write_with(durable, body)
    }

    /// [`Self::write`] for a body with its own error type.
    fn write_with<T, E: From<StoreError>>(
        &self,
        durable: bool,
        body: impl FnOnce(&mut dyn Write) -> Result<T, E>,
    ) -> Result<T, E> {
        let durable = durable && self.durability == Durability::Full;
        let out = self.group.write(&*self.engine, durable, body)?;
        if !durable {
            self.unflushed.store(true, Ordering::Release);
        }
        Ok(out)
    }

    fn publish(&self, notified: Notified) {
        let _receivers = self.notify.send(notified);
    }

    /// Runs `operation` on a blocking thread, since engines block on disk.
    fn blocking<T, E>(
        &self,
        operation: impl FnOnce(&KvStore) -> Result<T, E> + Send + 'static,
    ) -> Owned<T, E>
    where
        T: Send + 'static,
        E: From<StoreError> + Send + 'static,
    {
        let store = self.clone();
        let queued = std::time::Instant::now();
        Box::pin(async move {
            let permit = Arc::clone(&store.calls)
                .acquire_owned()
                .await
                .map_err(|error| E::from(StoreError::new(error)))?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                profile::record("queue to blocking thread", queued);
                operation(&store)
            })
            .await
            .map_err(|error| E::from(StoreError::new(error)))?
        })
    }
}

/// Puts every earlier commit on disk, if any commit since the last flush
/// skipped the disk.
fn flush(engine: &dyn Engine, unflushed: &AtomicBool) -> Result<(), StoreError> {
    if unflushed.swap(false, Ordering::AcqRel) {
        engine.flush()?;
    }
    Ok(())
}

fn spawn_flusher(engine: Weak<dyn Engine>, unflushed: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new()
        .name("newt-kv-flush".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(FLUSH_EVERY);
                let Some(engine) = engine.upgrade() else {
                    return;
                };
                if let Err(error) = flush(&*engine, &unflushed) {
                    unflushed.store(true, Ordering::Release);
                    tracing::error!(%error, "could not flush the store");
                }
            }
        });
    if let Err(error) = spawned {
        tracing::error!(%error, "could not start the store's flusher; commits wait for the disk");
    }
}

struct Subscription(broadcast::Receiver<Notified>);

impl Notifications for Subscription {
    fn next(
        &mut self,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Notified, StoreError>> + Send + '_>> {
        Box::pin(async move { self.0.recv().await.map_err(StoreError::new) })
    }
}

fn strings(values: [&str; 2]) -> (String, String) {
    (values[0].to_owned(), values[1].to_owned())
}

impl Storage for KvStore {
    fn ping(&self) -> Owned<()> {
        self.blocking(|store| store.read(|_| Ok(())))
    }

    fn flush(&self) -> Owned<()> {
        self.blocking(|store| flush(&*store.engine, &store.unflushed))
    }

    fn listen(&self) -> Owned<Box<dyn Notifications>> {
        let receiver = self.notify.subscribe();
        Box::pin(async move { Ok(Box::new(Subscription(receiver)) as Box<dyn Notifications>) })
    }

    fn session_status(&self, agent: &str, key: &str) -> Owned<Option<SessionStatus>> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.status(&agent, &key))
    }

    fn accept_event(
        &self,
        agent: &str,
        key: &str,
        event: &InboundEvent,
        detail: LiveDetail,
    ) -> Owned<Accepted, AcceptError> {
        let (agent, key) = strings([agent, key]);
        let event = event.clone();
        self.blocking(move |store| store.accept(&agent, &key, &event, detail))
    }

    fn request_cancel(&self, agent: &str, key: &str, turn: Option<&str>) -> Owned<CancelRequest> {
        let (agent, key) = strings([agent, key]);
        let turn = turn.map(str::to_owned);
        self.blocking(move |store| store.request_cancel(&agent, &key, turn.as_deref()))
    }

    fn requested_cancel(&self, owner: &str, agent: &str, key: &str) -> Owned<Option<String>> {
        let (agent, key) = strings([agent, key]);
        let owner = owner.to_owned();
        self.blocking(move |store| store.requested_cancel(&owner, &agent, &key))
    }

    fn claim(
        &self,
        agent: &str,
        key: &str,
        owner: &str,
        ttl: Duration,
    ) -> Owned<(Option<Lease>, u64)> {
        let (agent, key) = strings([agent, key]);
        let owner = owner.to_owned();
        self.blocking(move |store| Ok((store.claim(&agent, &key, &owner, ttl)?, 0)))
    }

    fn next_turn_or_release(&self, lease: &Lease) -> Owned<NextTurn> {
        let lease = lease.clone();
        self.blocking(move |store| store.next_turn_or_release(&lease))
    }

    fn begin_turn(
        &self,
        lease: &Lease,
        turn_id: &str,
        inbox_ids: &[i64],
        fresh: bool,
    ) -> Owned<Option<Begun>> {
        let lease = lease.clone();
        let turn_id = turn_id.to_owned();
        let inbox_ids = inbox_ids.to_vec();
        self.blocking(move |store| store.begin_turn(&lease, &turn_id, &inbox_ids, fresh))
    }

    fn append_journal_batch(
        &self,
        lease: &Lease,
        turn_id: &str,
        first_seq: i32,
        entries: Vec<JournalEntry>,
        durable: bool,
    ) -> Owned<bool> {
        let lease = lease.clone();
        let turn_id = turn_id.to_owned();
        self.blocking(move |store| {
            store.append_journal(&lease, &turn_id, first_seq, &entries, durable)
        })
    }

    fn pending_events(&self, lease: &Lease) -> Owned<Vec<PendingEvent>> {
        let lease = lease.clone();
        self.blocking(move |store| store.pending_events(&lease))
    }

    fn commit_turn(
        &self,
        lease: &Lease,
        turn: TurnCommit,
        ttl: Duration,
    ) -> Owned<(), CommitError> {
        let lease = lease.clone();
        self.blocking(move |store| store.commit_turn(&lease, &turn, ttl))
    }

    fn history(&self, lease: &Lease) -> Owned<Vec<Message>> {
        let lease = lease.clone();
        self.blocking(move |store| {
            store.read(|read| turns::history(read, &lease.agent, &lease.key))
        })
    }

    fn compaction_state(&self, lease: &Lease) -> Owned<CompactionState> {
        let lease = lease.clone();
        self.blocking(move |store| store.compaction_state(&lease))
    }

    fn commit_compaction(
        &self,
        lease: &Lease,
        turn_id: String,
        flushed: Vec<Message>,
        through_seq: i64,
        checkpoint: Checkpoint,
    ) -> Owned<(), CommitError> {
        let lease = lease.clone();
        self.blocking(move |store| {
            store.commit_compaction(&lease, &turn_id, &flushed, through_seq, &checkpoint)
        })
    }

    fn record_compaction_failure(&self, lease: &Lease, base_seconds: f64) -> Owned<i32> {
        let lease = lease.clone();
        self.blocking(move |store| store.record_compaction_failure(&lease, base_seconds))
    }

    fn pending_lane(&self, agent: &str, key: &str) -> Owned<Lane> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.pending_lane(&agent, &key))
    }

    fn release(&self, lease: &Lease) -> Owned<()> {
        let lease = lease.clone();
        self.blocking(move |store| store.release(&lease))
    }

    fn failed_attempts(&self, lease: &Lease) -> Owned<i32> {
        let lease = lease.clone();
        self.blocking(move |store| store.failed_attempts(&lease))
    }

    fn release_with_backoff(&self, lease: &Lease, base_seconds: f64) -> Owned<i32> {
        let lease = lease.clone();
        self.blocking(move |store| store.release_with_backoff(&lease, base_seconds))
    }

    fn heartbeat(
        &self,
        owner: &str,
        ttl: Duration,
        running: Vec<(String, String)>,
    ) -> Owned<Vec<(String, String, String)>> {
        let owner = owner.to_owned();
        self.blocking(move |store| store.heartbeat(&owner, ttl, &running))
    }

    fn sessions_needing_work(&self, limit: i64) -> Owned<Vec<(String, String)>> {
        self.blocking(move |store| store.sessions_needing_work(limit))
    }

    fn claim_turn_ends(&self, limit: i64) -> Owned<Vec<TurnEnd>> {
        self.blocking(move |store| store.claim_turn_ends(limit))
    }

    fn delete_turn_end(&self, id: i64) -> Owned<()> {
        self.blocking(move |store| store.delete_turn_end(id))
    }

    fn dead_letter(
        &self,
        lease: &Lease,
        inbox_ids: Vec<i64>,
        reason: String,
        turn_end: Option<Value>,
    ) -> Owned<bool> {
        let lease = lease.clone();
        self.blocking(move |store| {
            store.dead_letter(&lease, &inbox_ids, &reason, turn_end.as_ref())
        })
    }

    fn append_live_batch(
        &self,
        agent: &str,
        key: &str,
        events: Vec<Value>,
        notify_remote: bool,
    ) -> Owned<Option<i64>> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.append_live(&agent, &key, events, notify_remote))
    }

    fn notify_live(&self, agent: &str, key: &str, seq: i64) -> Owned<()> {
        self.publish(Notified::Live(super::live_payload(agent, key, seq)));
        Box::pin(async { Ok(()) })
    }

    fn live_since(&self, agent: &str, key: &str, cursor: i64, limit: i64) -> Owned<Vec<LiveEvent>> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.live_since(&agent, &key, cursor, limit))
    }

    fn live_gap(&self, agent: &str, key: &str, cursor: i64) -> Owned<Option<(i64, i64)>> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.live_gap(&agent, &key, cursor))
    }

    fn received_seq(&self, agent: &str, key: &str, event_id: &str) -> Owned<Option<i64>> {
        let (agent, key) = strings([agent, key]);
        let event_id = event_id.to_owned();
        self.blocking(move |store| store.received_seq(&agent, &key, &event_id))
    }

    fn read_history(&self, agent: &str, key: &str) -> Owned<Option<Vec<HistoryEntry>>> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.read_history(&agent, &key))
    }

    fn fork(&self, fork: Fork<'_>) -> Owned<i64, ForkError> {
        let (agent, key) = strings([fork.agent, fork.key]);
        let (into_agent, into_key) = strings([fork.into_agent, fork.into_key]);
        let through_turn = fork.through_turn.map(str::to_owned);
        self.blocking(move |store| {
            store.fork(Fork {
                agent: &agent,
                key: &key,
                into_agent: &into_agent,
                into_key: &into_key,
                through_turn: through_turn.as_deref(),
            })
        })
    }

    fn prune(&self, retention: Retention) -> Owned<Pruned> {
        self.blocking(move |store| store.prune(retention))
    }

    fn delete_session(&self, agent: &str, key: &str) -> Owned<Deleted> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.delete_session(&agent, &key))
    }
}
