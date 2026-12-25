use std::time::Instant;

use super::Timed;
use crate::capability::Capability;
use crate::event::{Event, EventKind};
use crate::journal::{Journal, JournalEntry};
use crate::message::ToolCall;
use crate::sink::EventSink;
use crate::tools::{CallContext, Report, ToolHost, ToolOutput};
use crate::turn::TurnContext;

/// Runs a call the capability answers, and journals its output if the
/// capability wants that.
pub(super) async fn timed_capability<J: Journal>(
    capability: &dyn Capability,
    call: &ToolCall,
    journal: &J,
) -> Timed {
    let started = Instant::now();
    let output = crate::nul::clean_output(capability.call(call).await);
    if capability.journals() {
        record_output(journal, call, &output);
    }
    (output, elapsed_ms(started))
}

/// Runs one host call, passing the progress it reports to the sink and the
/// task it starts to the journal. Its output is journaled as soon as it is
/// there, so a crash while other calls of the step still run does not lose it.
pub(super) async fn timed_call<H: ToolHost, J: Journal>(
    host: &H,
    call: &ToolCall,
    call_context: &CallContext,
    context: &TurnContext<'_>,
    sink: &dyn EventSink,
    journal: &J,
) -> (ToolOutput, u64) {
    let started = Instant::now();
    let (sender, mut reports) = tokio::sync::mpsc::unbounded_channel();
    let call_context = CallContext {
        progress: Some(crate::tools::Progress(sender)),
        ..call_context.clone()
    };
    let report = |report: Report| match report {
        Report::Progress(message) => sink.emit(Event::now(EventKind::ToolProgress {
            session: context.ids.session.to_owned(),
            turn: context.ids.turn.to_owned(),
            call_id: call.id.clone(),
            name: call.name.clone(),
            message,
        })),
        Report::Task(task) => journal.append(JournalEntry::TaskStarted {
            call_id: call.id.clone(),
            task,
        }),
    };
    let running = host.call(call, &call_context);
    tokio::pin!(running);
    let output = loop {
        tokio::select! {
            biased;
            Some(reported) = reports.recv() => report(reported),
            output = &mut running => break output,
        }
    };
    while let Ok(reported) = reports.try_recv() {
        report(reported);
    }
    let output = crate::nul::clean_output(output);
    record_output(journal, call, &output);
    (output, elapsed_ms(started))
}

pub(super) fn call_context(
    context: &TurnContext<'_>,
    call: &ToolCall,
    task: Option<&str>,
) -> CallContext {
    let mut call_context = CallContext {
        task: task.map(str::to_owned),
        idempotency_key: format!("{}:{}:{}", context.ids.session, context.ids.turn, call.id),
        traceparent: Some(crate::trace::tool_traceparent(
            context.ids.session,
            context.ids.turn,
            context.ids.started,
            &call.id,
        )),
        ..CallContext::default()
    };
    for capability in context.capabilities {
        capability.call_context(&mut call_context);
    }
    call_context
}

pub(super) fn record_output<J: Journal>(journal: &J, call: &ToolCall, output: &ToolOutput) {
    journal.append(JournalEntry::ToolOutput {
        call_id: call.id.clone(),
        output: output.clone(),
    });
}

pub(super) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
