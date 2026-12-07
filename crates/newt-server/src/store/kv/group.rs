//! Group commit: the writes that arrive while a commit is on its way to disk
//! share the next transaction and its one flush.
//!
//! Each caller runs its own body on its own thread, one at a time, into the
//! open batch, then waits for the batch to commit. The caller that finds
//! nobody else waiting to add to the batch commits it. A write that arrives
//! while nothing is committing goes straight through, so a quiet store adds
//! no delay; under load a batch is every write that arrived during the
//! previous flush. A body that fails has its own changes undone and leaves
//! the rest of the batch alone, so every write still commits all or nothing.

use std::collections::{BTreeMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use super::{Batch, Engine, Entries, Read, Write, profile};
use crate::store::StoreError;

/// How many failed batches to remember, for callers slow to wake.
const REMEMBERED_FAILURES: usize = 64;

#[derive(Default)]
struct State {
    open: Option<Box<dyn Batch>>,
    durable: bool,
    /// Writes waiting to join a batch or adding their body to it.
    waiting: usize,
    committing: bool,
    /// The id of the open batch, or the next one.
    batch: u64,
    committed: u64,
    failures: BTreeMap<u64, String>,
}

#[derive(Default)]
pub(super) struct Group {
    state: Mutex<State>,
    changed: Condvar,
}

impl std::fmt::Debug for Group {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Group").finish_non_exhaustive()
    }
}

impl Group {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `body` in the open batch and returns once that batch is on disk
    /// (or, for a batch of only relaxed writes, committed). `Err` from
    /// `body` undoes its changes.
    pub(super) fn write<T, E: From<StoreError>>(
        &self,
        engine: &dyn Engine,
        durable: bool,
        body: impl FnOnce(&mut dyn Write) -> Result<T, E>,
    ) -> Result<T, E> {
        let started = std::time::Instant::now();
        let mut state = self.lock();
        state.waiting += 1;
        while state.committing {
            state = self.wait(state);
        }
        profile::record("group wait to join", started);
        if state.open.is_none() {
            match engine.begin() {
                Ok(batch) => {
                    state.open = Some(batch);
                    state.durable = false;
                    state.batch += 1;
                }
                Err(error) => {
                    state.waiting -= 1;
                    self.changed.notify_all();
                    return Err(error.into());
                }
            }
        }
        let batch_id = state.batch;
        let outcome = {
            let Some(batch) = state.open.as_deref_mut() else {
                state.waiting -= 1;
                return Err(StoreError::new("no open batch").into());
            };
            let mut savepoint = Savepoint::new(batch);
            let outcome = catch_unwind(AssertUnwindSafe(|| body(&mut savepoint)));
            let undone = match &outcome {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(_)) | Err(_) => savepoint.undo(),
            };
            (outcome, undone)
        };
        state.waiting -= 1;
        let (outcome, undone) = outcome;
        if let Err(error) = undone {
            state.failures.insert(batch_id, error.to_string());
            state.open = None;
        }
        let result = match outcome {
            Ok(result) => result,
            Err(panic) => {
                drop(self.finish_if_last(state));
                resume_unwind(panic);
            }
        };
        if result.is_ok() {
            state.durable |= durable;
        }
        state = self.finish_if_last(state);
        while state.committed < batch_id {
            state = self.wait(state);
        }
        profile::record("group write total", started);
        if let Some(error) = state.failures.get(&batch_id) {
            return Err(StoreError::new(error.clone()).into());
        }
        result
    }

    /// Commits the open batch when no other write is waiting to join it.
    fn finish_if_last<'a>(&'a self, mut state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        if state.waiting > 0 || state.committing {
            return state;
        }
        let batch_id = state.batch;
        let Some(batch) = state.open.take() else {
            state.committed = state.committed.max(batch_id);
            self.changed.notify_all();
            return state;
        };
        let durable = state.durable;
        state.committing = true;
        drop(state);
        let started = std::time::Instant::now();
        let committed = batch.commit(durable);
        profile::record("group commit", started);
        let mut state = self.lock();
        state.committing = false;
        state.committed = batch_id;
        if let Err(error) = committed {
            state.failures.insert(batch_id, error.to_string());
        }
        while state.failures.len() > REMEMBERED_FAILURES {
            state.failures.pop_first();
        }
        self.changed.notify_all();
        state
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

    fn as_read(&self) -> &dyn Read {
        self
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    type Map = Arc<Mutex<BTreeMap<Vec<u8>, Vec<u8>>>>;

    /// An engine in memory that counts its commits and takes a while to
    /// make each one, as a flush does.
    #[derive(Debug, Default)]
    struct Memory {
        map: Map,
        commits: Arc<AtomicUsize>,
    }

    impl Memory {
        fn open(&self) -> Open {
            Open {
                map: Arc::clone(&self.map),
                commits: Arc::clone(&self.commits),
                changes: BTreeMap::new(),
            }
        }
    }

    struct Open {
        map: Map,
        commits: Arc<AtomicUsize>,
        changes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    }

    impl Read for Open {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            Ok(match self.changes.get(key) {
                Some(change) => change.clone(),
                None => self.map.lock().unwrap().get(key).cloned(),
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

        fn as_read(&self) -> &dyn Read {
            self
        }
    }

    impl Batch for Open {
        fn commit(self: Box<Self>, _durable: bool) -> Result<(), StoreError> {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let mut map = self.map.lock().unwrap();
            for (key, change) in self.changes {
                match change {
                    Some(value) => map.insert(key, value),
                    None => map.remove(&key),
                };
            }
            self.commits.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    impl Engine for Memory {
        fn read(
            &self,
            body: &mut dyn FnMut(&dyn Read) -> Result<(), StoreError>,
        ) -> Result<(), StoreError> {
            body(&self.open())
        }

        fn begin(&self) -> Result<Box<dyn Batch>, StoreError> {
            Ok(Box::new(self.open()))
        }

        fn flush(&self) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[test]
    fn concurrent_writes_share_commits_and_a_failed_one_undoes_only_itself() {
        let engine = Arc::new(Memory::default());
        let group = Arc::new(Group::default());
        let threads: Vec<_> = (0..64_u8)
            .map(|index| {
                let (engine, group) = (Arc::clone(&engine), Arc::clone(&group));
                std::thread::spawn(move || {
                    group.write(&*engine, true, |write| {
                        write.put(&[b'k', index], b"written")?;
                        let before = write.as_read().get(b"shared")?;
                        write.put(b"shared", &[index])?;
                        if index % 2 == 1 {
                            return Err(StoreError::new("odd writes fail"));
                        }
                        Ok(before)
                    })
                })
            })
            .collect();
        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();

        let map = engine.map.lock().unwrap();
        for (index, result) in (0..64_u8).zip(&results) {
            assert_eq!(
                map.contains_key(&vec![b'k', index]),
                index % 2 == 0,
                "key {index}"
            );
            match result {
                Ok(before) => {
                    assert_eq!(index % 2, 0);
                    let seen = before.as_ref().map(|value| value[0] % 2);
                    assert_ne!(seen, Some(1), "a failed write's value leaked to {index}");
                }
                Err(_) => assert_eq!(index % 2, 1),
            }
        }
        assert_eq!(map.get(b"shared".as_slice()).unwrap()[0] % 2, 0);
        let commits = engine.commits.load(Ordering::SeqCst);
        assert!(commits < 64, "64 writes took {commits} commits");
    }

    #[test]
    fn a_lone_write_commits_at_once() {
        let engine = Memory::default();
        let group = Group::default();
        let value = group
            .write(&engine, true, |write| {
                write.put(b"a", b"1")?;
                Ok::<_, StoreError>(7)
            })
            .unwrap();
        assert_eq!(value, 7);
        assert_eq!(engine.commits.load(Ordering::SeqCst), 1);
        assert_eq!(
            engine.map.lock().unwrap().get(b"a".as_slice()),
            Some(&b"1".to_vec())
        );
    }
}
