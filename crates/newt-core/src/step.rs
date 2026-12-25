//! One model step: its tool calls planned, run in lanes (the turn's own,
//! capabilities', concurrent host calls, outward calls in order) and
//! finished into results.

use std::collections::HashMap;

use futures_util::FutureExt;
use futures_util::future::{Shared, join_all};
use futures_util::stream::{self, StreamExt};

use crate::checkpoint::Checkpoint;
use crate::journal::{Journal, JournalError, Replay};
use crate::message::{ToolCall, ToolResult};
use crate::tools::{CallContext, END_TURN, EndTurn, Retention, ToolHost, ToolOutput};
use crate::turn::{TurnContext, TurnDeps};

mod calls;
mod early;
mod finish;
mod outward;
mod plan;

use calls::{call_context, record_output, timed_call, timed_capability};
pub(crate) use early::start_early;
use early::{take_early, take_early_capability};
use finish::{after_step, ended_by_tool, finish_step};
use outward::run_outward;
use plan::{END_TURN_BLOCKED, NOT_STARTED, Plan, Planned, failure, plan_calls};

pub(crate) struct StepOutcome {
    pub(crate) results: Vec<ToolResult>,
    pub(crate) summaries: HashMap<String, String>,
    pub(crate) end: Option<EndTurn>,
    pub(crate) checkpoint: Option<Checkpoint>,
    pub(crate) effects: bool,
}

const STOPPED: &str = "Not finished: the turn was stopped while this call ran.";
const TOOL_CONCURRENCY: usize = 5;

pub(crate) type Timed = (ToolOutput, u64);

/// Outputs of calls that started while the model was still streaming, by call id.
pub(crate) type Early = HashMap<String, Timed>;

/// Which slots run where: done already, capability calls (with the
/// capability's index), concurrent host calls, and outward calls in order.
struct Lanes {
    slots: Vec<Option<Timed>>,
    capability: Vec<(usize, usize)>,
    concurrent: Vec<usize>,
    outward: Vec<usize>,
}

impl Lanes {
    fn of(plans: Vec<Plan>) -> Self {
        let mut lanes = Self {
            slots: Vec::with_capacity(plans.len()),
            capability: Vec::new(),
            concurrent: Vec::new(),
            outward: Vec::new(),
        };
        for (slot, plan) in plans.into_iter().enumerate() {
            match plan {
                Plan::Done(output, ms) => {
                    lanes.slots.push(Some((output, ms)));
                    continue;
                }
                Plan::Capability(index) => lanes.capability.push((slot, index)),
                Plan::Concurrent => lanes.concurrent.push(slot),
                Plan::Outward => lanes.outward.push(slot),
            }
            lanes.slots.push(None);
        }
        lanes
    }
}

pub(crate) async fn run_step<M, H: ToolHost, S, J: Journal>(
    model_calls: &[ToolCall],
    context: &TurnContext<'_>,
    deps: &TurnDeps<'_, M, H, S, J>,
    replay: &Replay,
    early: &mut Early,
) -> StepOutcome {
    let resolved: Vec<ToolCall> = model_calls
        .iter()
        .map(|call| ToolCall {
            name: crate::tools::resolve_name(&call.name, context.retention),
            ..call.clone()
        })
        .collect();
    let tool_calls = resolved.as_slice();
    let journal = deps.journal;
    let Planned {
        plans,
        mut end,
        end_slot,
        checkpoint,
    } = plan_calls(tool_calls, context, replay, deps.sink, journal);

    let Lanes {
        mut slots,
        capability,
        concurrent,
        outward,
    } = Lanes::of(plans);

    let written = response_written(tool_calls, &concurrent, context, replay, journal);
    let capability =
        take_early_capability(tool_calls, capability, &mut slots, early, context, journal);
    let concurrent = take_early(tool_calls, concurrent, &mut slots, early, journal);
    let contexts: Vec<CallContext> = concurrent
        .iter()
        .map(|&slot| {
            let call = &tool_calls[slot];
            call_context(context, call, replay.task(&call.id))
        })
        .collect();
    let calls: Vec<_> = concurrent
        .iter()
        .zip(&contexts)
        .map(|(&slot, call_context)| {
            let call = &tool_calls[slot];
            let written = written
                .clone()
                .filter(|_| is_new_write(call, context, replay));
            run_call(call, call_context, written, context, deps, replay)
        })
        .collect();
    let own: Vec<_> = capability
        .iter()
        .map(|&(slot, index)| {
            timed_capability(context.capabilities[index], &tool_calls[slot], journal)
        })
        .collect();
    let (own_outputs, outputs): (Vec<Timed>, Vec<Timed>) = futures_util::join!(
        join_all(own),
        stream::iter(calls).buffered(TOOL_CONCURRENCY).collect()
    );
    for (&(slot, _), output) in capability.iter().zip(own_outputs) {
        slots[slot] = Some(output);
    }
    for (&slot, output) in concurrent.iter().zip(outputs) {
        slots[slot] = Some(output);
    }

    run_outward(tool_calls, &outward, &mut slots, context, deps, replay).await;

    let mut outputs: Vec<(ToolOutput, u64)> = slots
        .into_iter()
        .map(|slot| {
            slot.unwrap_or_else(|| (failure("internal error: tool was never scheduled"), 0))
        })
        .collect();
    let step_failed = tool_calls
        .iter()
        .zip(&outputs)
        .any(|(call, (output, _))| output.is_error && call.name != END_TURN);
    if step_failed
        && end.take().is_some()
        && let Some(slot) = end_slot
        && let Some(entry) = outputs.get_mut(slot)
    {
        entry.0 = failure(END_TURN_BLOCKED);
    }
    if end.is_none() && !step_failed && !context.ending.is_compaction() {
        end = ended_by_tool(tool_calls, &outputs, context);
    }

    after_step(tool_calls, &mut outputs, context, replay);
    let mut outcome = finish_step(tool_calls, outputs, end, context, deps.sink);
    outcome.checkpoint = checkpoint;
    outcome
}

/// Runs one host call of the step. A stopped turn starts no new write, and
/// does not wait for a call that only reads. The write's result is journaled,
/// as it did not run; the read's is not, so a turn that a shutdown stopped
/// reads again when it resumes.
async fn run_call<M, H: ToolHost, S, J: Journal>(
    call: &ToolCall,
    call_context: &CallContext,
    written: Option<impl Future<Output = Result<(), JournalError>>>,
    context: &TurnContext<'_>,
    deps: &TurnDeps<'_, M, H, S, J>,
    replay: &Replay,
) -> Timed {
    if is_new_write(call, context, replay) && deps.cancel.is_cancelled() {
        let stopped = failure(NOT_STARTED);
        record_output(deps.journal, call, &stopped);
        return (stopped, 0);
    }
    if let Some(written) = written
        && let Err(error) = written.await
    {
        return (failure(format!("Not run: {error}")), 0);
    }
    let (host, sink, journal) = (deps.host, deps.sink, deps.journal);
    let running = timed_call(host, call, call_context, context, sink, journal);
    if context.retention.get(&call.name) != Some(&Retention::Ephemeral) {
        return running.await;
    }
    let stopped = || (failure(STOPPED), 0);
    let output = deps.cancel.run_until_cancelled(running).await;
    output.unwrap_or_else(stopped)
}

/// A `durable` call that no earlier attempt of this turn can have run. It runs
/// only once the model response that asked for it is in the journal, so after a
/// crash newt knows the call may have run.
fn is_new_write(call: &ToolCall, context: &TurnContext<'_>, replay: &Replay) -> bool {
    context.retention.get(&call.name) == Some(&Retention::Durable) && !replay.started(&call.id)
}

/// When the step has a new write, a wait, shared by its writes, until the model
/// response that asked for them is written. It is queued now, before the outputs
/// of calls that started early, so it never waits for those.
fn response_written<'a, J: Journal>(
    tool_calls: &[ToolCall],
    concurrent: &[usize],
    context: &TurnContext<'_>,
    replay: &Replay,
    journal: &'a J,
) -> Option<Shared<impl Future<Output = Result<(), JournalError>> + Send + 'a>> {
    concurrent
        .iter()
        .any(|&slot| is_new_write(&tool_calls[slot], context, replay))
        .then(|| journal.flush_relaxed().shared())
}
