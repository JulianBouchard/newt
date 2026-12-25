use std::time::Duration;

use anyhow::{Context, bail};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgPool};

use crate::store::Durability;
use crate::store::database::Database;

const PING_AFTER_IDLE: Duration = Duration::from_secs(60);

#[cfg(feature = "embedded-postgres")]
type Server = crate::store::postgres::embedded::Embedded;
#[cfg(not(feature = "embedded-postgres"))]
type Server = std::convert::Infallible;

/// The pool, and the embedded server behind it when newt runs its own.
/// Dropping it stops that server.
#[derive(Debug)]
pub struct Connected {
    pub pool: PgPool,
    _server: Option<Server>,
}

pub async fn connect_and_migrate(config: &Database) -> anyhow::Result<Connected> {
    let (url, server) = match (&config.url_env, &config.embedded) {
        (Some(url_env), None) => {
            let url = std::env::var(url_env)
                .with_context(|| format!("environment variable {url_env} is not set"))?;
            (url, None)
        }
        (None, Some(dir)) => {
            let (server, url) =
                start_embedded(dir, config.durability() != Durability::Glass).await?;
            (url, Some(server))
        }
        _ => bail!("database needs exactly one of url_env and embedded for Postgres"),
    };
    let synchronous_commit = match config.durability() {
        Durability::Full => "set synchronous_commit = on",
        Durability::Relaxed | Durability::Glass => "set synchronous_commit = off",
    };
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _meta| {
            Box::pin(async move {
                sqlx::query(synchronous_commit).execute(connection).await?;
                Ok(())
            })
        })
        .max_connections(config.max_connections)
        .min_connections(config.max_connections)
        .test_before_acquire(false)
        .before_acquire(|connection, meta| {
            Box::pin(async move {
                if meta.idle_for < PING_AFTER_IDLE {
                    return Ok(true);
                }
                match connection.ping().await {
                    Ok(()) => Ok(true),
                    Err(error) => {
                        tracing::warn!(%error, "dropping a pooled connection that failed its ping");
                        Ok(false)
                    }
                }
            })
        })
        .connect(&url)
        .await
        .context("connecting to postgres")?;
    sqlx::migrate!("../../migrations")
        .run(&pool)
        .await
        .context("running migrations")?;
    Ok(Connected {
        pool,
        _server: server,
    })
}

#[cfg(feature = "embedded-postgres")]
async fn start_embedded(dir: &std::path::Path, fsync: bool) -> anyhow::Result<(Server, String)> {
    crate::store::postgres::embedded::Embedded::start(dir, fsync).await
}

#[cfg(not(feature = "embedded-postgres"))]
fn start_embedded(
    _dir: &std::path::Path,
    _fsync: bool,
) -> std::future::Ready<anyhow::Result<(Server, String)>> {
    std::future::ready(Err(anyhow::anyhow!(
        "this newt was built without the embedded-postgres feature; set database.url_env"
    )))
}
