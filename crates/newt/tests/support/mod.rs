//! A running newt whose model repeats what it hears.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::ModelRequest;
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_server::backend::StaticBackend;
use newt_server::client::{Client, SessionRef};
use newt_server::http::{AppState, router};
use newt_server::live::spawn_listener;
use newt_server::runner::{Runner, RunnerConfig};
use newt_server::store::Store;
use newt_server::store::kv::KvStore;
use newt_server::store::kv::memory::Memory;
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// Repeats every message of the person it can see.
struct Echo;

impl Model for Echo {
    async fn stream(
        &self,
        request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        let messages = request.prompt.messages();
        let heard: Vec<&str> = messages
            .filter(|message| message.role == Role::User)
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let end = ToolCall {
            id: format!("end-{}", heard.len()),
            name: "end_turn".into(),
            arguments: json!({ "nothing_new": "a chat" }),
        };
        Ok(ModelResponse {
            message: Message {
                role: Role::Assistant,
                parts: vec![Part::text(heard.join(" + ")), Part::ToolCall(end)],
            },
            usage: Usage::default(),
            stop: StopReason::ToolUse,
            timing: CallTiming::default(),
            response_id: None,
            request_ids: BTreeMap::new(),
        })
    }
}

/// A newt with agents `assistant` and `canary`, the second on a dry run, and
/// a conversation of two turns, `assistant/ana`.
pub async fn start() -> (Client, Store) {
    let store = Store::new(KvStore::new(Memory::default()));
    let (live, listener) = spawn_listener(store.clone()).await.unwrap();
    std::mem::forget(listener);
    let backend = StaticBackend {
        system: "You are a helpful agent.".into(),
        model: "test".into(),
        workspace: newt_capabilities::workspace::Workspace::default(),
    };
    let runner = Runner::builder(store.clone(), backend, Echo)
        .config(RunnerConfig {
            sweep_every: Duration::from_millis(50),
            ..RunnerConfig::default()
        })
        .live(live.clone())
        .build();
    std::mem::forget(runner.spawn_loops());
    let tokens = ["assistant", "canary"].map(|agent| (agent.to_owned(), "secret".to_owned()));
    let state = AppState {
        store: store.clone(),
        tokens: Arc::new(HashMap::from(tokens)),
        live,
        shutdown: CancellationToken::new(),
        observers: newt_server::observe::events::Observers::default(),
        live_meta: Arc::default(),
        live_stream: Arc::default(),
        dry_run: Arc::new(HashSet::from(["canary".to_owned()])),
        budgets: Arc::default(),
        metrics: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });

    let client = Client::new(&format!("http://{address}"), "secret");
    let ana: SessionRef = "assistant/ana".parse().unwrap();
    for text in ["add milk", "and eggs"] {
        client.send_event(&ana, text, text).await.unwrap();
        client.wait_until_idle(&ana).await.unwrap();
    }
    (client, store)
}
