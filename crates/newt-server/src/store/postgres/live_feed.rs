use std::collections::HashMap;

use super::gather::Statement;
use super::{LIVE_CHANNEL, PgStore};
use crate::store::{LiveEvent, StoreError, live_payload};

use serde_json::Value;
use sqlx::types::Json;
use sqlx::{PgPool, Row as _};

/// Sessions are locked in key order, as every statement that locks several
/// does, so two of them never wait for each other. A session appended to
/// twice gets the frames in the order they were asked for.
const APPEND: &str = "with relaxed as (select set_config('synchronous_commit', 'off', true)), \
     frames as ( \
       select asked.agent, asked.key, asked.batch, frame.event, \
         row_number() over (partition by asked.agent, asked.key order by frame.ordinality) as nth \
       from unnest($1::text[], $2::text[]) with ordinality as asked(agent, key, batch) \
       join unnest($3::int8[], $4::jsonb[]) with ordinality as frame(batch, event, ordinality) \
         on frame.batch = asked.batch), \
     counted as (select agent, key, count(*) as frames from frames group by agent, key), \
     held as materialized ( \
       select s.agent, s.key, counted.frames from counted \
       join sessions s on s.agent = counted.agent and s.key = counted.key \
       order by s.agent, s.key for no key update of s), \
     bumped as ( \
       update sessions s set next_live_seq = s.next_live_seq + held.frames \
       from held where s.agent = held.agent and s.key = held.key \
       returning s.agent, s.key, s.next_live_seq - held.frames as before), \
     numbered as ( \
       select frames.*, bumped.before + frames.nth as seq \
       from frames join bumped on bumped.agent = frames.agent and bumped.key = frames.key), \
     added as ( \
       insert into live_events (agent, key, seq, event) \
       select agent, key, seq, event from numbered), \
     newest as (select agent, key, batch, max(seq) as seq from numbered group by agent, key, batch) \
     select newest.batch, newest.seq, \
       case when ($5::bool[])[newest.batch::int4] \
         then pg_notify($6, newest.agent || '/' || newest.key || '/' || newest.seq) end \
     from newest, relaxed";

/// Frames for one session's live feed.
#[derive(Debug)]
pub(super) struct Frames {
    agent: String,
    key: String,
    events: Vec<Value>,
    /// Whether to tell other instances.
    notify: bool,
}

/// Appends frames to live feeds; the sequence number of each one's last
/// frame, or `None` when there is no such session.
pub(super) struct AppendFrames {
    pub(super) pool: PgPool,
}

impl Statement for AppendFrames {
    type Work = Frames;
    type Answer = Option<i64>;

    async fn run(&self, asked: &[Frames]) -> Result<Vec<Option<i64>>, sqlx::Error> {
        let agents: Vec<&str> = asked.iter().map(|frames| &*frames.agent).collect();
        let keys: Vec<&str> = asked.iter().map(|frames| &*frames.key).collect();
        let (batches, events): (Vec<i64>, Vec<Json<&Value>>) = (1..)
            .zip(asked)
            .flat_map(|(batch, frames)| frames.events.iter().map(move |event| (batch, Json(event))))
            .unzip();
        let notify: Vec<bool> = asked.iter().map(|frames| frames.notify).collect();
        let appended = sqlx::query(APPEND)
            .bind(agents)
            .bind(keys)
            .bind(batches)
            .bind(events)
            .bind(notify)
            .bind(LIVE_CHANNEL)
            .fetch_all(&self.pool)
            .await?;
        let last: HashMap<i64, i64> = appended
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<_, sqlx::Error>>()?;
        Ok((1..)
            .zip(asked)
            .map(|(batch, _)| last.get(&batch).copied())
            .collect())
    }
}

impl PgStore {
    /// Appends frames to a session's live feed and returns the sequence number
    /// of the last one, or `None` when there was nothing to append.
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
            .live
            .submit(Frames {
                agent,
                key,
                events,
                notify: notify_remote && !self.embedded,
            })
            .await?;
        last.map(Some)
            .ok_or_else(|| StoreError::new("no such session"))
    }

    /// Tells other instances that a session's live feed has frames up to
    /// `seq`. An embedded Postgres has no other instances.
    pub(super) async fn notify(&self, agent: &str, key: &str, seq: i64) -> Result<(), sqlx::Error> {
        if self.embedded {
            return Ok(());
        }
        sqlx::query("select pg_notify($1, $2)")
            .bind(LIVE_CHANNEL)
            .bind(live_payload(agent, key, seq))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn since(
        &self,
        agent: &str,
        key: &str,
        cursor: i64,
        limit: i64,
    ) -> Result<Vec<LiveEvent>, sqlx::Error> {
        let rows: Vec<(i64, Json<Value>)> = sqlx::query_as(
            "select seq, event from live_events \
             where agent = $1 and key = $2 and seq > $3 order by seq limit $4",
        )
        .bind(agent)
        .bind(key)
        .bind(cursor)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(seq, Json(event))| LiveEvent { seq, event })
            .collect())
    }

    /// The frames a client resuming after `cursor` can no longer get because
    /// retention deleted them, as the first and last missing sequence numbers.
    pub(super) async fn gap(
        &self,
        agent: &str,
        key: &str,
        cursor: i64,
    ) -> Result<Option<(i64, i64)>, sqlx::Error> {
        if cursor <= 0 {
            return Ok(None);
        }
        let (oldest, last): (Option<i64>, Option<i64>) = sqlx::query_as(
            "select (select min(seq) from live_events where agent = $1 and key = $2), \
                    (select next_live_seq from sessions where agent = $1 and key = $2)",
        )
        .bind(agent)
        .bind(key)
        .fetch_one(&self.pool)
        .await?;
        let Some(last) = last.filter(|last| *last > cursor) else {
            return Ok(None);
        };
        let first_kept = oldest.unwrap_or(last + 1);
        Ok((first_kept > cursor + 1).then_some((cursor + 1, first_kept - 1)))
    }

    pub(super) async fn received(
        &self,
        agent: &str,
        key: &str,
        event_id: &str,
    ) -> Result<Option<i64>, sqlx::Error> {
        sqlx::query_scalar(
            "select seq from live_events \
             where agent = $1 and key = $2 \
               and event ->> 'type' = 'received' and event ->> 'event_id' = $3 \
             order by seq desc limit 1",
        )
        .bind(agent)
        .bind(key)
        .bind(event_id)
        .fetch_optional(&self.pool)
        .await
    }
}
