//! Tools a turn offers: their definitions, what each call returns, the context a call
//! carries, and the [`ToolHost`] that runs the ones newt does not.

use std::future::Future;

use serde::{Deserialize, Serialize};

use crate::image::Image;
use crate::message::ToolCall;
use crate::prompt::ToolSpec;

/// Data a capability attaches to a tool, a result or a call, by key. The
/// turn carries it, journals it with a result, and never reads it.
pub type Extensions = serde_json::Map<String, serde_json::Value>;

mod builtin;
mod builtin_set;
mod end_turn;
#[cfg(test)]
mod fuzz;

pub use builtin::{BUILTINS, Builtin, END_TURN, builtin_tools};
pub use builtin_set::BuiltinTools;
pub use end_turn::{ENDS_TURN_NOTE, EndTurn};

const MODEL_NAMESPACE: &str = "functions.";

/// The tool a model meant: a name with the `functions.` namespace some models
/// add resolves to the tool without it, when only that one exists.
pub(crate) fn resolve_name(
    name: &str,
    retention: &std::collections::HashMap<String, Retention>,
) -> String {
    match name.strip_prefix(MODEL_NAMESPACE) {
        Some(bare) if !retention.contains_key(name) && retention.contains_key(bare) => {
            bare.to_owned()
        }
        _ => name.to_owned(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retention {
    Ephemeral,
    Durable,
    Outward,
}

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub spec: ToolSpec,
    pub retention: Retention,
    /// What capabilities need to know about the tool.
    pub extensions: Extensions,
    /// A successful call ends the turn once every call of its step succeeds.
    pub ends_turn: bool,
    /// A call repeated with the same idempotency key takes effect once, so a
    /// `durable` call interrupted by a crash is run again instead of reported.
    pub idempotent: bool,
    /// A call runs only once the person approved it ([`crate::approval`]).
    pub needs_approval: bool,
}

impl ToolDef {
    pub fn new(spec: ToolSpec, retention: Retention) -> Self {
        Self {
            spec,
            retention,
            extensions: Extensions::new(),
            ends_turn: false,
            idempotent: false,
            needs_approval: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    pub summary: Option<String>,
    /// Images the model sees with `content`, for this turn only. Each is an
    /// `[image]` in `content`, which is all that history can keep.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    /// Overrides the tool's [`ToolDef::ends_turn`] for this one call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_turn: Option<bool>,
    /// What the result tells capabilities, such as the pages it changed.
    #[serde(flatten)]
    pub extensions: Extensions,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            ..Self::default()
        }
    }

    /// A result history keeps as it is.
    pub fn kept(content: impl Into<String>) -> Self {
        let content = content.into();
        Self {
            summary: Some(content.clone()),
            ..Self::ok(content)
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            ..Self::default()
        }
    }
}

/// What a running call reports before it has a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    /// How far it got, in the words of the tool's server. Newt passes it to
    /// the live feed as `tool_progress`.
    Progress(String),
    /// The tool's server runs the call as a task with this id. Newt journals
    /// it, so a turn resumed after a crash waits for the task
    /// ([`CallContext::task`]) and does not call the tool again.
    Task(String),
}

/// Where a running call reports.
#[derive(Debug, Clone)]
pub struct Progress(pub tokio::sync::mpsc::UnboundedSender<Report>);

impl Progress {
    pub fn report(&self, message: impl Into<String>) {
        let _ = self.0.send(Report::Progress(message.into()));
    }

    pub fn task(&self, id: impl Into<String>) {
        let _ = self.0.send(Report::Task(id.into()));
    }
}

impl PartialEq for Progress {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Eq for Progress {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CallContext {
    pub idempotency_key: String,
    pub traceparent: Option<String>,
    /// What capabilities tell the call, such as the skills the turn loaded.
    pub extensions: Extensions,
    /// The task this call started before newt restarted. The host waits for
    /// it and does not call the tool again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip)]
    pub progress: Option<Progress>,
}

pub trait ToolHost: Send + Sync {
    fn call(
        &self,
        call: &ToolCall,
        context: &CallContext,
    ) -> impl Future<Output = ToolOutput> + Send;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoTools;

impl ToolHost for NoTools {
    fn call(
        &self,
        call: &ToolCall,
        _context: &CallContext,
    ) -> impl Future<Output = ToolOutput> + Send {
        std::future::ready(ToolOutput::error(format!("unknown tool `{}`", call.name)))
    }
}
