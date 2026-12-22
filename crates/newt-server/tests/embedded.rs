#![cfg(feature = "embedded-postgres")]
#![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

use newt_server::store::Durability;
use newt_server::store::database::Database;
use newt_server::store::postgres::db::connect_and_migrate;

fn config(dir: &std::path::Path, durability: Option<Durability>) -> Database {
    Database {
        url_env: None,
        embedded: Some(dir.join("pg")),
        redb: None,
        sled: None,
        memory: false,
        module: None,
        durability,
        max_connections: 2,
    }
}

async fn settings(pool: &sqlx::PgPool) -> (String, String) {
    let fsync: String = sqlx::query_scalar("show fsync")
        .fetch_one(pool)
        .await
        .unwrap();
    let full_page_writes: String = sqlx::query_scalar("show full_page_writes")
        .fetch_one(pool)
        .await
        .unwrap();
    (fsync, full_page_writes)
}

#[tokio::test]
async fn newt_runs_its_own_postgres_and_finds_its_data_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), None);

    let first = connect_and_migrate(&config).await.unwrap();
    sqlx::query("create table probe (answer int)")
        .execute(&first.pool)
        .await
        .unwrap();
    sqlx::query("insert into probe values (42)")
        .execute(&first.pool)
        .await
        .unwrap();
    first.pool.close().await;
    std::mem::forget(first);

    let second = connect_and_migrate(&config).await.unwrap();
    let answer: i32 = sqlx::query_scalar("select answer from probe")
        .fetch_one(&second.pool)
        .await
        .unwrap();
    assert_eq!(answer, 42);
    let migrated: i64 = sqlx::query_scalar("select count(*) from _sqlx_migrations")
        .fetch_one(&second.pool)
        .await
        .unwrap();
    assert!(migrated > 0);
    assert_eq!(
        settings(&second.pool).await,
        ("on".to_owned(), "on".to_owned())
    );
    second.pool.close().await;
    drop(second);
    assert!(!dir.path().join("pg/data/postmaster.pid").exists());
}

#[tokio::test]
async fn glass_runs_newts_own_postgres_without_fsync() {
    let dir = tempfile::tempdir().unwrap();
    let connected = connect_and_migrate(&config(dir.path(), Some(Durability::Glass)))
        .await
        .unwrap();
    assert_eq!(
        settings(&connected.pool).await,
        ("off".to_owned(), "off".to_owned())
    );
    connected.pool.close().await;
}
