//! `memory`: the agent's notes on the person it talks to, kept outside the
//! conversation and carried word for word by every checkpoint.

use futures_util::future::BoxFuture;
use newt_core::capability::Capability;
use newt_core::message::ToolCall;
use newt_core::notes::{NOTES_LIMIT, Notes, PROFILE_LIMIT, Target};
use newt_core::prompt::ToolSpec;
use newt_core::tools::{Retention, ToolDef, ToolOutput};
use serde::Deserialize;
use serde_json::json;

pub const MEMORY: &str = "memory";

/// Where one session's notes are kept.
pub trait NotesStore: Send + Sync {
    /// # Errors
    ///
    /// Why the notes could not be read, as the agent will read it.
    fn load(&self) -> BoxFuture<'_, Result<Notes, String>>;

    /// # Errors
    ///
    /// Why the notes could not be saved, as the agent will read it.
    fn save(&self, notes: Notes) -> BoxFuture<'_, Result<(), String>>;
}

/// The `memory` tool over one session's notes. Its calls in a turn run one
/// at a time, so two edits in one step never overwrite each other.
pub struct NotesTool<S> {
    store: S,
    one_at_a_time: tokio::sync::Mutex<()>,
}

impl<S> std::fmt::Debug for NotesTool<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("NotesTool")
    }
}

impl<S: NotesStore> NotesTool<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            one_at_a_time: tokio::sync::Mutex::new(()),
        }
    }

    async fn edit(&self, call: &ToolCall) -> ToolOutput {
        let edit = match crate::parse::<Edit>(call) {
            Ok(edit) => edit,
            Err(message) => return ToolOutput::error(message),
        };
        let _turn = self.one_at_a_time.lock().await;
        let mut notes = match self.store.load().await {
            Ok(notes) => notes,
            Err(message) => return ToolOutput::error(message),
        };
        if let Err(refusal) = edit.apply(&mut notes) {
            return ToolOutput::error(refusal);
        }
        let listing = notes.listing(edit.target);
        if let Err(message) = self.store.save(notes).await {
            return ToolOutput::error(message);
        }
        ToolOutput {
            summary: Some(format!(
                "Saved: {} {}.",
                edit.action.done(),
                edit.target.name()
            )),
            ..ToolOutput::ok(listing)
        }
    }
}

impl<S: NotesStore> Capability for NotesTool<S> {
    fn tools(&self) -> Vec<ToolDef> {
        vec![ToolDef::new(
            ToolSpec {
                name: MEMORY.to_owned(),
                description: format!(
                    "Edit your notes on this person. They outlast the conversation: every checkpoint carries them word for word, so they are what you still know once older messages are compacted away. profile: who they are and how they want to be treated, at most {PROFILE_LIMIT} characters. notes: anything else worth keeping, such as standing decisions, constraints in their words and commitments you made, at most {NOTES_LIMIT} characters. add saves a new entry; replace and remove change the one entry that contains old_text. A write past the limit is refused: shorten or remove entries first. Facts the workspace already shows need no note."
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["add", "replace", "remove"] },
                        "target": { "type": "string", "enum": ["profile", "notes"] },
                        "content": { "type": "string", "description": "The entry, for add and replace." },
                        "old_text": { "type": "string", "description": "Part of the entry to change, for replace and remove." },
                    },
                    "required": ["action", "target"],
                }),
            },
            Retention::Durable,
        )]
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        Box::pin(self.edit(call))
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Add,
    Replace,
    Remove,
}

impl Action {
    const fn done(self) -> &'static str {
        match self {
            Self::Add => "added to",
            Self::Replace => "replaced in",
            Self::Remove => "removed from",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    action: Action,
    target: Target,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    old_text: Option<String>,
}

impl Edit {
    fn apply(&self, notes: &mut Notes) -> Result<(), String> {
        let content = || {
            self.content
                .as_deref()
                .ok_or_else(|| "add and replace need content.".to_owned())
        };
        let old_text = || {
            self.old_text
                .as_deref()
                .ok_or_else(|| "replace and remove need old_text.".to_owned())
        };
        match self.action {
            Action::Add => notes.add(self.target, content()?),
            Action::Replace => notes.replace(self.target, old_text()?, content()?),
            Action::Remove => notes.remove(self.target, old_text()?),
        }
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Kept(Mutex<Notes>);

    impl NotesStore for &Kept {
        fn load(&self) -> BoxFuture<'_, Result<Notes, String>> {
            let notes = self.0.lock().unwrap().clone();
            Box::pin(std::future::ready(Ok(notes)))
        }

        fn save(&self, notes: Notes) -> BoxFuture<'_, Result<(), String>> {
            *self.0.lock().unwrap() = notes;
            Box::pin(std::future::ready(Ok(())))
        }
    }

    fn call(arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c1".to_owned(),
            name: MEMORY.to_owned(),
            arguments,
        }
    }

    #[tokio::test]
    async fn edits_save_and_show_the_list_they_changed() {
        let kept = Kept::default();
        let tool = NotesTool::new(&kept);
        let added = tool
            .call(&call(
                json!({ "action": "add", "target": "profile", "content": "Ana, data engineer" }),
            ))
            .await;
        assert!(!added.is_error);
        assert_eq!(added.summary.as_deref(), Some("Saved: added to profile."));
        assert_eq!(
            added.content,
            "Profile, 18 of 1375 characters:\n- Ana, data engineer"
        );

        let refused = tool
            .call(&call(
                json!({ "action": "replace", "target": "profile", "content": "x" }),
            ))
            .await;
        assert!(refused.is_error);
        assert_eq!(refused.content, "replace and remove need old_text.");
        let unknown = tool
            .call(&call(
                json!({ "action": "add", "target": "profile", "content": "x", "extra": 1 }),
            ))
            .await;
        assert!(unknown.is_error);

        let removed = tool
            .call(&call(
                json!({ "action": "remove", "target": "profile", "old_text": "Ana" }),
            ))
            .await;
        assert_eq!(removed.content, "Profile, 0 of 1375 characters:\n(empty)");
        assert!(kept.0.lock().unwrap().is_empty());
    }
}
