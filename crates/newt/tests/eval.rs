//! `newt eval` against a running server, with a model that repeats what it
//! hears.
#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the echo model answers at once"
)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use newt::eval::{Suite, run_suite};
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
async fn start() -> (Client, Store) {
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

async fn eval(client: &Client, suite: &str) -> (String, Result<(), String>) {
    let suite: Suite = suite.parse().unwrap();
    let mut out = Vec::new();
    let result = run_suite(client, &suite, false, &mut out).await;
    let result = result.map_err(|error| format!("{error:#}"));
    (String::from_utf8(out).unwrap(), result)
}

#[tokio::test]
async fn cases_run_on_copies_of_a_conversation_and_say_what_went_wrong() {
    let (client, store) = start().await;
    let (out, result) = eval(
        &client,
        r#"
        agent = "canary"

        [[case]]
        name = "the second turn again"
        from = "assistant/ana"
        turn = 1
        calls = ["end_turn"]
        never_calls = ["send_message"]
        says = ["Add milk + and eggs"]
        runs = 3

        [[case]]
        name = "another second message"
        from = "assistant/ana"
        turn = 1
        event = "and bread"
        says = ["add milk + and bread"]
        never_says = ["eggs"]

        [[case]]
        name = "a third message"
        from = "assistant/ana"
        event = "and bread"
        says = ["and eggs", "butter"]
        never_calls = ["end_turn"]

        [[case]]
        name = "the first turn again"
        from = "assistant/ana"
        turn = 0
        never_says = ["eggs"]

        [[case]]
        name = "a new conversation"
        event = "hello"
        says = ["hello"]
        "#,
    )
    .await;

    assert_eq!(
        out,
        "\
ok   3/3  the second turn again
ok   1/1  another second message
FAIL 0/1  a third message
       run 1: called end_turn
       run 1: did not say \"butter\"
ok   1/1  the first turn again
ok   1/1  a new conversation
"
    );
    assert_eq!(result, Err("1 of 5 cases failed".to_owned()));
    let ana = store.session_status("assistant", "ana").await.unwrap();
    assert_eq!(ana.unwrap().pending_events, 0);
    let sessions = newt_server::client::SessionRef {
        agent: "assistant".into(),
        key: "ana".into(),
    };
    assert_eq!(client.turns(&sessions).await.unwrap().len(), 2);
}

#[tokio::test]
async fn an_agent_whose_tools_run_for_real_is_refused() {
    let (client, _store) = start().await;
    let (out, result) = eval(
        &client,
        r#"
        agent = "assistant"
        [[case]]
        name = "hello"
        event = "hello"
        says = ["hello"]
        "#,
    )
    .await;
    assert_eq!(out, "");
    assert!(result.unwrap_err().contains("is not on a dry run"));
}

#[tokio::test]
async fn a_case_that_cannot_run_or_checks_nothing_is_refused_by_name() {
    let refused = |case: &str| {
        let suite = format!("agent = \"canary\"\n[[case]]\nname = \"x\"\n{case}");
        format!("{:#}", suite.parse::<Suite>().unwrap_err())
    };
    for (case, why) in [
        ("says = [\"a\"]", "say what happens"),
        ("event = \"a\"", "it checks nothing"),
        (
            "event = \"a\"\nturn = 1\nsays = [\"a\"]",
            "needs the conversation",
        ),
        ("event = \"a\"\nsays = [\"a\"]\nruns = 0", "`runs` must be"),
        (
            "event = \"a\"\nsays = [\"a\"]\npasses = 2",
            "`passes` must be",
        ),
        (
            "event = \"a\"\nfrom = \"ana\"\nsays = [\"a\"]",
            "is not agent/key",
        ),
    ] {
        let error = refused(case);
        assert!(
            error.starts_with("case \"x\": ") && error.contains(why),
            "{error}"
        );
    }
    assert!(refused("event = \"a\"\nsay = [\"a\"]").contains("unknown field `say`"));
}
