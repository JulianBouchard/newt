use newt_core::notes::Notes;
use sqlx::PgPool;
use sqlx::types::Json;

use super::sessions::fence;
use crate::sessions::{CommitError, Lease, Owned};

pub(super) fn notes(pool: PgPool, agent: String, key: String) -> Owned<Notes> {
    Box::pin(async move {
        let notes: Option<Json<Notes>> =
            sqlx::query_scalar("select notes from notes where agent = $1 and key = $2")
                .bind(&agent)
                .bind(&key)
                .fetch_optional(&pool)
                .await?;
        Ok(notes.map(|Json(notes)| notes).unwrap_or_default())
    })
}

pub(super) fn set_notes(pool: PgPool, lease: Lease, notes: Notes) -> Owned<(), CommitError> {
    Box::pin(async move {
        let mut tx = pool.begin().await?;
        fence(&mut tx, &lease).await?;
        sqlx::query(
            "insert into notes (agent, key, notes) values ($1, $2, $3) \
             on conflict (agent, key) do update set notes = excluded.notes",
        )
        .bind(&lease.agent)
        .bind(&lease.key)
        .bind(Json(&notes))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    })
}
