//! The agent turn loop, independent of any server or database.
//!
//! A turn sends a prompt in three layers: a frozen prefix (system text, skills index,
//! tools), the session's history, and the turn's scratch. Only the scratch changes
//! between model calls, so the provider's prompt cache keeps the rest. Tool results carry
//! a retention class: `ephemeral` results stay in the turn, `durable` ones are committed
//! to history, and `outward` calls are journaled before they run so a crash replays them
//! with the same idempotency key.
//!
//! Start at [`turn::run_turn`]; what an agent can do beyond the turn is a
//! [`Capability`](capability::Capability) (newt-capabilities has the workspace, skills and
//! memory), the
//! [`Model`](provider::Model) trait a turn calls in [`provider`] (its clients
//! are in newt-providers), and observability sinks in [`sink`].

pub mod approval;
pub mod capability;
pub mod checkpoint;
pub mod commit;
pub mod event;
pub mod image;
pub mod journal;
pub mod message;
pub mod notes;
mod nul;
pub mod prompt;
pub mod provider;
pub mod sink;
pub mod steering;
mod step;
pub mod tools;
pub mod trace;
pub mod turn;
