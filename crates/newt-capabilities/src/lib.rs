//! What an agent can do beyond newt's turn: read workspace pages
//! ([`workspace::Pages`]), load skills ([`skills::Skills`]), remember facts
//! ([`memory::Memory`]), keep notes on a person ([`notes::NotesTool`]),
//! search the conversation ([`history_search::HistorySearch`]) and wake its
//! own session later ([`timers::Timers`]). Each is a
//! [`Capability`](newt_core::capability::Capability) built for one turn; leave one out and the agent has no trace of it.

pub mod history_search;
pub mod memory;
pub mod notes;
pub mod repeat;
pub mod skills;
pub mod timers;
pub mod workspace;

use newt_core::message::ToolCall;
use serde::Deserialize;

fn parse<'a, T: Deserialize<'a>>(call: &'a ToolCall) -> Result<T, String> {
    T::deserialize(&call.arguments)
        .map_err(|error| format!("invalid arguments for {}: {error}", call.name))
}

fn ephemeral(
    name: &str,
    description: &str,
    input_schema: serde_json::Value,
) -> newt_core::tools::ToolDef {
    newt_core::tools::ToolDef::new(
        newt_core::prompt::ToolSpec {
            name: name.to_owned(),
            description: description.to_owned(),
            input_schema,
        },
        newt_core::tools::Retention::Ephemeral,
    )
}
