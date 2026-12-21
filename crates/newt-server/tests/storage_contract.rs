//! The storage contract (`newt_server::testing::storage`) run against
//! every store newt has: Postgres and the in-memory engine always, redb and
//! sled with their features.

mod postgres {
    newt_server::__storage_scenarios!([sqlx "../../migrations"]);
}

mod memory {
    use newt_server::store::Store;
    use newt_server::store::kv::KvStore;
    use newt_server::store::kv::memory::Memory;

    newt_server::storage_contract!(|caps| {
        Store::new(KvStore::new(Memory::default()).with_max_pending(caps))
    });
}

#[cfg(feature = "redb")]
#[expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]
mod redb {
    use std::path::PathBuf;

    use newt_server::store::Store;
    use newt_server::store::kv::KvStore;
    use newt_server::store::kv::redb::Redb;

    newt_server::storage_contract!(in_temp_dir, |dir: PathBuf, caps| {
        Store::new(KvStore::new(Redb::open(dir.join("newt.redb")).unwrap()).with_max_pending(caps))
    });
}

#[cfg(feature = "sled")]
#[expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]
mod sled {
    use std::path::PathBuf;

    use newt_server::store::Store;
    use newt_server::store::kv::KvStore;
    use newt_server::store::kv::sled::Sled;

    newt_server::storage_contract!(in_temp_dir, |dir: PathBuf, caps| {
        Store::new(KvStore::new(Sled::open(dir.join("newt.sled")).unwrap()).with_max_pending(caps))
    });
}
