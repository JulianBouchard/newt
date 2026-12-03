//! What an agent's turns can do beyond the turn itself, built for each turn
//! from what its backend prepared.

use newt_capabilities::memory::Memory;
use newt_capabilities::skills::{SkillSource, Skills};
use newt_capabilities::workspace::Pages;
use newt_core::capability::Capability;

use crate::backend::Prepared;

impl<H: SkillSource> Prepared<H> {
    /// What the agent's turns can do beyond the turn itself: its pages,
    /// `remember` and its skills. The page index opens a turn only when the
    /// agent can read pages.
    pub(crate) fn capabilities(&self) -> TurnCapabilities<'_> {
        let index_wait = if self.settings.builtin_tools.offers("read_file") {
            self.settings.page_index_wait
        } else {
            std::time::Duration::ZERO
        };
        TurnCapabilities {
            pages: Pages::new(self.workspace.clone(), index_wait),
            skills: Skills::new(&self.skills, &self.host),
        }
    }
}

/// One turn's capabilities, built from what [`Backend::prepare`](crate::backend::Backend::prepare) returned.
#[derive(Debug)]
pub struct TurnCapabilities<'a> {
    pages: Pages,
    skills: Skills<'a>,
}

impl TurnCapabilities<'_> {
    pub fn list(&self) -> [&dyn Capability; 3] {
        [&self.pages, &Memory, &self.skills]
    }
}
