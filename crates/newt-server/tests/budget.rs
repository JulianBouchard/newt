#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the scripted model answers at once"
)]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use newt_capabilities::workspace::Workspace;
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::ModelRequest;
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_server::backend::StaticBackend;
use newt_server::budget::Budgets;
use newt_server::http::{AppState, router};
use newt_server::observe::cache_card::Prices;
use newt_server::runner::{Runner, RunnerConfig};
use newt_server::store::kv::KvStore;
use newt_server::store::kv::memory::Memory;
use newt_server::store::timers::Timer;
use newt_server::store::{InboundKind, Policy, Priority, Store};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

/// Ends every turn in one call: 100,000 tokens in, half of them cached, and
/// 10,000 out.
struct OneCall;

impl Model for OneCall {
    async fn stream(
        &self,
        _request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        let end = ToolCall {
            id: "end".into(),
            name: "end_turn".into(),
            arguments: json!({ "nothing_new": "a chat" }),
        };
        Ok(ModelResponse {
            message: Message {
                role: Role::Assistant,
                parts: vec![Part::ToolCall(end)],
            },
            usage: Usage {
                input_tokens: 100_000,
                cache_read_tokens: 50_000,
                output_tokens: 10_000,
                ..Usage::default()
            },
            stop: StopReason::ToolUse,
            timing: CallTiming::default(),
            response_id: None,
            request_ids: BTreeMap::new(),
        })
    }
}

/// One call costs 0.05 x $2 + 0.05 x $1 + 0.01 x $10 = $0.25.
const PRICES: Prices = Prices {
    input: 2.0,
    cached: 1.0,
    output: 10.0,
};

struct Newt {
    url: String,
    store: Store,
    http: reqwest::Client,
}

impl Newt {
    /// Agent `capped` may spend $0.50 a day in each session, `free` anything.
    async fn start() -> Self {
        let store = Store::new(KvStore::new(Memory::default()));
        let budgets = Arc::new(Budgets {
            per_day: HashMap::from([("capped".to_owned(), 0.5)]),
            prices: HashMap::from([("test".to_owned(), PRICES)]),
        });
        let backend = StaticBackend {
            system: "You are a helpful agent.".into(),
            model: "test".into(),
            workspace: Workspace::default(),
        };
        let runner = Runner::builder(store.clone(), backend, OneCall)
            .config(RunnerConfig {
                sweep_every: Duration::from_millis(50),
                ..RunnerConfig::default()
            })
            .budgets(Arc::clone(&budgets))
            .build();
        std::mem::forget(runner.spawn_loops());
        let tokens = ["capped", "free"].map(|agent| (agent.to_owned(), "secret".to_owned()));
        let state = AppState {
            store: store.clone(),
            tokens: Arc::new(HashMap::from(tokens)),
            live: newt_server::live::Topics::default(),
            shutdown: CancellationToken::new(),
            observers: newt_server::observe::events::Observers::default(),
            live_meta: Arc::default(),
            live_stream: Arc::default(),
            budgets,
            dry_run: Arc::default(),
            metrics: Arc::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
        Self {
            url,
            store,
            http: reqwest::Client::new(),
        }
    }

    async fn send(&self, session: &str, id: &str) -> reqwest::Response {
        let (agent, key) = session.split_once('/').unwrap();
        self.http
            .post(format!(
                "{}/v1/agents/{agent}/sessions/{key}/events",
                self.url
            ))
            .bearer_auth("secret")
            .json(&json!({ "id": id, "text": "hello" }))
            .send()
            .await
            .unwrap()
    }

    async fn status(&self, session: &str) -> Value {
        let (agent, key) = session.split_once('/').unwrap();
        let response = self
            .http
            .get(format!("{}/v1/agents/{agent}/sessions/{key}", self.url))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        response.json().await.unwrap()
    }

    /// Sends an event newt must take, and waits for its turn to end.
    async fn turn(&self, session: &str, id: &str) {
        assert!(self.send(session, id).await.status().is_success());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = self.status(session).await;
            if status["pending_events"] == 0 && status["lease_owner"].is_null() {
                return;
            }
            assert!(Instant::now() < deadline, "{status}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn a_session_past_its_budget_takes_no_events_until_tomorrow() {
    let newt = Newt::start().await;
    newt.turn("capped/ana", "e1").await;
    assert_eq!(newt.status("capped/ana").await["spent_today"], 0.25);
    newt.turn("capped/ana", "e2").await;

    let refused = newt.send("capped/ana", "e3").await;
    assert_eq!(refused.status(), 429);
    let wait: u64 = refused.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=86_400).contains(&wait), "{wait}");
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["code"], "budget_reached");
    let status = newt.status("capped/ana").await;
    assert_eq!(status["spent_today"], 0.5);
    assert_eq!(status["pending_events"], 0);

    newt.turn("capped/ben", "e1").await;
}

#[tokio::test]
async fn an_agent_without_a_budget_is_neither_counted_nor_stopped() {
    let newt = Newt::start().await;
    for id in ["e1", "e2", "e3"] {
        newt.turn("free/ana", id).await;
    }
    assert_eq!(newt.status("free/ana").await.get("spent_today"), None);
}

#[tokio::test]
async fn work_that_reaches_a_spent_session_another_way_waits() {
    let newt = Newt::start().await;
    newt.turn("capped/ana", "e1").await;
    newt.turn("capped/ana", "e2").await;
    let timer = Timer {
        images: Vec::new(),
        id: "later".to_owned(),
        due_at: OffsetDateTime::UNIX_EPOCH,
        kind: InboundKind::default(),
        policy: Policy::default(),
        priority: Priority::default(),
        text: "check in".to_owned(),
        meta: None,
    };
    newt.store.set_timer("capped", "ana", timer).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while newt.status("capped/ana").await["pending_events"] == 0 {
        assert!(Instant::now() < deadline, "the timer never went off");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let status = newt.status("capped/ana").await;
    assert_eq!(status["pending_events"], 1);
    assert_eq!(status["spent_today"], 0.5);
    assert_eq!(status["lease_owner"], Value::Null);
}
