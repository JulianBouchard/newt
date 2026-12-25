use super::Timed;
use super::calls::{call_context, timed_call};
use super::plan::{NOT_STARTED, OUTWARD_SKIPPED, failure};
use crate::journal::{Journal, JournalEntry, Replay};
use crate::message::ToolCall;
use crate::tools::{Retention, ToolHost};
use crate::turn::{TurnContext, TurnDeps};

pub(super) async fn run_outward<M, H: ToolHost, S, J: Journal>(
    tool_calls: &[ToolCall],
    outward: &[usize],
    slots: &mut [Option<Timed>],
    context: &TurnContext<'_>,
    deps: &TurnDeps<'_, M, H, S, J>,
    replay: &Replay,
) {
    let mut skip_reason = None;
    for &slot in outward {
        let call = &tool_calls[slot];
        if skip_reason.is_none() && failed_before(slot, tool_calls, slots, context) {
            skip_reason = Some(OUTWARD_SKIPPED.to_owned());
        }
        if skip_reason.is_none() && deps.cancel.is_cancelled() {
            skip_reason = Some(NOT_STARTED.to_owned());
        }
        if skip_reason.is_none()
            && let Err(error) = deps
                .journal
                .append_and_wait(JournalEntry::OutwardIntent {
                    call_id: call.id.clone(),
                })
                .await
        {
            skip_reason = Some(format!("Not sent: {error}"));
        }
        let output = if let Some(reason) = &skip_reason {
            (failure(reason.clone()), 0)
        } else {
            timed_call(
                deps.host,
                call,
                &call_context(context, call, replay.task(&call.id)),
                context,
                deps.sink,
                deps.journal,
            )
            .await
        };
        slots[slot] = Some(output);
    }
}

/// Whether an earlier outward call of the step failed, also one that was
/// refused or replayed and so never got here.
fn failed_before(
    slot: usize,
    tool_calls: &[ToolCall],
    slots: &[Option<Timed>],
    context: &TurnContext<'_>,
) -> bool {
    tool_calls[..slot].iter().zip(slots).any(|(call, output)| {
        context.retention.get(&call.name) == Some(&Retention::Outward)
            && output.as_ref().is_some_and(|(output, _)| output.is_error)
    })
}
