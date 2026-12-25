//! An agent's notes on one person: two short lists it edits with the `memory`
//! tool. Each checkpoint carries them word for word, so compaction never
//! rewrites them.

use serde::{Deserialize, Serialize};

pub const PROFILE_LIMIT: usize = 1375;
pub const NOTES_LIMIT: usize = 2200;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notes {
    /// Who the person is and how they want to be treated.
    #[serde(default)]
    pub profile: Vec<String>,
    /// Everything else worth keeping about them.
    #[serde(default)]
    pub notes: Vec<String>,
    /// Turns committed since the agent last reviewed these notes, when it
    /// does.
    #[serde(default)]
    pub turns_since_review: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Profile,
    Notes,
}

impl Target {
    #[must_use]
    pub const fn limit(self) -> usize {
        match self {
            Self::Profile => PROFILE_LIMIT,
            Self::Notes => NOTES_LIMIT,
        }
    }

    /// The target as the `memory` tool names it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Profile => "profile",
            Self::Notes => "notes",
        }
    }

    const fn title(self) -> &'static str {
        match self {
            Self::Profile => "Profile",
            Self::Notes => "Notes",
        }
    }
}

impl Notes {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.profile.is_empty() && self.notes.is_empty()
    }

    #[must_use]
    pub fn entries(&self, target: Target) -> &[String] {
        match target {
            Target::Profile => &self.profile,
            Target::Notes => &self.notes,
        }
    }

    fn entries_mut(&mut self, target: Target) -> &mut Vec<String> {
        match target {
            Target::Profile => &mut self.profile,
            Target::Notes => &mut self.notes,
        }
    }

    /// The characters the target's entries hold.
    #[must_use]
    pub fn chars(&self, target: Target) -> usize {
        self.entries(target)
            .iter()
            .map(|entry| entry.chars().count())
            .sum()
    }

    /// Adds an entry.
    ///
    /// # Errors
    ///
    /// The refusal the agent reads: an empty or repeated entry, or one that
    /// takes the target past its limit.
    pub fn add(&mut self, target: Target, content: &str) -> Result<(), String> {
        let content = entry(content)?;
        if self.entries(target).contains(&content) {
            return Err(format!("{} already holds that entry.", target.title()));
        }
        self.edited(target, |entries| entries.push(content))
    }

    /// Replaces the one entry that contains `old_text`.
    ///
    /// # Errors
    ///
    /// The refusal the agent reads: no entry or several match, the new entry
    /// is empty, or it takes the target past its limit.
    pub fn replace(&mut self, target: Target, old_text: &str, content: &str) -> Result<(), String> {
        let content = entry(content)?;
        let index = self.find(target, old_text)?;
        self.edited(target, |entries| entries[index] = content)
    }

    /// Removes the one entry that contains `old_text`.
    ///
    /// # Errors
    ///
    /// The refusal the agent reads: no entry or several match.
    pub fn remove(&mut self, target: Target, old_text: &str) -> Result<(), String> {
        let index = self.find(target, old_text)?;
        self.entries_mut(target).remove(index);
        Ok(())
    }

    fn find(&self, target: Target, old_text: &str) -> Result<usize, String> {
        let old_text = old_text.trim();
        if old_text.is_empty() {
            return Err("old_text must quote part of the entry to change.".to_owned());
        }
        let entries = self.entries(target);
        if let Some(index) = entries.iter().position(|kept| kept == old_text) {
            return Ok(index);
        }
        let mut matches = entries
            .iter()
            .enumerate()
            .filter(|(_, kept)| kept.contains(old_text));
        match (matches.next(), matches.next()) {
            (Some((index, _)), None) => Ok(index),
            (None, _) => Err(format!(
                "No entry in {} contains that text.\n{}",
                target.name(),
                self.listing(target)
            )),
            (Some(_), Some(_)) => Err(format!(
                "Several entries in {} contain that text: quote more of the one you mean.",
                target.name()
            )),
        }
    }

    fn edited(
        &mut self,
        target: Target,
        edit: impl FnOnce(&mut Vec<String>),
    ) -> Result<(), String> {
        let mut entries = self.entries(target).to_vec();
        edit(&mut entries);
        let chars: usize = entries.iter().map(|entry| entry.chars().count()).sum();
        if chars > target.limit() {
            return Err(format!(
                "That would put {} at {chars} of {} characters. Remove or shorten entries first, or save less.\n{}",
                target.name(),
                target.limit(),
                self.listing(target)
            ));
        }
        *self.entries_mut(target) = entries;
        Ok(())
    }

    /// The target's entries, headed by how full it is.
    #[must_use]
    pub fn listing(&self, target: Target) -> String {
        let mut out = format!(
            "{}, {} of {} characters:",
            target.title(),
            self.chars(target),
            target.limit()
        );
        let entries = self.entries(target);
        if entries.is_empty() {
            out.push_str("\n(empty)");
        }
        for entry in entries {
            out.push_str("\n- ");
            out.push_str(entry);
        }
        out
    }

    /// The notes as a checkpoint carries them; empty when there are none.
    #[must_use]
    pub fn render(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut out = String::from("<notes>\nYour notes on this person, kept word for word.\n");
        for target in [Target::Profile, Target::Notes] {
            let entries = self.entries(target);
            if entries.is_empty() {
                continue;
            }
            out.push_str(target.title());
            out.push_str(":\n");
            for entry in entries {
                out.push_str("- ");
                out.push_str(entry);
                out.push('\n');
            }
        }
        out.push_str("</notes>");
        out
    }
}

fn entry(content: &str) -> Result<String, String> {
    let content = content.trim();
    if content.is_empty() {
        return Err("An entry needs content.".to_owned());
    }
    Ok(content.to_owned())
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use super::*;

    #[test]
    fn edits_pick_one_entry_and_keep_each_list_under_its_limit() {
        let mut notes = Notes::default();
        notes.add(Target::Notes, " likes tea ").unwrap();
        notes.add(Target::Notes, "likes tea and coffee").unwrap();
        assert!(notes.add(Target::Notes, "likes tea").is_err());
        assert!(notes.add(Target::Notes, "  ").is_err());
        notes
            .replace(Target::Notes, "likes tea", "likes green tea")
            .unwrap();
        assert_eq!(notes.notes, ["likes green tea", "likes tea and coffee"]);
        assert!(
            notes
                .remove(Target::Notes, "likes")
                .unwrap_err()
                .contains("Several")
        );
        assert!(
            notes
                .remove(Target::Notes, "water")
                .unwrap_err()
                .contains("No entry")
        );
        notes.remove(Target::Notes, "coffee").unwrap();
        assert_eq!(notes.notes, ["likes green tea"]);

        notes
            .add(Target::Profile, &"x".repeat(PROFILE_LIMIT))
            .unwrap();
        let refused = notes.add(Target::Profile, "one more").unwrap_err();
        assert!(refused.contains("1383 of 1375"), "{refused}");
        assert_eq!(notes.profile.len(), 1);
        notes.add(Target::Notes, "fits in its own list").unwrap();
    }

    #[test]
    fn render_lists_only_what_is_there() {
        assert_eq!(Notes::default().render(), "");
        let notes = Notes {
            profile: vec!["Ana, data engineer".to_owned()],
            notes: Vec::new(),
            ..Notes::default()
        };
        assert_eq!(
            notes.render(),
            "<notes>\nYour notes on this person, kept word for word.\nProfile:\n- Ana, data engineer\n</notes>"
        );
    }
}
