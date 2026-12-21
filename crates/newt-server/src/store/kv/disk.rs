//! Which commits are on disk, and flushes that share their work. The writer
//! counts its commits and marks the durable ones; a flush puts every commit
//! so far on disk and records how far that reached. A caller whose commits
//! are already covered returns at once, and callers that ask while a flush
//! runs wait for it instead of flushing again. Flushes run beside writes,
//! outside the writer thread: sled's can take seconds, and every write would
//! wait for it there.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::Engine;
use crate::store::StoreError;

#[derive(Debug, Default)]
pub(super) struct Disk {
    /// Commits made so far.
    committed: AtomicU64,
    /// How many of them are known to be on disk.
    durable: AtomicU64,
    flushing: tokio::sync::Mutex<()>,
}

impl Disk {
    /// Counts a commit the writer made. A durable commit puts every commit
    /// before it on disk too.
    pub(super) fn committed(&self, durable: bool) {
        let count = self.committed.fetch_add(1, Ordering::AcqRel) + 1;
        if durable {
            self.durable.fetch_max(count, Ordering::AcqRel);
        }
    }

    /// Whether a commit up to `count` may still be only in memory.
    fn behind(&self, count: u64) -> bool {
        self.durable.load(Ordering::Acquire) < count
    }

    /// Puts every commit made so far on disk.
    pub(super) async fn flush(&self, engine: Arc<dyn Engine>) -> Result<(), StoreError> {
        let mine = self.committed.load(Ordering::Acquire);
        if !self.behind(mine) {
            return Ok(());
        }
        let _flushing = self.flushing.lock().await;
        if !self.behind(mine) {
            return Ok(());
        }
        let reached = self.committed.load(Ordering::Acquire);
        tokio::task::spawn_blocking(move || engine.flush())
            .await
            .map_err(StoreError::new)??;
        self.durable.fetch_max(reached, Ordering::AcqRel);
        Ok(())
    }

    /// [`Self::flush`] for a thread outside the runtime.
    pub(super) fn flush_blocking(&self, engine: &dyn Engine) -> Result<(), StoreError> {
        let mine = self.committed.load(Ordering::Acquire);
        if !self.behind(mine) {
            return Ok(());
        }
        let _flushing = self.flushing.blocking_lock();
        if !self.behind(mine) {
            return Ok(());
        }
        let reached = self.committed.load(Ordering::Acquire);
        engine.flush()?;
        self.durable.fetch_max(reached, Ordering::AcqRel);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::store::kv::{Batch, Read};

    /// An engine that only flushes: it counts its flushes and can hold one
    /// until released.
    #[derive(Debug, Default)]
    struct Flushes {
        count: AtomicUsize,
        held: Mutex<bool>,
        released: Condvar,
    }

    impl Flushes {
        fn count(&self) -> usize {
            self.count.load(Ordering::SeqCst)
        }

        fn hold(&self) {
            *self.held.lock().unwrap() = true;
        }

        fn release(&self) {
            *self.held.lock().unwrap() = false;
            self.released.notify_all();
        }
    }

    impl Engine for Flushes {
        fn read(
            &self,
            _body: &mut dyn FnMut(&dyn Read) -> Result<(), StoreError>,
        ) -> Result<(), StoreError> {
            Err(StoreError::new("reads are not part of this test"))
        }

        fn begin(&self) -> Result<Box<dyn Batch>, StoreError> {
            Err(StoreError::new("writes are not part of this test"))
        }

        fn flush(&self) -> Result<(), StoreError> {
            self.count.fetch_add(1, Ordering::SeqCst);
            let mut held = self.held.lock().unwrap();
            while *held {
                held = self.released.wait(held).unwrap();
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_flush_puts_relaxed_commits_on_disk_once() {
        let engine = Arc::new(Flushes::default());
        let disk = Disk::default();

        disk.flush(Arc::<Flushes>::clone(&engine)).await.unwrap();
        assert_eq!(engine.count(), 0, "nothing was committed yet");
        disk.committed(false);
        disk.flush(Arc::<Flushes>::clone(&engine)).await.unwrap();
        disk.flush(Arc::<Flushes>::clone(&engine)).await.unwrap();

        assert_eq!(engine.count(), 1);
    }

    #[tokio::test]
    async fn a_durable_commit_leaves_nothing_to_flush() {
        let engine = Arc::new(Flushes::default());
        let disk = Disk::default();

        disk.committed(false);
        disk.committed(true);
        disk.flush(Arc::<Flushes>::clone(&engine)).await.unwrap();

        assert_eq!(engine.count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flushes_asked_for_during_a_flush_share_it() {
        let engine = Arc::new(Flushes::default());
        let disk = Arc::new(Disk::default());
        disk.committed(false);
        engine.hold();

        let flushes: Vec<_> = (0..4)
            .map(|_| {
                let (disk, engine) = (Arc::clone(&disk), Arc::<Flushes>::clone(&engine));
                tokio::spawn(async move { disk.flush(engine).await })
            })
            .collect();
        while engine.count() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        engine.release();
        for flush in flushes {
            flush.await.unwrap().unwrap();
        }

        assert_eq!(engine.count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_made_during_a_flush_gets_a_flush_of_its_own() {
        let engine = Arc::new(Flushes::default());
        let disk = Arc::new(Disk::default());
        disk.committed(false);
        engine.hold();
        let first = tokio::spawn({
            let (disk, engine) = (Arc::clone(&disk), Arc::<Flushes>::clone(&engine));
            async move { disk.flush(engine).await }
        });
        while engine.count() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        disk.committed(false);
        let second = tokio::spawn({
            let (disk, engine) = (Arc::clone(&disk), Arc::<Flushes>::clone(&engine));
            async move { disk.flush(engine).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        engine.release();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();

        assert_eq!(engine.count(), 2);
    }
}
