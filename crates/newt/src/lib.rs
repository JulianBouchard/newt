//! The `newt` server as a library: server.toml ([`config`]), the model
//! routes it names ([`models`]), the mods built into it ([`mods`]), and
//! [`app::Newt`], which puts them together with newt-server's runner and
//! HTTP API and newt-mcp's backend. The `newt` binary is `Newt` with no
//! mods, and `newt build` ([`build`]) makes one with mods.

pub mod app;
pub mod build;
pub mod config;
pub mod models;
pub mod mods;

pub use newt_core;
pub use newt_otlp;
pub use newt_server;
