#![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::Mutex;

use futures_util::future::BoxFuture;
use newt_core::capability::{Capability, StepResult};
use newt_core::journal::{JournalEntry, NoJournal};
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::{Lane, ModelRequest, ToolSpec};
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_core::sink::NoSink;
use newt_core::steering::NoSteering;
use newt_core::tools::{BuiltinTools, CallContext, Retention, ToolDef, ToolHost, ToolOutput};
use newt_core::turn::{TurnDeps, TurnFailure, TurnInput, TurnOutcome, TurnSettings, run_turn};
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// A capability newt does not ship: one `tally` tool, durable like
/// `remember`, with every hook recording what it saw.
#[derive(Default)]
struct Tally {
    ran: Mutex<Vec<String>>,
    replayed: Mutex<Vec<String>>,
    stepped: Mutex<Vec<Vec<String>>>,
}

impl Capability for Tally {
    fn tools(&self) -> Vec<ToolDef> {
        vec![ToolDef::new(
            ToolSpec {
                name: "tally".into(),
                description: "Count one.".into(),
                input_schema: json!({ "type": "object" }),
            },
            Retention::Durable,
        )]
    }

    fn system(&self) -> Option<String> {
        Some("<tally>Count what you see.</tally>".into())
    }

    fn opening(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(std::future::ready(Some("The tally is at 3.".into())))
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        self.ran.lock().unwrap().push(call.id.clone());
        Box::pin(std::future::ready(ToolOutput {
            summary: Some("Counted.".into()),
            ..ToolOutput::ok("Counted.")
        }))
    }

    fn replayed(&self, call: &ToolCall, _output: &ToolOutput) {
        self.replayed.lock().unwrap().push(call.id.clone());
    }

    fn call_context(&self, context: &mut CallContext) {
        context.extensions.insert("tally".into(), json!(3));
    }

    fn after_step(&self, step: &mut [StepResult<'_>]) {
        self.stepped
            .lock()
            .unwrap()
            .push(step.iter().map(|result| result.call.name.clone()).collect());
        for result in step {
            result.output.content.push_str(" (tallied)");
        }
    }
}

/// A request's system prompt, tool names and scratch.
type Seen = (String, Vec<String>, Vec<Message>);

#[derive(Default)]
struct Scripted {
    script: Mutex<VecDeque<Vec<Part>>>,
    requests: Mutex<Vec<Seen>>,
}

impl Model for Scripted {
    fn stream(
        &self,
        request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> impl Future<Output = Result<ModelResponse, ProviderError>> + Send {
        self.requests.lock().unwrap().push((
            request.prompt.system.to_owned(),
            request
                .prompt
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect(),
            request.prompt.scratch.to_vec(),
        ));
        let next = self.script.lock().unwrap().pop_front();
        std::future::ready(
            next.map(|parts| ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    parts,
                },
                usage: Usage::default(),
                stop: StopReason::ToolUse,
                timing: CallTiming::default(),
                response_id: None,
                request_ids: BTreeMap::new(),
            })
            .ok_or_else(|| ProviderError::Protocol("script exhausted".into())),
        )
    }
}

#[derive(Default)]
struct Lookups(Mutex<Vec<CallContext>>);

impl ToolHost for Lookups {
    fn call(
        &self,
        _call: &ToolCall,
        context: &CallContext,
    ) -> impl Future<Output = ToolOutput> + Send {
        self.0.lock().unwrap().push(context.clone());
        std::future::ready(ToolOutput::ok("found"))
    }
}

fn call(id: &str, name: &str) -> Part {
    Part::ToolCall(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: json!({}),
    })
}

fn lookup() -> ToolDef {
    ToolDef::new(
        ToolSpec {
            name: "lookup".into(),
            description: "Look something up.".into(),
            input_schema: json!({ "type": "object" }),
        },
        Retention::Ephemeral,
    )
}

async fn run(
    script: Vec<Vec<Part>>,
    capability: &dyn Capability,
    builtin_tools: BuiltinTools,
    replay: Vec<JournalEntry>,
) -> (Result<TurnOutcome, TurnFailure>, Scripted, Lookups) {
    let model = Scripted {
        script: Mutex::new(script.into()),
        ..Scripted::default()
    };
    let host = Lookups::default();
    let outcome = run_turn(
        &TurnDeps {
            model: &model,
            host: &host,
            steering: &NoSteering,
            journal: &NoJournal,
            history: &newt_core::commit::Retained,
            sink: &NoSink,
            cancel: &CancellationToken::new(),
        },
        TurnInput {
            session: "s",
            cache_key: "s",
            turn: "t",
            system: "Be useful.",
            external_tools: &[lookup()],
            history: &[],
            context: Some("It is Monday.".into()),
            events: vec![Message::user_text("Count this.")],
            capabilities: &[capability],
            replay,
            approved: Vec::new(),
        },
        &TurnSettings {
            model: "scripted",
            first_call_effort: None,
            effort: None,
            max_output_tokens: 1024,
            max_model_calls: 4,
            max_turn_tokens: None,
            recite: false,
            require_end_turn: false,
            builtin_tools,
            lane: Lane::Interactive,
            reset: false,
            streams_text: false,
            compaction: None,
        },
    )
    .await;
    (outcome, model, host)
}

fn text_of(message: &Message) -> String {
    message
        .parts
        .iter()
        .find_map(|part| match part {
            Part::Text { text } => Some(text.clone()),
            _ => None,
        })
        .unwrap()
}

fn result_text(messages: &[Message], id: &str) -> String {
    messages
        .iter()
        .flat_map(|message| &message.parts)
        .find_map(|part| match part {
            Part::ToolResult(result) if result.call_id == id => Some(result.content.clone()),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn a_capability_brings_its_tools_prompt_text_opening_and_hooks() {
    let tally = Tally::default();
    let (outcome, model, host) = run(
        vec![
            vec![call("c1", "tally"), call("c2", "lookup")],
            vec![Part::text("Counted it.")],
        ],
        &tally,
        BuiltinTools::ALL,
        Vec::new(),
    )
    .await;
    let outcome = outcome.unwrap();
    let requests = model.requests.lock().unwrap();
    let (system, tools, scratch) = &requests[0];
    assert_eq!(system, "Be useful.\n\n<tally>Count what you see.</tally>");
    assert_eq!(tools, &["end_turn", "checkpoint", "tally", "lookup"]);
    assert_eq!(
        text_of(&scratch[0]),
        "The tally is at 3.\n\nIt is Monday.",
        "the capability's opening comes before the server's context"
    );
    assert_eq!(*tally.ran.lock().unwrap(), ["c1"]);
    assert_eq!(*tally.stepped.lock().unwrap(), [vec!["tally", "lookup"]]);
    assert_eq!(result_text(&requests[1].2, "c2"), "found (tallied)");
    assert_eq!(host.0.lock().unwrap()[0].extensions["tally"], json!(3));
    assert!(
        outcome
            .committed
            .iter()
            .any(|message| message.tool_calls().any(|call| call.name == "tally")),
        "a durable capability call is kept in history"
    );
}

#[tokio::test]
async fn a_capability_with_no_tools_brings_its_prompt_text_and_opening() {
    struct Dated;
    impl Capability for Dated {
        fn tools(&self) -> Vec<ToolDef> {
            Vec::new()
        }
        fn system(&self) -> Option<String> {
            Some("<date>Dates are UTC.</date>".into())
        }
        fn opening(&self) -> BoxFuture<'_, Option<String>> {
            Box::pin(std::future::ready(Some("Today is 2026-12-21.".into())))
        }
        fn call<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
            Box::pin(std::future::ready(ToolOutput::error("no tools here")))
        }
    }
    let (outcome, model, _host) = run(
        vec![vec![Part::text("Noted.")]],
        &Dated,
        BuiltinTools::ALL,
        Vec::new(),
    )
    .await;
    outcome.unwrap();
    let requests = model.requests.lock().unwrap();
    let (system, _tools, scratch) = &requests[0];
    assert_eq!(system, "Be useful.\n\n<date>Dates are UTC.</date>");
    assert_eq!(
        text_of(&scratch[0]),
        "Today is 2026-12-21.\n\nIt is Monday."
    );
}

#[tokio::test]
async fn a_capability_call_is_not_an_effect() {
    let tally = Tally::default();
    let (outcome, _, _) = run(
        vec![vec![call("c1", "tally")]],
        &tally,
        BuiltinTools::ALL,
        Vec::new(),
    )
    .await;
    let failure = outcome.unwrap_err();
    assert!(!failure.effects);
}

#[tokio::test]
async fn a_journaled_capability_output_is_reused_after_a_crash() {
    let tally = Tally::default();
    let replay = vec![
        JournalEntry::ModelResponse {
            call: 1,
            message: Message {
                role: Role::Assistant,
                parts: vec![call("c1", "tally")],
            },
            usage: Usage::default(),
            stop: StopReason::ToolUse,
        },
        JournalEntry::ToolOutput {
            call_id: "c1".into(),
            output: ToolOutput::ok("Counted before the crash."),
        },
    ];
    let (outcome, model, _) = run(
        vec![vec![Part::text("Done.")]],
        &tally,
        BuiltinTools::ALL,
        replay,
    )
    .await;
    assert!(outcome.is_ok());
    assert!(tally.ran.lock().unwrap().is_empty());
    assert_eq!(*tally.replayed.lock().unwrap(), ["c1"]);
    let requests = model.requests.lock().unwrap();
    assert_eq!(
        result_text(&requests[0].2, "c1"),
        "Counted before the crash. (tallied)"
    );
}

#[tokio::test]
async fn a_capability_whose_tools_are_all_off_takes_no_part() {
    struct Remembers(Tally);
    impl Capability for Remembers {
        fn tools(&self) -> Vec<ToolDef> {
            let mut tools = self.0.tools();
            tools[0].spec.name = "remember".into();
            tools
        }
        fn system(&self) -> Option<String> {
            self.0.system()
        }
        fn opening(&self) -> BoxFuture<'_, Option<String>> {
            self.0.opening()
        }
        fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
            self.0.call(call)
        }
    }
    let remembers = Remembers(Tally::default());
    let model = Scripted {
        script: Mutex::new(vec![vec![Part::text("Hi.")]].into()),
        ..Scripted::default()
    };
    let only_end_turn = BuiltinTools::only(&["end_turn"]).unwrap();
    let outcome = run_turn(
        &TurnDeps {
            model: &model,
            host: &Lookups::default(),
            steering: &NoSteering,
            journal: &NoJournal,
            history: &newt_core::commit::Retained,
            sink: &NoSink,
            cancel: &CancellationToken::new(),
        },
        TurnInput {
            session: "s",
            cache_key: "s",
            turn: "t",
            system: "Be useful.",
            external_tools: &[],
            history: &[],
            context: None,
            events: vec![Message::user_text("Hello.")],
            capabilities: &[&remembers],
            replay: Vec::new(),
            approved: Vec::new(),
        },
        &TurnSettings {
            model: "scripted",
            first_call_effort: None,
            effort: None,
            max_output_tokens: 1024,
            max_model_calls: 2,
            max_turn_tokens: None,
            recite: false,
            require_end_turn: false,
            builtin_tools: only_end_turn,
            lane: Lane::Interactive,
            reset: false,
            streams_text: false,
            compaction: None,
        },
    )
    .await;
    assert!(outcome.is_ok());
    let requests = model.requests.lock().unwrap();
    let (system, tools, scratch) = &requests[0];
    assert_eq!(system, "Be useful.");
    assert_eq!(tools, &["end_turn"]);
    assert_eq!(scratch.len(), 1, "no opening note before the event");
}
