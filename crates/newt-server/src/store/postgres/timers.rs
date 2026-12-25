use sqlx::types::Json;
use sqlx::{PgConnection, PgExecutor, PgPool};
use time::OffsetDateTime;

use super::PgStore;
use crate::sessions::Owned;
use crate::store::timers::{DueTimer, MAX_TIMERS, SetTimerError, Timer};
use crate::store::{AcceptError, Accepted, LiveDetail, StoreError};

/// The lock accepting an event takes, until the transaction ends.
async fn lock_session(
    connection: &mut PgConnection,
    agent: &str,
    key: &str,
) -> Result<(), StoreError> {
    sqlx::query("select newt_locked_pending_events($1, $2)")
        .bind(agent)
        .bind(key)
        .execute(connection)
        .await?;
    Ok(())
}

/// The session's timers, soonest first.
async fn held(
    executor: impl PgExecutor<'_>,
    agent: &str,
    key: &str,
) -> Result<Vec<Timer>, StoreError> {
    let timers: Vec<Json<Timer>> = sqlx::query_scalar(
        "select timer from session_timers where agent = $1 and key = $2 order by due_at, id",
    )
    .bind(agent)
    .bind(key)
    .fetch_all(executor)
    .await?;
    Ok(timers.into_iter().map(|Json(timer)| timer).collect())
}

async fn put(
    connection: &mut PgConnection,
    agent: &str,
    key: &str,
    timer: &Timer,
) -> Result<(), StoreError> {
    sqlx::query(
        "insert into session_timers (agent, key, id, due_at, timer) \
         values ($1, $2, $3, to_timestamp($4::double precision / 1000), $5) \
         on conflict (agent, key, id) do update \
           set due_at = excluded.due_at, timer = excluded.timer",
    )
    .bind(agent)
    .bind(key)
    .bind(&timer.id)
    .bind(timer.due_ms())
    .bind(Json(timer))
    .execute(connection)
    .await?;
    Ok(())
}

pub(super) fn set_timer(
    pool: PgPool,
    agent: String,
    key: String,
    timer: Timer,
) -> Owned<(), SetTimerError> {
    Box::pin(async move {
        let mut tx = pool.begin().await.map_err(StoreError::from)?;
        lock_session(&mut tx, &agent, &key).await?;
        sqlx::query("insert into sessions (agent, key) values ($1, $2) on conflict do nothing")
            .bind(&agent)
            .bind(&key)
            .execute(&mut *tx)
            .await
            .map_err(StoreError::from)?;
        let held = held(&mut *tx, &agent, &key).await?;
        let timer = match held.iter().find(|held| held.id == timer.id) {
            Some(replaced) => timer.replacing(replaced),
            None if held.len() >= MAX_TIMERS => return Err(SetTimerError::Full),
            None => timer,
        };
        put(&mut tx, &agent, &key, &timer).await?;
        tx.commit().await.map_err(StoreError::from)?;
        Ok(())
    })
}

pub(super) fn timers(pool: PgPool, agent: String, key: String) -> Owned<Vec<Timer>> {
    Box::pin(async move { held(&pool, &agent, &key).await })
}

pub(super) fn delete_timer(pool: PgPool, agent: String, key: String, id: String) -> Owned<bool> {
    Box::pin(async move {
        let deleted =
            sqlx::query("delete from session_timers where agent = $1 and key = $2 and id = $3")
                .bind(&agent)
                .bind(&key)
                .bind(&id)
                .execute(&pool)
                .await?;
        Ok(deleted.rows_affected() > 0)
    })
}

pub(super) fn due_timers(pool: PgPool, limit: i64) -> Owned<Vec<DueTimer>> {
    Box::pin(async move {
        let due: Vec<(String, String, Json<Timer>)> = sqlx::query_as(
            "select agent, key, timer from ( \
               select distinct on (agent, key) agent, key, due_at, timer \
               from session_timers where due_at <= now() \
               order by agent, key, due_at, id) first \
             order by due_at limit $1",
        )
        .bind(limit)
        .fetch_all(&pool)
        .await?;
        Ok(due
            .into_iter()
            .map(|(agent, key, Json(timer))| DueTimer { agent, key, timer })
            .collect())
    })
}

impl PgStore {
    pub(super) async fn fire(
        &self,
        due: DueTimer,
        detail: LiveDetail,
    ) -> Result<Option<Accepted>, AcceptError> {
        let mut tx = self.pool.begin().await?;
        lock_session(&mut tx, &due.agent, &due.key).await?;
        let deleted = sqlx::query(
            "with session as (select 1 from sessions where agent = $1 and key = $2 \
               for no key update) \
             delete from session_timers \
             where agent = $1 and key = $2 and id = $3 and timer = $4 \
               and exists (select 1 from session)",
        )
        .bind(&due.agent)
        .bind(&due.key)
        .bind(&due.timer.id)
        .bind(Json(&due.timer))
        .execute(&mut *tx)
        .await?;
        if deleted.rows_affected() == 0 {
            return Ok(None);
        }
        if let Some(next) = due.timer.after(OffsetDateTime::now_utc()) {
            put(&mut tx, &due.agent, &due.key, &next).await?;
        }
        let event = due.timer.event();
        let accepted = self
            .accept_on(&mut tx, &due.agent, &due.key, &event, detail)
            .await?;
        tx.commit().await?;
        Ok(Some(accepted))
    }
}
