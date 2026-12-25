use super::calls::record_output;
use crate::approval::approval_id;
use crate::checkpoint::{CHECKPOINT, Checkpoint};
use crate::event::{Event, EventKind};
use crate::journal::{Journal, Replay};
use crate::message::ToolCall;
use crate::sink::EventSink;
use crate::tools::{END_TURN, EndTurn, Retention, ToolOutput};
use crate::turn::TurnContext;

pub(super) const END_TURN_BLOCKED: &str = "Turn not ended: a tool call in this response failed. Deal with the failure, then call end_turn again.";
const END_TURN_REPEATED: &str = "Only one end_turn per response; this one was ignored.";
pub(super) const OUTWARD_SKIPPED: &str =
    "Not run: an earlier outward call in this response failed, so later ones were skipped.";
pub(super) const NOT_STARTED: &str = "Not run: the turn was cancelled before this call started.";
const CHECKPOINT_OUTSIDE: &str = "Only call checkpoint when newt asks you to compact.";
const CHECKPOINT_ALONE: &str =
    "Call checkpoint on its own, after your saves have succeeded, not alongside other calls.";
const INTERRUPTED: &str = "Interrupted: newt stopped while this call was running, so it may or may not have taken effect. Check the current state before calling it again.";
const NO_SENDS_WHILE_COMPACTING: &str = "Not run: nothing is sent while compacting.";
const NO_APPROVALS_WHILE_COMPACTING: &str =
    "Not run: this tool needs the person's approval, which nobody is asked for while compacting.";
const END_TURN_WHILE_COMPACTING: &str = "Compaction ends with checkpoint, not end_turn.";

pub(super) enum Plan {
    Done(ToolOutput, u64),
    Capability(usize),
    Concurrent,
    Outward,
}

pub(super) fn failure(content: impl Into<String>) -> ToolOutput {
    ToolOutput::error(content)
}

fn success(content: impl Into<String>) -> ToolOutput {
    ToolOutput::ok(content)
}

pub(super) struct Planned {
    pub(super) plans: Vec<Plan>,
    pub(super) end: Option<EndTurn>,
    pub(super) end_slot: Option<usize>,
    pub(super) checkpoint: Option<Checkpoint>,
}

pub(super) fn plan_calls(
    tool_calls: &[ToolCall],
    context: &TurnContext<'_>,
    replay: &Replay,
    sink: &dyn EventSink,
    journal: &impl Journal,
) -> Planned {
    let mut end = None;
    let mut end_slot = None;
    let mut checkpoint = None;
    let plans = tool_calls
        .iter()
        .enumerate()
        .map(|(slot, call)| {
            if let Some(raw) = call.invalid_arguments() {
                return Plan::Done(
                    failure(format!(
                        "The arguments for {} were not a complete JSON object (possibly cut off by the output limit): call it again. Received: {raw}",
                        call.name
                    )),
                    0,
                );
            }
            let may_run = !context.needs_approval.contains(&call.name)
                || context.approvals.take(&approval_id(context.ids.session, call));
            if let Some(output) = replay.output(&call.id) {
                if let Some(capability) = context.owner(&call.name) {
                    capability.replayed(call, output);
                }
                return Plan::Done(output.clone(), 0);
            }
            if !may_run {
                return Plan::Done(ask_first(call, context, replay, sink, journal), 0);
            }
            if !context.retention.contains_key(&call.name) {
                return Plan::Done(failure(format!("unknown tool `{}`", call.name)), 0);
            }
            if let Some(&index) = context.owners.get(&call.name) {
                return Plan::Capability(index);
            }
            if call.name == CHECKPOINT {
                return Plan::Done(plan_checkpoint(call, tool_calls.len(), context, &mut checkpoint), 0);
            }
            if call.name == END_TURN {
                if context.ending.is_compaction() {
                    return Plan::Done(failure(END_TURN_WHILE_COMPACTING), 0);
                }
                if end_slot.is_some() {
                    return Plan::Done(failure(END_TURN_REPEATED), 0);
                }
                end_slot = Some(slot);
                return Plan::Done(
                    match EndTurn::parse(&call.arguments, context.ending.end_turn_must_record()) {
                        Ok(parsed) => {
                            end = Some(parsed);
                            success("Turn ended.")
                        }
                        Err(message) => failure(message),
                    },
                    0,
                );
            }
            match context.retention.get(&call.name) {
                Some(Retention::Outward) if context.ending.is_compaction() => {
                    Plan::Done(failure(NO_SENDS_WHILE_COMPACTING), 0)
                }
                Some(Retention::Outward) => Plan::Outward,
                Some(Retention::Durable)
                    if replay.started(&call.id)
                        && replay.task(&call.id).is_none()
                        && !context.idempotent.contains(&call.name) =>
                {
                    Plan::Done(failure(INTERRUPTED), 0)
                }
                _ => Plan::Concurrent,
            }
        })
        .collect();
    Planned {
        plans,
        end,
        end_slot,
        checkpoint,
    }
}

/// Asks the app to approve a call, and returns what the model is told. The
/// answer is journaled, so a call without one may have run before the tool
/// needed approval.
fn ask_first(
    call: &ToolCall,
    context: &TurnContext<'_>,
    replay: &Replay,
    sink: &dyn EventSink,
    journal: &impl Journal,
) -> ToolOutput {
    if context.ending.is_compaction() {
        return failure(NO_APPROVALS_WHILE_COMPACTING);
    }
    if replay.started(&call.id) {
        return failure(INTERRUPTED);
    }
    sink.emit(Event::now(EventKind::ApprovalNeeded {
        session: context.ids.session.to_owned(),
        turn: context.ids.turn.to_owned(),
        call_id: call.id.clone(),
        name: call.name.clone(),
        approval: approval_id(context.ids.session, call),
        input: call.arguments.clone(),
    }));
    let name = &call.name;
    let asked = failure(format!(
        "`{name}` needs the person's approval before it runs. Nothing was done yet. They can see this call and approve or decline it: tell them what it would do. Once they approve, call `{name}` again with exactly the same arguments."
    ));
    record_output(journal, call, &asked);
    asked
}

fn plan_checkpoint(
    call: &ToolCall,
    calls_in_step: usize,
    context: &TurnContext<'_>,
    accepted: &mut Option<Checkpoint>,
) -> ToolOutput {
    let Some(compaction) = context.ending.compaction() else {
        return failure(CHECKPOINT_OUTSIDE);
    };
    if calls_in_step != 1 {
        return failure(CHECKPOINT_ALONE);
    }
    match Checkpoint::accept(
        call,
        compaction.open_commitments,
        compaction.max_checkpoint_chars,
    ) {
        Ok(checkpoint) => {
            *accepted = Some(checkpoint);
            success("Checkpoint saved.")
        }
        Err(message) => failure(message),
    }
}
