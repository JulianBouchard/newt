#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the scripted model answers at once"
)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use newt_capabilities::workspace::Workspace;
use newt_core::capability::Capability;
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::{ModelRequest, ToolSpec};
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_core::tools::{Retention, ToolDef, ToolOutput};
use newt_server::backend::StaticBackend;
use newt_server::runner::capabilities::{CapabilitySource, TurnScope};
use newt_server::runner::{Runner, RunnerConfig};
use newt_server::store::{InboundEvent, LiveDetail, Store};
use serde_json::json;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

/// Answers from a script and keeps what each request offered and said.
struct RecordingModel {
    script: Mutex<VecDeque<Message>>,
    requests: Requests,
}

/// Each request's tool names and what its scratch said.
type Requests = Arc<Mutex<Vec<(Vec<String>, String)>>>;

impl Model for RecordingModel {
    async fn stream(
        &self,
        request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        let tools = request
            .prompt
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        let said = serde_json::to_string(request.prompt.scratch).unwrap();
        self.requests.lock().unwrap().push((tools, said));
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

/// A mod's capability: `stamp` answers with the session it was built for.
struct Stamps {
    serves: &'static str,
    built_for: Arc<Mutex<Vec<(String, String)>>>,
}

struct Stamp {
    key: String,
}

impl CapabilitySource for Stamps {
    fn for_turn(&self, turn: TurnScope<'_>) -> Option<Box<dyn Capability>> {
        if turn.agent != self.serves {
            return None;
        }
        self.built_for
            .lock()
            .unwrap()
            .push((turn.agent.to_owned(), turn.key.to_owned()));
        Some(Box::new(Stamp {
            key: turn.key.to_owned(),
        }))
    }
}

impl Capability for Stamp {
    fn tools(&self) -> Vec<ToolDef> {
        vec![ToolDef::new(
            ToolSpec {
                name: "stamp".to_owned(),
                description: "Stamps the session.".to_owned(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
            Retention::Ephemeral,
        )]
    }

    fn call<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        Box::pin(std::future::ready(ToolOutput::ok(format!(
            "stamped {}",
            self.key
        ))))
    }
}

fn call(name: &str, id: &str, arguments: serde_json::Value) -> Part {
    Part::ToolCall(ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    })
}

fn assistant(parts: Vec<Part>) -> Message {
    Message {
        role: Role::Assistant,
        parts,
    }
}

fn end() -> Message {
    assistant(vec![
        Part::text("Done."),
        call("end_turn", "end", json!({ "nothing_new": "stamped" })),
    ])
}

fn fast() -> RunnerConfig {
    RunnerConfig {
        lease_ttl: Duration::from_secs(1),
        sweep_every: Duration::from_millis(50),
        shutdown_grace: Duration::from_secs(1),
        backoff_base: Duration::from_millis(10),
        ..RunnerConfig::default()
    }
}

async fn run_one_turn(
    pool: &PgPool,
    agent: &str,
    script: Vec<Message>,
) -> (Requests, Vec<(String, String)>) {
    let store = Store::postgres(pool.clone());
    let requests = Requests::default();
    let model = RecordingModel {
        script: Mutex::new(script.into()),
        requests: Arc::clone(&requests),
    };
    let built_for = Arc::new(Mutex::new(Vec::new()));
    let runner = Runner::builder(
        store.clone(),
        StaticBackend {
            system: "You stamp.".into(),
            model: "test".into(),
            workspace: Workspace::default(),
        },
        model,
    )
    .config(fast())
    .capability(Arc::new(Stamps {
        serves: "assistant",
        built_for: Arc::clone(&built_for),
    }))
    .build();
    let loops = runner.spawn_loops();
    let event: InboundEvent =
        serde_json::from_value(json!({ "id": "e1", "text": "stamp it" })).unwrap();
    store
        .accept_event(agent, "s1", &event, LiveDetail::default())
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = store.session_status(agent, "s1").await.unwrap();
        if status.is_some_and(|status| status.pending_events == 0 && status.lease_owner.is_none()) {
            break;
        }
        assert!(Instant::now() < deadline, "the turn never committed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    runner.shutdown().await;
    drop(runner);
    loops.await.unwrap();
    let built = built_for.lock().unwrap().clone();
    (requests, built)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_capability_source_adds_its_tool_to_the_turns_of_the_agents_it_serves(pool: PgPool) {
    let script = vec![assistant(vec![call("stamp", "c1", json!({}))]), end()];

    let (requests, built_for) = run_one_turn(&pool, "assistant", script).await;

    assert_eq!(built_for, [("assistant".to_owned(), "s1".to_owned())]);
    let requests = requests.lock().unwrap();
    assert!(
        requests[0].0.iter().any(|tool| tool == "stamp"),
        "stamp is offered: {:?}",
        requests[0].0
    );
    assert!(
        requests[1].1.contains("stamped s1"),
        "its result reaches the model: {}",
        requests[1].1
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_capability_source_stays_out_of_agents_it_does_not_serve(pool: PgPool) {
    let (requests, built_for) = run_one_turn(&pool, "other", vec![end()]).await;

    assert_eq!(built_for, []);
    let requests = requests.lock().unwrap();
    assert!(!requests[0].0.iter().any(|tool| tool == "stamp"));
}
