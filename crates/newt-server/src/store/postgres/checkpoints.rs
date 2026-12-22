use newt_core::checkpoint::Checkpoint;
use newt_core::message::Message;
use sqlx::PgConnection;
use sqlx::types::Json;

use super::PgStore;
use super::sessions::{fence, insert_history};
use crate::sessions::{CommitError, Lease, Owned};
use crate::store::checkpoints::{CompactionState, LiveRow};

type CompactionRow = (
    Option<String>,
    Option<Json<Checkpoint>>,
    Json<Vec<(i64, String, i32)>>,
    Option<bool>,
);

const COMPACTION_STATE: &str = "with latest as ( \
       select through_seq, summary, snapshot from checkpoints \
       where agent = $1 and key = $2 order by through_seq desc limit 1) \
     select (select summary from latest), (select snapshot from latest), \
       coalesce((select jsonb_agg(jsonb_build_array(h.seq, h.turn_id, h.tokens) order by h.seq) \
         from history h where h.agent = $1 and h.key = $2 and h.kind = 'message' \
           and h.seq > coalesce((select through_seq from latest), -1)), '[]'::jsonb), \
       (select compaction_retry_after is null or compaction_retry_after <= now() \
         from sessions where agent = $1 and key = $2)";

impl PgStore {
    pub(super) fn conversation(&self, agent: &str, key: &str) -> Owned<Vec<Message>> {
        let pool = self.pool.clone();
        let (agent, key) = (agent.to_owned(), key.to_owned());
        Box::pin(async move {
            let messages: Vec<Json<Message>> = sqlx::query_scalar(CONVERSATION)
                .bind(agent)
                .bind(key)
                .fetch_all(&pool)
                .await?;
            Ok(messages.into_iter().map(|Json(message)| message).collect())
        })
    }

    pub(super) fn history(&self, lease: &Lease) -> Owned<Vec<Message>> {
        let pool = self.pool.clone();
        let lease = lease.clone();
        Box::pin(async move {
            let mut connection = pool.acquire().await?;
            Ok(history_on(&mut connection, &lease).await?)
        })
    }

    pub(super) fn compaction_state(&self, lease: &Lease) -> Owned<CompactionState> {
        let pool = self.pool.clone();
        let lease = lease.clone();
        Box::pin(async move {
            let (summary, snapshot, Json(rows), due): CompactionRow =
                sqlx::query_as(COMPACTION_STATE)
                    .bind(&lease.agent)
                    .bind(&lease.key)
                    .fetch_one(&pool)
                    .await?;
            let due = due.ok_or(sqlx::Error::RowNotFound)?;
            Ok(CompactionState {
                due,
                rows: rows
                    .into_iter()
                    .map(|(seq, turn_id, tokens)| LiveRow {
                        seq,
                        turn_id,
                        tokens: i64::from(tokens),
                    })
                    .collect(),
                checkpoint_tokens: summary.as_ref().map_or(0, |summary| {
                    i64::try_from(crate::store::estimate_tokens(summary)).unwrap_or(i64::MAX)
                }),
                open_commitments: snapshot
                    .map(|Json(checkpoint)| checkpoint.commitments)
                    .unwrap_or_default(),
            })
        })
    }

    pub(super) fn commit_compaction(
        &self,
        lease: &Lease,
        turn_id: String,
        flushed: Vec<Message>,
        through_seq: i64,
        checkpoint: Checkpoint,
    ) -> Owned<(), CommitError> {
        let pool = self.pool.clone();
        let lease = lease.clone();
        Box::pin(async move {
            let mut tx = pool.begin().await?;
            let next_seq = fence(&mut tx, &lease).await?;
            let seq =
                insert_history(&mut tx, &lease, &turn_id, "message", next_seq, &flushed).await?;
            sqlx::query(
                "insert into checkpoints (agent, key, through_seq, snapshot, summary) \
                 values ($1, $2, $3, $4, $5)",
            )
            .bind(&lease.agent)
            .bind(&lease.key)
            .bind(through_seq)
            .bind(Json(&checkpoint))
            .bind(checkpoint.render())
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "update sessions set next_history_seq = $3, compaction_failures = 0, \
                   compaction_retry_after = null where agent = $1 and key = $2",
            )
            .bind(&lease.agent)
            .bind(&lease.key)
            .bind(seq)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }
}

impl PgStore {
    pub(super) fn record_compaction_failure(&self, lease: &Lease, base_seconds: f64) -> Owned<i32> {
        let pool = self.pool.clone();
        let lease = lease.clone();
        Box::pin(async move {
            sqlx::query_scalar(
                "update sessions set compaction_failures = compaction_failures + 1, \
                   compaction_retry_after = now() + make_interval(secs => \
                     least($3 * power(2, compaction_failures), $4)) \
                 where agent = $1 and key = $2 returning compaction_failures",
            )
            .bind(&lease.agent)
            .bind(&lease.key)
            .bind(base_seconds)
            .bind(crate::store::MAX_COMPACTION_BACKOFF_SECONDS)
            .fetch_one(&pool)
            .await
            .map_err(Into::into)
        })
    }
}

/// A reset writes a checkpoint with no summary.
const CONVERSATION: &str = "select h.entry from history h \
     where h.agent = $1 and h.key = $2 and h.kind = 'message' \
       and h.seq > coalesce((select max(through_seq) from checkpoints \
         where agent = $1 and key = $2 and summary = ''), -1) \
     order by h.seq";

const HISTORY: &str = "with latest as ( \
       select through_seq, nullif(summary, '') as summary from checkpoints \
       where agent = $1 and key = $2 order by through_seq desc limit 1) \
     select (select summary from latest), \
       coalesce((select jsonb_agg(h.entry order by h.seq) from history h \
         where h.agent = $1 and h.key = $2 and h.kind = 'message' \
           and h.seq > coalesce((select through_seq from latest), -1)), '[]'::jsonb)";

pub(super) async fn history_on(
    connection: &mut PgConnection,
    lease: &Lease,
) -> Result<Vec<Message>, sqlx::Error> {
    let (summary, Json(messages)): (Option<String>, Json<Vec<Message>>) = sqlx::query_as(HISTORY)
        .bind(&lease.agent)
        .bind(&lease.key)
        .fetch_one(&mut *connection)
        .await?;
    let mut history = Vec::with_capacity(messages.len() + 1);
    if let Some(summary) = summary {
        history.push(Message::user_text(summary));
    }
    history.extend(messages);
    Ok(history)
}
