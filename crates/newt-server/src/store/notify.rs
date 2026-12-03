//! Postgres notifications: live feed rows, new inbox events and cancel
//! requests, sent by any instance with `pg_notify`.

use sqlx::PgPool;
use sqlx::postgres::PgListener;

use super::{CANCEL_CHANNEL, INBOX_CHANNEL, LIVE_CHANNEL};

/// One notification: a live feed payload, or the topic of a session with
/// new inbox events or a cancel request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Notified {
    Live(String),
    Inbox(String),
    Cancel(String),
}

/// A connection listening on newt's channels.
#[derive(Debug)]
pub(crate) struct Listener(PgListener);

impl Listener {
    pub(crate) async fn connect(pool: &PgPool) -> Result<Self, sqlx::Error> {
        let mut listener = PgListener::connect_with(pool).await?;
        listener
            .listen_all([LIVE_CHANNEL, INBOX_CHANNEL, CANCEL_CHANNEL])
            .await?;
        Ok(Self(listener))
    }

    pub(crate) async fn next(&mut self) -> Result<Notified, sqlx::Error> {
        let notification = self.0.recv().await?;
        let payload = notification.payload().to_owned();
        Ok(match notification.channel() {
            INBOX_CHANNEL => Notified::Inbox(payload),
            CANCEL_CHANNEL => Notified::Cancel(payload),
            _ => Notified::Live(payload),
        })
    }
}
