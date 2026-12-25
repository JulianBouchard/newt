//! Stopping a turn while its tool calls run.
#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the scripted model answers at once"
)]

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use newt_core::commit::Retained;
use newt_core::event::Event;
use newt_core::journal::{Journal, JournalEntry, JournalError};
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::{Lane, ModelRequest, ToolSpec};
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_core::sink::EventSink;
use newt_core::steering::NoSteering;
use newt_core::tools::{BuiltinTools, CallContext, Retention, ToolDef, ToolHost, ToolOutput};
use newt_core::turn::{TurnDeps, TurnFailure, TurnInput, TurnSettings, run_turn};
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// Asks for one call of `tool`, as it streams when `early` is set.
struct Asks {
    tool: &'static str,
    early: bool,
}

impl Model for Asks {
    async fn stream(
        &self,
        _request: &ModelRequest<'_>,
        cancel: &CancellationToken,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let call = ToolCall {
            id: "c1".into(),
            name: self.tool.into(),
            arguments: json!({}),
        };
        if self.early {
            on_event(StreamEvent::ToolCallReady(call.clone()));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(ModelResponse {
            message: Message {
                role: Role::Assistant,
                parts: vec![Part::ToolCall(call)],
            },
            usage: Usage::default(),
            stop: StopReason::ToolUse,
            timing: CallTiming::default(),
            response_id: None,
            request_ids: BTreeMap::new(),
        })
    }
}

/// Has the turn stopped as soon as a call runs, which takes `seconds`.
struct Slow {
    stop: CancellationToken,
    seconds: u64,
}

impl ToolHost for Slow {
    async fn call(&self, _call: &ToolCall, _context: &CallContext) -> ToolOutput {
        let stop = self.stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stop.cancel();
        });
        tokio::time::sleep(Duration::from_secs(self.seconds)).await;
        ToolOutput::ok("it is done")
    }
}

#[derive(Default)]
struct Outputs(Mutex<Vec<String>>);

impl Journal for Outputs {
    fn append(&self, entry: JournalEntry) {
        if let JournalEntry::ToolOutput { output, .. } = entry {
            self.0.lock().unwrap().push(output.content);
        }
    }

    async fn append_and_wait(&self, entry: JournalEntry) -> Result<(), JournalError> {
        self.append(entry);
        Ok(())
    }

    async fn flush_relaxed(&self) -> Result<(), JournalError> {
        Ok(())
    }
}

struct Quiet;

impl EventSink for Quiet {
    fn emit(&self, _event: Event) {}
}

/// A turn stopped during a call that takes `seconds`: how it ended, and the
/// outputs its journal has.
async fn stopped(retention: Retention, early: bool, seconds: u64) -> (TurnFailure, Vec<String>) {
    let stop = CancellationToken::new();
    let journal = Outputs::default();
    let spec = ToolSpec {
        name: "slow".into(),
        description: "Takes a while.".into(),
        input_schema: json!({ "type": "object" }),
    };
    let failure = run_turn(
        &TurnDeps {
            model: &Asks {
                tool: "slow",
                early,
            },
            host: &Slow {
                stop: stop.clone(),
                seconds,
            },
            steering: &NoSteering,
            journal: &journal,
            history: &Retained,
            sink: &Quiet,
            cancel: &stop,
        },
        TurnInput {
            session: "assistant/ana",
            cache_key: "ana",
            turn: "t1",
            system: "You look things up.",
            external_tools: &[ToolDef::new(spec, retention)],
            history: &[],
            context: None,
            events: vec![Message::user_text("Look it up.")],
            capabilities: &[],
            replay: Vec::new(),
            approved: Vec::new(),
        },
        &TurnSettings {
            model: "scripted",
            first_call_effort: None,
            effort: None,
            max_output_tokens: 1024,
            max_model_calls: 6,
            max_turn_tokens: None,
            recite: false,
            require_end_turn: false,
            builtin_tools: BuiltinTools::ALL,
            lane: Lane::Interactive,
            reset: false,
            streams_text: false,
            compaction: None,
        },
    )
    .await
    .unwrap_err();
    assert!(failure.error.is_cancelled(), "{}", failure.error);
    (failure, journal.0.into_inner().unwrap())
}

#[tokio::test]
async fn a_stopped_turn_does_not_wait_for_a_call_that_only_reads() {
    for early in [false, true] {
        let turn = stopped(Retention::Ephemeral, early, 60);
        let (failure, journaled) = tokio::time::timeout(Duration::from_secs(5), turn)
            .await
            .unwrap();
        assert!(!failure.effects);
        assert_eq!(
            journaled, [""; 0],
            "a resumed turn has to make the call again"
        );
    }
}

#[tokio::test]
async fn a_stopped_turn_waits_for_a_write_and_keeps_its_output() {
    let (failure, journaled) = stopped(Retention::Durable, false, 1).await;
    assert!(failure.effects);
    assert_eq!(journaled, ["it is done"]);
}
