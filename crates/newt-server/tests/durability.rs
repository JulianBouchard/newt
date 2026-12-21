//! What `durability` changes: Postgres connections commit with or without
//! waiting for the disk, and an embedded store's relaxed commits reach the
//! disk within a flush interval and on shutdown.

#![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

use newt_server::store::Durability;
use newt_server::store::database::Database;

fn config(durability: Option<Durability>) -> Database {
    Database {
        url_env: Some("DATABASE_URL".to_owned()),
        embedded: None,
        redb: None,
        sled: None,
        module: None,
        durability,
        max_connections: 2,
    }
}

async fn synchronous_commit(durability: Option<Durability>) -> String {
    let pool = newt_server::store::postgres::db::connect_and_migrate(&config(durability))
        .await
        .unwrap()
        .pool;
    let setting: String = sqlx::query_scalar("show synchronous_commit")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    setting
}

#[tokio::test]
async fn postgres_waits_for_the_disk_unless_relaxed() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    assert_eq!(
        synchronous_commit(None).await,
        "on",
        "url_env defaults to full"
    );
    assert_eq!(synchronous_commit(Some(Durability::Full)).await, "on");
    assert_eq!(synchronous_commit(Some(Durability::Relaxed)).await, "off");
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_embedded_postgres_flush_puts_every_commit_so_far_in_the_wal_on_disk(
    pool: sqlx::PgPool,
) {
    let mut connection = pool.acquire().await.unwrap();
    sqlx::query("set synchronous_commit = off")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("create table relaxed_rows (id int)")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("insert into relaxed_rows values (1)")
        .execute(&mut *connection)
        .await
        .unwrap();
    let written: String = sqlx::query_scalar("select pg_current_wal_insert_lsn()::text")
        .fetch_one(&mut *connection)
        .await
        .unwrap();

    newt_server::store::Store::new(
        newt_server::store::postgres::PgStore::new(pool.clone()).embedded(),
    )
    .flush()
    .await
    .unwrap();

    let flushed: bool = sqlx::query_scalar("select pg_current_wal_flush_lsn() >= $1::pg_lsn")
        .bind(written)
        .fetch_one(&mut *connection)
        .await
        .unwrap();
    assert!(flushed, "the relaxed commit is in the WAL on disk");
}

#[test]
fn embedded_stores_default_to_relaxed_and_postgres_urls_to_full() {
    assert_eq!(config(None).durability(), Durability::Full);
    let embedded = Database {
        url_env: None,
        redb: Some("x".into()),
        ..config(None)
    };
    assert_eq!(embedded.durability(), Durability::Relaxed);
    let asked = Database {
        url_env: None,
        redb: Some("x".into()),
        ..config(Some(Durability::Full))
    };
    assert_eq!(asked.durability(), Durability::Full);
}

#[cfg(any(feature = "redb", feature = "sled"))]
mod embedded {
    use super::*;
    use newt_server::store::database::open;
    use newt_server::store::{InboundEvent, LiveDetail};
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::Path;
    use std::time::Duration;

    fn kv(path: &Path, engine: &str) -> Database {
        Database {
            url_env: None,
            embedded: None,
            redb: (engine == "redb").then(|| path.join("newt.redb")),
            sled: (engine == "sled").then(|| path.join("newt.sled")),
            module: None,
            durability: None,
            max_connections: 1,
        }
    }

    fn event() -> InboundEvent {
        serde_json::from_value(json!({ "id": "e1", "text": "hi" })).unwrap()
    }

    /// Accepts an event, lets `settle` run, drops every handle on the store
    /// without closing it, and says whether a reopened store has the event.
    async fn kept_after(
        engine: &str,
        settle: impl AsyncFnOnce(&newt_server::store::Store),
    ) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let opened = open(&kv(dir.path(), engine), HashMap::<String, usize>::new())
            .await
            .unwrap();
        opened
            .store
            .accept_event("a", "k", &event(), LiveDetail::default())
            .await
            .unwrap();
        settle(&opened.store).await;
        drop(opened);
        tokio::time::sleep(Duration::from_millis(600)).await;
        let reopened = open(&kv(dir.path(), engine), HashMap::<String, usize>::new())
            .await
            .unwrap();
        let status = reopened.store.session_status("a", "k").await.unwrap();
        reopened.close().await;
        status.is_some_and(|status| status.pending_events == 1)
    }

    async fn relaxed_commits_reach_the_disk_on_flush_and_within_the_interval(engine: &str) {
        assert!(
            kept_after(engine, async |store| store.flush().await.unwrap()).await,
            "{engine}: an explicit flush"
        );
        assert!(
            kept_after(engine, async |_| {
                tokio::time::sleep(Duration::from_millis(1200)).await;
            })
            .await,
            "{engine}: the flusher"
        );
    }

    #[cfg(feature = "redb")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn redb_relaxed_commits_reach_the_disk() {
        relaxed_commits_reach_the_disk_on_flush_and_within_the_interval("redb").await;
    }

    #[cfg(feature = "sled")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sled_relaxed_commits_reach_the_disk() {
        relaxed_commits_reach_the_disk_on_flush_and_within_the_interval("sled").await;
    }
}
