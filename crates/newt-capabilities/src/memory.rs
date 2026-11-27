//! `remember`: one durable fact per call, kept in history by its summary.

use futures_util::future::BoxFuture;
use newt_core::capability::Capability;
use newt_core::message::ToolCall;
use newt_core::prompt::ToolSpec;
use newt_core::tools::{Retention, ToolDef, ToolOutput};
use serde::Deserialize;
use serde_json::json;

pub const REMEMBER: &str = "remember";
pub const REMEMBER_LIMIT: usize = 1000;

/// The `remember` tool. A fact lives in the session's history, so the
/// capability itself keeps nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct Memory;

impl Capability for Memory {
    fn tools(&self) -> Vec<ToolDef> {
        vec![ToolDef::new(
            ToolSpec {
                name: REMEMBER.to_owned(),
                description: format!(
                    "Save one durable fact worth keeping across turns: a preference, a constraint in the person's words, a commitment you made. One fact per call, at most {REMEMBER_LIMIT} characters. Facts the workspace already shows need no saving."
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": { "note": { "type": "string" } },
                    "required": ["note"],
                }),
            },
            Retention::Durable,
        )]
    }

    fn journals(&self) -> bool {
        false
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        Box::pin(std::future::ready(remember(call)))
    }
}

#[derive(Deserialize)]
struct RememberArgs {
    note: String,
}

fn remember(call: &ToolCall) -> ToolOutput {
    match crate::parse::<RememberArgs>(call) {
        Ok(args) if args.note.trim().is_empty() => {
            ToolOutput::error("remember needs a non-empty note")
        }
        Ok(args) if args.note.chars().count() > REMEMBER_LIMIT => ToolOutput::error(format!(
            "A note holds at most {REMEMBER_LIMIT} characters: save the fact, not the conversation."
        )),
        Ok(_) => ToolOutput {
            summary: Some("Remembered.".to_owned()),
            ..ToolOutput::ok("Remembered.")
        },
        Err(message) => ToolOutput::error(message),
    }
}
