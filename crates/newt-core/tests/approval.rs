//! Tools whose calls wait for the person's approval.
#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the scripted model answers at once"
)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use newt_core::approval::approval_id;
use newt_core::commit::Retained;
use newt_core::event::{Event, EventKind};
use newt_core::journal::{JournalEntry, NoJournal};
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::{Lane, ModelRequest, ToolSpec};
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_core::sink::EventSink;
use newt_core::steering::NoSteering;
use newt_core::tools::{BuiltinTools, CallContext, Retention, ToolDef, ToolHost, ToolOutput};
use newt_core::turn::{Compaction, TurnDeps, TurnInput, TurnSettings, run_turn};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const NONE: [&str; 0] = [];

struct Scripted(Mutex<VecDeque<Message>>);

impl Model for Scripted {
    async fn stream(
        &self,
        _request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        let message = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ProviderError::Protocol("script exhausted".into()))?;
        Ok(response(message))
    }
}

fn response(message: Message) -> ModelResponse {
    ModelResponse {
        message,
        usage: Usage::default(),
        stop: StopReason::ToolUse,
        timing: CallTiming::default(),
        response_id: None,
        request_ids: BTreeMap::new(),
    }
}

/// The ids of the calls that ran.
#[derive(Default)]
struct Host(Mutex<Vec<String>>);

impl ToolHost for Host {
    async fn call(&self, call: &ToolCall, _context: &CallContext) -> ToolOutput {
        self.0.lock().unwrap().push(call.id.clone());
        ToolOutput::ok("done")
    }
}

/// The approvals the app was asked for.
#[derive(Default)]
struct Asked(Mutex<Vec<String>>);

impl EventSink for Asked {
    fn emit(&self, event: Event) {
        if let EventKind::ApprovalNeeded { approval, .. } = event.kind {
            self.0.lock().unwrap().push(approval);
        }
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

fn pay(id: &str, dollars: u32) -> ToolCall {
    call(id, "pay", json!({ "to": "Ana", "dollars": dollars }))
}

fn step(calls: &[ToolCall]) -> Message {
    Message {
        role: Role::Assistant,
        parts: calls.iter().cloned().map(Part::ToolCall).collect(),
    }
}

fn tools() -> Vec<ToolDef> {
    let tool = |name: &str, retention| {
        let spec = ToolSpec {
            name: name.into(),
            description: name.into(),
            input_schema: json!({ "type": "object" }),
        };
        ToolDef::new(spec, retention)
    };
    let waits = |name: &str, retention| ToolDef {
        needs_approval: true,
        ..tool(name, retention)
    };
    vec![
        waits("pay", Retention::Durable),
        waits("send_invoice", Retention::Outward),
        tool("send_message", Retention::Outward),
    ]
}

/// What one turn ran and asked for. It ends once the script does.
async fn turn(
    script: &[Message],
    approved: &[String],
    replay: Vec<JournalEntry>,
    compaction: Option<Compaction<'_>>,
) -> (Vec<String>, Vec<String>) {
    let host = Host::default();
    let asked = Asked::default();
    let tools = tools();
    let ended = run_turn(
        &TurnDeps {
            model: &Scripted(Mutex::new(script.to_vec().into())),
            host: &host,
            steering: &NoSteering,
            journal: &NoJournal,
            history: &Retained,
            sink: &asked,
            cancel: &CancellationToken::new(),
        },
        TurnInput {
            session: "assistant/ana",
            cache_key: "ana",
            turn: "t1",
            system: "You pay bills.",
            external_tools: &tools,
            history: &[],
            context: None,
            events: vec![Message::user_text("Pay Ana.")],
            capabilities: &[],
            replay,
            approved: approved.to_vec(),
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
            compaction,
        },
    )
    .await;
    let why = ended.map_or_else(|failure| failure.error.to_string(), |_| String::new());
    assert!(why.is_empty() || why.contains("script exhausted"), "{why}");
    (host.0.into_inner().unwrap(), asked.0.into_inner().unwrap())
}

fn id_of(call: &ToolCall) -> String {
    approval_id("assistant/ana", call)
}

#[tokio::test]
async fn a_send_that_waits_for_approval_holds_back_the_sends_after_it() {
    let invoice = call("i1", "send_invoice", json!({ "to": "Ana" }));
    let step = step(&[
        pay("p1", 5),
        invoice.clone(),
        call("m1", "send_message", json!({ "text": "Shall I?" })),
    ]);
    let (ran, asked) = turn(&[step], &[], Vec::new(), None).await;
    assert_eq!(ran, NONE, "a message must not report what did not happen");
    assert_eq!(asked, [id_of(&pay("p1", 5)), id_of(&invoice)]);
}

#[tokio::test]
async fn a_write_that_waits_for_approval_holds_nothing_back() {
    let message = call("m1", "send_message", json!({ "text": "Shall I?" }));
    let (ran, asked) = turn(&[step(&[pay("p1", 5), message])], &[], Vec::new(), None).await;
    assert_eq!(ran, ["m1"]);
    assert_eq!(asked, [id_of(&pay("p1", 5))]);
}

/// A step that called `p1`, as the journal has it after a crash.
fn journaled(output: Option<ToolOutput>) -> Vec<JournalEntry> {
    let response = JournalEntry::ModelResponse {
        call: 0,
        message: step(&[pay("p1", 5)]),
        stop: StopReason::ToolUse,
        usage: Usage::default(),
    };
    let output = output.map(|output| JournalEntry::ToolOutput {
        call_id: "p1".into(),
        output,
    });
    std::iter::once(response).chain(output).collect()
}

#[tokio::test]
async fn a_call_from_before_the_tool_needed_approval_is_not_asked_about() {
    for output in [None, Some(ToolOutput::ok("paid"))] {
        let (ran, asked) = turn(&[], &[], journaled(output), None).await;
        assert_eq!(ran, NONE);
        assert_eq!(asked, NONE, "it may have run already");
    }
}

#[tokio::test]
async fn an_approval_is_good_for_one_call_with_the_same_arguments() {
    let approved = [id_of(&pay("earlier", 5))];
    let steps = [
        step(&[pay("other", 6)]),
        step(&[pay("first", 5), pay("second", 5)]),
        step(&[pay("third", 5)]),
    ];
    let (ran, asked) = turn(&steps, &approved, Vec::new(), None).await;
    assert_eq!(ran, ["first"]);
    assert_eq!(asked.len(), 3);
}

#[tokio::test]
async fn an_approval_from_another_session_approves_nothing() {
    let approved = [approval_id("assistant/ben", &pay("p1", 5))];
    let (ran, _) = turn(&[step(&[pay("p1", 5)])], &approved, Vec::new(), None).await;
    assert_eq!(ran, NONE);
}

#[tokio::test]
async fn a_call_that_a_crash_interrupted_has_used_up_its_approval() {
    let approved = [id_of(&pay("p1", 5))];
    let (ran, asked) = turn(&[step(&[pay("p2", 5)])], &approved, journaled(None), None).await;
    assert_eq!(ran, NONE, "the first call may have paid already");
    assert_eq!(asked, approved);
}

#[tokio::test]
async fn nobody_is_asked_while_compacting() {
    let compaction = Compaction {
        open_commitments: &[],
        max_checkpoint_chars: 1000,
    };
    let (ran, asked) = turn(&[step(&[pay("p1", 5)])], &[], Vec::new(), Some(compaction)).await;
    assert_eq!(ran, NONE);
    assert_eq!(asked, NONE);
}
