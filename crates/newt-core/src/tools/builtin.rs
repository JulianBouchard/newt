use serde_json::json;

use super::{Retention, ToolDef};
use crate::checkpoint::CHECKPOINT;
use crate::prompt::ToolSpec;

pub const END_TURN: &str = "end_turn";

const END_TURN_STRICT: &str = "End the turn. Every turn ends with this call. List what you recorded this turn, or say why there was nothing new to record.";

const END_TURN_OPTIONAL: &str = "End the turn without a reply. A reply with no tool calls already ends the turn, so use this when you end on an action: put it in the same response as your last tool call to save a model call. Optionally list what you recorded this turn, or say why there was nothing new.";

/// One of newt's own tool names, as the agent's `builtin_tools` setting
/// lists them. The turn defines `end_turn` and `checkpoint`; capabilities
/// define the others, and the setting filters them all by name.
#[derive(Debug, Clone, Copy)]
pub struct Builtin {
    pub name: &'static str,
    define: Option<fn(bool) -> ToolDef>,
}

/// Every built-in name, in the order the setting's error lists them.
pub const BUILTINS: [Builtin; 7] = [
    Builtin {
        name: "read_file",
        define: None,
    },
    Builtin {
        name: "glob",
        define: None,
    },
    Builtin {
        name: "grep",
        define: None,
    },
    Builtin {
        name: END_TURN,
        define: Some(|require_end_turn| {
            ToolDef::new(
                ToolSpec {
                    name: END_TURN.to_owned(),
                    description: if require_end_turn {
                        END_TURN_STRICT
                    } else {
                        END_TURN_OPTIONAL
                    }
                    .to_owned(),
                    input_schema: json!({
                        "type": "object",
                        "properties": {
                            "recorded": { "type": "array", "items": { "type": "string" } },
                            "nothing_new": { "type": "string" },
                        },
                    }),
                },
                Retention::Ephemeral,
            )
        }),
    },
    Builtin {
        name: "remember",
        define: None,
    },
    Builtin {
        name: CHECKPOINT,
        define: Some(|_| crate::checkpoint::checkpoint_tool()),
    },
    Builtin {
        name: "load_skill",
        define: None,
    },
];

/// The tools the turn itself defines, for a turn that does or does not
/// require `end_turn`.
pub fn builtin_tools(require_end_turn: bool) -> Vec<ToolDef> {
    BUILTINS
        .iter()
        .filter_map(|builtin| builtin.define.map(|define| define(require_end_turn)))
        .collect()
}
