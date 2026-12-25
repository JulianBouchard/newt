//! [`Storage`] on an embedded ordered key-value store, for one newt process.
//!
//! [`KvStore`] holds newt's semantics once; an [`Engine`] only gets, puts,
//! deletes and scans keys in a transaction that commits all or nothing.
//! The engines are `redb` and `sled`, each behind its feature, and
//! [`memory`], which keeps nothing on disk. Leases
//! still fence a crashed turn's writes, but nothing is shared between
//! processes: notifications stay in this process.
//!
//! Writes commit in groups on one writer thread (see `group`): the writes
//! that arrive while one commit is flushing share the next transaction and
//! its one flush, which is what keeps a burst of sessions from queueing
//! behind one flush each. A write waiting for its group holds no thread;
//! reads run on tokio's blocking threads.
//!
//! Writes the Postgres store makes with `synchronous_commit` off (journal
//! batches that are not `durable`, live feed frames) are not forced to disk
//! here either, unless a durable write shares their group. With an embedded
//! store that means they can be lost if the process dies before the next
//! durable commit.

mod disk;
mod feed;
mod group;
mod keys;
mod lifecycle;
pub mod memory;
pub mod profile;
#[cfg(feature = "redb")]
pub mod redb;
mod rows;
mod sessions;
#[cfg(feature = "sled")]
pub mod sled;
mod timers;
mod turns;

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use newt_core::checkpoint::Checkpoint;
use newt_core::journal::JournalEntry;
use newt_core::message::Message;
use newt_core::notes::Notes;
use newt_core::prompt::Lane;
use serde_json::Value;
use tokio::sync::broadcast;

use super::cancel::CancelRequest;
use super::checkpoints::CompactionState;
use super::fork::{Fork, ForkError, HistoryEntry};
use super::retention::{Deleted, Pruned, Retention};
use super::timers::{DueTimer, SetTimerError, Timer};
use super::turn_start::{Begun, NextTurn};
use super::{
    AcceptError, Accepted, Durability, InboundEvent, LiveDetail, LiveEvent, Notifications,
    Notified, PendingCaps, SessionStatus, Storage, StoreError,
};
use crate::sessions::{CommitError, Lease, Owned, PendingEvent, TurnCommit, TurnEnd};

/// A key and its value.
pub type Entry = (Vec<u8>, Vec<u8>);

/// Keys and their values, in key order.
pub type Entries = Vec<Entry>;

/// Reads inside a transaction.
pub trait Read {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;

    /// Up to `limit` keys that start with `prefix` and are not before
    /// `start`, with their values, in key order.
    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError>;

    /// The last key starting with `prefix` and its value. Engines that can
    /// read backwards override it.
    fn last(&self, prefix: &[u8]) -> Result<Option<Entry>, StoreError> {
        Ok(self.scan(prefix)?.pop())
    }

    /// How many keys start with `prefix`. Engines that can count without
    /// copying values override it.
    fn count(&self, prefix: &[u8]) -> Result<usize, StoreError> {
        Ok(self.scan(prefix)?.len())
    }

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

/// The writes of a batch that collects them in memory and applies them at
/// commit, read over what is committed (`None` deletes the key).
#[derive(Debug, Default)]
pub(crate) struct Changes(std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>);

impl Changes {
    pub(crate) fn put(&mut self, key: &[u8], value: &[u8]) {
        self.0.insert(key.to_vec(), Some(value.to_vec()));
    }

    pub(crate) fn delete(&mut self, key: &[u8]) {
        self.0.insert(key.to_vec(), None);
    }

    pub(crate) fn get(
        &self,
        key: &[u8],
        committed: &dyn Read,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        match self.0.get(key) {
            Some(change) => Ok(change.clone()),
            None => committed.get(key),
        }
    }

    /// [`Read::range`] with these changes over `committed`, which is read
    /// for as many more keys as could have been deleted here.
    pub(crate) fn range(
        &self,
        committed: &dyn Read,
        prefix: &[u8],
        start: &[u8],
        limit: usize,
    ) -> Result<Entries, StoreError> {
        let changed = self
            .0
            .range(start.to_vec()..)
            .take_while(|(key, _)| key.starts_with(prefix));
        let mut merged: std::collections::BTreeMap<Vec<u8>, Vec<u8>> = committed
            .range(prefix, start, limit.saturating_add(changed.clone().count()))?
            .into_iter()
            .collect();
        for (key, change) in changed {
            match change {
                Some(value) => merged.insert(key.clone(), value.clone()),
                None => merged.remove(key),
            };
        }
        Ok(merged.into_iter().take(limit).collect())
    }

    pub(crate) fn into_inner(self) -> std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        self.0
    }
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
    disk: Arc<disk::Disk>,
    notify: broadcast::Sender<Notified>,
    max_pending: PendingCaps,
    durability: Durability,
    /// Reads running on blocking threads at once.
    calls: Arc<tokio::sync::Semaphore>,
}

/// How often a store with unflushed commits puts them on disk.
const FLUSH_EVERY: Duration = Duration::from_millis(500);

/// The most reads on blocking threads at once. Writes go to the writer
/// thread and hold none; without a cap 1,000 busy sessions held over 1,000
/// threads, each with its stack.
const MAX_CALLS: usize = 128;

impl KvStore {
    /// A store on `engine` with `relaxed` durability. Commits that did not
    /// wait for the disk are flushed every half second, for as long as any
    /// clone of the store is alive.
    pub fn new(engine: impl Engine) -> Self {
        let engine: Arc<dyn Engine> = Arc::new(engine);
        let disk = Arc::new(disk::Disk::default());
        let store = Self {
            group: Arc::new(group::Group::start(Arc::clone(&engine), Arc::clone(&disk))),
            disk,
            engine,
            notify: broadcast::channel(NOTIFICATION_BUFFER).0,
            max_pending: PendingCaps::default(),
            durability: Durability::Relaxed,
            calls: Arc::new(tokio::sync::Semaphore::new(MAX_CALLS)),
        };
        spawn_flusher(Arc::downgrade(&store.engine), Arc::clone(&store.disk));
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

    /// Runs `body` in a write transaction on the writer thread. An `Err` from
    /// `body` discards everything it wrote.
    async fn write<T: Send + 'static>(
        &self,
        durable: bool,
        body: impl FnOnce(&mut dyn Write) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        self.write_with(durable, body).await
    }

    /// [`Self::write`] for a body with its own error type.
    async fn write_with<T, E>(
        &self,
        durable: bool,
        body: impl FnOnce(&mut dyn Write) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<StoreError> + Send + 'static,
    {
        let durable = durable && self.durability == Durability::Full;
        self.group.write(durable, body).await
    }

    fn publish(&self, notified: Notified) {
        let _receivers = self.notify.send(notified);
    }

    /// Runs a read on a blocking thread, since engines block on disk.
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

/// Puts commits that skipped the disk on it every [`FLUSH_EVERY`], beside
/// writes, for as long as the store is alive.
fn spawn_flusher(engine: Weak<dyn Engine>, disk: Arc<disk::Disk>) {
    let spawned = std::thread::Builder::new()
        .name("newt-kv-flush".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(FLUSH_EVERY);
                let Some(engine) = engine.upgrade() else {
                    return;
                };
                if let Err(error) = disk.flush_blocking(&*engine) {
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
        let (disk, engine) = (Arc::clone(&self.disk), Arc::clone(&self.engine));
        Box::pin(async move { disk.flush(engine).await })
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
        let (store, (agent, key)) = (self.clone(), strings([agent, key]));
        let event = event.clone();
        Box::pin(async move { store.accept(agent, key, event, detail).await })
    }

    fn request_cancel(&self, agent: &str, key: &str, turn: Option<&str>) -> Owned<CancelRequest> {
        let (store, (agent, key)) = (self.clone(), strings([agent, key]));
        let turn = turn.map(str::to_owned);
        Box::pin(async move { store.request_cancel(agent, key, turn).await })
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
        let (store, (agent, key)) = (self.clone(), strings([agent, key]));
        let owner = owner.to_owned();
        Box::pin(async move { Ok((store.claim(agent, key, owner, ttl).await?, 0)) })
    }

    fn next_turn_or_release(&self, lease: &Lease) -> Owned<NextTurn> {
        let (store, lease) = (self.clone(), lease.clone());
        Box::pin(async move { store.next_turn_or_release(lease).await })
    }

    fn begin_turn(
        &self,
        lease: &Lease,
        turn_id: &str,
        inbox_ids: &[i64],
        fresh: bool,
    ) -> Owned<Option<Begun>> {
        let (store, lease) = (self.clone(), lease.clone());
        let turn_id = turn_id.to_owned();
        let inbox_ids = inbox_ids.to_vec();
        Box::pin(async move { store.begin_turn(lease, turn_id, inbox_ids, fresh).await })
    }

    fn append_journal_batch(
        &self,
        lease: &Lease,
        turn_id: &str,
        first_seq: i32,
        entries: Vec<JournalEntry>,
        durable: bool,
    ) -> Owned<bool> {
        let (store, lease) = (self.clone(), lease.clone());
        let turn_id = turn_id.to_owned();
        Box::pin(async move {
            store
                .append_journal(lease, turn_id, first_seq, entries, durable)
                .await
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
        let (store, lease) = (self.clone(), lease.clone());
        Box::pin(async move { store.commit_turn(lease, turn, ttl).await })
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
        let (store, lease) = (self.clone(), lease.clone());
        Box::pin(async move {
            store
                .commit_compaction(lease, turn_id, flushed, through_seq, checkpoint)
                .await
        })
    }

    fn record_compaction_failure(&self, lease: &Lease, base_seconds: f64) -> Owned<i32> {
        let (store, lease) = (self.clone(), lease.clone());
        Box::pin(async move { store.record_compaction_failure(lease, base_seconds).await })
    }

    fn pending_lane(&self, agent: &str, key: &str) -> Owned<Lane> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.pending_lane(&agent, &key))
    }

    fn release(&self, lease: &Lease) -> Owned<()> {
        let (store, lease) = (self.clone(), lease.clone());
        Box::pin(async move { store.release(lease).await })
    }

    fn release_for(&self, lease: &Lease, pause: Duration) -> Owned<()> {
        let (store, lease) = (self.clone(), lease.clone());
        Box::pin(async move { store.release_for(lease, pause).await })
    }

    fn failed_attempts(&self, lease: &Lease) -> Owned<i32> {
        let lease = lease.clone();
        self.blocking(move |store| store.failed_attempts(&lease))
    }

    fn release_with_backoff(&self, lease: &Lease, base_seconds: f64) -> Owned<i32> {
        let (store, lease) = (self.clone(), lease.clone());
        Box::pin(async move { store.release_with_backoff(lease, base_seconds).await })
    }

    fn heartbeat(
        &self,
        owner: &str,
        ttl: Duration,
        running: Vec<(String, String)>,
    ) -> Owned<Vec<(String, String, String)>> {
        let (store, owner) = (self.clone(), owner.to_owned());
        Box::pin(async move { store.heartbeat(owner, ttl, running).await })
    }

    fn sessions_needing_work(&self, limit: i64) -> Owned<Vec<(String, String)>> {
        self.blocking(move |store| store.sessions_needing_work(limit))
    }

    fn claim_turn_ends(&self, limit: i64) -> Owned<Vec<TurnEnd>> {
        let store = self.clone();
        Box::pin(async move { store.claim_turn_ends(limit).await })
    }

    fn delete_turn_end(&self, id: i64) -> Owned<()> {
        let store = self.clone();
        Box::pin(async move { store.delete_turn_end(id).await })
    }

    fn dead_letter(
        &self,
        lease: &Lease,
        inbox_ids: Vec<i64>,
        reason: String,
        turn_end: Option<Value>,
    ) -> Owned<bool> {
        let (store, lease) = (self.clone(), lease.clone());
        Box::pin(async move { store.dead_letter(lease, inbox_ids, reason, turn_end).await })
    }

    fn append_live_batch(
        &self,
        agent: &str,
        key: &str,
        events: Vec<Value>,
        notify_remote: bool,
    ) -> Owned<Option<i64>> {
        let (store, (agent, key)) = (self.clone(), strings([agent, key]));
        Box::pin(async move { store.append_live(agent, key, events, notify_remote).await })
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

    fn conversation(&self, agent: &str, key: &str) -> Owned<Vec<Message>> {
        let (agent, key) = (agent.to_owned(), key.to_owned());
        self.blocking(move |store| store.read(|read| turns::conversation(read, &agent, &key)))
    }

    fn read_history(&self, agent: &str, key: &str) -> Owned<Option<Vec<HistoryEntry>>> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.read_history(&agent, &key))
    }

    fn fork(&self, fork: Fork<'_>) -> Owned<i64, ForkError> {
        let store = self.clone();
        let fork = lifecycle::OwnedFork::from(fork);
        Box::pin(async move { store.fork(fork).await })
    }

    fn prune(&self, retention: Retention) -> Owned<Pruned> {
        let store = self.clone();
        Box::pin(async move { store.prune(retention).await })
    }

    fn delete_session(&self, agent: &str, key: &str) -> Owned<Deleted> {
        let (store, (agent, key)) = (self.clone(), strings([agent, key]));
        Box::pin(async move { store.delete_session(agent, key).await })
    }

    fn notes(&self, agent: &str, key: &str) -> Owned<Notes> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| {
            store.read(|read| {
                Ok(rows::get(read, &keys::session(keys::NOTES, &agent, &key))?.unwrap_or_default())
            })
        })
    }

    fn set_timer(&self, agent: &str, key: &str, timer: Timer) -> Owned<(), SetTimerError> {
        let (store, (agent, key)) = (self.clone(), strings([agent, key]));
        Box::pin(async move { store.set_timer(agent, key, timer).await })
    }

    fn timers(&self, agent: &str, key: &str) -> Owned<Vec<Timer>> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| store.timers(&agent, &key))
    }

    fn delete_timer(&self, agent: &str, key: &str, id: &str) -> Owned<bool> {
        let (store, (agent, key)) = (self.clone(), strings([agent, key]));
        let id = id.to_owned();
        Box::pin(async move { store.delete_timer(agent, key, id).await })
    }

    fn due_timers(&self, limit: i64) -> Owned<Vec<DueTimer>> {
        self.blocking(move |store| store.due_timers(limit))
    }

    fn add_spend(&self, agent: &str, key: &str, day: i32, micros: i64) -> Owned<()> {
        let (store, (agent, key)) = (self.clone(), strings([agent, key]));
        Box::pin(async move {
            store
                .write(true, move |write| {
                    let Some(mut session) = rows::session(&*write, &agent, &key)? else {
                        return Ok(());
                    };
                    session.spent_micros = session.spent(day) + micros;
                    session.spent_day = day;
                    rows::put_session(write, &agent, &key, &session)
                })
                .await
        })
    }

    fn spent(&self, agent: &str, key: &str, day: i32) -> Owned<i64> {
        let (agent, key) = strings([agent, key]);
        self.blocking(move |store| {
            let session = store.read(|read| rows::session(read, &agent, &key))?;
            Ok(session.map_or(0, |session| session.spent(day)))
        })
    }

    fn fire_timer(
        &self,
        due: DueTimer,
        detail: LiveDetail,
    ) -> Owned<Option<Accepted>, AcceptError> {
        let store = self.clone();
        Box::pin(async move { store.fire_timer(due, detail).await })
    }

    fn set_notes(&self, lease: &Lease, notes: Notes) -> Owned<(), CommitError> {
        let (store, lease) = (self.clone(), lease.clone());
        Box::pin(async move {
            store
                .write_with(true, move |write| {
                    let (agent, key) = (lease.agent.as_str(), lease.key.as_str());
                    let held = rows::session(&*write, agent, key)?
                        .is_some_and(|session| session.holds(&lease));
                    if !held {
                        return Err(CommitError::Fenced);
                    }
                    rows::put(write, &keys::session(keys::NOTES, agent, key), &notes)?;
                    Ok(())
                })
                .await
        })
    }
}

#[cfg(all(test, any(feature = "redb", feature = "sled")))]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use super::*;

    fn entry(key: &[u8], value: &[u8]) -> Entry {
        (key.to_vec(), value.to_vec())
    }

    /// `last` and `count` in a read and in a batch with uncommitted changes.
    fn reads_the_last_entry_and_counts_under_a_prefix(engine: &dyn Engine) {
        let mut batch = engine.begin().unwrap();
        for key in [
            &b"a1"[..],
            b"b1",
            b"b2",
            b"b3",
            b"c1",
            b"x\xff\x01",
            b"x\xff\x02",
        ] {
            batch.put(key, key).unwrap();
        }
        batch.put(b"y", b"y").unwrap();
        batch.put(b"\xff\x01", b"top").unwrap();
        batch.commit(true).unwrap();
        engine
            .read(&mut |read| {
                assert_eq!(read.last(b"b")?, Some(entry(b"b3", b"b3")));
                assert_eq!(read.count(b"b")?, 3);
                assert_eq!(
                    read.last(b"x\xff")?,
                    Some(entry(b"x\xff\x02", b"x\xff\x02"))
                );
                assert_eq!(read.count(b"x\xff")?, 2);
                assert_eq!(read.last(b"\xff")?, Some(entry(b"\xff\x01", b"top")));
                assert_eq!((read.last(b"d")?, read.count(b"d")?), (None, 0));
                Ok(())
            })
            .unwrap();

        let mut batch = engine.begin().unwrap();
        batch.delete(b"b3").unwrap();
        batch.put(b"b0", b"new").unwrap();
        assert_eq!(batch.last(b"b").unwrap(), Some(entry(b"b2", b"b2")));
        assert_eq!(batch.count(b"b").unwrap(), 3);
        batch.put(b"b2", b"changed").unwrap();
        assert_eq!(batch.last(b"b").unwrap(), Some(entry(b"b2", b"changed")));
        for key in [&b"b0"[..], b"b1", b"b2"] {
            batch.delete(key).unwrap();
        }
        assert_eq!(
            (batch.last(b"b").unwrap(), batch.count(b"b").unwrap()),
            (None, 0)
        );
        batch.put(b"b9", b"late").unwrap();
        assert_eq!(batch.last(b"b").unwrap(), Some(entry(b"b9", b"late")));
        assert_eq!(batch.count(b"b").unwrap(), 1);
    }

    #[cfg(feature = "redb")]
    #[test]
    fn redb_reads_the_last_entry_and_counts_under_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let engine = redb::Redb::open(dir.path().join("newt.redb")).unwrap();
        reads_the_last_entry_and_counts_under_a_prefix(&engine);
    }

    #[cfg(feature = "sled")]
    #[test]
    fn sled_reads_the_last_entry_and_counts_under_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let engine = sled::Sled::open(dir.path().join("newt.sled")).unwrap();
        reads_the_last_entry_and_counts_under_a_prefix(&engine);
    }
}
