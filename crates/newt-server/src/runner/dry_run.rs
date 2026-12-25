//! A dry run: an agent that reads from its servers and changes nothing on
//! them, for trying a new prompt or model on real conversations.

use std::collections::BTreeMap;

use newt_core::message::ToolCall;
use newt_core::tools::{CallContext, Retention, ToolDef, ToolHost, ToolOutput};

const DONE: &str = "Done.";

/// How an agent on a dry run is answered. Its `ephemeral` tools run; the
/// others are answered and never called.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DryRun {
    /// The answer to every call of a tool, by name, which then never runs
    /// whatever its retention. A tool without one is answered `Done.`
    pub answers: BTreeMap<String, String>,
}

/// The session a dry run's agent core is told about: `ana~2` is a copy of
/// `ana`, so the agent reads what `ana` would.
pub(crate) fn original(key: &str) -> &str {
    key.split_once('~').map_or(key, |(original, _)| original)
}

/// A turn's tool host, with the agent's dry run in front when it has one.
pub(crate) struct DryRunHost<'a, H> {
    pub(crate) host: &'a H,
    pub(crate) dry_run: Option<&'a DryRun>,
    pub(crate) tools: &'a [ToolDef],
}

impl<H> DryRunHost<'_, H> {
    fn answer(&self, name: &str) -> Option<&str> {
        let dry_run = self.dry_run?;
        if let Some(answer) = dry_run.answers.get(name) {
            return Some(answer);
        }
        let reads = self
            .tools
            .iter()
            .any(|tool| tool.spec.name == name && tool.retention == Retention::Ephemeral);
        (!reads).then_some(DONE)
    }
}

impl<H: ToolHost> ToolHost for DryRunHost<'_, H> {
    async fn call(&self, call: &ToolCall, context: &CallContext) -> ToolOutput {
        match self.answer(&call.name) {
            Some(answer) => ToolOutput {
                summary: Some(answer.to_owned()),
                ..ToolOutput::ok(answer)
            },
            None => self.host.call(call, context).await,
        }
    }
}
