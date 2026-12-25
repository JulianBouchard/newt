#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the scripted model answers at once"
)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use newt_capabilities::skills::SkillSource;
use newt_capabilities::workspace::Workspace;
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::{ModelRequest, ToolSpec};
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_core::tools::{CallContext, Retention, ToolDef, ToolHost, ToolOutput};
use newt_server::agents::{AgentOptions, Agents};
use newt_server::backend::{Backend, BackendError, Prepared, StaticBackend, TurnRequest};
use newt_server::runner::dry_run::DryRun;
use newt_server::runner::{Runner, RunnerConfig};
use newt_server::store::kv::KvStore;
use newt_server::store::kv::memory::Memory;
use newt_server::store::{InboundEvent, LiveDetail, Store};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// The tools that ran, by name, and the sessions the backend was asked for.
#[derive(Clone, Default)]
struct App {
    /// Whether `order_book` waits for the person's approval.
    asks: bool,
    ran: Arc<Mutex<Vec<String>>>,
    sessions: Arc<Mutex<Vec<String>>>,
    turn_ends: Arc<Mutex<Vec<Value>>>,
}

impl SkillSource for App {}

impl ToolHost for App {
    async fn call(&self, call: &ToolCall, _context: &CallContext) -> ToolOutput {
        self.ran.lock().unwrap().push(call.name.clone());
        ToolOutput::ok(format!("{} ran", call.name))
    }
}

impl Backend for App {
    type Host = Self;

    async fn prepare(
        &self,
        agent: &str,
        key: &str,
        request: &TurnRequest,
    ) -> Result<Prepared<Self>, BackendError> {
        self.sessions.lock().unwrap().push(key.to_owned());
        let backend = StaticBackend {
            system: "You sell books.".into(),
            model: "test".into(),
            workspace: Workspace::default(),
        };
        let prepared = backend.prepare(agent, key, request).await?;
        let tool = |name: &str, retention| {
            let spec = ToolSpec {
                name: name.to_owned(),
                description: name.to_owned(),
                input_schema: json!({ "type": "object" }),
            };
            ToolDef::new(spec, retention)
        };
        Ok(Prepared {
            system: prepared.system,
            tools: vec![
                tool("find_book", Retention::Ephemeral),
                tool("look_up_price", Retention::Ephemeral),
                ToolDef {
                    needs_approval: self.asks,
                    ..tool("order_book", Retention::Durable)
                },
                tool("send_message", Retention::Outward),
            ],
            context: prepared.context,
            skills: prepared.skills,
            workspace: prepared.workspace,
            settings: prepared.settings,
            state: prepared.state,
            choice: prepared.choice,
            turn_end: true,
            turn_state: prepared.turn_state,
            host: self.clone(),
        })
    }

    async fn turn_end(&self, _agent: &str, payload: &Value) -> Result<(), BackendError> {
        self.turn_ends.lock().unwrap().push(payload.clone());
        Ok(())
    }
}

/// Answers from a script and keeps what the last request said.
struct Scripted {
    script: Mutex<VecDeque<Message>>,
    last: Arc<Mutex<String>>,
}

impl Model for Scripted {
    async fn stream(
        &self,
        request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        *self.last.lock().unwrap() = serde_json::to_string(request.prompt.scratch).unwrap();
        let message = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ProviderError::Protocol("script exhausted".into()))?;
        Ok(ModelResponse {
            message,
            usage: Usage::default(),
            stop: StopReason::ToolUse,
            timing: CallTiming::default(),
            response_id: None,
            request_ids: BTreeMap::new(),
        })
    }
}

fn calls(names: &[&str]) -> Message {
    let parts = names.iter().map(|name| {
        Part::ToolCall(ToolCall {
            id: format!("call-{name}"),
            name: (*name).to_owned(),
            arguments: json!({ "nothing_new": "done" }),
        })
    });
    Message {
        role: Role::Assistant,
        parts: parts.collect(),
    }
}

/// One turn of agent `shop` in session `ana~2`, and what the model was told.
async fn one_turn(dry_run: Option<DryRun>) -> (App, String) {
    let store = Store::new(KvStore::new(Memory::default()));
    let app = App {
        asks: dry_run.is_some(),
        ..App::default()
    };
    let last = Arc::default();
    let model = Scripted {
        script: Mutex::new(VecDeque::from([
            calls(&["find_book", "look_up_price", "order_book", "send_message"]),
            calls(&["end_turn"]),
        ])),
        last: Arc::clone(&last),
    };
    let runner = Runner::builder(store.clone(), app.clone(), model)
        .config(RunnerConfig {
            sweep_every: Duration::from_millis(50),
            shutdown_grace: Duration::from_secs(1),
            ..RunnerConfig::default()
        })
        .agents(Agents::from_iter([(
            "shop",
            AgentOptions {
                dry_run,
                ..AgentOptions::default()
            },
        )]))
        .build();
    let loops = runner.spawn_loops();
    let event: InboundEvent =
        serde_json::from_value(json!({ "id": "e1", "text": "Order me Dune" })).unwrap();
    store
        .accept_event("shop", "ana~2", &event, LiveDetail::default())
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = store.session_status("shop", "ana~2").await.unwrap();
        if status.is_some_and(|status| status.pending_events == 0 && status.lease_owner.is_none()) {
            break;
        }
        assert!(Instant::now() < deadline, "the turn never committed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    runner.deliver_turn_ends().await;
    runner.shutdown().await;
    loops.await.unwrap();
    let told = last.lock().unwrap().clone();
    (app, told)
}

#[tokio::test]
async fn a_dry_run_reads_for_real_and_answers_the_rest_itself() {
    let answers = BTreeMap::from([("look_up_price".to_owned(), "$12".to_owned())]);
    let (app, told) = one_turn(Some(DryRun { answers })).await;

    assert_eq!(*app.ran.lock().unwrap(), ["find_book"]);
    assert_eq!(
        *app.sessions.lock().unwrap(),
        ["ana"],
        "the agent core is asked about the session this one is a copy of"
    );
    assert_eq!(*app.turn_ends.lock().unwrap(), [] as [Value; 0]);
    for said in ["find_book ran", "$12", "Done."] {
        assert!(told.contains(said), "{said}: {told}");
    }
    assert!(!told.contains("order_book ran"), "{told}");
}

#[tokio::test]
async fn an_agent_not_on_a_dry_run_runs_every_call() {
    let (app, _) = one_turn(None).await;

    let mut ran = app.ran.lock().unwrap().clone();
    ran.sort();
    assert_eq!(
        ran,
        ["find_book", "look_up_price", "order_book", "send_message"]
    );
    assert_eq!(*app.sessions.lock().unwrap(), ["ana~2"]);
    assert_eq!(app.turn_ends.lock().unwrap().len(), 1);
}
