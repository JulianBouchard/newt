use crate::sessions::Owned;
use sqlx::PgPool;

use super::{CANCEL_CHANNEL, PgStore};
use crate::store::cancel::CancelRequest;
use crate::store::live_topic;

const REQUEST: &str = "with running as ( \
       select j.turn_id from sessions s \
       join turn_journal j on j.agent = s.agent and j.key = s.key and j.kind = 'start' \
       where s.agent = $1 and s.key = $2 \
         and s.lease_owner is not null and s.lease_expires_at > now() \
       order by j.created_at desc limit 1), \
     flagged as ( \
       update sessions s set cancel_turn = r.turn_id, \
         cancel_requested_at = case when s.cancel_turn = r.turn_id \
           then s.cancel_requested_at else now() end \
       from running r \
       where s.agent = $1 and s.key = $2 and ($3::text is null or $3 = r.turn_id) \
       returning r.turn_id), \
     notified as (select pg_notify($4, $5) from flagged) \
     select exists (select 1 from sessions where agent = $1 and key = $2), \
       (select turn_id from flagged), (select count(*) from notified)";

/// Flags the session's running turn for cancellation and notifies every
/// instance. `turn`, when given, must be the running one.
pub(super) async fn request(
    pool: &PgPool,
    agent: &str,
    key: &str,
    turn: Option<&str>,
) -> Result<CancelRequest, sqlx::Error> {
    let (known, flagged, _notified): (bool, Option<String>, i64) = sqlx::query_as(REQUEST)
        .bind(agent)
        .bind(key)
        .bind(turn)
        .bind(CANCEL_CHANNEL)
        .bind(live_topic(agent, key))
        .fetch_one(pool)
        .await?;
    Ok(match (known, flagged) {
        (false, _) => CancelRequest::SessionNotFound,
        (true, None) => CancelRequest::NotRunning,
        (true, Some(turn)) => CancelRequest::Requested(turn),
    })
}

impl PgStore {
    /// The turn a cancel was requested for, when `owner` still holds the
    /// session.
    pub(super) fn requested_cancel(
        &self,
        owner: &str,
        agent: &str,
        key: &str,
    ) -> Owned<Option<String>> {
        let pool = self.pool.clone();
        let (owner, agent, key) = (owner.to_owned(), agent.to_owned(), key.to_owned());
        Box::pin(async move {
            let turn: Option<Option<String>> = sqlx::query_scalar(
                "select cancel_turn from sessions \
                 where agent = $1 and key = $2 and lease_owner = $3",
            )
            .bind(agent)
            .bind(key)
            .bind(owner)
            .fetch_optional(&pool)
            .await?;
            Ok(turn.flatten())
        })
    }
}
