//! What an agent can do beyond the turn itself: reading pages, loading
//! skills, remembering facts. A turn is the engine plus a list of
//! capabilities, built for that turn and dropped after it.

use futures_util::future::BoxFuture;

use crate::message::ToolCall;
use crate::tools::{CallContext, Extensions, ToolDef, ToolOutput};

/// One result of a model step, as a capability sees it after the step ran.
#[derive(Debug)]
pub struct StepResult<'a> {
    pub call: &'a ToolCall,
    pub output: &'a mut ToolOutput,
    /// The called tool's extensions, when it has any.
    pub tool: Option<&'a Extensions>,
    /// The output came from the journal: the call ran before a crash.
    pub replayed: bool,
}

/// A set of tools with what they need around them. Its tools are
/// `ephemeral` or `durable`; sends belong to MCP servers. Its calls never
/// count as a turn's effects.
pub trait Capability: Send + Sync {
    /// The tools it offers. When it offers some and the agent's
    /// `builtin_tools` leaves none of them, the capability takes no part in
    /// the turn; one with no tools, only text, always takes part.
    fn tools(&self) -> Vec<ToolDef>;

    /// Text added to the end of the system prompt. It is part of the
    /// cached prefix, so it must not change between turns of a session.
    fn system(&self) -> Option<String> {
        None
    }

    /// Text that opens the turn, before the context its server gave. It
    /// may wait, and bounds its own wait.
    fn opening(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(std::future::ready(None))
    }

    /// Whether its outputs are journaled, so a turn resumed after a crash
    /// reuses them instead of running the call again.
    fn journals(&self) -> bool {
        true
    }

    /// Runs one of its own calls.
    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput>;

    /// A journaled output of one of its calls that the turn reused.
    fn replayed(&self, call: &ToolCall, output: &ToolOutput) {
        let _ = (call, output);
    }

    /// Adds what every call to an MCP server is told.
    fn call_context(&self, context: &mut CallContext) {
        let _ = context;
    }

    /// Sees every result of a model step once the step has run.
    fn after_step(&self, step: &mut [StepResult<'_>]) {
        let _ = step;
    }
}

impl std::fmt::Debug for dyn Capability + '_ {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Capability")
    }
}
