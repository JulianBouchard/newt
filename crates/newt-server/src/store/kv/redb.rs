//! The [`redb`](::redb) engine: one table in one file. A write transaction
//! batch is one redb write transaction, so it commits all or nothing; a read
//! is a snapshot that never waits for a writer.

use std::path::Path;

use ::redb::{Database, Durability, ReadableDatabase, ReadableTable, TableDefinition};

use super::{Batch, Engine, Entries, Entry, Read, Write};
use crate::store::StoreError;

const TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("newt");

/// redb's page cache. Its default, 1 GiB, lets newt's memory grow with the
/// file; the rows a turn reads are recent and few.
const CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub struct Redb(Database);

impl Redb {
    /// Opens the database file at `path`, creating it when missing.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let database = ::redb::Builder::new()
            .set_cache_size(CACHE_BYTES)
            .create(path)
            .map_err(StoreError::new)?;
        let write = database.begin_write().map_err(StoreError::new)?;
        write.open_table(TABLE).map_err(StoreError::new)?;
        write.commit().map_err(StoreError::new)?;
        Ok(Self(database))
    }
}

fn range<T: ReadableTable<&'static [u8], &'static [u8]>>(
    table: &T,
    prefix: &[u8],
    start: &[u8],
    limit: usize,
) -> Result<Entries, StoreError> {
    let mut out = Vec::new();
    for entry in table.range(start..).map_err(StoreError::new)? {
        if out.len() >= limit {
            break;
        }
        let (key, value) = entry.map_err(StoreError::new)?;
        if !key.value().starts_with(prefix) {
            break;
        }
        out.push((key.value().to_vec(), value.value().to_vec()));
    }
    Ok(out)
}

/// The first key after every key that starts with `prefix`; `None` when no
/// key is.
fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(byte) = end.pop() {
        if byte < u8::MAX {
            end.push(byte + 1);
            return Some(end);
        }
    }
    None
}

/// The entries whose keys start with `prefix`.
fn under<'t, T: ReadableTable<&'static [u8], &'static [u8]>>(
    table: &'t T,
    prefix: &[u8],
) -> Result<::redb::Range<'t, &'static [u8], &'static [u8]>, StoreError> {
    match prefix_end(prefix) {
        Some(end) => table.range(prefix..end.as_slice()),
        None => table.range(prefix..),
    }
    .map_err(StoreError::new)
}

fn last<T: ReadableTable<&'static [u8], &'static [u8]>>(
    table: &T,
    prefix: &[u8],
) -> Result<Option<Entry>, StoreError> {
    under(table, prefix)?
        .next_back()
        .transpose()
        .map_err(StoreError::new)
        .map(|entry| entry.map(|(key, value)| (key.value().to_vec(), value.value().to_vec())))
}

fn count<T: ReadableTable<&'static [u8], &'static [u8]>>(
    table: &T,
    prefix: &[u8],
) -> Result<usize, StoreError> {
    let mut count = 0;
    for entry in under(table, prefix)? {
        entry.map_err(StoreError::new)?;
        count += 1;
    }
    Ok(count)
}

struct Snapshot(::redb::ReadOnlyTable<&'static [u8], &'static [u8]>);

impl Read for Snapshot {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .0
            .get(key)
            .map_err(StoreError::new)?
            .map(|value| value.value().to_vec()))
    }

    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError> {
        range(&self.0, prefix, start, limit)
    }

    fn last(&self, prefix: &[u8]) -> Result<Option<Entry>, StoreError> {
        last(&self.0, prefix)
    }

    fn count(&self, prefix: &[u8]) -> Result<usize, StoreError> {
        count(&self.0, prefix)
    }
}

/// A write transaction, shared by the writes of one group commit.
struct Transaction(::redb::WriteTransaction);

impl Transaction {
    fn table(&self) -> Result<::redb::Table<'_, &'static [u8], &'static [u8]>, StoreError> {
        self.0.open_table(TABLE).map_err(StoreError::new)
    }
}

impl Read for Transaction {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .table()?
            .get(key)
            .map_err(StoreError::new)?
            .map(|value| value.value().to_vec()))
    }

    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError> {
        range(&self.table()?, prefix, start, limit)
    }

    fn last(&self, prefix: &[u8]) -> Result<Option<Entry>, StoreError> {
        last(&self.table()?, prefix)
    }

    fn count(&self, prefix: &[u8]) -> Result<usize, StoreError> {
        count(&self.table()?, prefix)
    }
}

impl Write for Transaction {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.table()?.insert(key, value).map_err(StoreError::new)?;
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), StoreError> {
        self.table()?.remove(key).map_err(StoreError::new)?;
        Ok(())
    }
}

impl Batch for Transaction {
    fn commit(self: Box<Self>, durable: bool) -> Result<(), StoreError> {
        let mut write = self.0;
        let durability = if durable {
            Durability::Immediate
        } else {
            Durability::None
        };
        write.set_durability(durability).map_err(StoreError::new)?;
        write.commit().map_err(StoreError::new)
    }
}

impl Engine for Redb {
    fn read(
        &self,
        body: &mut dyn FnMut(&dyn Read) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let read = self.0.begin_read().map_err(StoreError::new)?;
        let table = read.open_table(TABLE).map_err(StoreError::new)?;
        body(&Snapshot(table))
    }

    fn begin(&self) -> Result<Box<dyn Batch>, StoreError> {
        let write = self.0.begin_write().map_err(StoreError::new)?;
        Ok(Box::new(Transaction(write)))
    }

    /// An empty durable commit, which puts the non-durable ones before it on
    /// disk. It waits for the batch being written, as any writer does.
    fn flush(&self) -> Result<(), StoreError> {
        Box::new(Transaction(self.0.begin_write().map_err(StoreError::new)?)).commit(true)
    }
}
