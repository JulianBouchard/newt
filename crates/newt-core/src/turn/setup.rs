use std::collections::{HashMap, HashSet};

use super::{Ending, TurnError, TurnInput, TurnSettings};
use crate::capability::Capability;
use crate::checkpoint::CHECKPOINT;
use crate::event::{Event, EventKind};
use crate::message::Message;
use crate::prompt::ToolSpec;
use crate::tools::{BuiltinTools, ENDS_TURN_NOTE, Extensions, Retention, ToolDef, builtin_tools};

pub(super) fn turn_started(
    input: &TurnInput<'_>,
    settings: &TurnSettings<'_>,
    ending: Ending<'_>,
) -> Event {
    Event::now(EventKind::TurnStarted {
        session: input.session.to_owned(),
        turn: input.turn.to_owned(),
        model: settings.model.to_owned(),
        reset: settings.reset,
        history_messages: input.history.len(),
        events: input.events.len(),
        compaction: ending.is_compaction(),
    })
}

/// The turn's opening note: what each capability opens it with, in order,
/// then the context its server gave for the turn.
pub(super) async fn turn_context(
    capabilities: &[&dyn Capability],
    context: Option<String>,
) -> Option<String> {
    let openings =
        futures_util::future::join_all(capabilities.iter().map(|capability| capability.opening()))
            .await;
    let parts: Vec<String> = openings.into_iter().chain([context]).flatten().collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// The system prompt with each capability's text after it.
pub(super) fn with_capability_text(system: &str, capabilities: &[&dyn Capability]) -> String {
    capabilities
        .iter()
        .filter_map(|capability| capability.system())
        .fold(system.to_owned(), |mut out, part| {
            out.push_str("\n\n");
            out.push_str(&part);
            out
        })
}

pub(super) fn initial_scratch(
    context: Option<String>,
    events: Vec<Message>,
) -> (Vec<Message>, HashSet<usize>) {
    let mut scratch = Vec::with_capacity(events.len() + 1);
    let mut harness_notes = HashSet::new();
    if let Some(context) = context.filter(|context| !context.trim().is_empty()) {
        harness_notes.insert(0);
        scratch.push(Message::user_text(context));
    }
    scratch.extend(events);
    (scratch, harness_notes)
}

pub(super) struct ToolTable<'a> {
    pub(super) specs: Vec<ToolSpec>,
    pub(super) retention: HashMap<String, Retention>,
    pub(super) extensions: HashMap<String, Extensions>,
    pub(super) ends_turn: HashSet<String>,
    pub(super) idempotent: HashSet<String>,
    pub(super) needs_approval: HashSet<String>,
    pub(super) capabilities: Vec<&'a dyn Capability>,
    pub(super) owners: HashMap<String, usize>,
}

/// The turn's tools: its own, then the capabilities' that the agent's
/// `builtin_tools` keeps, then the servers'. A capability whose tools were
/// all left out takes no part in the turn; one with no tools takes part.
pub(super) fn tool_table<'a>(
    external_tools: &[ToolDef],
    capabilities: &[&'a dyn Capability],
    ending: Ending<'_>,
    builtin: BuiltinTools,
) -> Result<ToolTable<'a>, TurnError> {
    let compacting = ending.is_compaction();
    let mut offered = Vec::new();
    let mut owners = HashMap::new();
    let mut capability_tools = Vec::new();
    for &capability in capabilities {
        let tools = capability.tools();
        let has_tools = !tools.is_empty();
        let kept: Vec<ToolDef> = tools
            .into_iter()
            .filter(|tool| builtin.offers(&tool.spec.name))
            .collect();
        if has_tools && kept.is_empty() {
            continue;
        }
        for tool in &kept {
            owners.insert(tool.spec.name.clone(), offered.len());
        }
        offered.push(capability);
        capability_tools.extend(kept);
    }
    let tools: Vec<ToolDef> = builtin_tools(ending.end_turn_must_record())
        .into_iter()
        .filter(|tool| {
            builtin.offers(&tool.spec.name) || (compacting && tool.spec.name == CHECKPOINT)
        })
        .chain(capability_tools)
        .chain(external_tools.iter().cloned())
        .collect();
    let mut retention = HashMap::new();
    let mut extensions = HashMap::new();
    let mut ends_turn = HashSet::new();
    let mut idempotent = HashSet::new();
    let mut needs_approval = HashSet::new();
    for tool in &tools {
        if retention
            .insert(tool.spec.name.clone(), tool.retention)
            .is_some()
        {
            return Err(TurnError::DuplicateTool(tool.spec.name.clone()));
        }
        if !tool.extensions.is_empty() {
            extensions.insert(tool.spec.name.clone(), tool.extensions.clone());
        }
        if tool.ends_turn {
            ends_turn.insert(tool.spec.name.clone());
        }
        if tool.idempotent {
            idempotent.insert(tool.spec.name.clone());
        }
        if tool.needs_approval {
            needs_approval.insert(tool.spec.name.clone());
        }
    }
    let specs = tools
        .into_iter()
        .map(|tool| {
            let mut spec = tool.spec;
            if tool.ends_turn {
                spec.description.push_str(ENDS_TURN_NOTE);
            }
            spec
        })
        .collect();
    Ok(ToolTable {
        specs,
        retention,
        extensions,
        ends_turn,
        idempotent,
        needs_approval,
        capabilities: offered,
        owners,
    })
}
