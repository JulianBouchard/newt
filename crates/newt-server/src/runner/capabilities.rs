//! What an agent's turns can do beyond the turn itself, built for each turn
//! from what its backend prepared and from the capabilities the runner was
//! given.

use std::sync::Arc;

use newt_capabilities::memory::Memory;
use newt_capabilities::skills::{SkillSource, Skills};
use newt_capabilities::workspace::Pages;
use newt_core::capability::Capability;

use crate::backend::Prepared;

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
    /// What the agent's turns can do beyond the turn itself: its pages,
    /// `remember`, its skills, then what each source adds. The page index
    /// opens a turn only when the agent can read pages.
    pub(crate) fn capabilities(
        &self,
        sources: &[Arc<dyn CapabilitySource>],
        turn: TurnScope<'_>,
    ) -> TurnCapabilities<'_> {
        let index_wait = if self.settings.builtin_tools.offers("read_file") {
            self.settings.page_index_wait
        } else {
            std::time::Duration::ZERO
        };
        TurnCapabilities {
            pages: Pages::new(self.workspace.clone(), index_wait),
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
    skills: Option<Skills<'a>>,
    added: Vec<Box<dyn Capability>>,
}

impl std::fmt::Debug for TurnCapabilities<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TurnCapabilities")
            .field("pages", &self.pages)
            .field("skills", &self.skills)
            .field("added", &self.added.len())
            .finish()
    }
}

impl TurnCapabilities<'_> {
    pub fn list(&self) -> Vec<&dyn Capability> {
        let built_in: [&dyn Capability; 2] = [&self.pages, &Memory];
        built_in
            .into_iter()
            .chain(self.skills.as_ref().map(|skills| skills as &dyn Capability))
            .chain(self.added.iter().map(|added| &**added))
            .collect()
    }
}
