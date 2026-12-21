//! Group commit: the writes that arrive while a commit is on its way to disk
//! share the next transaction and its one flush.
//!
//! One writer thread per store owns every write transaction. A caller hands
//! it a job (its body and a way to answer) and awaits the answer without
//! holding a thread. The writer takes the first job, then every job queued
//! behind it, runs their bodies one after another in one batch and commits
//! it once, durably if any of them that changed something asked to be; a
//! batch that changed nothing is dropped without a commit. Jobs that arrive
//! during the commit form the next batch, so a quiet store commits a lone
//! write at once and under load a batch is every write that arrived during
//! the previous flush. A body that fails or panics has its own changes undone
//! and leaves the rest of the batch alone, so every write still commits all
//! or nothing.

use std::collections::{HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use tokio::sync::oneshot;

use super::disk::Disk;
use super::{Batch, Engine, Entries, Entry, Read, Write, profile};
use crate::store::StoreError;

/// Tells a caller how the batch its body ran in ended.
type Answer = Box<dyn FnOnce(Result<(), &StoreError>) + Send>;

/// Runs a caller's body in the batch: `Ok` when it succeeded, `Err` when
/// its changes must be undone; either way with how to answer the caller.
type Run = Box<dyn FnOnce(&mut dyn Write) -> Result<Answer, Answer> + Send>;

/// A caller's write, waiting for the writer thread.
struct Job {
    durable: bool,
    run: Run,
}

pub(super) struct Group {
    jobs: mpsc::Sender<Job>,
    writer: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for Group {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Group").finish_non_exhaustive()
    }
}

/// Dropping the group answers every queued write and waits for the writer
/// to let go of the engine, so the store's files can be opened again at once.
impl Drop for Group {
    fn drop(&mut self) {
        drop(std::mem::replace(&mut self.jobs, mpsc::channel().0));
        if let Some(writer) = self.writer.take()
            && writer.join().is_err()
        {
            tracing::error!("the store's writer panicked");
        }
    }
}

impl Group {
    /// Starts the writer thread on `engine`, counting its commits on `disk`.
    pub(super) fn start(engine: Arc<dyn Engine>, disk: Arc<Disk>) -> Self {
        let (jobs, queue) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("newt-kv-writer".to_owned())
            .spawn(move || write_batches(&*engine, &disk, &queue));
        let writer = spawned
            .inspect_err(|error| {
                tracing::error!(%error, "could not start the store's writer; every write fails");
            })
            .ok();
        Self { jobs, writer }
    }

    /// Queues `body` for the next batch and resolves once that batch is on
    /// disk (or, for a batch of only relaxed writes, committed). `Err` from
    /// `body` undoes its changes.
    pub(super) fn write<T, E>(
        &self,
        durable: bool,
        body: impl FnOnce(&mut dyn Write) -> Result<T, E> + Send + 'static,
    ) -> impl Future<Output = Result<T, E>> + Send
    where
        T: Send + 'static,
        E: From<StoreError> + Send + 'static,
    {
        let submitted = Instant::now();
        let (reply, answered) = oneshot::channel();
        let run = Box::new(move |write: &mut dyn Write| {
            let outcome = body(write);
            let succeeded = outcome.is_ok();
            let answer: Answer = Box::new(move |committed: Result<(), &StoreError>| {
                let answer = match committed {
                    Ok(()) => outcome,
                    Err(error) => Err(StoreError::new(error.to_string()).into()),
                };
                let _caller_gone = reply.send(answer);
            });
            if succeeded { Ok(answer) } else { Err(answer) }
        });
        let queued = self.jobs.send(Job { durable, run }).is_ok();
        async move {
            if !queued {
                return Err(StoreError::new("the store's writer has stopped").into());
            }
            let outcome = answered.await.map_err(|_| {
                StoreError::new("the write did not commit: its body panicked or no batch began")
            })?;
            profile::record("group write total", submitted);
            outcome
        }
    }
}

/// The writer thread: one batch at a time, each holding every job queued
/// when it began.
fn write_batches(engine: &dyn Engine, disk: &Disk, jobs: &mpsc::Receiver<Job>) {
    let mut queued = VecDeque::new();
    loop {
        if queued.is_empty() {
            let Ok(job) = jobs.recv() else {
                return;
            };
            queued.push_back(job);
        }
        queued.extend(jobs.try_iter());
        write_batch(engine, disk, &mut queued);
    }
}

/// Runs the queued jobs in one batch and commits it. When undoing a body
/// fails the batch is abandoned: the writes already in it fail, and the jobs
/// still queued go to the next batch.
fn write_batch(engine: &dyn Engine, disk: &Disk, queued: &mut VecDeque<Job>) {
    let mut batch = match engine.begin() {
        Ok(batch) => batch,
        Err(error) => {
            tracing::error!(%error, writes = queued.len(), "could not begin a batch; its writes fail");
            queued.clear();
            return;
        }
    };
    let mut durable = false;
    let mut changed = false;
    let mut answers = Vec::with_capacity(queued.len());
    while let Some(Job {
        durable: wants_durable,
        run,
    }) = queued.pop_front()
    {
        let mut savepoint = Savepoint::new(&mut *batch);
        let ran = catch_unwind(AssertUnwindSafe(|| run(&mut savepoint)));
        let succeeded = matches!(ran, Ok(Ok(_)));
        let wrote = succeeded && !savepoint.undo.is_empty();
        let undone = if succeeded { Ok(()) } else { savepoint.undo() };
        changed |= wrote;
        durable |= wrote && wants_durable;
        if let Ok(Ok(answer) | Err(answer)) = ran {
            answers.push(answer);
        }
        if let Err(error) = undone {
            for answer in answers {
                answer(Err(&error));
            }
            return;
        }
    }
    if !changed {
        drop(batch);
        for answer in answers {
            answer(Ok(()));
        }
        return;
    }
    let started = Instant::now();
    let committed = batch.commit(durable);
    profile::record("group commit", started);
    if committed.is_ok() {
        disk.committed(durable);
    }
    for answer in answers {
        answer(committed.as_ref().copied());
    }
}

/// One write's view of the shared batch: it remembers what each key held
/// before this write first changed it, so the write can be undone alone.
struct Savepoint<'a> {
    batch: &'a mut dyn Batch,
    touched: HashSet<Vec<u8>>,
    undo: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

impl<'a> Savepoint<'a> {
    fn new(batch: &'a mut dyn Batch) -> Self {
        Self {
            batch,
            touched: HashSet::new(),
            undo: Vec::new(),
        }
    }

    fn remember(&mut self, key: &[u8]) -> Result<(), StoreError> {
        if self.touched.insert(key.to_vec()) {
            let before = self.batch.get(key)?;
            self.undo.push((key.to_vec(), before));
        }
        Ok(())
    }

    fn undo(mut self) -> Result<(), StoreError> {
        for (key, before) in self.undo.drain(..).rev() {
            match before {
                Some(value) => self.batch.put(&key, &value)?,
                None => self.batch.delete(&key)?,
            }
        }
        Ok(())
    }
}

impl Read for Savepoint<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.batch.get(key)
    }

    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError> {
        self.batch.range(prefix, start, limit)
    }

    fn last(&self, prefix: &[u8]) -> Result<Option<Entry>, StoreError> {
        self.batch.last(prefix)
    }

    fn count(&self, prefix: &[u8]) -> Result<usize, StoreError> {
        self.batch.count(prefix)
    }
}

impl Write for Savepoint<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.remember(key)?;
        self.batch.put(key, value)
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), StoreError> {
        self.remember(key)?;
        self.batch.delete(key)
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use super::*;

    /// An engine in memory that counts the commits it began, and can hold a
    /// commit until released or fail the next ones.
    #[derive(Debug, Default)]
    struct Shared {
        map: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
        commits: AtomicUsize,
        held: Mutex<bool>,
        released: Condvar,
        failing: AtomicBool,
    }

    #[derive(Debug, Default, Clone)]
    struct Memory(Arc<Shared>);

    impl Memory {
        fn group(&self) -> Group {
            Group::start(Arc::new(self.clone()), Arc::default())
        }

        fn commits(&self) -> usize {
            self.0.commits.load(Ordering::SeqCst)
        }

        fn value(&self, key: &[u8]) -> Option<Vec<u8>> {
            self.0.map.lock().unwrap().get(key).cloned()
        }

        fn hold(&self) {
            *self.0.held.lock().unwrap() = true;
        }

        fn release(&self) {
            *self.0.held.lock().unwrap() = false;
            self.0.released.notify_all();
        }

        fn wait_for_commits(&self, commits: usize) {
            while self.commits() < commits {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    struct Open {
        shared: Arc<Shared>,
        changes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    }

    impl Read for Open {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            Ok(match self.changes.get(key) {
                Some(change) => change.clone(),
                None => self.shared.map.lock().unwrap().get(key).cloned(),
            })
        }

        fn range(&self, _: &[u8], _: &[u8], _: usize) -> Result<Entries, StoreError> {
            Ok(Vec::new())
        }
    }

    impl Write for Open {
        fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
            self.changes.insert(key.to_vec(), Some(value.to_vec()));
            Ok(())
        }

        fn delete(&mut self, key: &[u8]) -> Result<(), StoreError> {
            self.changes.insert(key.to_vec(), None);
            Ok(())
        }
    }

    impl Batch for Open {
        fn commit(self: Box<Self>, _durable: bool) -> Result<(), StoreError> {
            let failing = self.shared.failing.load(Ordering::SeqCst);
            self.shared.commits.fetch_add(1, Ordering::SeqCst);
            let mut held = self.shared.held.lock().unwrap();
            while *held {
                held = self.shared.released.wait(held).unwrap();
            }
            drop(held);
            if failing {
                return Err(StoreError::new("the disk is full"));
            }
            let mut map = self.shared.map.lock().unwrap();
            for (key, change) in self.changes {
                match change {
                    Some(value) => map.insert(key, value),
                    None => map.remove(&key),
                };
            }
            Ok(())
        }
    }

    impl Engine for Memory {
        fn read(
            &self,
            body: &mut dyn FnMut(&dyn Read) -> Result<(), StoreError>,
        ) -> Result<(), StoreError> {
            body(&Open {
                shared: Arc::clone(&self.0),
                changes: BTreeMap::new(),
            })
        }

        fn begin(&self) -> Result<Box<dyn Batch>, StoreError> {
            Ok(Box::new(Open {
                shared: Arc::clone(&self.0),
                changes: BTreeMap::new(),
            }))
        }

        fn flush(&self) -> Result<(), StoreError> {
            Ok(())
        }
    }

    fn put(key: &'static [u8]) -> impl FnOnce(&mut dyn Write) -> Result<(), StoreError> {
        move |write| write.put(key, b"written")
    }

    #[tokio::test]
    async fn a_lone_write_commits_at_once() {
        let engine = Memory::default();
        let group = engine.group();
        let value = group
            .write(true, |write| {
                write.put(b"a", b"1")?;
                Ok::<_, StoreError>(7)
            })
            .await
            .unwrap();
        assert_eq!(value, 7);
        assert_eq!(engine.commits(), 1);
        assert_eq!(engine.value(b"a"), Some(b"1".to_vec()));
    }

    #[tokio::test]
    async fn a_write_that_changes_nothing_commits_nothing() {
        let engine = Memory::default();
        let group = engine.group();
        let value = group
            .write(true, |write| {
                Ok::<_, StoreError>(write.get(b"a")?.is_none())
            })
            .await
            .unwrap();
        assert!(value);
        assert_eq!(engine.commits(), 0);
        group.write(true, put(b"a")).await.unwrap();
        assert_eq!(engine.commits(), 1);
    }

    #[tokio::test]
    async fn writes_arriving_during_a_slow_commit_share_the_next_one() {
        let engine = Memory::default();
        let group = engine.group();
        engine.hold();
        let first = group.write(true, put(b"first"));
        engine.wait_for_commits(1);
        let rest: Vec<_> = (0..10_u8)
            .map(|index| group.write(true, move |write| write.put(&[b'k', index], b"written")))
            .collect();
        engine.release();
        first.await.unwrap();
        for write in rest {
            write.await.unwrap();
        }
        assert_eq!(engine.commits(), 2);
        assert!((0..10_u8).all(|index| engine.value(&[b'k', index]).is_some()));
    }

    #[tokio::test]
    async fn a_failed_body_is_undone_alone_and_the_rest_commit() {
        let engine = Memory::default();
        let group = engine.group();
        engine.hold();
        let first = group.write(true, put(b"first"));
        engine.wait_for_commits(1);
        let writes: Vec<_> = (0..64_u8)
            .map(|index| {
                group.write(true, move |write| {
                    write.put(&[b'k', index], b"written")?;
                    let before = write.get(b"shared")?;
                    write.put(b"shared", &[index])?;
                    if index % 2 == 1 {
                        return Err(StoreError::new("odd writes fail"));
                    }
                    Ok(before)
                })
            })
            .collect();
        engine.release();
        first.await.unwrap();
        for (index, write) in (0..64_u8).zip(writes) {
            match write.await {
                Ok(before) => {
                    assert_eq!(index % 2, 0);
                    let seen = before.map(|value| value[0] % 2);
                    assert_ne!(seen, Some(1), "a failed write's value leaked to {index}");
                }
                Err(_) => assert_eq!(index % 2, 1),
            }
            assert_eq!(
                engine.value(&[b'k', index]).is_some(),
                index % 2 == 0,
                "key {index}"
            );
        }
        assert_eq!(engine.value(b"shared").unwrap()[0] % 2, 0);
        assert_eq!(engine.commits(), 2);
    }

    #[expect(clippy::panic, reason = "the test is about a body that panics")]
    fn put_then_panic(write: &mut dyn Write) -> Result<(), StoreError> {
        write.put(b"panicked", b"written")?;
        panic!("a body panics")
    }

    #[tokio::test]
    async fn a_panicking_body_fails_only_its_caller_and_the_writer_goes_on() {
        let engine = Memory::default();
        let group = engine.group();
        engine.hold();
        let first = group.write(true, put(b"first"));
        engine.wait_for_commits(1);
        let panicking = group.write(true, put_then_panic);
        let beside = group.write(true, put(b"beside"));
        engine.release();
        first.await.unwrap();
        assert!(panicking.await.is_err());
        beside.await.unwrap();
        group.write(true, put(b"after")).await.unwrap();
        assert_eq!(engine.value(b"panicked"), None);
        assert!(engine.value(b"beside").is_some());
        assert!(engine.value(b"after").is_some());
    }

    #[tokio::test]
    async fn a_failed_commit_fails_every_write_in_its_batch() {
        let engine = Memory::default();
        let group = engine.group();
        engine.hold();
        let first = group.write(true, put(b"first"));
        engine.wait_for_commits(1);
        engine.0.failing.store(true, Ordering::SeqCst);
        let failed = [
            group.write(true, put(b"one")),
            group.write(false, put(b"two")),
        ];
        engine.release();
        first.await.unwrap();
        for write in failed {
            assert!(write.await.is_err());
        }
        assert_eq!(engine.commits(), 2);
        assert_eq!(engine.value(b"one"), None);
        assert_eq!(engine.value(b"two"), None);
    }
}
