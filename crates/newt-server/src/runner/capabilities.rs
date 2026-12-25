//! What an agent's turns can do beyond the turn itself, built for each turn
//! from what its backend prepared and from the capabilities the runner was
//! given.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use newt_capabilities::history_search::{HistorySearch, HistorySource};
use newt_capabilities::memory::Memory;
use newt_capabilities::notes::{NotesStore, NotesTool};
use newt_capabilities::skills::{SkillSource, Skills};
use newt_capabilities::timers::{AgentTimer, TimerStore, Timers};
use newt_capabilities::workspace::Pages;
use newt_core::capability::Capability;
use newt_core::message::{Message, ToolCall};
use newt_core::notes::Notes;
use newt_core::tools::{ToolDef, ToolOutput};
use serde::Deserialize;
use serde_json::json;

use crate::backend::Prepared;
use crate::sessions::{CommitError, Lease};
use crate::store::timers::{SetTimerError, Timer};
use crate::store::{InboundKind, Policy, Priority, Store};

/// What an agent keeps between turns beyond its conversation: its `memory`
/// setting in the server config.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryLevel {
    /// Only the conversation and the checkpoints that sum it up.
    None,
    /// The `remember` tool: a fact lives in history until a checkpoint sums
    /// it up.
    #[default]
    Remember,
    /// The `memory` tool over notes on the person, which every checkpoint
    /// carries word for word.
    Notes,
    /// `Notes`, with `search_history` over the whole conversation and a
    /// review of the notes every ten turns.
    #[serde(rename = "notes+")]
    NotesPlus,
}

impl MemoryLevel {
    /// Whether the agent keeps notes on the person.
    #[must_use]
    pub const fn keeps_notes(self) -> bool {
        matches!(self, Self::Notes | Self::NotesPlus)
    }

    /// The capabilities that give a turn this memory.
    #[must_use]
    pub fn capabilities(self, store: &Store, lease: &Lease) -> Vec<Box<dyn Capability>> {
        let session = || LeasedSession {
            store: store.clone(),
            lease: lease.clone(),
        };
        match self {
            Self::None => Vec::new(),
            Self::Remember => vec![Box::new(Memory)],
            Self::Notes => vec![Box::new(NotesTool::new(session()))],
            Self::NotesPlus => vec![
                Box::new(NotesTool::new(session())),
                Box::new(HistorySearch::new(session())),
            ],
        }
    }
}

/// One session in the store: its history to search, its timers, and its
/// notes, written under the turn's lease.
struct LeasedSession {
    store: Store,
    lease: Lease,
}

impl HistorySource for LeasedSession {
    fn messages(&self) -> BoxFuture<'_, Result<Vec<Message>, String>> {
        Box::pin(async move {
            self.store
                .conversation(&self.lease.agent, &self.lease.key)
                .await
                .map_err(|error| {
                    tracing::warn!(agent = %self.lease.agent, key = %self.lease.key, %error, "reading history failed");
                    "newt could not read the conversation.".to_owned()
                })
        })
    }
}

impl NotesStore for LeasedSession {
    fn load(&self) -> BoxFuture<'_, Result<Notes, String>> {
        Box::pin(async move {
            self.store
                .notes(&self.lease.agent, &self.lease.key)
                .await
                .map_err(|error| {
                    tracing::warn!(agent = %self.lease.agent, key = %self.lease.key, %error, "reading notes failed");
                    "newt could not read your notes; nothing changed.".to_owned()
                })
        })
    }

    fn save(&self, notes: Notes) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            match self.store.set_notes(&self.lease, notes).await {
                Ok(()) => Ok(()),
                Err(CommitError::Fenced) => {
                    Err("Another newt took over this session; nothing was saved.".to_owned())
                }
                Err(CommitError::Store(error)) => {
                    tracing::warn!(agent = %self.lease.agent, key = %self.lease.key, %error, "saving notes failed");
                    Err("newt could not save your notes; nothing changed.".to_owned())
                }
            }
        })
    }
}

/// The timer tools over the leased session.
pub(crate) fn timers(store: &Store, lease: &Lease, turn: &str) -> Box<dyn Capability> {
    let session = LeasedSession {
        store: store.clone(),
        lease: lease.clone(),
    };
    Box::new(Timers::new(session, turn.to_owned()))
}

/// Sets the agent's timers apart from the application's: the agent sees and
/// cancels only its own.
const AGENT_TIMER: &str = "agent-";

impl TimerStore for LeasedSession {
    fn list(&self) -> BoxFuture<'_, Result<Vec<AgentTimer>, String>> {
        Box::pin(async move {
            let timers = self
                .store
                .timers(&self.lease.agent, &self.lease.key)
                .await
                .map_err(|error| {
                    tracing::warn!(agent = %self.lease.agent, key = %self.lease.key, %error, "reading timers failed");
                    "newt could not read your timers.".to_owned()
                })?;
            Ok(timers.iter().filter_map(agent_timer).collect())
        })
    }

    fn set(&self, timer: AgentTimer) -> BoxFuture<'_, Result<(), String>> {
        let ending = if timer.repeat.is_some() {
            "If nothing is left to do this time, do nothing. It goes off again until you cancel it, so cancel it once it is no longer wanted."
        } else {
            "If nothing is left to do, do nothing."
        };
        let timer = Timer {
            images: Vec::new(),
            id: format!("{AGENT_TIMER}{}", timer.id),
            due_at: timer.due_at,
            repeat: timer.repeat,
            kind: InboundKind::Signal,
            policy: Policy::Queue,
            priority: Priority::Background,
            text: format!(
                "A timer you set went off: {}\n\nThings may have changed since you set it, so check before you act. {ending}",
                timer.note
            ),
            meta: Some(json!({ "timer": { "id": timer.id, "note": timer.note } })),
        };
        Box::pin(async move {
            match self
                .store
                .set_timer(&self.lease.agent, &self.lease.key, timer)
                .await
            {
                Ok(()) => Ok(()),
                Err(error @ SetTimerError::Full) => Err(format!("{error}; cancel one first.")),
                Err(SetTimerError::Store(error)) => {
                    tracing::warn!(agent = %self.lease.agent, key = %self.lease.key, %error, "setting a timer failed");
                    Err("newt could not set the timer.".to_owned())
                }
            }
        })
    }

    fn cancel(&self, id: String) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async move {
            self.store
                .delete_timer(
                    &self.lease.agent,
                    &self.lease.key,
                    &format!("{AGENT_TIMER}{id}"),
                )
                .await
                .map_err(|error| {
                    tracing::warn!(agent = %self.lease.agent, key = %self.lease.key, %error, "cancelling a timer failed");
                    "newt could not cancel the timer.".to_owned()
                })
        })
    }
}

/// The timer as the agent set it; `None` for one the application set.
fn agent_timer(timer: &Timer) -> Option<AgentTimer> {
    Some(AgentTimer {
        id: timer.id.strip_prefix(AGENT_TIMER)?.to_owned(),
        due_at: timer.due_at,
        repeat: timer.repeat.clone(),
        note: timer.meta.as_ref()?["timer"]["note"].as_str()?.to_owned(),
    })
}

/// The turn a capability is built for.
#[derive(Debug, Clone, Copy)]
pub struct TurnScope<'a> {
    pub agent: &'a str,
    pub key: &'a str,
    pub turn_id: &'a str,
}

/// Adds a capability to every turn: tools, text for the system prompt, an
/// opening for the turn, a look at each step's results. It is built for
/// each turn and dropped after it, so it can hold what one session needs.
pub trait CapabilitySource: Send + Sync {
    /// The capability for this turn, or `None` to stay out of it, for an
    /// agent it does not serve.
    fn for_turn(&self, turn: TurnScope<'_>) -> Option<Box<dyn Capability>>;
}

impl<H: SkillSource> Prepared<H> {
    /// What the agent's turns can do beyond the turn itself: its pages, its
    /// memory, its timers, its skills, then what each source adds. The page index opens
    /// a turn only when the agent can read pages.
    pub(crate) fn capabilities(
        &self,
        sources: &[Arc<dyn CapabilitySource>],
        turn: TurnScope<'_>,
        memory: Vec<Box<dyn Capability>>,
        timers: Option<Box<dyn Capability>>,
    ) -> TurnCapabilities<'_> {
        let index_wait = if self.settings.builtin_tools.offers("read_file") {
            self.settings.page_index_wait
        } else {
            std::time::Duration::ZERO
        };
        TurnCapabilities {
            pages: Pages::new(self.workspace.clone(), index_wait),
            memory,
            timers,
            skills: (!self.skills.is_empty()).then(|| Skills::new(&self.skills, &self.host)),
            added: sources
                .iter()
                .filter_map(|source| source.for_turn(turn))
                .collect(),
        }
    }
}

/// One turn's capabilities, built from what [`Backend::prepare`](crate::backend::Backend::prepare) returned.
pub struct TurnCapabilities<'a> {
    pages: Pages,
    memory: Vec<Box<dyn Capability>>,
    timers: Option<Box<dyn Capability>>,
    skills: Option<Skills<'a>>,
    added: Vec<Box<dyn Capability>>,
}

impl std::fmt::Debug for TurnCapabilities<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TurnCapabilities")
            .field("pages", &self.pages)
            .field("memory", &self.memory.len())
            .field("timers", &self.timers.is_some())
            .field("skills", &self.skills)
            .field("added", &self.added.len())
            .finish()
    }
}

/// A capability in a turn that must not act: the prompt is the
/// same, and its calls are refused.
struct Refused(Box<dyn Capability>);

impl Capability for Refused {
    fn tools(&self) -> Vec<ToolDef> {
        self.0.tools()
    }

    fn system(&self) -> Option<String> {
        self.0.system()
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        Box::pin(std::future::ready(refused_in_review(call)))
    }
}

/// The answer to a call that would act during a review of the notes.
pub(crate) fn refused_in_review(call: &ToolCall) -> ToolOutput {
    ToolOutput::error(format!(
        "`{}` does not run while you review your notes; only the memory tool changes anything now.",
        call.name
    ))
}

impl TurnCapabilities<'_> {
    /// The same capabilities with the timers and what the sources added
    /// refusing their calls.
    pub(crate) fn for_review(mut self) -> Self {
        self.timers = self
            .timers
            .map(|timers| Box::new(Refused(timers)) as Box<dyn Capability>);
        self.added = self
            .added
            .into_iter()
            .map(|added| Box::new(Refused(added)) as Box<dyn Capability>)
            .collect();
        self
    }

    pub fn list(&self) -> Vec<&dyn Capability> {
        std::iter::once(&self.pages as &dyn Capability)
            .chain(self.memory.iter().map(|memory| &**memory))
            .chain(self.timers.as_deref())
            .chain(self.skills.as_ref().map(|skills| skills as &dyn Capability))
            .chain(self.added.iter().map(|added| &**added))
            .collect()
    }
}
