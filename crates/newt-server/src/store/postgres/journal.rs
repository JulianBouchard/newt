use newt_core::journal::JournalEntry;
use sqlx::types::Json;

use super::PgStore;
use crate::sessions::{Lease, Owned};
use crate::store::journal::entry_kind;

const FENCED_BATCH_RELAXED: &str = "with relaxed as (select set_config('synchronous_commit', 'off', true)), \
     written as ( \
       insert into turn_journal (agent, key, turn_id, seq, kind, payload) \
       select $1, $2, $3, $4 + entry.ordinality::int - 1, entry.kind, entry.payload \
       from unnest($5::text[], $6::jsonb[]) with ordinality as entry(kind, payload, ordinality) \
       where exists (select 1 from sessions \
         where agent = $1 and key = $2 and lease_owner = $7 and lease_epoch = $8 for share) \
       returning 1) \
     select 1 from written, relaxed";

const FENCED_BATCH: &str = "insert into turn_journal (agent, key, turn_id, seq, kind, payload) \
     select $1, $2, $3, $4 + entry.ordinality::int - 1, entry.kind, entry.payload \
     from unnest($5::text[], $6::jsonb[]) with ordinality as entry(kind, payload, ordinality) \
     where exists (select 1 from sessions \
       where agent = $1 and key = $2 and lease_owner = $7 and lease_epoch = $8 for share) \
     returning 1";

impl PgStore {
    pub(super) fn append_journal_batch(
        &self,
        lease: &Lease,
        turn_id: &str,
        first_seq: i32,
        entries: Vec<JournalEntry>,
        durable: bool,
    ) -> Owned<bool> {
        let pool = self.pool.clone();
        let lease = lease.clone();
        let turn_id = turn_id.to_owned();
        let kinds: Vec<&'static str> = entries.iter().map(entry_kind).collect();
        let expected = entries.len();
        let payloads: Vec<Json<JournalEntry>> = entries.into_iter().map(Json).collect();
        Box::pin(async move {
            let statement = if durable {
                FENCED_BATCH
            } else {
                FENCED_BATCH_RELAXED
            };
            let written: Vec<i32> = sqlx::query_scalar(statement)
                .bind(&lease.agent)
                .bind(&lease.key)
                .bind(&turn_id)
                .bind(first_seq)
                .bind(kinds)
                .bind(payloads)
                .bind(&lease.owner)
                .bind(lease.epoch)
                .fetch_all(&pool)
                .await?;
            Ok(written.len() == expected)
        })
    }
}
