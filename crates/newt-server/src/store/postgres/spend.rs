use sqlx::PgPool;

use crate::sessions::Owned;

pub(super) fn add_spend(
    pool: PgPool,
    agent: String,
    key: String,
    day: i32,
    micros: i64,
) -> Owned<()> {
    Box::pin(async move {
        sqlx::query(
            "update sessions set spent_day = $3, \
               spent_micros = $4 + case when spent_day = $3 then spent_micros else 0 end \
             where agent = $1 and key = $2",
        )
        .bind(&agent)
        .bind(&key)
        .bind(day)
        .bind(micros)
        .execute(&pool)
        .await?;
        Ok(())
    })
}

pub(super) fn spent(pool: PgPool, agent: String, key: String, day: i32) -> Owned<i64> {
    Box::pin(async move {
        let spent: Option<i64> = sqlx::query_scalar(
            "select spent_micros from sessions \
             where agent = $1 and key = $2 and spent_day = $3",
        )
        .bind(&agent)
        .bind(&key)
        .bind(day)
        .fetch_optional(&pool)
        .await?;
        Ok(spent.unwrap_or(0))
    })
}
