//! A journal entry a turn waits on survives newt's process ending, even on a
//! store that goes down with it: before a durable call runs, the model
//! response that asked for it is on disk, so after a crash newt resumes with
//! the same call ids instead of asking the model again.

#![cfg(any(feature = "redb", feature = "sled"))]
#![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use newt_core::journal::{Journal, JournalEntry};
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::provider::{StopReason, Usage};
use newt_server::runner::journal::TurnJournal;
use newt_server::store::kv::{Batch, Engine, Entries, KvStore, Read, Write};
use newt_server::store::{InboundEvent, LiveDetail, Store, StoreError};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

type Map = BTreeMap<Vec<u8>, Vec<u8>>;

/// An engine that keeps commits the way redb and sled do: one that does not
/// ask for the disk stays in memory until a durable commit or a flush.
/// `disk` is what a crash of newt would leave.
#[derive(Debug, Clone, Default)]
struct Volatile {
    memory: Arc<Mutex<Map>>,
    disk: Arc<Mutex<Map>>,
}

impl Volatile {
    fn persist(&self) {
        let memory = self.memory.lock().unwrap().clone();
        *self.disk.lock().unwrap() = memory;
    }

    fn on_disk(&self, needle: &str) -> bool {
        self.disk.lock().unwrap().values().any(|value| {
            value
                .windows(needle.len())
                .any(|bytes| bytes == needle.as_bytes())
        })
    }
}

struct View<'a>(&'a Map);

impl Read for View<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.0.get(key).cloned())
    }

    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError> {
        Ok(self
            .0
            .range(start.to_vec()..)
            .take_while(|(key, _)| key.starts_with(prefix))
            .take(limit)
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect())
    }
}

/// A write transaction: the memory as it was, with its changes applied.
struct Open {
    engine: Volatile,
    view: Map,
}

impl Read for Open {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        View(&self.view).get(key)
    }

    fn range(&self, prefix: &[u8], start: &[u8], limit: usize) -> Result<Entries, StoreError> {
        View(&self.view).range(prefix, start, limit)
    }
}

impl Write for Open {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.view.insert(key.to_vec(), value.to_vec());
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), StoreError> {
        self.view.remove(key);
        Ok(())
    }
}

impl Batch for Open {
    fn commit(self: Box<Self>, durable: bool) -> Result<(), StoreError> {
        *self.engine.memory.lock().unwrap() = self.view;
        if durable {
            self.engine.persist();
        }
        Ok(())
    }
}

impl Engine for Volatile {
    fn read(
        &self,
        body: &mut dyn FnMut(&dyn Read) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        body(&View(&self.memory.lock().unwrap()))
    }

    fn begin(&self) -> Result<Box<dyn Batch>, StoreError> {
        Ok(Box::new(Open {
            engine: self.clone(),
            view: self.memory.lock().unwrap().clone(),
        }))
    }

    fn flush(&self) -> Result<(), StoreError> {
        self.persist();
        Ok(())
    }
}

/// A turn's journal on a relaxed store over `engine`.
async fn turn_journal(engine: &Volatile) -> (TurnJournal, JoinHandle<()>) {
    let store = Store::new(KvStore::new(engine.clone()));
    let event: InboundEvent = serde_json::from_value(json!({ "id": "e1", "text": "hi" })).unwrap();
    store
        .accept_event("assistant", "s", &event, LiveDetail::default())
        .await
        .unwrap();
    let (lease, _waited) = store
        .claim("assistant", "s", "owner", Duration::from_secs(60))
        .await
        .unwrap();
    TurnJournal::spawn(
        store,
        lease.unwrap(),
        "t1".to_owned(),
        1,
        CancellationToken::new(),
    )
}

fn response_calling(call_id: &str) -> JournalEntry {
    JournalEntry::ModelResponse {
        call: 1,
        message: Message {
            role: Role::Assistant,
            parts: vec![Part::ToolCall(ToolCall {
                id: call_id.to_owned(),
                name: "create_ticket".to_owned(),
                arguments: json!({}),
            })],
        },
        usage: Usage::default(),
        stop: StopReason::ToolUse,
    }
}

#[tokio::test]
async fn the_response_a_durable_call_waits_on_is_on_disk() {
    let engine = Volatile::default();
    let (journal, _writer) = turn_journal(&engine).await;

    journal.append(response_calling("call-durable-7f3a"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    journal.flush_relaxed().await.unwrap();

    assert!(
        engine.on_disk("call-durable-7f3a"),
        "a crash now would lose the response, and the call would run again with a new id"
    );
}

#[tokio::test]
async fn an_outward_intent_is_on_disk_before_the_send_on_a_relaxed_store() {
    let engine = Volatile::default();
    let (journal, _writer) = turn_journal(&engine).await;

    journal.append(response_calling("call-outward-9c21"));
    journal
        .append_and_wait(JournalEntry::OutwardIntent {
            call_id: "call-outward-9c21".to_owned(),
        })
        .await
        .unwrap();

    assert!(engine.on_disk("call-outward-9c21"));
}
