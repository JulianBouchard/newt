//! The newt server: an HTTP event API and a Postgres-backed runner.
//!
//! Events land in a per-session inbox; the runner leases sessions, runs turns with
//! [`newt_core`] for an agent its [`backend::Backend`] prepares (newt-mcp has the MCP
//! one), and commits history and journal entries in Postgres. The `newt` binary
//! assembles it from server.toml. See `docs/` in the repository for the protocol,
//! configuration and design.

pub mod agents;
pub mod backend;
pub mod budget;
pub mod client;
pub mod http;
pub mod live;
pub mod observe;
pub mod replay;
pub mod runner;
pub mod sessions;
pub mod store;
pub mod testing;
