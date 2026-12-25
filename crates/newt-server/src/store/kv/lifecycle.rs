//! Turn-end delivery, dead letters, forks, retention and deleting sessions.

use std::collections::VecDeque;

use serde::Deserialize;
use serde_json::Value;

use super::rows::{self, HistoryRow, SessionRow, TurnEndRow, now_ms};
use super::{KvStore, Write, keys};
use crate::sessions::{Lease, TurnEnd};
use crate::store::StoreError;
use crate::store::fork::{Fork, ForkError, HistoryEntry};
use crate::store::retention::{Deleted, Pruned, Retention};

use crate::store::{TURN_END_LEASE_SECONDS, TURN_END_MAX_BACKOFF_SECONDS};

/// Every table keyed by session, which deleting a session clears.
const SESSION_TABLES: [u8; 9] = [
    keys::SESSION,
    keys::INBOX,
    keys::PENDING,
    keys::EVENT_ID,
    keys::HISTORY,
    keys::CHECKPOINT,
    keys::JOURNAL,
    keys::LIVE,
    keys::NOTES,
];

fn age_cutoff(now: i64, age: std::time::Duration) -> i64 {
    now.saturating_sub(rows::millis(age))
}

/// What a fork reads of a checkpoint; it copies the checkpoint's bytes.
#[derive(Deserialize)]
struct ForkedCheckpoint {
    through_seq: i64,
    summary: String,
}

/// A [`Fork`] that owns its names, so a write body can take it.
pub(super) struct OwnedFork {
    agent: String,
    key: String,
    into_agent: String,
    into_key: String,
    through_turn: Option<String>,
}

impl From<Fork<'_>> for OwnedFork {
    fn from(fork: Fork<'_>) -> Self {
        Self {
            agent: fork.agent.to_owned(),
            key: fork.key.to_owned(),
            into_agent: fork.into_agent.to_owned(),
            into_key: fork.into_key.to_owned(),
            through_turn: fork.through_turn.map(str::to_owned),
        }
    }
}

impl KvStore {
    pub(super) async fn claim_turn_ends(&self, limit: i64) -> Result<Vec<TurnEnd>, StoreError> {
        self.write(true, move |write| {
            let now = now_ms();
            let due: Vec<TurnEndRow> = rows::scan::<TurnEndRow>(&*write, &[keys::TURN_END])?
                .into_iter()
                .filter(|row| row.next_attempt_at <= now)
                .take(usize::try_from(limit).unwrap_or(0))
                .collect();
            let mut claimed = Vec::with_capacity(due.len());
            for mut row in due {
                let backoff = 2_f64
                    .powi(row.attempts.min(10))
                    .clamp(TURN_END_LEASE_SECONDS, TURN_END_MAX_BACKOFF_SECONDS);
                row.attempts += 1;
                row.next_attempt_at = rows::after_seconds(now, backoff);
                rows::put(write, &keys::turn_end(row.id), &row)?;
                claimed.push(TurnEnd {
                    id: row.id,
                    agent: row.agent,
                    payload: row.payload,
                    attempts: row.attempts,
                });
            }
            Ok(claimed)
        })
        .await
    }

    pub(super) async fn delete_turn_end(&self, id: i64) -> Result<(), StoreError> {
        self.write(true, move |write| write.delete(&keys::turn_end(id)))
            .await
    }

    pub(super) async fn dead_letter(
        &self,
        lease: Lease,
        inbox_ids: Vec<i64>,
        reason: String,
        turn_end: Option<Value>,
    ) -> Result<bool, StoreError> {
        self.write(true, move |write| {
            let (agent, key) = (lease.agent.as_str(), lease.key.as_str());
            let now = now_ms();
            let Some(mut session) = rows::session(&*write, agent, key)? else {
                return Ok(false);
            };
            if !session.holds(&lease) {
                return Ok(false);
            }
            session.failed_attempts = 0;
            session.retry_after = None;
            session.cancel_turn = None;
            session.cancel_requested_at = None;
            session.release();
            let consumed = rows::consume(
                write,
                agent,
                key,
                &mut session,
                &inbox_ids,
                now,
                Some(&reason),
            )?;
            rows::put_session(write, agent, key, &session)?;
            if let Some(payload) = &turn_end {
                let turn = payload["turn"].as_str().unwrap_or_default().to_owned();
                let payload = rows::turn_end_payload(payload, &consumed);
                rows::queue_turn_end(write, agent, key, &turn, payload, now)?;
            }
            rows::delete_all(write, keys::JOURNAL, agent, key)?;
            Ok(true)
        })
        .await
    }

    pub(super) fn read_history(
        &self,
        agent: &str,
        key: &str,
    ) -> Result<Option<Vec<HistoryEntry>>, StoreError> {
        self.read(|read| {
            if rows::session(read, agent, key)?.is_none() {
                return Ok(None);
            }
            let rows = rows::scan::<HistoryRow>(read, &keys::session(keys::HISTORY, agent, key))?;
            Ok(Some(
                rows.into_iter()
                    .map(|row| HistoryEntry {
                        seq: row.seq,
                        turn: row.turn_id,
                        kind: row.kind,
                        entry: row.entry,
                    })
                    .collect(),
            ))
        })
    }

    pub(super) async fn fork(&self, fork: OwnedFork) -> Result<i64, ForkError> {
        self.write_with(true, move |write| {
            let Some(source) = rows::session(&*write, &fork.agent, &fork.key)? else {
                return Err(ForkError::NoSession);
            };
            let history = write
                .scan(&keys::session(keys::HISTORY, &fork.agent, &fork.key))?
                .into_iter()
                .map(|(_, bytes)| Ok((rows::decode::<rows::HistoryMeta>(&bytes)?, bytes)))
                .collect::<Result<Vec<_>, StoreError>>()?;
            let cut = match &fork.through_turn {
                None => source.next_history_seq - 1,
                Some(turn) => history
                    .iter()
                    .filter(|(row, _)| &row.turn_id == turn)
                    .map(|(row, _)| row.seq)
                    .max()
                    .ok_or(ForkError::NoTurn)?,
            };
            if rows::session(&*write, &fork.into_agent, &fork.into_key)?.is_some() {
                return Err(ForkError::Exists);
            }
            rows::put_session(
                write,
                &fork.into_agent,
                &fork.into_key,
                &SessionRow {
                    next_history_seq: cut + 1,
                    created_at: now_ms(),
                    ..SessionRow::default()
                },
            )?;
            let mut copied = 0;
            for (row, bytes) in history.into_iter().filter(|(row, _)| row.seq <= cut) {
                write.put(
                    &keys::numbered(keys::HISTORY, &fork.into_agent, &fork.into_key, row.seq),
                    &bytes,
                )?;
                copied += 1;
            }
            let checkpoints =
                write.scan(&keys::session(keys::CHECKPOINT, &fork.agent, &fork.key))?;
            for (_, bytes) in checkpoints {
                let checkpoint: ForkedCheckpoint = rows::decode(&bytes)?;
                if checkpoint.through_seq <= cut
                    && (!checkpoint.summary.is_empty() || checkpoint.through_seq < cut)
                {
                    write.put(
                        &keys::numbered(
                            keys::CHECKPOINT,
                            &fork.into_agent,
                            &fork.into_key,
                            checkpoint.through_seq,
                        ),
                        &bytes,
                    )?;
                }
            }
            if let Some(notes) = write.get(&keys::session(keys::NOTES, &fork.agent, &fork.key))? {
                write.put(
                    &keys::session(keys::NOTES, &fork.into_agent, &fork.into_key),
                    &notes,
                )?;
            }
            Ok(copied)
        })
        .await
    }

    pub(super) async fn prune(&self, retention: Retention) -> Result<Pruned, StoreError> {
        self.prune_in_steps(retention, PRUNE_SESSIONS_PER_READ, PRUNE_ROWS_PER_WRITE)
            .await
    }

    /// Prunes session by session: a read lists up to `sessions_per_read`
    /// sessions, then writes that read at most `rows_per_write` rows each
    /// prune them, so other writes never wait long behind a prune.
    async fn prune_in_steps(
        &self,
        retention: Retention,
        sessions_per_read: usize,
        rows_per_write: usize,
    ) -> Result<Pruned, StoreError> {
        let now = now_ms();
        let cutoffs: Vec<(u8, i64)> =
            [(keys::INBOX, retention.inbox), (keys::LIVE, retention.live)]
                .into_iter()
                .filter_map(|(table, age)| Some((table, age_cutoff(now, age?))))
                .collect();
        let mut pruned = Pruned::default();
        if cutoffs.is_empty() {
            return Ok(pruned);
        }
        let mut from = vec![keys::SESSION];
        loop {
            let start = from;
            let sessions = self
                .blocking(move |store| {
                    store.read(|read| read.range(&[keys::SESSION], &start, sessions_per_read))
                })
                .await?;
            let Some((last, _)) = sessions.last() else {
                break;
            };
            from = keys::past(last);
            let mut steps: VecDeque<PruneStep> = sessions
                .iter()
                .filter_map(|(session_key, _)| keys::session_of(session_key))
                .flat_map(|(agent, key)| {
                    cutoffs
                        .iter()
                        .map(move |&(table, cutoff)| PruneStep::new(table, &agent, &key, cutoff))
                })
                .collect();
            while !steps.is_empty() {
                let (left, done) = self
                    .write(false, move |write| prune_some(write, steps, rows_per_write))
                    .await?;
                steps = left;
                pruned.inbox += done.inbox;
                pruned.live += done.live;
            }
            if sessions.len() < sessions_per_read {
                break;
            }
        }
        if pruned != Pruned::default() && self.durability == crate::store::Durability::Full {
            self.disk.flush(std::sync::Arc::clone(&self.engine)).await?;
        }
        Ok(pruned)
    }

    pub(super) async fn delete_session(
        &self,
        agent: String,
        key: String,
    ) -> Result<Deleted, StoreError> {
        self.write(true, move |write| {
            let Some(session) = rows::session(&*write, &agent, &key)? else {
                return Ok(Deleted::NotFound);
            };
            if !session.lease_free(now_ms()) {
                return Ok(Deleted::Running);
            }
            for table in SESSION_TABLES {
                rows::delete_all(write, table, &agent, &key)?;
            }
            super::timers::delete_all(write, &agent, &key)?;
            delete_turn_ends(write, &agent, &key)?;
            Ok(Deleted::Deleted)
        })
        .await
    }
}

/// Rows one prune write reads at most.
const PRUNE_ROWS_PER_WRITE: usize = 512;

/// Sessions one prune read lists.
const PRUNE_SESSIONS_PER_READ: usize = 256;

/// One table of one session still to prune, from `from` on.
struct PruneStep {
    table: u8,
    agent: String,
    key: String,
    prefix: Vec<u8>,
    from: Vec<u8>,
    cutoff: i64,
}

impl PruneStep {
    fn new(table: u8, agent: &str, key: &str, cutoff: i64) -> Self {
        let prefix = keys::session(table, agent, key);
        Self {
            table,
            agent: agent.to_owned(),
            key: key.to_owned(),
            from: prefix.clone(),
            prefix,
            cutoff,
        }
    }
}

/// What prune reads of an inbox row. Ids grow with `received_at` and a row
/// is consumed after it arrives, so once a row arrived after the cutoff no
/// later row was consumed before it.
#[derive(Deserialize)]
struct InboxAge {
    event_id: String,
    received_at: i64,
    consumed_at: Option<i64>,
}

/// What prune reads of a live row. Seqs grow with `created_at`.
#[derive(Deserialize)]
struct LiveAge {
    created_at: i64,
}

/// Works through `steps` until `rows_per_write` rows are read; returns the
/// steps left and what it pruned.
fn prune_some(
    write: &mut dyn Write,
    mut steps: VecDeque<PruneStep>,
    rows_per_write: usize,
) -> Result<(VecDeque<PruneStep>, Pruned), StoreError> {
    let mut pruned = Pruned::default();
    let mut budget = rows_per_write;
    while budget > 0 {
        let Some(step) = steps.front_mut() else {
            break;
        };
        let page = write.range(&step.prefix, &step.from, budget)?;
        let finished = prune_page(write, step, &page, &mut pruned)? || page.len() < budget;
        budget = budget.saturating_sub(page.len().max(1));
        match page.last() {
            Some((last, _)) if !finished => step.from = keys::past(last),
            _ => {
                steps.pop_front();
            }
        }
    }
    Ok((steps, pruned))
}

/// Prunes the rows of one page; true when a row too new to prune ends the
/// table, since every row after it is newer.
fn prune_page(
    write: &mut dyn Write,
    step: &PruneStep,
    page: &[(Vec<u8>, Vec<u8>)],
    pruned: &mut Pruned,
) -> Result<bool, StoreError> {
    for (row_key, bytes) in page {
        if step.table == keys::INBOX {
            let row: InboxAge = rows::decode(bytes)?;
            if row.consumed_at.is_some_and(|at| at < step.cutoff) {
                write.delete(row_key)?;
                write.delete(&keys::event_id(&step.agent, &step.key, &row.event_id))?;
                pruned.inbox += 1;
            } else if row.received_at >= step.cutoff {
                return Ok(true);
            }
        } else {
            let row: LiveAge = rows::decode(bytes)?;
            if row.created_at >= step.cutoff {
                return Ok(true);
            }
            write.delete(row_key)?;
            pruned.live += 1;
        }
    }
    Ok(false)
}

fn delete_turn_ends(write: &mut dyn Write, agent: &str, key: &str) -> Result<(), StoreError> {
    for row in rows::scan::<TurnEndRow>(&*write, &[keys::TURN_END])? {
        if row.agent == agent && row.key == key {
            write.delete(&keys::turn_end(row.id))?;
        }
    }
    Ok(())
}

#[cfg(all(test, any(feature = "redb", feature = "sled")))]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::time::Duration;

    use serde_json::json;

    use super::super::rows::{InboxRow, LiveRow};
    use super::*;

    const AGENT: &str = "agent";
    const HOUR: i64 = 3_600_000;

    /// A session whose rows are newer the higher their id: inbox rows
    /// consumed long ago, one that arrived long ago and was consumed just
    /// now, one still pending and one new; live frames from long ago and one
    /// from just now.
    fn seed(write: &mut dyn Write, key: &str, now: i64) -> Result<(), StoreError> {
        rows::put_session(write, AGENT, key, &SessionRow::default())?;
        let old = now - 3 * HOUR;
        let inbox = [
            (old, Some(old)),
            (old + 1, Some(old + 1)),
            (old + 2, Some(now)),
            (old + 3, None),
            (now, Some(now)),
        ];
        for (id, (received_at, consumed_at)) in (0..).zip(inbox) {
            let event_id = format!("e{id}");
            let row = InboxRow {
                id,
                event_id: event_id.clone(),
                kind: "message".to_owned(),
                policy: "queue".to_owned(),
                priority: 0,
                text: String::new(),
                images: Vec::new(),
                meta: None,
                payload_hash: None,
                received_at,
                consumed_at,
                dead_letter: None,
                live_seq: None,
            };
            rows::put(write, &keys::numbered(keys::INBOX, AGENT, key, id), &row)?;
            rows::put(write, &keys::event_id(AGENT, key, &event_id), &id)?;
        }
        for (seq, created_at) in (1..).zip([old, old + 1, old + 2, now]) {
            let row = LiveRow {
                seq,
                event: json!(seq),
                created_at,
            };
            rows::put(write, &keys::numbered(keys::LIVE, AGENT, key, seq), &row)?;
        }
        Ok(())
    }

    /// Pruning a few rows per write and one session per read gives what one
    /// pass over everything would.
    async fn prunes_in_small_steps_across_sessions(store: KvStore) {
        let now = now_ms();
        store
            .write(true, move |write| {
                for key in ["a", "b", "c"] {
                    seed(write, key, now)?;
                }
                rows::put_session(write, AGENT, "empty", &SessionRow::default())
            })
            .await
            .unwrap();
        let retention = Retention {
            inbox: Some(Duration::from_hours(1)),
            live: Some(Duration::from_hours(1)),
        };
        let pruned = store.prune_in_steps(retention, 1, 2).await.unwrap();
        assert_eq!((pruned.inbox, pruned.live), (6, 9));
        store
            .read(|read| {
                for key in ["a", "b", "c"] {
                    let inbox =
                        rows::scan::<InboxRow>(read, &keys::session(keys::INBOX, AGENT, key))?;
                    let ids: Vec<i64> = inbox.iter().map(|row| row.id).collect();
                    assert_eq!(ids, [2, 3, 4], "inbox of {key}");
                    let mut event_ids = Vec::new();
                    for id in 0..5 {
                        let event_id = keys::event_id(AGENT, key, &format!("e{id}"));
                        event_ids.push(read.get(&event_id)?.is_some());
                    }
                    assert_eq!(event_ids, [false, false, true, true, true], "{key}");
                    let live = rows::scan::<LiveRow>(read, &keys::session(keys::LIVE, AGENT, key))?;
                    let seqs: Vec<i64> = live.iter().map(|row| row.seq).collect();
                    assert_eq!(seqs, [4], "live of {key}");
                }
                Ok(())
            })
            .unwrap();
        let again = store.prune_in_steps(retention, 1, 2).await.unwrap();
        assert_eq!(again, Pruned::default());
    }

    #[cfg(feature = "redb")]
    #[tokio::test]
    async fn redb_prunes_in_small_steps_across_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let engine = super::super::redb::Redb::open(dir.path().join("newt.redb")).unwrap();
        prunes_in_small_steps_across_sessions(KvStore::new(engine)).await;
    }

    #[cfg(feature = "sled")]
    #[tokio::test]
    async fn sled_prunes_in_small_steps_across_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let engine = super::super::sled::Sled::open(dir.path().join("newt.sled")).unwrap();
        prunes_in_small_steps_across_sessions(KvStore::new(engine)).await;
    }
}
