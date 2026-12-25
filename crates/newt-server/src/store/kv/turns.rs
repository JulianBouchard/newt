//! A turn from start to commit: reading its work, the journal, the commit,
//! history and checkpoints.

use std::time::Duration;

use newt_core::checkpoint::Checkpoint;
use newt_core::journal::JournalEntry;
use newt_core::message::Message;
use serde_json::{Value, json};

use super::rows::{
    self, CheckpointRow, InboxRow, JournalRow, NewHistoryRow, after_seconds, now_ms,
};
use super::{KvStore, Read, Write, keys};
use crate::sessions::{CommitError, Lease, PendingEvent, TurnCommit};
use crate::store::StoreError;
use crate::store::checkpoints::{CompactionState, LiveRow};
use crate::store::journal::{entry_kind, open_turn_from};
use crate::store::turn_start::{Begun, NextTurn};

use crate::store::{MAX_COMPACTION_BACKOFF_SECONDS, estimate_tokens};

fn pending_event(row: &InboxRow) -> PendingEvent {
    PendingEvent {
        inbox_id: row.id,
        event_id: row.event_id.clone(),
        interactive: row.priority == 0,
        steer: row.policy == "steer",
        text: row.text.clone(),
        images: row.images.clone(),
        meta: row.meta.clone(),
    }
}

/// The session's latest checkpoint.
fn latest_checkpoint(
    read: &dyn Read,
    agent: &str,
    key: &str,
) -> Result<Option<CheckpointRow>, StoreError> {
    rows::last(read, &keys::session(keys::CHECKPOINT, agent, key))
}

/// The conversation since the latest checkpoint, starting with its summary.
pub(super) fn history(read: &dyn Read, agent: &str, key: &str) -> Result<Vec<Message>, StoreError> {
    let latest = latest_checkpoint(read, agent, key)?;
    let through = latest
        .as_ref()
        .map_or(-1, |checkpoint| checkpoint.through_seq);
    let mut history = Vec::new();
    if let Some(summary) = latest
        .map(|checkpoint| checkpoint.summary)
        .filter(|summary| !summary.is_empty())
    {
        history.push(Message::user_text(summary));
    }
    history.extend(rows::messages_after(read, agent, key, through)?);
    Ok(history)
}

/// Every message since the latest reset, whose checkpoint has no summary.
pub(super) fn conversation(
    read: &dyn Read,
    agent: &str,
    key: &str,
) -> Result<Vec<Message>, StoreError> {
    let checkpoints: Vec<CheckpointRow> =
        rows::scan(read, &keys::session(keys::CHECKPOINT, agent, key))?;
    let reset = checkpoints
        .iter()
        .rfind(|checkpoint| checkpoint.summary.is_empty())
        .map_or(-1, |checkpoint| checkpoint.through_seq);
    rows::messages_after(read, agent, key, reset)
}

/// Appends messages to history from `seq`; returns the seq after the last.
fn append_history(
    write: &mut dyn Write,
    lease: &Lease,
    turn_id: &str,
    seq: i64,
    messages: &[Message],
    now: i64,
) -> Result<i64, StoreError> {
    let mut seq = seq;
    for message in messages {
        let text = serde_json::to_string(message).map_err(StoreError::new)?;
        let tokens = i32::try_from(estimate_tokens(&text)).unwrap_or(i32::MAX);
        rows::put(
            write,
            &keys::numbered(keys::HISTORY, &lease.agent, &lease.key, seq),
            &NewHistoryRow {
                seq,
                turn_id,
                kind: "message",
                entry: message,
                tokens,
                created_at: now,
            },
        )?;
        seq += 1;
    }
    Ok(seq)
}

/// What a session's next turn starts from.
#[derive(Default)]
struct Waiting {
    journal: Vec<JournalRow>,
    /// Unconsumed events, and those an unfinished turn already took.
    inbox: Vec<InboxRow>,
    state: Option<Value>,
    /// The lease holds and nothing waits, so the session can be released.
    idle: bool,
}

impl Waiting {
    fn read(read: &dyn Read, lease: &Lease) -> Result<Self, StoreError> {
        let (agent, key) = (lease.agent.as_str(), lease.key.as_str());
        let Some(session) = rows::session(read, agent, key)? else {
            return Ok(Self::default());
        };
        let journal = rows::journal(read, agent, key)?;
        if session.holds(lease) && session.pending == 0 && journal.is_empty() {
            return Ok(Self {
                idle: true,
                ..Self::default()
            });
        }
        let mut inbox = rows::pending(read, agent, key)?;
        for row in journal.iter().filter(|row| row.kind == "start") {
            let ids: Vec<i64> = serde_json::from_value(row.payload["inbox_ids"].clone())
                .map_err(StoreError::new)?;
            for id in ids {
                if !inbox.iter().any(|pending| pending.id == id) {
                    inbox.extend(rows::inbox_row(read, agent, key, id)?);
                }
            }
        }
        inbox.sort_by_key(|row| row.id);
        Ok(Self {
            journal,
            inbox,
            state: session.provider_state,
            idle: false,
        })
    }
}

impl KvStore {
    /// Reads the next turn's work from a snapshot. Only a session that looks
    /// idle goes through the writer, which looks again and releases it.
    pub(super) async fn next_turn_or_release(&self, lease: Lease) -> Result<NextTurn, StoreError> {
        let held = lease.clone();
        let mut waiting = self
            .blocking(move |store| store.read(|read| Waiting::read(read, &held)))
            .await?;
        if waiting.idle {
            waiting = self
                .write(true, move |write| {
                    let waiting = Waiting::read(&*write, &lease)?;
                    if waiting.idle
                        && let Some(mut session) = rows::session(&*write, &lease.agent, &lease.key)?
                    {
                        session.release();
                        rows::put_session(write, &lease.agent, &lease.key, &session)?;
                    }
                    Ok::<_, StoreError>(waiting)
                })
                .await?;
            if waiting.idle {
                return Ok(NextTurn::Idle { released: true });
            }
        }
        let Waiting {
            journal,
            inbox,
            state,
            ..
        } = waiting;
        let journal = journal
            .into_iter()
            .map(|row| (row.turn_id, row.seq, row.kind, row.payload))
            .collect();
        if let Some(open) = open_turn_from(journal)? {
            let events = inbox
                .iter()
                .filter(|row| open.inbox_ids.contains(&row.id))
                .map(pending_event)
                .collect();
            return Ok(NextTurn::Resume {
                open,
                events,
                state,
            });
        }
        let events: Vec<PendingEvent> = inbox
            .iter()
            .filter(|row| row.consumed_at.is_none())
            .map(pending_event)
            .collect();
        if events.is_empty() {
            return Ok(NextTurn::Idle { released: false });
        }
        Ok(NextTurn::Fresh { events, state })
    }

    pub(super) async fn begin_turn(
        &self,
        lease: Lease,
        turn_id: String,
        inbox_ids: Vec<i64>,
        fresh: bool,
    ) -> Result<Option<Begun>, StoreError> {
        let (agent, key) = (lease.agent.clone(), lease.key.clone());
        if fresh {
            let (row_key, row) = encode_journal_row(
                &lease,
                &JournalRow {
                    turn_id,
                    seq: 0,
                    kind: "start".to_owned(),
                    payload: json!({ "inbox_ids": inbox_ids }),
                    created_at: now_ms(),
                },
            )?;
            let started = self
                .write(true, move |write| {
                    let holds = rows::session(&*write, &lease.agent, &lease.key)?
                        .is_some_and(|session| session.holds(&lease));
                    if holds {
                        put_journal_row(write, &row_key, &row)?;
                    }
                    Ok(holds)
                })
                .await?;
            if !started {
                return Ok(None);
            }
        }
        self.blocking(move |store| store.read(|read| history(read, &agent, &key)))
            .await
            .map(|history| Some((history, 0)))
    }

    pub(super) async fn append_journal(
        &self,
        lease: Lease,
        turn_id: String,
        first_seq: i32,
        entries: Vec<JournalEntry>,
        durable: bool,
    ) -> Result<bool, StoreError> {
        let now = now_ms();
        let rows = (first_seq..)
            .zip(entries)
            .map(|(seq, entry)| {
                encode_journal_row(
                    &lease,
                    &JournalRow {
                        turn_id: turn_id.clone(),
                        seq,
                        kind: entry_kind(&entry).to_owned(),
                        payload: serde_json::to_value(entry).map_err(StoreError::new)?,
                        created_at: now,
                    },
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.write(durable, move |write| {
            let holds = rows::session(&*write, &lease.agent, &lease.key)?
                .is_some_and(|session| session.holds(&lease));
            if holds {
                for (key, row) in &rows {
                    put_journal_row(write, key, row)?;
                }
            }
            Ok(holds)
        })
        .await
    }

    pub(super) fn pending_events(&self, lease: &Lease) -> Result<Vec<PendingEvent>, StoreError> {
        self.read(|read| {
            Ok(rows::pending(read, &lease.agent, &lease.key)?
                .iter()
                .map(pending_event)
                .collect())
        })
    }

    pub(super) async fn commit_turn(
        &self,
        lease: Lease,
        turn: TurnCommit,
        ttl: Duration,
    ) -> Result<(), CommitError> {
        self.write_with(true, move |write| {
            let (agent, key) = (lease.agent.as_str(), lease.key.as_str());
            let now = now_ms();
            let Some(mut session) = rows::session(&*write, agent, key)? else {
                return Err(CommitError::Fenced);
            };
            if !session.holds(&lease) {
                return Err(CommitError::Fenced);
            }
            let first_seq = session.next_history_seq;
            session.next_history_seq =
                append_history(write, &lease, &turn.turn_id, first_seq, &turn.messages, now)?;
            if turn.reset && !turn.messages.is_empty() {
                rows::put(
                    write,
                    &keys::numbered(keys::CHECKPOINT, agent, key, first_seq - 1),
                    &CheckpointRow {
                        through_seq: first_seq - 1,
                        snapshot: json!({}),
                        summary: String::new(),
                        created_at: now,
                    },
                )?;
            }
            session.failed_attempts = 0;
            session.retry_after = None;
            session.lease_expires_at = Some(after_seconds(now, ttl.as_secs_f64()));
            if turn.provider_state.is_some() {
                session.provider_state.clone_from(&turn.provider_state);
            }
            session.cancel_turn = None;
            session.cancel_requested_at = None;
            let consumed =
                rows::consume(write, agent, key, &mut session, &turn.consumed, now, None)?;
            rows::put_session(write, agent, key, &session)?;
            rows::delete_prefix(write, &keys::journal_turn(agent, key, &turn.turn_id))?;
            if let Some(payload) = &turn.turn_end {
                let payload = rows::turn_end_payload(payload, &consumed);
                rows::queue_turn_end(write, agent, key, &turn.turn_id, payload, now)?;
            }
            Ok(())
        })
        .await
    }

    pub(super) fn compaction_state(&self, lease: &Lease) -> Result<CompactionState, StoreError> {
        self.read(|read| {
            let (agent, key) = (lease.agent.as_str(), lease.key.as_str());
            let session = rows::session(read, agent, key)?
                .ok_or_else(|| StoreError::new("no such session"))?;
            let latest = latest_checkpoint(read, agent, key)?;
            let through = latest
                .as_ref()
                .map_or(-1, |checkpoint| checkpoint.through_seq);
            let rows = rows::history_after(read, agent, key, through)?
                .into_iter()
                .filter(|row| row.kind == "message")
                .map(|row| LiveRow {
                    seq: row.seq,
                    turn_id: row.turn_id,
                    tokens: i64::from(row.tokens),
                })
                .collect();
            let (checkpoint_tokens, open_commitments) = latest.map_or((0, Vec::new()), |latest| {
                let tokens = i64::try_from(estimate_tokens(&latest.summary)).unwrap_or(i64::MAX);
                let commitments = serde_json::from_value::<Checkpoint>(latest.snapshot)
                    .map(|checkpoint| checkpoint.commitments)
                    .unwrap_or_default();
                (tokens, commitments)
            });
            Ok(CompactionState {
                rows,
                checkpoint_tokens,
                open_commitments,
                due: session
                    .compaction_retry_after
                    .is_none_or(|at| at <= now_ms()),
            })
        })
    }

    pub(super) async fn commit_compaction(
        &self,
        lease: Lease,
        turn_id: String,
        flushed: Vec<Message>,
        through_seq: i64,
        checkpoint: Checkpoint,
    ) -> Result<(), CommitError> {
        self.write_with(true, move |write| {
            let (agent, key) = (lease.agent.as_str(), lease.key.as_str());
            let now = now_ms();
            let Some(mut session) = rows::session(&*write, agent, key)? else {
                return Err(CommitError::Fenced);
            };
            if !session.holds(&lease) {
                return Err(CommitError::Fenced);
            }
            session.next_history_seq = append_history(
                write,
                &lease,
                &turn_id,
                session.next_history_seq,
                &flushed,
                now,
            )?;
            let checkpoint_key = keys::numbered(keys::CHECKPOINT, agent, key, through_seq);
            if write.get(&checkpoint_key)?.is_some() {
                return Err(StoreError::new("a checkpoint through that seq already exists").into());
            }
            rows::put(
                write,
                &checkpoint_key,
                &CheckpointRow {
                    through_seq,
                    snapshot: serde_json::to_value(&checkpoint).map_err(StoreError::new)?,
                    summary: checkpoint.render(),
                    created_at: now,
                },
            )?;
            session.compaction_failures = 0;
            session.compaction_retry_after = None;
            rows::put_session(write, agent, key, &session)?;
            Ok(())
        })
        .await
    }

    pub(super) async fn record_compaction_failure(
        &self,
        lease: Lease,
        base_seconds: f64,
    ) -> Result<i32, StoreError> {
        self.write(true, move |write| {
            let (agent, key) = (lease.agent.as_str(), lease.key.as_str());
            let mut session = rows::session(&*write, agent, key)?
                .ok_or_else(|| StoreError::new("no such session"))?;
            let backoff = (base_seconds * 2_f64.powi(session.compaction_failures))
                .min(MAX_COMPACTION_BACKOFF_SECONDS);
            session.compaction_failures += 1;
            session.compaction_retry_after = Some(after_seconds(now_ms(), backoff));
            rows::put_session(write, agent, key, &session)?;
            Ok(session.compaction_failures)
        })
        .await
    }
}

/// A journal row's key and bytes, made before the write is queued so the
/// writer thread does not spend its time on them.
fn encode_journal_row(lease: &Lease, row: &JournalRow) -> Result<(Vec<u8>, Vec<u8>), StoreError> {
    let key = keys::journal(&lease.agent, &lease.key, &row.turn_id, row.seq);
    Ok((key, rows::encode(row)?))
}

/// Writes a journal row; a row already at that turn and seq is an error, as
/// the Postgres primary key makes it.
fn put_journal_row(write: &mut dyn Write, key: &[u8], row: &[u8]) -> Result<(), StoreError> {
    if write.get(key)?.is_some() {
        return Err(StoreError::new(
            "a journal row at that turn and seq already exists",
        ));
    }
    write.put(key, row)
}
