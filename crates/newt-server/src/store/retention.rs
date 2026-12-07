//! What newt deletes on its own, and deleting a session on request.
//!
//! Consumed inbox rows and live feed rows are operational: once a turn has committed, the
//! history holds what the agent remembers. The runner prunes both on a schedule. History
//! and checkpoints are the agent's memory and stay until the app deletes the session.

use std::time::Duration;

/// How long consumed events and live feed rows are kept. `None` keeps them forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    pub inbox: Option<Duration>,
    pub live: Option<Duration>,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            inbox: Some(Duration::from_hours(30 * 24)),
            live: Some(Duration::from_hours(7 * 24)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pruned {
    pub inbox: u64,
    pub live: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deleted {
    Deleted,
    NotFound,
    Running,
}
