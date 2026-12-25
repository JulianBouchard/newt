use futures_util::future::BoxFuture;

use super::calls::{call_context, record_output, timed_call, timed_capability};
use super::{Early, Timed};
use crate::journal::{Journal, NoJournal};
use crate::message::ToolCall;
use crate::tools::{Retention, ToolHost};
use crate::turn::{TurnContext, TurnDeps};

/// Starts a call before its model response has finished streaming, if running it
/// early is safe: a tool whose retention is `ephemeral`.
/// Writes and sends wait for the whole response, so a crash before the response is
/// journaled can never repeat them. A task an early call starts is not journaled:
/// after a crash the model is asked again, and the call is a new one.
pub(crate) fn start_early<'a, M, H: ToolHost, S, J>(
    call: ToolCall,
    context: &'a TurnContext<'a>,
    deps: &'a TurnDeps<'a, M, H, S, J>,
) -> Option<BoxFuture<'a, (String, Timed)>>
where
    M: Sync,
    S: Sync,
    J: Sync,
{
    if call.invalid_arguments().is_some() {
        return None;
    }
    let call = ToolCall {
        name: crate::tools::resolve_name(&call.name, context.retention),
        ..call
    };
    if !context.retention.contains_key(&call.name) {
        return None;
    }
    if context.retention.get(&call.name) != Some(&Retention::Ephemeral)
        || context.needs_approval.contains(&call.name)
    {
        return None;
    }
    if let Some(capability) = context.owner(&call.name) {
        return Some(Box::pin(async move {
            let output = timed_capability(capability, &call, &NoJournal).await;
            (call.id, output)
        }));
    }
    let call_context = call_context(context, &call, None);
    Some(Box::pin(async move {
        let output = timed_call(
            deps.host,
            &call,
            &call_context,
            context,
            deps.sink,
            &NoJournal,
        )
        .await;
        (call.id, output)
    }))
}

/// Fills the slots of host calls that already ran while the model was
/// streaming, journaled as they would be after running, and returns the ones
/// still to run.
pub(super) fn take_early<J: Journal>(
    tool_calls: &[ToolCall],
    lane: Vec<usize>,
    slots: &mut [Option<Timed>],
    early: &mut Early,
    journal: &J,
) -> Vec<usize> {
    lane.into_iter()
        .filter(|&slot| {
            let call = &tool_calls[slot];
            let Some(output) = early.remove(&call.id) else {
                return true;
            };
            record_output(journal, call, &output.0);
            slots[slot] = Some(output);
            false
        })
        .collect()
}

/// The same for capability calls, journaled when their capability journals.
pub(super) fn take_early_capability<J: Journal>(
    tool_calls: &[ToolCall],
    lane: Vec<(usize, usize)>,
    slots: &mut [Option<Timed>],
    early: &mut Early,
    context: &TurnContext<'_>,
    journal: &J,
) -> Vec<(usize, usize)> {
    lane.into_iter()
        .filter(|&(slot, index)| {
            let call = &tool_calls[slot];
            let Some(output) = early.remove(&call.id) else {
                return true;
            };
            if context.capabilities[index].journals() {
                record_output(journal, call, &output.0);
            }
            slots[slot] = Some(output);
            false
        })
        .collect()
}
