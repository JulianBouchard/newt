//! The newt server: an HTTP event API and a Postgres-backed runner.
//!
//! Events land in a per-session inbox; the runner leases sessions, runs turns with
//! [`newt_core`] for an agent its [`backend::Backend`] prepares (newt-mcp has the MCP
//! one), and commits history and journal entries in Postgres. The `newt` binary
//! assembles it from server.toml. See `docs/` in the repository for the protocol,
//! configuration and design.

pub mod backend;
pub mod cache_card;
pub mod cache_keys;
pub mod cancel;
pub mod capabilities;
pub mod checkpoints;
mod compaction;
pub mod counters;
pub mod db;
#[cfg(feature = "embedded-postgres")]
pub mod embedded;
pub mod events;
pub mod failures;
pub mod fork;
pub mod http;
pub mod journal;
pub mod journal_store;
pub mod jsonl;
pub mod live;
pub mod metrics;
pub mod profile;
pub mod replay;
pub mod retention;
pub mod runner;
pub mod sessions;
pub mod sinks;
pub mod steering;
pub mod store;
pub mod testing;
mod turn_runner;
pub mod turn_start;
