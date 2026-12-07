//! `[database]` in server.toml, and opening the store it names.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::bail;
use serde::Deserialize;

use super::postgres::{PgStore, db};
use super::{Durability, Store};

/// Where newt keeps its sessions: exactly one of a Postgres URL from the
/// environment (`url_env`), a directory for newt to run its own Postgres in
/// (`embedded`), a redb file (`redb`) or a sled directory (`sled`). Several
/// instances can share Postgres; redb and sled belong to one process.
/// `durability` defaults to `full` for `url_env` and `relaxed` for the rest.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    pub url_env: Option<String>,
    pub embedded: Option<PathBuf>,
    pub redb: Option<PathBuf>,
    pub sled: Option<PathBuf>,
    pub durability: Option<Durability>,
    /// The Postgres pool's size.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

const fn default_max_connections() -> u32 {
    10
}

impl Database {
    /// The durability asked for, or the default for this kind of store.
    pub fn durability(&self) -> Durability {
        self.durability.unwrap_or(if self.url_env.is_some() {
            Durability::Full
        } else {
            Durability::Relaxed
        })
    }

    pub fn check(&self) -> anyhow::Result<()> {
        let named = [
            self.url_env.is_some(),
            self.embedded.is_some(),
            self.redb.is_some(),
            self.sled.is_some(),
        ];
        if named.iter().filter(|named| **named).count() != 1 {
            bail!("database needs exactly one of url_env, embedded, redb and sled");
        }
        if self.max_connections == 0 {
            bail!("database max_connections must be at least 1");
        }
        Ok(())
    }
}

/// An open store, and what has to stay alive or be closed with it.
#[derive(Debug)]
pub struct Opened {
    pub store: Store,
    postgres: Option<db::Connected>,
}

impl Opened {
    /// Closes the Postgres pool and stops newt's own Postgres, if any.
    pub async fn close(self) {
        if let Err(error) = self.store.flush().await {
            tracing::error!(%error, "could not flush the store on shutdown");
        }
        if let Some(connected) = self.postgres {
            connected.pool.close().await;
        }
    }
}

/// Opens the store `config` names, with per-agent caps on unconsumed events.
pub async fn open<S: std::hash::BuildHasher>(
    config: &Database,
    max_pending: HashMap<String, usize, S>,
) -> anyhow::Result<Opened> {
    let max_pending: HashMap<String, usize> = max_pending.into_iter().collect();
    if let Some(path) = &config.redb {
        return open_redb(path, max_pending, config.durability());
    }
    if let Some(path) = &config.sled {
        return open_sled(path, max_pending, config.durability());
    }
    let connected = db::connect_and_migrate(config).await?;
    Ok(Opened {
        store: Store::new(PgStore::new(connected.pool.clone()).with_max_pending(max_pending)),
        postgres: Some(connected),
    })
}

#[cfg(feature = "redb")]
fn open_redb(
    path: &std::path::Path,
    max_pending: HashMap<String, usize>,
    durability: Durability,
) -> anyhow::Result<Opened> {
    use super::kv::{KvStore, redb::Redb};
    let engine = Redb::open(path)
        .map_err(|error| anyhow::anyhow!("opening redb at {}: {error}", path.display()))?;
    Ok(Opened {
        store: Store::new(
            KvStore::new(engine)
                .with_max_pending(max_pending)
                .with_durability(durability),
        ),
        postgres: None,
    })
}

#[cfg(not(feature = "redb"))]
fn open_redb(
    _path: &std::path::Path,
    _: HashMap<String, usize>,
    _: Durability,
) -> anyhow::Result<Opened> {
    bail!("this newt was built without the redb feature")
}

#[cfg(feature = "sled")]
fn open_sled(
    path: &std::path::Path,
    max_pending: HashMap<String, usize>,
    durability: Durability,
) -> anyhow::Result<Opened> {
    use super::kv::{KvStore, sled::Sled};
    let engine = Sled::open(path)
        .map_err(|error| anyhow::anyhow!("opening sled at {}: {error}", path.display()))?;
    Ok(Opened {
        store: Store::new(
            KvStore::new(engine)
                .with_max_pending(max_pending)
                .with_durability(durability),
        ),
        postgres: None,
    })
}

#[cfg(not(feature = "sled"))]
fn open_sled(
    _path: &std::path::Path,
    _: HashMap<String, usize>,
    _: Durability,
) -> anyhow::Result<Opened> {
    bail!("this newt was built without the sled feature")
}
