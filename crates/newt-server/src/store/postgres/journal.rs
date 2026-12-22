use newt_core::journal::JournalEntry;
use sqlx::PgPool;
use sqlx::types::Json;

use super::PgStore;
use super::gather::Statement;
use crate::sessions::{Lease, Owned};
use crate::store::journal::entry_kind;

/// Sessions are locked in key order, as every statement that locks several
/// does, so two of them never wait for each other.
const APPEND: &str = "with waits as ( \
       select set_config('synchronous_commit', \
         case when $10 then current_setting('synchronous_commit') else 'off' end, true)), \
     asked as ( \
       select * from unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::int8[]) \
         with ordinality as asked(agent, key, turn_id, owner, epoch, batch)), \
     held as materialized ( \
       select asked.* from asked join sessions s on s.agent = asked.agent and s.key = asked.key \
         and s.lease_owner = asked.owner and s.lease_epoch = asked.epoch \
       order by s.agent, s.key for share of s), \
     written as ( \
       insert into turn_journal (agent, key, turn_id, seq, kind, payload) \
       select held.agent, held.key, held.turn_id, entry.seq, entry.kind, entry.payload \
       from unnest($6::int8[], $7::int4[], $8::text[], $9::jsonb[]) \
         as entry(batch, seq, kind, payload) join held on held.batch = entry.batch) \
     select batch from held, waits";

/// Entries for one turn's journal, written while its lease holds.
#[derive(Debug)]
pub(super) struct JournalBatch {
    lease: Lease,
    turn_id: String,
    first_seq: i32,
    entries: Vec<JournalEntry>,
}

/// Appends journal batches; whether the lease of each still held.
pub(super) struct AppendJournal {
    pub(super) pool: PgPool,
    /// Whether the commit waits for the disk as the pool's connections do;
    /// it never waits otherwise.
    pub(super) durable: bool,
}

impl Statement for AppendJournal {
    type Work = JournalBatch;
    type Answer = bool;

    async fn run(&self, batches: &[JournalBatch]) -> Result<Vec<bool>, sqlx::Error> {
        let of = |field: fn(&JournalBatch) -> &str| batches.iter().map(field).collect::<Vec<_>>();
        let epochs: Vec<i64> = batches.iter().map(|batch| batch.lease.epoch).collect();
        let entries = || {
            (1_i64..).zip(batches).flat_map(|(ordinal, batch)| {
                (batch.first_seq..)
                    .zip(&batch.entries)
                    .map(move |(seq, entry)| (ordinal, seq, entry))
            })
        };
        let held: Vec<i64> = sqlx::query_scalar(APPEND)
            .bind(of(|batch| &batch.lease.agent))
            .bind(of(|batch| &batch.lease.key))
            .bind(of(|batch| &batch.turn_id))
            .bind(of(|batch| &batch.lease.owner))
            .bind(epochs)
            .bind(entries().map(|(ordinal, ..)| ordinal).collect::<Vec<_>>())
            .bind(entries().map(|(_, seq, _)| seq).collect::<Vec<_>>())
            .bind(
                entries()
                    .map(|(.., entry)| entry_kind(entry))
                    .collect::<Vec<_>>(),
            )
            .bind(entries().map(|(.., entry)| Json(entry)).collect::<Vec<_>>())
            .bind(self.durable)
            .fetch_all(&self.pool)
            .await?;
        Ok((1..)
            .zip(batches)
            .map(|(ordinal, _)| held.contains(&ordinal))
            .collect())
    }
}

impl PgStore {
    pub(super) fn append_journal_batch(
        &self,
        lease: &Lease,
        turn_id: &str,
        first_seq: i32,
        entries: Vec<JournalEntry>,
        durable: bool,
    ) -> Owned<bool> {
        let journal = if durable {
            &self.durable_journal
        } else {
            &self.journal
        };
        Box::pin(journal.submit(JournalBatch {
            lease: lease.clone(),
            turn_id: turn_id.to_owned(),
            first_seq,
            entries,
        }))
    }
}
