//! The `newt` server as a library: server.toml ([`config`]), the model
//! routes it names ([`models`]), the mods built into it ([`mods`]), and
//! [`app::Newt`], which puts them together with newt-server's runner and
//! HTTP API and newt-mcp's backend. The `newt` binary is `Newt` with no
//! mods, `newt build` ([`build`]) makes one with mods, and `newt loadout`
//! ([`loadout`]) writes a server.toml from parts. `newt eval` ([`eval`]) runs
//! real conversations again and checks what the agent did, and `newt chat`
//! ([`chat`]) talks to an agent from the terminal.

pub mod app;
pub mod build;
pub mod chat;
pub mod config;
mod connect;
pub mod eval;
pub mod loadout;
pub mod models;
pub mod mods;

/// The system's allocator, where jemalloc does not build.
#[cfg(target_env = "msvc")]
pub use std::alloc::System as Allocator;
/// The allocator the `newt` server runs on. A busy newt builds and drops
/// whole prompts on many threads at once, which jemalloc does with about a
/// quarter less CPU per turn than the system's allocator. A binary of your
/// own takes it with:
///
/// ```
/// #[global_allocator]
/// static ALLOCATOR: newt::Allocator = newt::Allocator;
/// ```
#[cfg(not(target_env = "msvc"))]
pub use tikv_jemallocator::Jemalloc as Allocator;

pub use newt_core;
pub use newt_otlp;
pub use newt_server;
