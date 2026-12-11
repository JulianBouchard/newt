//! The live feed: frames a client can follow and resume.

use serde_json::Value;

use super::rows::{self, LiveRow, now_ms};
use super::{KvStore, keys};
use crate::store::{LiveEvent, Notified, StoreError, live_payload};

impl KvStore {
    pub(super) async fn append_live(
        &self,
        agent: String,
        key: String,
        events: Vec<Value>,
        notify_remote: bool,
    ) -> Result<Option<i64>, StoreError> {
        if events.is_empty() {
            return Ok(None);
        }
        let last = self
            .write(false, {
                let (agent, key) = (agent.clone(), key.clone());
                move |write| {
                    let mut session = rows::session(&*write, &agent, &key)?
                        .ok_or_else(|| StoreError::new("no such session"))?;
                    let now = now_ms();
                    for event in events {
                        session.next_live_seq += 1;
                        rows::put(
                            write,
                            &keys::numbered(keys::LIVE, &agent, &key, session.next_live_seq),
                            &LiveRow {
                                seq: session.next_live_seq,
                                event,
                                created_at: now,
                            },
                        )?;
                    }
                    rows::put_session(write, &agent, &key, &session)?;
                    Ok(session.next_live_seq)
                }
            })
            .await?;
        if notify_remote {
            self.publish(Notified::Live(live_payload(&agent, &key, last)));
        }
        Ok(Some(last))
    }

    pub(super) fn live_since(
        &self,
        agent: &str,
        key: &str,
        cursor: i64,
        limit: i64,
    ) -> Result<Vec<LiveEvent>, StoreError> {
        self.read(|read| {
            let rows = rows::range::<LiveRow>(
                read,
                &keys::session(keys::LIVE, agent, key),
                &keys::numbered(keys::LIVE, agent, key, cursor.saturating_add(1)),
                usize::try_from(limit).unwrap_or(0),
            )?;
            Ok(rows
                .into_iter()
                .map(|row| LiveEvent {
                    seq: row.seq,
                    event: row.event,
                })
                .collect())
        })
    }

    pub(super) fn live_gap(
        &self,
        agent: &str,
        key: &str,
        cursor: i64,
    ) -> Result<Option<(i64, i64)>, StoreError> {
        if cursor <= 0 {
            return Ok(None);
        }
        self.read(|read| {
            let prefix = keys::session(keys::LIVE, agent, key);
            let oldest = rows::range::<LiveRow>(read, &prefix, &prefix, 1)?
                .first()
                .map(|row| row.seq);
            let Some(last) = rows::session(read, agent, key)?
                .map(|session| session.next_live_seq)
                .filter(|last| *last > cursor)
            else {
                return Ok(None);
            };
            let first_kept = oldest.unwrap_or(last + 1);
            Ok((first_kept > cursor + 1).then_some((cursor + 1, first_kept - 1)))
        })
    }

    pub(super) fn received_seq(
        &self,
        agent: &str,
        key: &str,
        event_id: &str,
    ) -> Result<Option<i64>, StoreError> {
        self.read(|read| {
            let Some(id) = rows::get::<i64>(read, &keys::event_id(agent, key, event_id))? else {
                return Ok(None);
            };
            let Some(seq) = rows::inbox_row(read, agent, key, id)?.and_then(|row| row.live_seq)
            else {
                return Ok(None);
            };
            let frame = read.get(&keys::numbered(keys::LIVE, agent, key, seq))?;
            Ok(frame.map(|_| seq))
        })
    }
}
