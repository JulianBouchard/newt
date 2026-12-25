//! Timers, and an index of them by when they are due, so a sweep reads only
//! the ones that are.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::rows::{self, SessionRow, now_ms};
use super::sessions::{Outcome, add_event};
use super::{KvStore, Read, Write, keys};
use crate::store::timers::{DueTimer, MAX_TIMERS, SetTimerError, Timer};
use crate::store::{AcceptError, Accepted, LiveDetail, StoreError};

/// Index rows one sweep step reads.
const DUE_PAGE: usize = 256;

/// The timer an index row points at.
#[derive(Serialize, Deserialize)]
struct Entry {
    due_ms: i64,
    agent: String,
    key: String,
    id: String,
}

fn put(write: &mut dyn Write, agent: String, key: String, timer: &Timer) -> Result<(), StoreError> {
    rows::put(write, &keys::timer(&agent, &key, &timer.id), timer)?;
    let index_key = keys::timer_due(timer.due_ms(), &agent, &key, &timer.id);
    let row = Entry {
        due_ms: timer.due_ms(),
        agent,
        key,
        id: timer.id.clone(),
    };
    rows::put(write, &index_key, &row)
}

fn remove(write: &mut dyn Write, agent: &str, key: &str, timer: &Timer) -> Result<(), StoreError> {
    write.delete(&keys::timer(agent, key, &timer.id))?;
    write.delete(&keys::timer_due(timer.due_ms(), agent, key, &timer.id))
}

/// Deletes the session's timers and their index rows.
pub(super) fn delete_all(write: &mut dyn Write, agent: &str, key: &str) -> Result<(), StoreError> {
    let timers = rows::scan::<Timer>(&*write, &keys::session(keys::TIMER, agent, key))?;
    timers
        .iter()
        .try_for_each(|timer| remove(write, agent, key, timer))
}

/// The first due timer of each session, soonest first.
fn due(read: &dyn Read, now: i64, limit: usize) -> Result<Vec<DueTimer>, StoreError> {
    let mut found = Vec::new();
    let mut sessions = HashSet::new();
    let mut from = vec![keys::TIMER_DUE];
    loop {
        let page = read.range(&[keys::TIMER_DUE], &from, DUE_PAGE)?;
        for (index_key, bytes) in &page {
            let row: Entry = rows::decode(bytes)?;
            if row.due_ms > now || found.len() >= limit {
                return Ok(found);
            }
            if sessions.insert((row.agent.clone(), row.key.clone()))
                && let Some(timer) = rows::get(read, &keys::timer(&row.agent, &row.key, &row.id))?
            {
                found.push(DueTimer {
                    agent: row.agent,
                    key: row.key,
                    timer,
                });
            }
            from = keys::past(index_key);
        }
        if page.len() < DUE_PAGE {
            return Ok(found);
        }
    }
}

impl KvStore {
    pub(super) async fn set_timer(
        &self,
        agent: String,
        key: String,
        timer: Timer,
    ) -> Result<(), SetTimerError> {
        self.write_with(true, move |write| {
            let held = rows::scan::<Timer>(&*write, &keys::session(keys::TIMER, &agent, &key))?;
            let timer = match held.iter().find(|held| held.id == timer.id) {
                Some(replaced) => {
                    remove(write, &agent, &key, replaced)?;
                    timer.replacing(replaced)
                }
                None if held.len() >= MAX_TIMERS => return Err(SetTimerError::Full),
                None => timer,
            };
            if rows::session(&*write, &agent, &key)?.is_none() {
                let created = SessionRow {
                    created_at: now_ms(),
                    ..SessionRow::default()
                };
                rows::put_session(write, &agent, &key, &created)?;
            }
            Ok(put(write, agent, key, &timer)?)
        })
        .await
    }

    pub(super) fn timers(&self, agent: &str, key: &str) -> Result<Vec<Timer>, StoreError> {
        let mut timers =
            self.read(|read| rows::scan::<Timer>(read, &keys::session(keys::TIMER, agent, key)))?;
        timers.sort_by(|a, b| (a.due_ms(), &a.id).cmp(&(b.due_ms(), &b.id)));
        Ok(timers)
    }

    pub(super) async fn delete_timer(
        &self,
        agent: String,
        key: String,
        id: String,
    ) -> Result<bool, StoreError> {
        self.write(true, move |write| {
            let Some(timer) = rows::get::<Timer>(&*write, &keys::timer(&agent, &key, &id))? else {
                return Ok(false);
            };
            remove(write, &agent, &key, &timer)?;
            Ok(true)
        })
        .await
    }

    pub(super) fn due_timers(&self, limit: i64) -> Result<Vec<DueTimer>, StoreError> {
        let limit = usize::try_from(limit).unwrap_or(0);
        self.read(|read| due(read, now_ms(), limit))
    }

    pub(super) async fn fire_timer(
        &self,
        due: DueTimer,
        detail: LiveDetail,
    ) -> Result<Option<Accepted>, AcceptError> {
        let new = self.new_event(&due.agent, due.timer.event(), detail);
        let (agent, key) = (due.agent.clone(), due.key.clone());
        let (new, outcome) = self
            .write(true, move |write| {
                let held = keys::timer(&due.agent, &due.key, &due.timer.id);
                if rows::get::<Timer>(&*write, &held)?.is_none_or(|held| held != due.timer) {
                    return Ok((new, None));
                }
                let outcome = add_event(write, &due.agent, &due.key, &new)?;
                if !matches!(outcome, Outcome::Full) {
                    remove(write, &due.agent, &due.key, &due.timer)?;
                    if let Some(next) = due.timer.after(OffsetDateTime::now_utc()) {
                        put(write, due.agent, due.key, &next)?;
                    }
                }
                Ok((new, Some(outcome)))
            })
            .await?;
        outcome
            .map(|outcome| self.accepted(&agent, &key, &new, outcome))
            .transpose()
    }
}
