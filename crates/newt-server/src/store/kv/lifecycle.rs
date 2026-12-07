//! Turn-end delivery, dead letters, forks, retention and deleting sessions.

use serde_json::Value;

use super::rows::{
    self, CheckpointRow, HistoryRow, InboxRow, LiveRow, SessionRow, TurnEndRow, now_ms,
};
use super::{KvStore, Write, keys};
use crate::sessions::{Lease, TurnEnd};
use crate::store::StoreError;
use crate::store::fork::{Fork, ForkError, HistoryEntry};
use crate::store::retention::{Deleted, Pruned, Retention};

const TURN_END_MAX_BACKOFF_SECONDS: f64 = 300.0;
const TURN_END_LEASE_SECONDS: f64 = 30.0;

/// Every table keyed by session, which deleting a session clears.
const SESSION_TABLES: [u8; 8] = [
    keys::SESSION,
    keys::INBOX,
    keys::PENDING,
    keys::EVENT_ID,
    keys::HISTORY,
    keys::CHECKPOINT,
    keys::JOURNAL,
    keys::LIVE,
];

fn age_cutoff(now: i64, age: std::time::Duration) -> i64 {
    now.saturating_sub(i64::try_from(age.as_millis()).unwrap_or(i64::MAX))
}

impl KvStore {
    pub(super) fn claim_turn_ends(&self, limit: i64) -> Result<Vec<TurnEnd>, StoreError> {
        self.write(true, |write| {
            let now = now_ms();
            let due: Vec<TurnEndRow> =
                rows::scan::<TurnEndRow>(write.as_read(), &[keys::TURN_END])?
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
    }

    pub(super) fn delete_turn_end(&self, id: i64) -> Result<(), StoreError> {
        self.write(true, |write| write.delete(&keys::turn_end(id)))
    }

    pub(super) fn dead_letter(
        &self,
        lease: &Lease,
        inbox_ids: &[i64],
        reason: &str,
        turn_end: Option<&Value>,
    ) -> Result<bool, StoreError> {
        self.write(true, |write| {
            let (agent, key) = (lease.agent.as_str(), lease.key.as_str());
            let now = now_ms();
            let Some(mut session) = rows::session(write.as_read(), agent, key)? else {
                return Ok(false);
            };
            if !session.holds(lease) {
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
                inbox_ids,
                now,
                Some(reason),
            )?;
            rows::put_session(write, agent, key, &session)?;
            if let Some(payload) = turn_end {
                let turn = payload["turn"].as_str().unwrap_or_default().to_owned();
                let payload = rows::turn_end_payload(payload, &consumed);
                rows::queue_turn_end(write, agent, key, &turn, payload, now)?;
            }
            rows::delete_all(write, keys::JOURNAL, agent, key)?;
            Ok(true)
        })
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

    pub(super) fn fork(&self, fork: Fork<'_>) -> Result<i64, ForkError> {
        self.write_with(true, |write| {
            let Some(source) = rows::session(write.as_read(), fork.agent, fork.key)? else {
                return Err(ForkError::NoSession);
            };
            let history = rows::scan::<HistoryRow>(
                write.as_read(),
                &keys::session(keys::HISTORY, fork.agent, fork.key),
            )?;
            let cut = match fork.through_turn {
                None => source.next_history_seq - 1,
                Some(turn) => history
                    .iter()
                    .filter(|row| row.turn_id == turn)
                    .map(|row| row.seq)
                    .max()
                    .ok_or(ForkError::NoTurn)?,
            };
            if rows::session(write.as_read(), fork.into_agent, fork.into_key)?.is_some() {
                return Err(ForkError::Exists);
            }
            rows::put_session(
                write,
                fork.into_agent,
                fork.into_key,
                &SessionRow {
                    next_history_seq: cut + 1,
                    created_at: now_ms(),
                    ..SessionRow::default()
                },
            )?;
            let mut copied = 0;
            for row in history.into_iter().filter(|row| row.seq <= cut) {
                rows::put(
                    write,
                    &keys::numbered(keys::HISTORY, fork.into_agent, fork.into_key, row.seq),
                    &row,
                )?;
                copied += 1;
            }
            let checkpoints = rows::scan::<CheckpointRow>(
                write.as_read(),
                &keys::session(keys::CHECKPOINT, fork.agent, fork.key),
            )?;
            for checkpoint in checkpoints.into_iter().filter(|checkpoint| {
                checkpoint.through_seq <= cut
                    && (!checkpoint.summary.is_empty() || checkpoint.through_seq < cut)
            }) {
                rows::put(
                    write,
                    &keys::numbered(
                        keys::CHECKPOINT,
                        fork.into_agent,
                        fork.into_key,
                        checkpoint.through_seq,
                    ),
                    &checkpoint,
                )?;
            }
            Ok(copied)
        })
    }

    pub(super) fn prune(&self, retention: Retention) -> Result<Pruned, StoreError> {
        self.write(true, |write| {
            let now = now_ms();
            let mut pruned = Pruned::default();
            if let Some(age) = retention.inbox {
                let cutoff = age_cutoff(now, age);
                for (row_key, row) in rows::scan_keyed::<InboxRow>(write.as_read(), &[keys::INBOX])?
                {
                    if row.consumed_at.is_some_and(|at| at < cutoff) {
                        let Some((agent, key)) = keys::session_of(&row_key) else {
                            continue;
                        };
                        write.delete(&row_key)?;
                        write.delete(&keys::event_id(&agent, &key, &row.event_id))?;
                        pruned.inbox += 1;
                    }
                }
            }
            if let Some(age) = retention.live {
                let cutoff = age_cutoff(now, age);
                for (row_key, row) in rows::scan_keyed::<LiveRow>(write.as_read(), &[keys::LIVE])? {
                    if row.created_at < cutoff {
                        write.delete(&row_key)?;
                        pruned.live += 1;
                    }
                }
            }
            Ok(pruned)
        })
    }

    pub(super) fn delete_session(&self, agent: &str, key: &str) -> Result<Deleted, StoreError> {
        self.write(true, |write| {
            let Some(session) = rows::session(write.as_read(), agent, key)? else {
                return Ok(Deleted::NotFound);
            };
            if !session.lease_free(now_ms()) {
                return Ok(Deleted::Running);
            }
            for table in SESSION_TABLES {
                rows::delete_all(write, table, agent, key)?;
            }
            delete_turn_ends(write, agent, key)?;
            Ok(Deleted::Deleted)
        })
    }
}

fn delete_turn_ends(write: &mut dyn Write, agent: &str, key: &str) -> Result<(), StoreError> {
    for row in rows::scan::<TurnEndRow>(write.as_read(), &[keys::TURN_END])? {
        if row.agent == agent && row.key == key {
            write.delete(&keys::turn_end(row.id))?;
        }
    }
    Ok(())
}
