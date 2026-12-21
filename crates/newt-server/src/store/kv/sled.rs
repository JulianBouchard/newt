//! The [`sled`](::sled) engine: one tree in one directory. sled has no
//! transaction that can scan, so a write batch collects its changes in
//! memory over the tree and applies them as one atomic sled batch. Applying
//! takes a lock that reads take too, so a read of several keys never sees a
//! batch half-applied.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{Batch, Changes, Engine, Entries, Entry, Read, Write};
use crate::store::StoreError;

#[derive(Debug)]
pub struct Sled {
    tree: ::sled::Db,
    lock: Arc<Mutex<()>>,
}

impl Sled {
    /// Opens the database directory at `path`, creating it when missing.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Ok(Self {
            tree: ::sled::open(path).map_err(StoreError::new)?,
            lock: Arc::default(),
        })
    }
}

fn locked(lock: &Mutex<()>) -> MutexGuard<'_, ()> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

fn range(
    tree: &::sled::Db,
    prefix: &[u8],
    start: &[u8],
    limit: usize,
) -> Result<Entries, StoreError> {
    let mut out = Vec::new();
    for entry in tree.range(start..) {
        if out.len() >= limit {
            break;
        }
        let (key, value) = entry.map_err(StoreError::new)?;
        if !key.starts_with(prefix) {
            break;
        }
        out.push((key.to_vec(), value.to_vec()));
    }
    Ok(out)
}

struct Snapshot<'a>(&'a ::sled::Db);

impl Read for Snapshot<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .0
            .get(key)
            .map_err(StoreError::new)?
            .map(|value| value.to_vec()))
    }

    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError> {
        range(self.0, prefix, start, limit)
    }

    fn last(&self, prefix: &[u8]) -> Result<Option<Entry>, StoreError> {
        self.0
            .scan_prefix(prefix)
            .next_back()
            .transpose()
            .map_err(StoreError::new)
            .map(|entry| entry.map(|(key, value)| (key.to_vec(), value.to_vec())))
    }

    fn count(&self, prefix: &[u8]) -> Result<usize, StoreError> {
        let mut count = 0;
        for key in self.0.scan_prefix(prefix).keys() {
            key.map_err(StoreError::new)?;
            count += 1;
        }
        Ok(count)
    }
}

/// A write batch in progress: the tree, and its changes over it.
struct Transaction {
    tree: ::sled::Db,
    lock: Arc<Mutex<()>>,
    changes: Changes,
}

impl Read for Transaction {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.changes.get(key, &Snapshot(&self.tree))
    }

    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError> {
        self.changes
            .range(&Snapshot(&self.tree), prefix, start, limit)
    }
}

impl Write for Transaction {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.changes.put(key, value);
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), StoreError> {
        self.changes.delete(key);
        Ok(())
    }
}

impl Batch for Transaction {
    fn commit(self: Box<Self>, durable: bool) -> Result<(), StoreError> {
        let mut batch = ::sled::Batch::default();
        for (key, change) in self.changes.into_inner() {
            match change {
                Some(value) => batch.insert(key, value),
                None => batch.remove(key),
            }
        }
        {
            let _guard = locked(&self.lock);
            self.tree.apply_batch(batch).map_err(StoreError::new)?;
        }
        if durable {
            let started = std::time::Instant::now();
            self.tree.flush().map_err(StoreError::new)?;
            super::profile::record("sled flush", started);
        }
        Ok(())
    }
}

impl Engine for Sled {
    fn read(
        &self,
        body: &mut dyn FnMut(&dyn Read) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let _guard = locked(&self.lock);
        body(&Snapshot(&self.tree))
    }

    /// sled's own flush, beside writes: batches keep being applied while it
    /// writes the ones before it.
    fn flush(&self) -> Result<(), StoreError> {
        self.tree.flush().map_err(StoreError::new)?;
        Ok(())
    }

    fn begin(&self) -> Result<Box<dyn Batch>, StoreError> {
        Ok(Box::new(Transaction {
            tree: self.tree.clone(),
            lock: Arc::clone(&self.lock),
            changes: Changes::default(),
        }))
    }
}
