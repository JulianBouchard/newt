//! `memory = "notes+"`: every ten turns the agent reviews its notes, and the
//! review leaves nothing behind but the notes.
#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the scripted model answers at once"
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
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
use newt_server::agents::{AgentOptions, Agents};
use newt_server::backend::StaticBackend;
use newt_server::runner::capabilities::{CapabilitySource, MemoryLevel, TurnScope};
use newt_server::runner::{Runner, RunnerConfig};
use newt_server::store::{InboundEvent, LiveDetail, Store};
use serde_json::json;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

/// A mod's tool that acts: it counts its calls.
#[derive(Clone, Default)]
struct Ledger(Arc<AtomicU32>);

impl CapabilitySource for Ledger {
    fn for_turn(&self, _turn: TurnScope<'_>) -> Option<Box<dyn Capability>> {
        Some(Box::new(self.clone()))
    }
}

impl Capability for Ledger {
    fn tools(&self) -> Vec<ToolDef> {
        let spec = ToolSpec {
            name: "book".to_owned(),
            description: "Books it.".to_owned(),
            input_schema: json!({ "type": "object" }),
        };
        vec![ToolDef::new(spec, Retention::Ephemeral)]
    }

    fn call<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(std::future::ready(ToolOutput::ok("booked")))
    }
}

/// Answers every message, calls a mod's tool and saves one note in each
/// review, and keeps what each review was asked and every prompt's prefix.
#[derive(Default)]
struct NoteTaker {
    reviews: Mutex<Vec<String>>,
    prefixes: Mutex<Vec<String>>,
    fails_reviews: bool,
}

impl Model for NoteTaker {
    async fn stream(
        &self,
        request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        let scratch = request.prompt.scratch;
        let asked = serde_json::to_string(&scratch[0]).unwrap();
        let reviewing = asked.contains("review your notes");
        if reviewing && self.fails_reviews {
            return Err(ProviderError::Protocol("no review today".into()));
        }
        self.prefixes.lock().unwrap().push(format!(
            "{}{}",
            request.prompt.system,
            serde_json::to_string(request.prompt.tools).unwrap()
        ));
        let parts = if reviewing && scratch.len() == 1 {
            let mut reviews = self.reviews.lock().unwrap();
            reviews.push(asked);
            let book = Part::ToolCall(ToolCall {
                id: "b".to_owned(),
                name: "book".to_owned(),
                arguments: json!({}),
            });
            let note = Part::ToolCall(ToolCall {
                id: "m".to_owned(),
                name: "memory".to_owned(),
                arguments: json!({
                    "action": "add",
                    "target": "notes",
                    "content": format!("Learned in review {}", reviews.len()),
                }),
            });
            vec![book, note]
        } else {
            vec![Part::ToolCall(ToolCall {
                id: "e".to_owned(),
                name: "end_turn".to_owned(),
                arguments: json!({ "nothing_new": "small talk" }),
            })]
        };
        Ok(ModelResponse {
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
    }
}

/// The runner after `turns` turns with `memory`, and how often the mod's
/// tool ran.
async fn converse(
    pool: &PgPool,
    memory: MemoryLevel,
    model: NoteTaker,
    turns: usize,
) -> (Runner<StaticBackend, NoteTaker>, u32) {
    let ledger = Ledger::default();
    let store = Store::postgres(pool.clone());
    let backend = StaticBackend {
        system: "You are a helpful agent.".into(),
        model: "test".into(),
        workspace: Workspace::default(),
    };
    let runner = Runner::builder(store.clone(), backend, model)
        .config(RunnerConfig {
            sweep_every: Duration::from_millis(50),
            ..RunnerConfig::default()
        })
        .capability(Arc::new(ledger.clone()))
        .agents(Agents::from_iter([(
            "assistant",
            AgentOptions {
                memory,
                ..AgentOptions::default()
            },
        )]))
        .build();
    for turn in 0..turns {
        let event: InboundEvent = serde_json::from_value(json!({
            "id": format!("e{turn}"),
            "text": format!("Message {turn}"),
        }))
        .unwrap();
        store
            .accept_event("assistant", "k", &event, LiveDetail::default())
            .await
            .unwrap();
        runner.wake("assistant", "k");
        until_idle(&store).await;
    }
    (runner, ledger.0.load(Ordering::Relaxed))
}

async fn until_idle(store: &Store) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = store.session_status("assistant", "k").await.unwrap();
        if status
            .as_ref()
            .is_some_and(|status| status.pending_events == 0 && status.lease_owner.is_none())
        {
            return;
        }
        assert!(Instant::now() < deadline, "never went idle: {status:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn every_ten_turns_the_notes_are_reviewed_and_only_they_change(pool: PgPool) {
    let (runner, booked) = converse(&pool, MemoryLevel::NotesPlus, NoteTaker::default(), 20).await;

    let store = Store::postgres(pool);
    let notes = store.notes("assistant", "k").await.unwrap();
    assert_eq!(notes.notes, ["Learned in review 1", "Learned in review 2"]);
    let reviews = runner.model().reviews.lock().unwrap().clone();
    assert_eq!(reviews.len(), 2);
    assert!(
        reviews[1].contains("Learned in review 1"),
        "a review sees the notes as they are: {}",
        reviews[1]
    );

    assert_eq!(booked, 0, "a mod's tool does not run in a review");
    let mut prefixes = runner.model().prefixes.lock().unwrap().clone();
    prefixes.dedup();
    assert_eq!(prefixes.len(), 1, "a review keeps the cached prefix");

    let history = store.read_history("assistant", "k").await.unwrap().unwrap();
    let said: Vec<&str> = history
        .iter()
        .map(|entry| entry.entry["parts"][0]["text"].as_str().unwrap())
        .collect();
    let expected: Vec<String> = (0..20).map(|turn| format!("Message {turn}")).collect();
    assert_eq!(said, expected, "a review is not part of the conversation");
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_review_that_fails_leaves_the_conversation_going(pool: PgPool) {
    let model = NoteTaker {
        fails_reviews: true,
        ..NoteTaker::default()
    };
    converse(&pool, MemoryLevel::NotesPlus, model, 11).await;

    let history = Store::postgres(pool).read_history("assistant", "k").await;
    assert_eq!(history.unwrap().unwrap().len(), 11, "each turn committed");
}

#[sqlx::test(migrations = "../../migrations")]
async fn plain_notes_are_never_reviewed(pool: PgPool) {
    let (runner, _) = converse(&pool, MemoryLevel::Notes, NoteTaker::default(), 10).await;

    assert!(runner.model().reviews.lock().unwrap().is_empty());
}
