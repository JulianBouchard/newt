#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the scripted model answers at once"
)]

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use newt_capabilities::workspace::Workspace;
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::ModelRequest;
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_server::backend::StaticBackend;
use newt_server::http::{AppState, router};
use newt_server::runner::{Runner, RunnerConfig};
use newt_server::store::Store;
use newt_server::store::kv::KvStore;
use newt_server::store::kv::memory::Memory;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const GIF: &str = "Image(image/gif, 8 base64 bytes)";

/// Ends every turn at once and keeps the parts of the last message it saw,
/// history's and the turn's.
struct Looks {
    history: Arc<Mutex<Vec<Message>>>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Model for Looks {
    async fn stream(
        &self,
        request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        *self.history.lock().unwrap() = request.prompt.history.to_vec();
        *self.seen.lock().unwrap() = request.prompt.scratch[0]
            .parts
            .iter()
            .map(|part| match part {
                Part::Image(image) => format!("{image:?}"),
                Part::Text { text } => text.clone(),
                other => format!("{other:?}"),
            })
            .collect();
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
            usage: Usage::default(),
            stop: StopReason::ToolUse,
            timing: CallTiming::default(),
            response_id: None,
            request_ids: BTreeMap::new(),
        })
    }
}

struct Newt {
    url: String,
    pictures: String,
    history: Arc<Mutex<Vec<Message>>>,
    seen: Arc<Mutex<Vec<String>>>,
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// Where the app keeps its pictures: `/flaky.gif` answers from the second
/// request on.
async fn pictures() -> String {
    let asked = Arc::new(Mutex::new(false));
    let flaky = move || {
        let first = !std::mem::replace(&mut *asked.lock().unwrap(), true);
        async move {
            if first {
                Err(StatusCode::BAD_GATEWAY)
            } else {
                Ok("GIF89a")
            }
        }
    };
    serve(
        Router::new()
            .route("/a.gif", get(|| async { "GIF89a" }))
            .route("/flaky.gif", get(flaky))
            .route("/page", get(|| async { "<html></html>" })),
    )
    .await
}

impl Newt {
    async fn start() -> Self {
        Self::start_with(true).await
    }

    async fn start_with(private_image_urls: bool) -> Self {
        let store = Store::new(KvStore::new(Memory::default()));
        let backend = StaticBackend {
            system: "You are a helpful agent.".into(),
            model: "test".into(),
            workspace: Workspace::default(),
        };
        let (history, seen) = (Arc::default(), Arc::default());
        let model = Looks {
            history: Arc::clone(&history),
            seen: Arc::clone(&seen),
        };
        let runner = Runner::builder(store.clone(), backend, model)
            .config(RunnerConfig {
                sweep_every: Duration::from_millis(50),
                private_image_urls,
                ..RunnerConfig::default()
            })
            .build();
        std::mem::forget(runner.spawn_loops());
        let state = AppState {
            store,
            tokens: Arc::new(HashMap::from([("shop".to_owned(), "secret".to_owned())])),
            live: newt_server::live::Topics::default(),
            shutdown: CancellationToken::new(),
            observers: newt_server::observe::events::Observers::default(),
            live_meta: Arc::default(),
            live_stream: Arc::default(),
            budgets: Arc::default(),
            dry_run: Arc::default(),
            metrics: Arc::default(),
        };
        Self {
            url: serve(router(state)).await,
            pictures: pictures().await,
            history,
            seen,
        }
    }

    async fn post(&self, event: &Value) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("{}/v1/agents/shop/sessions/ana/events", self.url))
            .bearer_auth("secret")
            .json(event)
            .send()
            .await
            .unwrap()
    }

    /// What the model saw of an event with these pictures.
    async fn turn(&self, id: &str, text: &str, pictures: &[&str]) -> Vec<String> {
        self.seen.lock().unwrap().clear();
        let images: Vec<String> = pictures
            .iter()
            .map(|path| format!("{}/{path}", self.pictures))
            .collect();
        let event = json!({ "id": id, "text": text, "images": images });
        assert_eq!(self.post(&event).await.status(), 202);
        self.next_seen().await
    }

    async fn next_seen(&self) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen = self.seen.lock().unwrap().clone();
            if !seen.is_empty() {
                return seen;
            }
            assert!(Instant::now() < deadline, "the model was never asked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn the_model_sees_an_events_images_in_its_turn_and_a_marker_afterwards() {
    let newt = Newt::start().await;
    let seen = newt
        .turn("e1", "Which is better?", &["a.gif", "flaky.gif"])
        .await;
    assert_eq!(seen, [GIF, GIF, "Which is better?"]);

    assert_eq!(newt.turn("e2", " ", &["a.gif"]).await, [GIF]);
    assert_eq!(
        newt.history.lock().unwrap()[0],
        Message::user_text("[image]\n[image]\nWhich is better?")
    );
    newt.turn("e3", "And?", &[]).await;
    assert!(
        newt.history
            .lock()
            .unwrap()
            .contains(&Message::user_text("[image]"))
    );
}

#[tokio::test]
async fn an_image_that_does_not_load_says_why_in_its_place() {
    let newt = Newt::start().await;
    let seen = newt.turn("e1", "Look", &["gone.gif", "page"]).await;
    assert_eq!(
        seen,
        [
            "[an image that did not load: its server answered 404 Not Found]",
            "[an image that did not load: it is not a PNG, JPEG, GIF or WebP image]",
            "Look",
        ]
    );
}

#[tokio::test]
async fn images_newt_cannot_load_are_refused_with_the_event() {
    let newt = Newt::start().await;
    for event in [
        json!({ "id": "e1", "text": "Look", "images": ["data:image/gif;base64,R0lGODlh"] }),
        json!({ "id": "e1", "text": "Look", "images": vec!["https://a.test/1.gif"; 11] }),
        json!({ "id": "e1", "text": "", "images": [] }),
        json!({ "id": "e1", "text": "", "images": ["https://a.test/1.gif"], "meta": "\0" }),
    ] {
        assert_eq!(newt.post(&event).await.status(), 400, "{event}");
    }
}

#[tokio::test]
async fn an_image_inside_newts_network_is_not_loaded_by_default() {
    let newt = Newt::start_with(false).await;
    assert_eq!(
        newt.turn("e1", "Look", &["a.gif"]).await,
        [
            "[an image that did not load: it is not at a public address]",
            "Look"
        ]
    );
}

#[tokio::test]
async fn a_timer_brings_its_images() {
    let newt = Newt::start().await;
    let image = format!("{}/a.gif", newt.pictures);
    let timer = json!({
        "id": "t1", "due_at": "2026-01-01T09:00:00Z", "text": "Look again", "images": [image],
    });
    let set = reqwest::Client::new()
        .post(format!("{}/v1/agents/shop/sessions/ana/timers", newt.url))
        .bearer_auth("secret")
        .json(&timer)
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), 200);
    assert_eq!(newt.next_seen().await, [GIF, "Look again"]);
}
