//! What the live feed says about events that got no answer.
#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the model fails at once"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use newt_capabilities::workspace::Workspace;
use newt_core::prompt::ModelRequest;
use newt_core::provider::{Model, ModelResponse, ProviderError, StreamEvent};
use newt_core::tools::NoTools;
use newt_server::backend::{Backend, BackendError, Prepared, StaticBackend, TurnRequest};
use newt_server::runner::failures::GiveUpAfter;
use newt_server::runner::{Runner, RunnerConfig};
use newt_server::store::kv::KvStore;
use newt_server::store::kv::memory::Memory;
use newt_server::store::{InboundEvent, LiveDetail, Store};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// An agent core that is down for its first turn.
#[derive(Default)]
struct DownAtFirst(AtomicUsize);

impl Backend for DownAtFirst {
    type Host = NoTools;

    async fn prepare(
        &self,
        agent: &str,
        key: &str,
        request: &TurnRequest,
    ) -> Result<Prepared<NoTools>, BackendError> {
        if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(BackendError("nobody is home".into()));
        }
        let backend = StaticBackend {
            system: "You are a helpful agent.".into(),
            model: "test".into(),
            workspace: Workspace::default(),
        };
        backend.prepare(agent, key, request).await
    }
}

struct Broken;

impl Model for Broken {
    async fn stream(
        &self,
        _request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        Err(ProviderError::Protocol("out of words".into()))
    }
}

#[tokio::test]
async fn the_feed_says_that_newt_tries_again_and_that_it_gave_up() {
    let store = Store::new(KvStore::new(Memory::default()));
    let runner = Runner::builder(store.clone(), DownAtFirst::default(), Broken)
        .config(RunnerConfig {
            sweep_every: Duration::from_millis(10),
            backoff_base: Duration::from_millis(1),
            ..RunnerConfig::default()
        })
        .failures(Arc::new(GiveUpAfter { attempts: 3 }))
        .build();
    let _loops = runner.spawn_loops();
    let event: InboundEvent = serde_json::from_value(json!({ "id": "e1", "text": "hi" })).unwrap();
    let accepted = store
        .accept_event("assistant", "ana", &event, LiveDetail::default())
        .await
        .unwrap();

    let mut frames: Vec<Value> = Vec::new();
    while !frames.iter().any(|frame| frame["type"] == "gave_up") {
        tokio::time::sleep(Duration::from_millis(5)).await;
        frames = store
            .live_since("assistant", "ana", 0, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.event)
            .collect();
    }

    let kinds: Vec<&str> = frames.iter().filter_map(|f| f["type"].as_str()).collect();
    assert_eq!(
        kinds,
        [
            "received",
            "retrying",
            "turn_started",
            "turn_failed",
            "retrying",
            "turn_started",
            "turn_failed",
            "gave_up"
        ]
    );
    assert_eq!(frames[1]["attempts"], 1);
    assert_eq!(frames[1]["session"], "assistant/ana");
    assert_eq!(
        frames[1]["error"],
        "could not prepare the turn: nobody is home"
    );
    assert_eq!(frames[4]["attempts"], 2);
    assert_eq!(frames[4]["error"], frames[3]["error"]);
    assert_eq!(frames[7]["turn"], frames[6]["turn"]);
    assert_eq!(frames[7]["inbox_ids"], json!([accepted.inbox_id]));
    assert_eq!(frames[7]["reason"], frames[6]["error"]);
}
