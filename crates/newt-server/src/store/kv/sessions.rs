//! Accepting events, leases, backoff and cancel requests.

use std::time::Duration;

use newt_core::prompt::Lane;
use serde_json::{Map, Value, json};

use super::rows::{self, InboxRow, SessionRow, after_seconds, now_ms};
use super::{KvStore, Write, keys};
use crate::sessions::Lease;
use crate::store::cancel::CancelRequest;
use crate::store::{
    AcceptError, Accepted, InboundEvent, LiveDetail, Notified, SessionStatus, StoreError,
    live_payload, live_topic,
};

use crate::store::MAX_BACKOFF_SECONDS;

/// The `received` frame an accepted event adds to the live feed.
fn received_frame(event: &InboundEvent, inbox_id: i64, detail: LiveDetail) -> Value {
    let mut frame = Map::new();
    frame.insert("type".to_owned(), json!("received"));
    frame.insert("event_id".to_owned(), json!(event.id));
    frame.insert("inbox_id".to_owned(), json!(inbox_id));
    if detail.meta
        && let Some(meta) = event.meta.as_ref().filter(|meta| !meta.is_null())
    {
        frame.insert("meta".to_owned(), meta.clone());
    }
    if detail.text {
        frame.insert("text".to_owned(), json!(event.text));
    }
    Value::Object(frame)
}

pub(super) enum Outcome {
    Added { inbox_id: i64, live_seq: i64 },
    Existing { inbox_id: i64, hash: Option<String> },
    Full,
}

pub(super) struct NewEvent {
    pub(super) event: InboundEvent,
    pub(super) hash: String,
    pub(super) detail: LiveDetail,
    pub(super) max_pending: i64,
}

/// Adds the event to the session's inbox in `write`, creating the session.
pub(super) fn add_event(
    write: &mut dyn Write,
    agent: &str,
    key: &str,
    new: &NewEvent,
) -> Result<Outcome, StoreError> {
    let event = &new.event;
    let now = now_ms();
    let existing = rows::get::<i64>(&*write, &keys::event_id(agent, key, &event.id))?;
    let session = rows::session(&*write, agent, key)?;
    let created = session.is_none();
    let mut row = session.unwrap_or_else(|| SessionRow {
        next_live_seq: 1,
        created_at: now,
        ..SessionRow::default()
    });
    if let Some(inbox_id) = existing {
        if created {
            rows::put_session(write, agent, key, &row)?;
        }
        let stored = rows::inbox_row(&*write, agent, key, inbox_id)?;
        return Ok(Outcome::Existing {
            inbox_id,
            hash: stored.and_then(|stored| stored.payload_hash),
        });
    }
    if row.pending >= new.max_pending {
        if created {
            rows::put_session(write, agent, key, &row)?;
        }
        return Ok(Outcome::Full);
    }
    if !created {
        row.next_live_seq += 1;
    }
    let live_seq = row.next_live_seq;
    let inbox_id = rows::next_id(write, keys::INBOX_IDS)?;
    rows::add_inbox(
        write,
        agent,
        key,
        &InboxRow {
            id: inbox_id,
            event_id: event.id.clone(),
            kind: event.kind.as_str().to_owned(),
            policy: event.policy.as_str().to_owned(),
            priority: event.priority.rank(),
            text: event.text.clone(),
            images: event.images.clone(),
            meta: event.meta.clone().filter(|meta| !meta.is_null()),
            payload_hash: Some(new.hash.clone()),
            received_at: now,
            consumed_at: None,
            dead_letter: None,
            live_seq: Some(live_seq),
        },
    )?;
    rows::put(write, &keys::event_id(agent, key, &event.id), &inbox_id)?;
    row.pending += 1;
    rows::put_session(write, agent, key, &row)?;
    rows::put(
        write,
        &keys::numbered(keys::LIVE, agent, key, live_seq),
        &rows::LiveRow {
            seq: live_seq,
            event: received_frame(event, inbox_id, new.detail),
            created_at: now,
        },
    )?;
    Ok(Outcome::Added { inbox_id, live_seq })
}

impl KvStore {
    pub(super) fn status(
        &self,
        agent: &str,
        key: &str,
    ) -> Result<Option<SessionStatus>, StoreError> {
        self.read(|read| {
            let Some(session) = rows::session(read, agent, key)? else {
                return Ok(None);
            };
            let history = read.count(&keys::session(keys::HISTORY, agent, key))?;
            Ok(Some(SessionStatus {
                lease_owner: session.lease_owner,
                lease_epoch: session.lease_epoch,
                pending_events: session.pending,
                history_entries: i64::try_from(history).unwrap_or(i64::MAX),
                live_seq: session.next_live_seq,
            }))
        })
    }

    pub(super) fn new_event(
        &self,
        agent: &str,
        event: InboundEvent,
        detail: LiveDetail,
    ) -> NewEvent {
        NewEvent {
            hash: event.content_hash(),
            max_pending: self.max_pending.cap(agent),
            event,
            detail,
        }
    }

    pub(super) async fn accept(
        &self,
        agent: String,
        key: String,
        event: InboundEvent,
        detail: LiveDetail,
    ) -> Result<Accepted, AcceptError> {
        let new = self.new_event(&agent, event, detail);
        let (new, outcome) = self
            .write(true, {
                let (agent, key) = (agent.clone(), key.clone());
                move |write| {
                    let outcome = add_event(write, &agent, &key, &new)?;
                    Ok((new, outcome))
                }
            })
            .await?;
        self.accepted(&agent, &key, &new, outcome)
    }

    /// Tells listeners of an event that was added, and the caller what came
    /// of it.
    pub(super) fn accepted(
        &self,
        agent: &str,
        key: &str,
        new: &NewEvent,
        outcome: Outcome,
    ) -> Result<Accepted, AcceptError> {
        match outcome {
            Outcome::Added { inbox_id, live_seq } => {
                self.publish(Notified::Inbox(live_topic(agent, key)));
                self.publish(Notified::Live(live_payload(agent, key, live_seq)));
                Ok(Accepted {
                    inbox_id,
                    duplicate: false,
                    pool_wait_ms: 0,
                })
            }
            Outcome::Existing {
                inbox_id,
                hash: stored,
            } => {
                if stored.is_some_and(|stored| stored != new.hash) {
                    return Err(AcceptError::Conflict);
                }
                Ok(Accepted {
                    inbox_id,
                    duplicate: true,
                    pool_wait_ms: 0,
                })
            }
            Outcome::Full => Err(AcceptError::Full {
                max_pending: new.max_pending,
            }),
        }
    }

    pub(super) async fn request_cancel(
        &self,
        agent: String,
        key: String,
        turn: Option<String>,
    ) -> Result<CancelRequest, StoreError> {
        let topic = live_topic(&agent, &key);
        let request = self
            .write(true, move |write| {
                let now = now_ms();
                let Some(mut session) = rows::session(&*write, &agent, &key)? else {
                    return Ok(CancelRequest::SessionNotFound);
                };
                if !session.lease_live(now) {
                    return Ok(CancelRequest::NotRunning);
                }
                let running = rows::journal(&*write, &agent, &key)?
                    .into_iter()
                    .filter(|row| row.kind == "start")
                    .max_by_key(|row| row.created_at)
                    .map(|row| row.turn_id);
                let Some(running) =
                    running.filter(|running| turn.as_ref().is_none_or(|turn| turn == running))
                else {
                    return Ok(CancelRequest::NotRunning);
                };
                if session.cancel_turn.as_deref() != Some(running.as_str()) {
                    session.cancel_requested_at = Some(now);
                }
                session.cancel_turn = Some(running.clone());
                rows::put_session(write, &agent, &key, &session)?;
                Ok(CancelRequest::Requested(running))
            })
            .await?;
        if matches!(request, CancelRequest::Requested(_)) {
            self.publish(Notified::Cancel(topic));
        }
        Ok(request)
    }

    pub(super) fn requested_cancel(
        &self,
        owner: &str,
        agent: &str,
        key: &str,
    ) -> Result<Option<String>, StoreError> {
        self.read(|read| {
            Ok(rows::session(read, agent, key)?
                .filter(|session| session.lease_owner.as_deref() == Some(owner))
                .and_then(|session| session.cancel_turn))
        })
    }

    pub(super) async fn claim(
        &self,
        agent: String,
        key: String,
        owner: String,
        ttl: Duration,
    ) -> Result<Option<Lease>, StoreError> {
        self.write(true, move |write| {
            let now = now_ms();
            let Some(mut session) = rows::session(&*write, &agent, &key)? else {
                return Ok(None);
            };
            if !session.lease_free(now) || session.backing_off(now) {
                return Ok(None);
            }
            let taken_over = session.lease_owner.is_some();
            session.lease_owner = Some(owner.clone());
            session.lease_epoch += 1;
            session.lease_expires_at = Some(after_seconds(now, ttl.as_secs_f64()));
            session.failed_attempts += i32::from(taken_over);
            rows::put_session(write, &agent, &key, &session)?;
            Ok(Some(Lease {
                agent,
                key,
                owner,
                epoch: session.lease_epoch,
                failed_attempts: session.failed_attempts,
                taken_over,
            }))
        })
        .await
    }

    pub(super) fn pending_lane(&self, agent: &str, key: &str) -> Result<Lane, StoreError> {
        self.read(|read| {
            let mut pending = rows::pending(read, agent, key)?.into_iter().peekable();
            if pending.peek().is_none() {
                return Ok(Lane::Interactive);
            }
            Ok(if pending.any(|row| row.priority == 0) {
                Lane::Interactive
            } else {
                Lane::Background
            })
        })
    }

    /// Changes the session while `lease` holds it; `None` when it does not.
    async fn update_held<T: Send + 'static>(
        &self,
        lease: Lease,
        change: impl FnOnce(&mut SessionRow, i64) -> T + Send + 'static,
    ) -> Result<Option<T>, StoreError> {
        self.write(true, move |write| {
            let Some(mut session) = rows::session(&*write, &lease.agent, &lease.key)? else {
                return Ok(None);
            };
            if !session.holds(&lease) {
                return Ok(None);
            }
            let out = change(&mut session, now_ms());
            rows::put_session(write, &lease.agent, &lease.key, &session)?;
            Ok(Some(out))
        })
        .await
    }

    pub(super) async fn release(&self, lease: Lease) -> Result<(), StoreError> {
        self.update_held(lease, |session, _| session.release())
            .await?;
        Ok(())
    }

    pub(super) fn failed_attempts(&self, lease: &Lease) -> Result<i32, StoreError> {
        self.read(|read| {
            Ok(rows::session(read, &lease.agent, &lease.key)?
                .filter(|session| session.holds(lease))
                .map_or(0, |session| session.failed_attempts))
        })
    }

    pub(super) async fn release_for(
        &self,
        lease: Lease,
        pause: Duration,
    ) -> Result<(), StoreError> {
        self.update_held(lease, move |session, now| {
            session.release();
            session.retry_after = Some(after_seconds(now, pause.as_secs_f64()));
        })
        .await?;
        Ok(())
    }

    pub(super) async fn release_with_backoff(
        &self,
        lease: Lease,
        base_seconds: f64,
    ) -> Result<i32, StoreError> {
        let attempts = self
            .update_held(lease, move |session, now| {
                let backoff =
                    (base_seconds * 2_f64.powi(session.failed_attempts)).min(MAX_BACKOFF_SECONDS);
                session.release();
                session.failed_attempts += 1;
                session.retry_after = Some(after_seconds(now, backoff));
                session.failed_attempts
            })
            .await?;
        Ok(attempts.unwrap_or(0))
    }

    pub(super) async fn heartbeat(
        &self,
        owner: String,
        ttl: Duration,
        running: Vec<(String, String)>,
    ) -> Result<Vec<(String, String, String)>, StoreError> {
        self.write(true, move |write| {
            let expires = after_seconds(now_ms(), ttl.as_secs_f64());
            let mut cancelled = Vec::new();
            for (agent, key) in running {
                let Some(mut session) = rows::session(&*write, &agent, &key)? else {
                    continue;
                };
                if session.lease_owner.as_deref() != Some(owner.as_str()) {
                    continue;
                }
                session.lease_expires_at = Some(expires);
                rows::put_session(write, &agent, &key, &session)?;
                if let Some(turn) = session.cancel_turn {
                    cancelled.push((agent, key, turn));
                }
            }
            Ok(cancelled)
        })
        .await
    }

    pub(super) fn sessions_needing_work(
        &self,
        limit: i64,
    ) -> Result<Vec<(String, String)>, StoreError> {
        self.read(|read| {
            let now = now_ms();
            let mut waiting = Vec::new();
            for (session_key, session) in rows::scan_keyed::<SessionRow>(read, &[keys::SESSION])? {
                if session.pending == 0 || !session.lease_free(now) || session.backing_off(now) {
                    continue;
                }
                let Some((agent, key)) = keys::session_of(&session_key) else {
                    continue;
                };
                if let Some(oldest) = rows::oldest_pending(read, &agent, &key)? {
                    waiting.push((oldest, agent, key));
                }
            }
            waiting.sort_unstable();
            Ok(waiting
                .into_iter()
                .take(usize::try_from(limit).unwrap_or(0))
                .map(|(_, agent, key)| (agent, key))
                .collect())
        })
    }
}
