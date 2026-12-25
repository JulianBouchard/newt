//! What a turn tells its sinks as it runs: model calls, tool calls, usage and how it ended.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::message::Message;
use crate::prompt::{Effort, LayerFingerprint};
use crate::provider::{CallTiming, StopReason, Usage};
use crate::tools::Retention;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    #[serde(flatten)]
    pub kind: EventKind,
}

fn empty_message() -> Message {
    Message {
        role: crate::message::Role::Assistant,
        parts: Vec::new(),
    }
}

impl Event {
    pub fn now(kind: EventKind) -> Self {
        Self {
            at: OffsetDateTime::now_utc(),
            kind,
        }
    }

    #[must_use]
    pub fn without_content(mut self) -> Self {
        match &mut self.kind {
            EventKind::ModelCallStarted { input, .. } => input.clear(),
            EventKind::ModelCallFinished { output, .. } => output.parts.clear(),
            _ => {}
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    TurnStarted {
        session: String,
        turn: String,
        #[serde(default)]
        model: String,
        #[serde(default)]
        reset: bool,
        history_messages: usize,
        events: usize,
        #[serde(default)]
        compaction: bool,
    },
    ModelCallStarted {
        session: String,
        turn: String,
        call: u32,
        model: String,
        /// The prompt cache key the request carried.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        cache_key: String,
        effort: Option<Effort>,
        prefix: LayerFingerprint,
        history: LayerFingerprint,
        scratch: LayerFingerprint,
        #[serde(default)]
        input: Vec<Message>,
    },
    ModelCallFinished {
        session: String,
        turn: String,
        call: u32,
        usage: Usage,
        timing: CallTiming,
        stop: StopReason,
        response_id: Option<String>,
        request_ids: BTreeMap<String, String>,
        #[serde(default = "empty_message")]
        output: Message,
    },
    ModelCallReplayed {
        session: String,
        turn: String,
        call: u32,
    },
    ModelCallInterrupted {
        session: String,
        turn: String,
        call: u32,
    },
    TurnSteered {
        session: String,
        turn: String,
        events: usize,
    },
    ModelCallFailed {
        session: String,
        turn: String,
        call: u32,
        error: String,
    },
    TextDelta {
        session: String,
        turn: String,
        text: String,
    },
    ToolStarted {
        session: String,
        turn: String,
        call_id: String,
        name: String,
    },
    ToolInputDelta {
        session: String,
        turn: String,
        call_id: String,
        name: String,
        delta: String,
    },
    ToolInput {
        session: String,
        turn: String,
        call_id: String,
        name: String,
        input: serde_json::Value,
    },
    /// A tool call's result as the model will see it, cut to [`TOOL_OUTPUT_LIVE_CHARS`].
    /// Live only, for agents with `live_stream`.
    ToolOutput {
        session: String,
        turn: String,
        call_id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    ToolProgress {
        session: String,
        turn: String,
        call_id: String,
        name: String,
        message: String,
    },
    /// A call that runs only once the person approved it. `approval` is what
    /// the app sends back to approve this very call. Live only.
    ApprovalNeeded {
        session: String,
        turn: String,
        call_id: String,
        name: String,
        approval: String,
        input: serde_json::Value,
    },
    ToolFinished {
        session: String,
        turn: String,
        call_id: String,
        name: String,
        retention: Retention,
        is_error: bool,
        ms: u64,
    },
    TurnCompleted {
        session: String,
        turn: String,
        model_calls: u32,
        committed_messages: usize,
    },
    TurnFailed {
        session: String,
        turn: String,
        error: String,
        committed_messages: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<FailureReason>,
    },
}

impl EventKind {
    /// Whether the event exists only for the live feed: never journaled,
    /// never in the JSONL file or OTLP.
    #[must_use]
    pub fn is_live_only(&self) -> bool {
        matches!(
            self,
            Self::TextDelta { .. }
                | Self::ToolInputDelta { .. }
                | Self::ToolInput { .. }
                | Self::ToolOutput { .. }
                | Self::ApprovalNeeded { .. }
        )
    }
}

/// Why a turn failed, when the cause is not an error to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    /// The turn was cancelled, by a caller or by shutdown.
    Cancelled,
}

/// How much of a tool result a `tool_output` live frame carries.
pub const TOOL_OUTPUT_LIVE_CHARS: usize = 4_000;

/// `text` cut to at most `limit` characters, on a character boundary.
pub fn live_excerpt(text: &str, limit: usize) -> String {
    text.char_indices()
        .nth(limit)
        .map_or_else(|| text.to_owned(), |(end, _)| text[..end].to_owned())
}
