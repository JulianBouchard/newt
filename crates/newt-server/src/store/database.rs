//! `[database]` in server.toml, and opening the store it names.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::bail;
use serde::Deserialize;

use super::postgres::{PgStore, db};
use super::{Durability, Store};

/// Where newt keeps its sessions: exactly one of a Postgres URL from the
/// environment (`url_env`), a directory for newt to run its own Postgres in
/// (`embedded`), a redb file (`redb`), a sled directory (`sled`), newt's
/// memory (`memory = true`, gone when newt stops) or the store of a mod
/// built into this newt (`mod`, which reads its own `[mods.<name>]`
/// section). Several instances can share Postgres; the others belong to one
/// process. `durability` defaults to `full` for `url_env` and `relaxed` for
/// the rest.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    pub url_env: Option<String>,
    pub embedded: Option<PathBuf>,
    pub redb: Option<PathBuf>,
    pub sled: Option<PathBuf>,
    #[serde(default)]
    pub memory: bool,
    #[serde(rename = "mod")]
    pub module: Option<String>,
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
            self.memory,
            self.module.is_some(),
        ];
        if named.iter().filter(|named| **named).count() != 1 {
            bail!("database needs exactly one of url_env, embedded, redb, sled, memory and mod");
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
    /// A store with nothing to close but itself, such as a mod's.
    pub const fn new(store: Store) -> Self {
        Self {
            store,
            postgres: None,
        }
    }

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
    if let Some(name) = &config.module {
        bail!("database mod `{name}` is not built into this newt");
    }
    if config.memory {
        return Ok(open_kv(
            super::kv::memory::Memory::default(),
            max_pending,
            config.durability(),
        ));
    }
    if let Some(path) = &config.redb {
        #[cfg(feature = "redb")]
        return Ok(open_kv(
            super::kv::redb::Redb::open(path)
                .map_err(|error| anyhow::anyhow!("opening redb at {}: {error}", path.display()))?,
            max_pending,
            config.durability(),
        ));
        #[cfg(not(feature = "redb"))]
        bail!(
            "this newt was built without the redb feature, so it cannot open {}",
            path.display()
        );
    }
    if let Some(path) = &config.sled {
        #[cfg(feature = "sled")]
        return Ok(open_kv(
            super::kv::sled::Sled::open(path)
                .map_err(|error| anyhow::anyhow!("opening sled at {}: {error}", path.display()))?,
            max_pending,
            config.durability(),
        ));
        #[cfg(not(feature = "sled"))]
        bail!(
            "this newt was built without the sled feature, so it cannot open {}",
            path.display()
        );
    }
    let connected = db::connect_and_migrate(config).await?;
    let mut store = PgStore::new(connected.pool.clone()).with_max_pending(max_pending);
    if config.embedded.is_some() {
        store = store.embedded();
    }
    Ok(Opened {
        store: Store::new(store),
        postgres: Some(connected),
    })
}

/// newt's key-value store over `engine`.
pub fn open_kv<S: std::hash::BuildHasher>(
    engine: impl super::kv::Engine,
    max_pending: HashMap<String, usize, S>,
    durability: Durability,
) -> Opened {
    Opened {
        store: Store::new(
            super::kv::KvStore::new(engine)
                .with_max_pending(max_pending.into_iter().collect())
                .with_durability(durability),
        ),
        postgres: None,
    }
}
