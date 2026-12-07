//! Postgres notifications: live feed rows, new inbox events and cancel
//! requests, sent by any instance with `pg_notify`.

use sqlx::PgPool;
use sqlx::postgres::PgListener;

use std::future::Future;
use std::pin::Pin;

use super::{CANCEL_CHANNEL, INBOX_CHANNEL, LIVE_CHANNEL};
use crate::store::{Notifications, Notified, StoreError};

/// A connection listening on newt's channels.
#[derive(Debug)]
pub(super) struct Listener(PgListener);

impl Listener {
    pub(super) async fn connect(pool: &PgPool) -> Result<Self, sqlx::Error> {
        let mut listener = PgListener::connect_with(pool).await?;
        listener
            .listen_all([LIVE_CHANNEL, INBOX_CHANNEL, CANCEL_CHANNEL])
            .await?;
        Ok(Self(listener))
    }

    async fn receive(&mut self) -> Result<Notified, sqlx::Error> {
        let notification = self.0.recv().await?;
        let payload = notification.payload().to_owned();
        Ok(match notification.channel() {
            INBOX_CHANNEL => Notified::Inbox(payload),
            CANCEL_CHANNEL => Notified::Cancel(payload),
            _ => Notified::Live(payload),
        })
    }
}

impl Notifications for Listener {
    fn next(&mut self) -> Pin<Box<dyn Future<Output = Result<Notified, StoreError>> + Send + '_>> {
        Box::pin(async move { Ok(self.receive().await?) })
    }
}
