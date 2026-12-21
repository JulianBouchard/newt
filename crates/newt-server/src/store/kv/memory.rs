//! An engine that keeps everything in memory, lost when the process ends:
//! for tests, for trying newt, and as the smallest example of an engine. A
//! write batch collects its changes over the map and applies them at once
//! under the lock that reads take, so a read never sees half a batch.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use super::{Batch, Changes, Engine, Entries, Read, Write};
use crate::store::StoreError;

type Map = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Debug, Default, Clone)]
pub struct Memory {
    map: Arc<RwLock<Map>>,
}

fn range(map: &Map, prefix: &[u8], start: &[u8], limit: usize) -> Entries {
    map.range(start.to_vec()..)
        .take_while(|(key, _)| key.starts_with(prefix))
        .take(limit)
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

struct Snapshot<'a>(&'a Map);

impl Read for Snapshot<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.0.get(key).cloned())
    }

    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError> {
        Ok(range(self.0, prefix, start, limit))
    }
}

/// A write batch in progress: its changes over the map.
struct Transaction {
    map: Arc<RwLock<Map>>,
    changes: Changes,
}

impl Transaction {
    fn committed(&self) -> std::sync::RwLockReadGuard<'_, Map> {
        self.map.read().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Read for Transaction {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.changes.get(key, &Snapshot(&self.committed()))
    }

    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError> {
        self.changes
            .range(&Snapshot(&self.committed()), prefix, start, limit)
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
    fn commit(self: Box<Self>, _durable: bool) -> Result<(), StoreError> {
        let mut map = self.map.write().unwrap_or_else(PoisonError::into_inner);
        for (key, change) in self.changes.into_inner() {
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
        body(&Snapshot(
            &self.map.read().unwrap_or_else(PoisonError::into_inner),
        ))
    }

    /// Nothing reaches a disk, so there is nothing to flush.
    fn flush(&self) -> Result<(), StoreError> {
        Ok(())
    }

    fn begin(&self) -> Result<Box<dyn Batch>, StoreError> {
        Ok(Box::new(Transaction {
            map: Arc::clone(&self.map),
            changes: Changes::default(),
        }))
    }
}
