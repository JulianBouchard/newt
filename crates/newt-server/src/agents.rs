//! What newt does differently from one agent to the next.

use std::collections::HashMap;
use std::sync::Arc;

use crate::runner::capabilities::MemoryLevel;
use crate::runner::dry_run::DryRun;
use crate::store::LiveDetail;

/// One agent's options, each as its `[agents.<name>]` setting describes it.
#[derive(Debug, Clone, Default)]
pub struct AgentOptions {
    /// The live feed carries the event's text and what the model writes, as
    /// it writes it. `/chat` needs it.
    pub live_stream: bool,
    /// The live feed's `received` frames carry the event's `meta`.
    pub live_meta: bool,
    /// The agent can set timers for its own session.
    pub timers: bool,
    /// How the agent's writes are answered when they must not run.
    pub dry_run: Option<DryRun>,
    pub memory: MemoryLevel,
}

impl AgentOptions {
    pub(crate) const fn live_detail(&self) -> LiveDetail {
        LiveDetail {
            meta: self.live_meta,
            text: self.live_stream,
        }
    }
}

/// Every agent's options. The runner and the HTTP API take the same ones.
#[derive(Debug, Clone, Default)]
pub struct Agents(Arc<HashMap<String, AgentOptions>>);

impl Agents {
    /// The agent's options, the defaults for one that has none.
    #[must_use]
    pub fn get(&self, agent: &str) -> &AgentOptions {
        static DEFAULT: AgentOptions = AgentOptions {
            live_stream: false,
            live_meta: false,
            timers: false,
            dry_run: None,
            memory: MemoryLevel::Remember,
        };
        self.0.get(agent).unwrap_or(&DEFAULT)
    }
}

impl<Name: Into<String>> FromIterator<(Name, AgentOptions)> for Agents {
    fn from_iter<I: IntoIterator<Item = (Name, AgentOptions)>>(agents: I) -> Self {
        let agents = agents.into_iter();
        Self(Arc::new(
            agents
                .map(|(name, options)| (name.into(), options))
                .collect(),
        ))
    }
}
