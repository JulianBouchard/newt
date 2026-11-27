//! Skills: instructions for one kind of task, listed in the system prompt
//! and loaded with `load_skill` for the turn.

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard};

use futures_util::future::BoxFuture;
use newt_core::capability::Capability;
use newt_core::message::ToolCall;
use newt_core::prompt::ToolSpec;
use newt_core::tools::{CallContext, NoTools, Retention, ToolDef, ToolOutput};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const LOAD_SKILL: &str = "load_skill";
/// The skills a call's turn has loaded, as every MCP call is told them.
pub const SKILLS_LOADED: &str = "newt/skills_loaded";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub content: String,
    /// The MCP server that serves this skill. Its content is fetched through
    /// [`SkillSource::load`] when the model loads it, and `content` is empty.
    #[serde(skip)]
    pub served_by: Option<String>,
}

impl Skill {
    pub fn inline(name: &str, description: &str, content: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            content: content.to_owned(),
            served_by: None,
        }
    }
}

fn load_skill_tool(skills: &[Skill]) -> ToolDef {
    let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
    let mut properties = json!({ "name": { "type": "string", "enum": names } });
    if skills.iter().any(|skill| skill.served_by.is_some()) {
        properties["file"] = json!({
            "type": "string",
            "description": "A file the loaded skill lists, relative to the skill, such as references/guide.md. Omit it to load the skill itself.",
        });
    }
    ToolDef::new(
        ToolSpec {
            name: LOAD_SKILL.to_owned(),
            description: "Load a skill: instructions for one kind of task, listed under <skills> in your instructions. Load it before doing the task it covers; it stays loaded for this turn only.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": properties,
                "required": ["name"],
            }),
        },
        Retention::Ephemeral,
    )
}

fn requested_file(call: &ToolCall) -> Option<&str> {
    call.arguments
        .get("file")
        .and_then(serde_json::Value::as_str)
}

fn served(call: &ToolCall, skills: &[Skill]) -> Option<usize> {
    let name = requested(call)?;
    skills
        .iter()
        .position(|skill| skill.name == name && skill.served_by.is_some())
}

fn index(skills: &[Skill]) -> String {
    let mut out = String::with_capacity(skills.len() * 80 + 80);
    out.push_str("<skills>\nLoad a skill with load_skill before doing what it covers.\n");
    for skill in skills {
        out.push_str("- ");
        out.push_str(&skill.name);
        out.push_str(": ");
        out.push_str(skill.description.trim());
        out.push('\n');
    }
    out.push_str("</skills>");
    out
}

fn requested(call: &ToolCall) -> Option<&str> {
    call.arguments
        .get("name")
        .and_then(serde_json::Value::as_str)
}

fn load(call: &ToolCall, skills: &[Skill]) -> ToolOutput {
    let Some(name) = requested(call) else {
        return ToolOutput::error("load_skill needs the skill's name");
    };
    match skills.iter().find(|skill| skill.name == name) {
        Some(_) if requested_file(call).is_some() => {
            ToolOutput::error(format!("The skill `{name}` has no files besides itself."))
        }
        Some(skill) => ToolOutput::ok(skill.content.clone()),
        None => ToolOutput::error(format!("There is no skill named `{name}`.")),
    }
}

/// The skills a call's turn has loaded.
pub fn skills_loaded(context: &CallContext) -> Vec<String> {
    context
        .extensions
        .get(SKILLS_LOADED)
        .and_then(|loaded| serde_json::from_value(loaded.clone()).ok())
        .unwrap_or_default()
}

/// Where skills an MCP server serves are fetched from. The default serves
/// none.
pub trait SkillSource: Send + Sync {
    /// The skill, or one of its files when `file` is given.
    fn load<'a>(&'a self, skill: &'a Skill, file: Option<&'a str>) -> BoxFuture<'a, ToolOutput> {
        let _ = file;
        Box::pin(std::future::ready(ToolOutput::error(format!(
            "The skill `{}` cannot be loaded here.",
            skill.name
        ))))
    }
}

impl SkillSource for NoTools {}

/// The agent's skills for one turn: their index in the system prompt,
/// `load_skill`, and which ones the turn has loaded.
pub struct Skills<'a> {
    listed: &'a [Skill],
    source: &'a dyn SkillSource,
    loaded: Mutex<BTreeSet<String>>,
}

impl std::fmt::Debug for Skills<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Skills")
            .field("listed", &self.listed)
            .finish_non_exhaustive()
    }
}

impl<'a> Skills<'a> {
    pub fn new(skills: &'a [Skill], source: &'a dyn SkillSource) -> Self {
        Self {
            listed: skills,
            source,
            loaded: Mutex::new(BTreeSet::new()),
        }
    }

    fn loaded(&self) -> MutexGuard<'_, BTreeSet<String>> {
        match self.loaded.lock() {
            Ok(loaded) => loaded,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn mark_loaded(&self, call: &ToolCall, output: &ToolOutput) {
        if !output.is_error
            && let Some(name) = requested(call)
            && requested_file(call).is_none()
        {
            self.loaded().insert(name.to_owned());
        }
    }
}

impl Capability for Skills<'_> {
    fn tools(&self) -> Vec<ToolDef> {
        if self.listed.is_empty() {
            Vec::new()
        } else {
            vec![load_skill_tool(self.listed)]
        }
    }

    fn system(&self) -> Option<String> {
        (!self.listed.is_empty()).then(|| index(self.listed))
    }

    fn call<'b>(&'b self, call: &'b ToolCall) -> BoxFuture<'b, ToolOutput> {
        Box::pin(async move {
            let output = match served(call, self.listed) {
                Some(found) => {
                    self.source
                        .load(&self.listed[found], requested_file(call))
                        .await
                }
                None => load(call, self.listed),
            };
            self.mark_loaded(call, &output);
            output
        })
    }

    fn replayed(&self, call: &ToolCall, output: &ToolOutput) {
        self.mark_loaded(call, output);
    }

    fn call_context(&self, context: &mut CallContext) {
        let loaded: Vec<String> = self.loaded().iter().cloned().collect();
        context
            .extensions
            .insert(SKILLS_LOADED.to_owned(), json!(loaded));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skills() -> Vec<Skill> {
        vec![Skill::inline(
            "writing",
            "How to word a message to the person.",
            "Short sentences.",
        )]
    }

    #[test]
    fn the_index_lists_each_skill() {
        assert_eq!(
            index(&skills()),
            "<skills>\nLoad a skill with load_skill before doing what it covers.\n- writing: How to word a message to the person.\n</skills>"
        );
    }

    #[test]
    fn loading_returns_the_content_or_an_error() {
        let call = |name: &str| ToolCall {
            id: "s1".into(),
            name: LOAD_SKILL.into(),
            arguments: json!({ "name": name }),
        };
        assert_eq!(
            load(&call("writing"), &skills()).content,
            "Short sentences."
        );
        assert!(load(&call("nope"), &skills()).is_error);
    }
}
