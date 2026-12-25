use sqlx::PgPool;
use sqlx::types::Json;

use crate::sessions::Owned;
use crate::store::StoreError;
use crate::store::timers::{DueTimer, MAX_TIMERS, SetTimerError, Timer};

pub(super) fn set_timer(
    pool: PgPool,
    agent: String,
    key: String,
    timer: Timer,
) -> Owned<(), SetTimerError> {
    Box::pin(async move {
        let mut tx = pool.begin().await.map_err(StoreError::from)?;
        sqlx::query("insert into sessions (agent, key) values ($1, $2) on conflict do nothing")
            .bind(&agent)
            .bind(&key)
            .execute(&mut *tx)
            .await
            .map_err(StoreError::from)?;
        let set = sqlx::query(
            "insert into session_timers (agent, key, id, due_at, timer) \
             select $1, $2, $3, to_timestamp($4::double precision / 1000), $5 \
             where (select count(*) from session_timers \
                    where agent = $1 and key = $2 and id <> $3) < $6 \
             on conflict (agent, key, id) do update \
               set due_at = excluded.due_at, timer = excluded.timer",
        )
        .bind(&agent)
        .bind(&key)
        .bind(&timer.id)
        .bind(timer.due_ms())
        .bind(Json(&timer))
        .bind(i64::try_from(MAX_TIMERS).unwrap_or(i64::MAX))
        .execute(&mut *tx)
        .await
        .map_err(StoreError::from)?;
        if set.rows_affected() == 0 {
            return Err(SetTimerError::Full);
        }
        tx.commit().await.map_err(StoreError::from)?;
        Ok(())
    })
}

pub(super) fn timers(pool: PgPool, agent: String, key: String) -> Owned<Vec<Timer>> {
    Box::pin(async move {
        let timers: Vec<Json<Timer>> = sqlx::query_scalar(
            "select timer from session_timers where agent = $1 and key = $2 order by due_at, id",
        )
        .bind(&agent)
        .bind(&key)
        .fetch_all(&pool)
        .await?;
        Ok(timers.into_iter().map(|Json(timer)| timer).collect())
    })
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

pub(super) fn timer_fired(pool: PgPool, fired: DueTimer) -> Owned<()> {
    Box::pin(async move {
        sqlx::query(
            "delete from session_timers \
             where agent = $1 and key = $2 and id = $3 and timer = $4",
        )
        .bind(&fired.agent)
        .bind(&fired.key)
        .bind(&fired.timer.id)
        .bind(Json(&fired.timer))
        .execute(&pool)
        .await?;
        Ok(())
    })
}
