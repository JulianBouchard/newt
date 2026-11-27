use std::collections::HashMap;

use super::Batch;
use crate::capability::StepResult;
use crate::event::{Event, EventKind};
use crate::journal::Replay;
use crate::message::{ToolCall, ToolResult};
use crate::sink::EventSink;
use crate::tools::{EndTurn, Retention, ToolOutput};
use crate::turn::TurnContext;

/// The end of the turn when a successful call of a tool that ends it (its
/// definition's `ends_turn`, or its result's override) is in a batch with no failures.
pub(super) fn ended_by_tool(
    tool_calls: &[ToolCall],
    outputs: &[(ToolOutput, u64)],
    context: &TurnContext<'_>,
) -> Option<EndTurn> {
    tool_calls
        .iter()
        .zip(outputs)
        .find(|(call, (output, _))| {
            !output.is_error
                && output
                    .ends_turn
                    .unwrap_or_else(|| context.ends_turn.contains(&call.name))
        })
        .map(|(call, _)| EndTurn::by_tool(&call.name))
}

pub(super) fn finish_batch(
    tool_calls: &[ToolCall],
    outputs: Vec<(ToolOutput, u64)>,
    end: Option<EndTurn>,
    context: &TurnContext<'_>,
    sink: &dyn EventSink,
) -> Batch {
    let mut summaries = HashMap::new();
    let mut results = Vec::with_capacity(outputs.len());
    let effects = tool_calls.iter().zip(&outputs).any(|(call, (output, _))| {
        !output.is_error
            && !context.owners.contains_key(&call.name)
            && matches!(
                context.retention.get(&call.name),
                Some(Retention::Durable | Retention::Outward)
            )
    });
    for (call, (output, ms)) in tool_calls.iter().zip(outputs) {
        sink.emit(Event::now(EventKind::ToolOutput {
            session: context.ids.session.to_owned(),
            turn: context.ids.turn.to_owned(),
            call_id: call.id.clone(),
            name: call.name.clone(),
            output: crate::event::live_excerpt(
                &output.content,
                crate::event::TOOL_OUTPUT_LIVE_CHARS,
            ),
            is_error: output.is_error,
        }));
        sink.emit(Event::now(EventKind::ToolFinished {
            session: context.ids.session.to_owned(),
            turn: context.ids.turn.to_owned(),
            call_id: call.id.clone(),
            name: call.name.clone(),
            retention: context
                .retention
                .get(&call.name)
                .copied()
                .unwrap_or(Retention::Ephemeral),
            is_error: output.is_error,
            ms,
        }));
        if !output.is_error
            && let Some(summary) = output.summary
        {
            summaries.insert(call.id.clone(), summary);
        }
        results.push(ToolResult {
            call_id: call.id.clone(),
            content: output.content,
            is_error: output.is_error,
        });
    }
    Batch {
        results,
        summaries,
        end,
        checkpoint: None,
        effects,
    }
}

/// Shows each capability the step's results, a tool's declared invalidations
/// added to each of its successful results.
pub(super) fn after_step(
    tool_calls: &[ToolCall],
    outputs: &mut [(ToolOutput, u64)],
    context: &TurnContext<'_>,
    replay: &Replay,
) {
    if context.capabilities.is_empty() {
        return;
    }
    let mut step: Vec<StepResult<'_>> = tool_calls
        .iter()
        .zip(outputs.iter_mut())
        .map(|(call, (output, _))| {
            if !output.is_error
                && let Some(declared) = context.invalidates.get(&call.name)
            {
                output.invalidate.extend(declared.iter().cloned());
            }
            StepResult {
                call,
                output,
                replayed: replay.output(&call.id).is_some(),
            }
        })
        .collect();
    for capability in context.capabilities {
        capability.after_step(&mut step);
    }
}
