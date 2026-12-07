//! Reading a session's history, and forking a session: a new session that
//! starts with a copy of another's history up to a turn.

use serde::Serialize;

use super::StoreError;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryEntry {
    pub seq: i64,
    pub turn: String,
    pub kind: String,
    pub entry: serde_json::Value,
}

#[derive(Debug, thiserror::Error)]
pub enum ForkError {
    #[error("no such session")]
    NoSession,
    #[error("the session has no turn with that id")]
    NoTurn,
    #[error("the target session already exists")]
    Exists,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Where a fork comes from and where it goes.
#[derive(Debug, Clone, Copy)]
pub struct Fork<'a> {
    pub agent: &'a str,
    pub key: &'a str,
    pub into_agent: &'a str,
    pub into_key: &'a str,
    /// Copy history through this turn; `None` copies all of it.
    pub through_turn: Option<&'a str>,
}
