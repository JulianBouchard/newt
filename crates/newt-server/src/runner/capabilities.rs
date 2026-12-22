//! What an agent's turns can do beyond the turn itself, built for each turn
//! from what its backend prepared and from the capabilities the runner was
//! given.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use newt_capabilities::memory::Memory;
use newt_capabilities::notes::{NotesStore, NotesTool};
use newt_capabilities::skills::{SkillSource, Skills};
use newt_capabilities::workspace::Pages;
use newt_core::capability::Capability;
use newt_core::notes::Notes;
use serde::Deserialize;

use crate::backend::Prepared;
use crate::sessions::{CommitError, Lease};
use crate::store::Store;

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
}

impl MemoryLevel {
    /// The capability that gives a turn this memory.
    #[must_use]
    pub fn capability(self, store: &Store, lease: &Lease) -> Option<Box<dyn Capability>> {
        match self {
            Self::None => None,
            Self::Remember => Some(Box::new(Memory)),
            Self::Notes => Some(Box::new(NotesTool::new(SessionNotes {
                store: store.clone(),
                lease: lease.clone(),
            }))),
        }
    }
}

/// One session's notes in the store, written under the turn's lease.
struct SessionNotes {
    store: Store,
    lease: Lease,
}

impl NotesStore for SessionNotes {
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
    /// memory, its skills, then what each source adds. The page index opens
    /// a turn only when the agent can read pages.
    pub(crate) fn capabilities(
        &self,
        sources: &[Arc<dyn CapabilitySource>],
        turn: TurnScope<'_>,
        memory: Option<Box<dyn Capability>>,
    ) -> TurnCapabilities<'_> {
        let index_wait = if self.settings.builtin_tools.offers("read_file") {
            self.settings.page_index_wait
        } else {
            std::time::Duration::ZERO
        };
        TurnCapabilities {
            pages: Pages::new(self.workspace.clone(), index_wait),
            memory,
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
    memory: Option<Box<dyn Capability>>,
    skills: Option<Skills<'a>>,
    added: Vec<Box<dyn Capability>>,
}

impl std::fmt::Debug for TurnCapabilities<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TurnCapabilities")
            .field("pages", &self.pages)
            .field("memory", &self.memory.is_some())
            .field("skills", &self.skills)
            .field("added", &self.added.len())
            .finish()
    }
}

impl TurnCapabilities<'_> {
    pub fn list(&self) -> Vec<&dyn Capability> {
        std::iter::once(&self.pages as &dyn Capability)
            .chain(self.memory.as_deref())
            .chain(self.skills.as_ref().map(|skills| skills as &dyn Capability))
            .chain(self.added.iter().map(|added| &**added))
            .collect()
    }
}
