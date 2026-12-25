#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the scripted model answers at once"
)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use newt_capabilities::workspace::Workspace;
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::ModelRequest;
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_server::agents::{AgentOptions, Agents};
use newt_server::backend::StaticBackend;
use newt_server::http::{AppState, router};
use newt_server::runner::{Runner, RunnerConfig};
use newt_server::store::timers::Timer;
use newt_server::store::{InboundEvent, LiveDetail, Store};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio_util::sync::CancellationToken;

/// Answers from a script and keeps what each request said.
struct Scripted {
    script: Mutex<VecDeque<Message>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Model for Scripted {
    async fn stream(
        &self,
        request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        let said = serde_json::to_string(request.prompt.scratch).unwrap();
        self.requests.lock().unwrap().push(said);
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

fn calls(name: &str, id: &str, arguments: Value) -> Message {
    Message {
        role: Role::Assistant,
        parts: vec![Part::ToolCall(ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        })],
    }
}

fn end(id: &str) -> Message {
    calls("end_turn", id, json!({ "nothing_new": "done" }))
}

fn runner(
    store: &Store,
    script: Vec<Message>,
) -> (Runner<StaticBackend, Scripted>, Arc<Mutex<Vec<String>>>) {
    let requests = Arc::default();
    let model = Scripted {
        script: Mutex::new(script.into()),
        requests: Arc::clone(&requests),
    };
    let backend = StaticBackend {
        system: "You keep your word.".into(),
        model: "test".into(),
        workspace: Workspace::default(),
    };
    let runner = Runner::builder(store.clone(), backend, model)
        .config(RunnerConfig {
            lease_ttl: Duration::from_secs(1),
            sweep_every: Duration::from_millis(50),
            shutdown_grace: Duration::from_secs(1),
            backoff_base: Duration::from_millis(10),
            ..RunnerConfig::default()
        })
        .agents(Agents::from_iter([(
            "assistant",
            AgentOptions {
                timers: true,
                ..AgentOptions::default()
            },
        )]))
        .build();
    (runner, requests)
}

async fn eventually(what: &str, check: impl AsyncFn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !check().await {
        assert!(Instant::now() < deadline, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn timer(id: &str, due_at: &str) -> Timer {
    serde_json::from_value(json!({ "id": id, "due_at": due_at, "text": format!("{id} is due") }))
        .unwrap()
}

const LONG_AGO: &str = "2026-01-01T09:00:00Z";

async fn history(store: &Store, key: &str) -> String {
    let entries = store.read_history("assistant", key).await.unwrap();
    serde_json::to_string(&entries).unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_agent_wakes_its_own_session_with_the_note_it_left(pool: PgPool) {
    let store = Store::postgres(pool);
    let at = (OffsetDateTime::now_utc() + Duration::from_secs(2))
        .format(&Rfc3339)
        .unwrap();
    let note = "Ask how the interview went";
    let (runner, requests) = runner(
        &store,
        vec![
            calls("set_timer", "c1", json!({ "note": note, "at": at })),
            end("c2"),
            end("c3"),
        ],
    );
    let loops = runner.spawn_loops();
    let event: InboundEvent =
        serde_json::from_value(json!({ "id": "e1", "text": "My interview is at noon" })).unwrap();
    store
        .accept_event("assistant", "s", &event, LiveDetail::default())
        .await
        .unwrap();

    eventually("the timer's own turn", async || {
        requests.lock().unwrap().len() == 3
    })
    .await;
    eventually("the timer's turn commits", async || {
        history(&store, "s")
            .await
            .contains("A timer you set went off")
    })
    .await;
    runner.shutdown().await;
    loops.await.unwrap();

    let requests = requests.lock().unwrap().clone();
    assert!(requests[0].contains("It is "), "{}", requests[0]);
    assert!(!requests[0].contains(note), "{}", requests[0]);
    assert!(requests[2].contains(note), "{}", requests[2]);
    assert_eq!(store.timers("assistant", "s").await.unwrap(), []);
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_instances_firing_one_timer_add_its_event_once(pool: PgPool) {
    let store = Store::postgres(pool.clone());
    for id in ["a", "b", "c"] {
        store
            .set_timer("other", id, timer(id, LONG_AGO))
            .await
            .unwrap();
    }
    let (one, _) = runner(&store, vec![]);
    let (two, _) = runner(&store, vec![]);
    tokio::join!(one.sweep(), two.sweep());
    for id in ["a", "b", "c"] {
        assert_eq!(store.timers("other", id).await.unwrap(), []);
    }
    let events: Vec<(String, i64)> =
        sqlx::query_as("select key, count(*) from inbox group by key order by key")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(events, ["a", "b", "c"].map(|key| (key.to_owned(), 1)));
    one.shutdown().await;
    two.shutdown().await;
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_timer_waits_for_room_in_a_full_inbox_and_holds_up_no_other_session(pool: PgPool) {
    let store = Store::new(
        newt_server::store::postgres::PgStore::new(pool.clone())
            .with_max_pending(HashMap::from([("other".to_owned(), 1)])),
    );
    let event: InboundEvent =
        serde_json::from_value(json!({ "id": "e1", "text": "first" })).unwrap();
    store
        .accept_event("other", "full", &event, LiveDetail::default())
        .await
        .unwrap();
    sqlx::query("update sessions set retry_after = now() + interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    for key in ["full", "free"] {
        store
            .set_timer("other", key, timer("t", LONG_AGO))
            .await
            .unwrap();
    }
    let (runner, _) = runner(&store, vec![]);
    runner.sweep().await;
    assert_eq!(store.timers("other", "full").await.unwrap().len(), 1);
    assert_eq!(store.timers("other", "free").await.unwrap(), []);

    sqlx::query("update inbox set consumed_at = now() where key = 'full'")
        .execute(&pool)
        .await
        .unwrap();
    runner.sweep().await;
    assert_eq!(store.timers("other", "full").await.unwrap(), []);
    runner.shutdown().await;
}

async fn serve(pool: PgPool) -> String {
    let state = AppState::new(
        Store::postgres(pool),
        HashMap::from([("assistant".to_owned(), "secret".to_owned())]),
        newt_server::live::Topics::default(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    format!("http://{address}/v1/agents/assistant/sessions/s/timers")
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_application_sets_lists_and_deletes_timers(pool: PgPool) {
    let url = serve(pool).await;
    let client = reqwest::Client::new();
    let post = async |body: Value| {
        let answer = client
            .post(&url)
            .bearer_auth("secret")
            .json(&body)
            .send()
            .await
            .unwrap();
        (
            answer.status().as_u16(),
            answer.json::<Value>().await.unwrap(),
        )
    };
    let list = async || {
        let answer = client.get(&url).bearer_auth("secret").send().await.unwrap();
        answer.json::<Value>().await.unwrap()["timers"].clone()
    };
    assert_eq!(list().await, json!([]));

    let mut body = json!({ "id": "check-in", "due_at": "2199-01-04T09:00:00+01:00", "text": "Check in", "kind": "signal" });
    let (status, set) = post(body.clone()).await;
    assert_eq!((status, &set["due_at"]), (200, &body["due_at"]));
    body["text"] = json!("Check in, gently");
    post(body).await;
    let timers = list().await;
    assert_eq!(timers.as_array().unwrap().len(), 1, "{timers}");
    assert_eq!(timers[0]["text"], "Check in, gently");

    let digest = json!({ "id": "digest", "text": "Send the digest", "repeat": { "cron": "0 9 * * 1-5", "timezone": "Europe/Lisbon" } });
    let (status, set) = post(digest.clone()).await;
    assert_eq!((status, &set["repeat"]), (200, &digest["repeat"]));
    assert!(set["due_at"].is_string(), "{set}");
    assert_eq!(post(digest).await.1, set);

    for wrong in [
        json!({ "id": "x", "text": "hi", "repeat": { "cron": "0 9 * *" } }),
        json!({ "id": "x", "text": "hi", "repeat": { "cron": "0 9 * * *", "until": LONG_AGO } }),
        json!({ "id": "x", "text": "hi", "repeat": { "cron": "0 9 * * *", "seconds": 5 } }),
        json!({ "id": "x", "text": "hi", "due_at": "2199-01-04T09:00:00Z", "repeat": { "cron": "0 9 * * *" } }),
        json!({ "id": "x", "text": "no time" }),
        json!({ "id": "x", "due_at": "tomorrow", "text": "hi" }),
        json!({ "id": "x", "due_at": "2199-01-04T09:00:00Z", "text": " " }),
        json!({ "id": "x/y", "due_at": "2199-01-04T09:00:00Z", "text": "hi" }),
        json!({ "id": "", "due_at": "2199-01-04T09:00:00Z", "text": "hi" }),
        json!({ "id": "x", "due_at": "2199-01-04T09:00:00Z", "text": "hi", "cron": "* * * * *" }),
    ] {
        let (status, answer) = post(wrong).await;
        assert_eq!(status, 400, "{answer}");
    }

    let delete = async || {
        let request = client.delete(format!("{url}/check-in"));
        let answer = request.bearer_auth("secret").send().await.unwrap();
        answer.status().as_u16()
    };
    assert_eq!(delete().await, 204);
    assert_eq!(delete().await, 404);
    let unsigned = client.get(&url).send().await.unwrap();
    assert_eq!(unsigned.status(), 401);
}
