use newt_core::message::Message;
use serde_json::Value;

use super::journal::OpenTurn;
use crate::sessions::PendingEvent;

#[derive(Debug)]
pub enum NextTurn {
    /// A turn a crash interrupted, with the events it answers.
    Resume {
        open: OpenTurn,
        events: Vec<PendingEvent>,
        state: Option<Value>,
    },
    /// The events waiting for a new turn, never empty.
    Fresh {
        events: Vec<PendingEvent>,
        state: Option<Value>,
    },
    /// No open turn and no waiting events. `released` is false when the
    /// lease had already moved to another owner.
    Idle { released: bool },
}

/// A started turn's history, and the milliseconds spent waiting for a
/// connection.
pub type Begun = (Vec<Message>, u64);
