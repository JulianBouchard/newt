//! The storage contract: what every [`Storage`](crate::store::Storage)
//! backend must do. Each scenario takes a [`Make`] that builds the store
//! under test and checks it through the `Storage` methods only, so a
//! backend passes by behaving the same, not by storing the same rows.
//! [`storage_contract!`](crate::storage_contract) turns them into one test
//! each, in the test files of whatever crate the backend lives in.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::missing_panics_doc,
    reason = "a contract check fails loudly, as the test it runs in"
)]

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::sessions::{CommitError, Lease, TurnCommit};
use crate::store::cancel::CancelRequest;
use crate::store::fork::{Fork, ForkError};
use crate::store::retention::{Deleted, Retention};
use crate::store::timers::{DueTimer, MAX_TIMERS, SetTimerError, Timer};
use crate::store::turn_start::NextTurn;
use crate::store::{AcceptError, Accepted, InboundEvent, LiveDetail, Notified, Store};
use newt_core::checkpoint::Checkpoint;
use newt_core::journal::JournalEntry;
use newt_core::message::Message;
use newt_core::notes::Notes;
use newt_core::prompt::Lane;
use serde_json::{Value, json};

const TTL: Duration = Duration::from_secs(60);
const A: &str = "assistant";

/// Makes the store under test once, with per-agent inbox caps.
pub type Make = Box<dyn FnOnce(HashMap<String, usize>) -> Store + Send>;

/// One `#[tokio::test]` per storage scenario, each with a store from
/// `$make`, given each agent's inbox cap. Put it in a test file of a crate
/// that has `tokio` (with `macros` and `rt-multi-thread`) among its
/// dev-dependencies:
///
/// ```ignore
/// newt_server::storage_contract!(|caps| {
///     Store::new(KvStore::new(MyEngine::default()).with_max_pending(caps))
/// });
/// ```
///
/// A store on disk gets a fresh directory per scenario, kept until the
/// scenario ends, with `tempfile` among the dev-dependencies too:
///
/// ```ignore
/// newt_server::storage_contract!(in_temp_dir, |dir: PathBuf, caps| {
///     Store::new(KvStore::new(MyEngine::open(dir.join("db")).unwrap()).with_max_pending(caps))
/// });
/// ```
#[macro_export]
macro_rules! storage_contract {
    (in_temp_dir, $make:expr) => {
        $crate::__storage_scenarios!([temp_dir $make]);
    };
    ($make:expr) => {
        $crate::__storage_scenarios!([tokio $make]);
    };
}

/// Every scenario's name, handed to `__storage_tests!` with the mode.
#[doc(hidden)]
#[macro_export]
macro_rules! __storage_scenarios {
    ($mode:tt) => {
        $crate::__storage_tests!($mode
            accepting_creates_the_session_with_a_received_frame,
            an_events_images_reach_its_turn,
            a_repeated_event_is_a_duplicate_and_changed_content_a_conflict,
            the_received_frame_carries_meta_and_text_only_when_asked,
            a_full_inbox_refuses_new_events_but_not_duplicates,
            one_owner_holds_a_lease_until_it_releases_it,
            taking_over_an_expired_lease_counts_a_failed_attempt,
            an_owner_with_nothing_to_do_releases_its_lease,
            a_crashed_turn_resumes_with_its_journal_and_events,
            a_stale_owner_writes_nothing,
            commits_number_history_and_consume_their_events,
            a_commit_saves_provider_state_and_queues_its_turn_end,
            a_reset_turn_starts_the_conversation_over,
            compaction_writes_a_checkpoint_the_history_starts_from,
            notes_are_written_under_the_lease_and_follow_forks_and_deletes,
            timers_are_replaced_by_id_listed_soonest_first_and_capped,
            a_due_timer_leaves_with_its_event_or_not_at_all,
            a_timer_waits_for_room_in_the_inbox,
            a_repeating_timer_goes_off_once_for_all_it_missed,
            a_repeating_timer_set_again_keeps_the_time_it_is_due,
            each_session_offers_one_due_timer_at_a_time,
            spending_adds_up_within_a_day,
            a_failed_compaction_backs_off,
            a_failed_turn_backs_the_session_off,
            a_paused_session_is_left_alone_until_the_pause_is_over,
            cancel_requests_reach_the_owner_and_its_heartbeat,
            the_lane_follows_the_most_urgent_pending_event,
            sessions_needing_work_come_oldest_event_first,
            dead_letters_consume_events_and_release_the_session,
            the_live_feed_pages_and_reports_pruned_gaps,
            forks_copy_history_up_to_a_turn,
            deleting_a_session_waits_for_its_lease_and_frees_its_event_ids,
            retention_prunes_consumed_events,
            retention_prunes_only_old_rows_in_every_session,
            listeners_hear_events_and_cancels
        );
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __storage_tests {
    ([tokio $make:expr] $($name:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $name() {
                $crate::testing::storage::$name(::std::boxed::Box::new($make)).await;
            }
        )*
    };
    ([temp_dir $make:expr] $($name:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $name() {
                let dir = ::tempfile::tempdir().unwrap();
                let path = dir.path().to_owned();
                $crate::testing::storage::$name(::std::boxed::Box::new(move |caps| {
                    ($make)(path, caps)
                }))
                .await;
                drop(dir);
            }
        )*
    };
    ([sqlx $migrations:literal] $($name:ident),* $(,)?) => {
        $(
            #[sqlx::test(migrations = $migrations)]
            async fn $name(pool: sqlx::PgPool) {
                $crate::testing::storage::$name(::std::boxed::Box::new(move |caps| {
                    $crate::store::Store::new(
                        $crate::store::postgres::PgStore::new(pool).with_max_pending(caps),
                    )
                }))
                .await;
            }
        )*
    };
}

fn event(id: &str, text: &str) -> InboundEvent {
    serde_json::from_value(json!({ "id": id, "text": text })).unwrap()
}

fn with(id: &str, fields: &Value) -> InboundEvent {
    let mut body = json!({ "id": id, "text": id });
    body.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    serde_json::from_value(body).unwrap()
}

fn store(make: Make) -> Store {
    make(HashMap::new())
}

async fn accept(store: &Store, key: &str, id: &str) -> i64 {
    store
        .accept_event(A, key, &event(id, id), LiveDetail::default())
        .await
        .unwrap()
        .inbox_id
}

async fn claim(store: &Store, key: &str, owner: &str) -> Lease {
    try_claim(store, key, owner, TTL).await.unwrap()
}

async fn try_claim(store: &Store, key: &str, owner: &str, ttl: Duration) -> Option<Lease> {
    store.claim(A, key, owner, ttl).await.unwrap().0
}

/// Claims the session with a lease that is already over when this returns.
async fn claim_expired(store: &Store, key: &str, owner: &str) -> Lease {
    let lease = try_claim(store, key, owner, Duration::from_millis(1))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    lease
}

async fn start_turn(store: &Store, lease: &Lease, turn: &str) -> Vec<i64> {
    let NextTurn::Fresh { events, .. } = store.next_turn_or_release(lease).await.unwrap() else {
        panic!("expected waiting events");
    };
    let ids: Vec<i64> = events.iter().map(|event| event.inbox_id).collect();
    store
        .begin_turn(lease, turn, &ids, true)
        .await
        .unwrap()
        .unwrap();
    ids
}

fn commit(turn: &str, texts: &[&str], consumed: Vec<i64>) -> TurnCommit {
    TurnCommit {
        turn_id: turn.to_owned(),
        messages: texts.iter().map(|text| Message::user_text(*text)).collect(),
        consumed,
        ..TurnCommit::default()
    }
}

fn steered(id: &str) -> JournalEntry {
    JournalEntry::Steered {
        id: id.to_owned(),
        message: Message::user_text(id),
    }
}

fn texts(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .map(|message| serde_json::to_value(message).unwrap().to_string())
        .collect()
}

pub async fn accepting_creates_the_session_with_a_received_frame(make: Make) {
    let store = store(make);
    assert_eq!(store.session_status(A, "k").await.unwrap(), None);
    let inbox_id = accept(&store, "k", "e1").await;

    let status = store.session_status(A, "k").await.unwrap().unwrap();
    assert_eq!(
        (status.pending_events, status.live_seq, status.lease_owner),
        (1, 1, None)
    );
    let frames = store.live_since(A, "k", 0, 10).await.unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(
        frames[0].event,
        json!({ "type": "received", "event_id": "e1", "inbox_id": inbox_id })
    );
    assert_eq!(store.received_seq(A, "k", "e1").await.unwrap(), Some(1));
    assert_eq!(store.received_seq(A, "k", "nope").await.unwrap(), None);

    accept(&store, "k", "e2").await;
    assert_eq!(
        store
            .session_status(A, "k")
            .await
            .unwrap()
            .unwrap()
            .live_seq,
        2
    );
    assert_eq!(store.received_seq(A, "k", "e2").await.unwrap(), Some(2));
}

pub async fn an_events_images_reach_its_turn(make: Make) {
    let store = store(make);
    let images = json!({ "images": ["https://a.test/1.png", "https://a.test/2.png"] });
    for event in [with("e1", &images), event("e2", "no image")] {
        store
            .accept_event(A, "k", &event, LiveDetail::default())
            .await
            .unwrap();
    }
    let lease = claim(&store, "k", "one").await;
    let waiting = store.pending_events(&lease).await.unwrap();
    assert_eq!(json!(waiting[0].images), images["images"]);
    assert_eq!(waiting[1].images, NONE);
    let NextTurn::Fresh { events, .. } = store.next_turn_or_release(&lease).await.unwrap() else {
        unreachable!("two events wait");
    };
    assert_eq!(events, waiting);
}

pub async fn a_repeated_event_is_a_duplicate_and_changed_content_a_conflict(make: Make) {
    let store = store(make);
    let first = store
        .accept_event(A, "k", &event("e1", "hi"), LiveDetail::default())
        .await
        .unwrap();
    let again = store
        .accept_event(A, "k", &event("e1", "hi"), LiveDetail::default())
        .await
        .unwrap();
    assert!(!first.duplicate);
    assert!(again.duplicate);
    assert_eq!(first.inbox_id, again.inbox_id);
    let changed = store
        .accept_event(A, "k", &event("e1", "bye"), LiveDetail::default())
        .await;
    assert!(matches!(changed, Err(AcceptError::Conflict)));
    let status = store.session_status(A, "k").await.unwrap().unwrap();
    assert_eq!((status.pending_events, status.live_seq), (1, 1));
}

pub async fn the_received_frame_carries_meta_and_text_only_when_asked(make: Make) {
    let store = store(make);
    let meta = json!({ "screen": "WEB-12" });
    store
        .accept_event(
            A,
            "k",
            &with("plain", &json!({ "meta": meta })),
            LiveDetail::default(),
        )
        .await
        .unwrap();
    store
        .accept_event(
            A,
            "k",
            &with("full", &json!({ "meta": meta })),
            LiveDetail {
                meta: true,
                text: true,
            },
        )
        .await
        .unwrap();
    store
        .accept_event(
            A,
            "k",
            &with("null", &json!({ "meta": null })),
            LiveDetail::from(true),
        )
        .await
        .unwrap();
    let frames = store.live_since(A, "k", 0, 10).await.unwrap();
    assert_eq!(frames[0].event.get("meta"), None);
    assert_eq!(frames[1].event["meta"], meta);
    assert_eq!(frames[1].event["text"], "full");
    assert_eq!(frames[2].event.get("meta"), None);
}

pub async fn a_full_inbox_refuses_new_events_but_not_duplicates(make: Make) {
    let store = make(HashMap::from([(A.to_owned(), 2)]));
    accept(&store, "k", "e1").await;
    accept(&store, "k", "e2").await;
    let full = store
        .accept_event(A, "k", &event("e3", "e3"), LiveDetail::default())
        .await;
    assert!(matches!(full, Err(AcceptError::Full { max_pending: 2 })));
    let duplicate = store
        .accept_event(A, "k", &event("e1", "e1"), LiveDetail::default())
        .await
        .unwrap();
    assert!(duplicate.duplicate);
    let other_agent = store
        .accept_event("other", "k", &event("e3", "e3"), LiveDetail::default())
        .await;
    assert!(other_agent.is_ok());
}

pub async fn one_owner_holds_a_lease_until_it_releases_it(make: Make) {
    let store = store(make);
    assert!(try_claim(&store, "k", "one", TTL).await.is_none());
    accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    assert_eq!(
        (lease.epoch, lease.failed_attempts, lease.taken_over),
        (1, 0, false)
    );
    assert!(try_claim(&store, "k", "two", TTL).await.is_none());
    store.release(&lease).await.unwrap();
    let second = claim(&store, "k", "two").await;
    assert_eq!((second.epoch, second.taken_over), (2, false));
    store.release(&lease).await.unwrap();
    assert_eq!(
        store
            .session_status(A, "k")
            .await
            .unwrap()
            .unwrap()
            .lease_owner,
        Some("two".to_owned())
    );
}

pub async fn taking_over_an_expired_lease_counts_a_failed_attempt(make: Make) {
    let store = store(make);
    accept(&store, "k", "e1").await;
    let first = claim_expired(&store, "k", "one").await;
    let second = claim(&store, "k", "two").await;
    assert_eq!(
        (second.epoch, second.failed_attempts, second.taken_over),
        (first.epoch + 1, 1, true)
    );
    assert_eq!(store.failed_attempts(&second).await.unwrap(), 1);
    assert_eq!(store.failed_attempts(&first).await.unwrap(), 0);
}

pub async fn an_owner_with_nothing_to_do_releases_its_lease(make: Make) {
    let store = store(make);
    let inbox_id = accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    store
        .commit_turn(&lease, commit("t1", &["hi"], vec![inbox_id]), TTL)
        .await
        .unwrap();
    let next = store.next_turn_or_release(&lease).await.unwrap();
    assert!(matches!(next, NextTurn::Idle { released: true }));
    assert_eq!(
        store
            .session_status(A, "k")
            .await
            .unwrap()
            .unwrap()
            .lease_owner,
        None
    );
    let stale = store.next_turn_or_release(&lease).await.unwrap();
    assert!(matches!(stale, NextTurn::Idle { released: false }));
}

pub async fn a_crashed_turn_resumes_with_its_journal_and_events(make: Make) {
    let store = store(make);
    accept(&store, "k", "e1").await;
    let crashed = claim_expired(&store, "k", "one").await;
    let ids = start_turn(&store, &crashed, "t1").await;
    assert!(
        store
            .append_journal_batch(&crashed, "t1", 1, vec![steered("s1"), steered("s2")], true)
            .await
            .unwrap()
    );
    accept(&store, "k", "late").await;

    let lease = claim(&store, "k", "two").await;
    let NextTurn::Resume { open, events, .. } = store.next_turn_or_release(&lease).await.unwrap()
    else {
        panic!("expected the crashed turn");
    };
    assert_eq!(open.turn_id, "t1");
    assert_eq!(open.inbox_ids, ids);
    assert_eq!(open.entries, vec![steered("s1"), steered("s2")]);
    assert_eq!(open.next_seq, 3);
    assert_eq!(
        events
            .iter()
            .map(|event| event.inbox_id)
            .collect::<Vec<_>>(),
        ids
    );
    let history = store
        .begin_turn(&lease, "t1", &ids, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(texts(&history.0), Vec::<String>::new());
}

pub async fn a_stale_owner_writes_nothing(make: Make) {
    let store = store(make);
    let inbox_id = accept(&store, "k", "e1").await;
    let stale = claim_expired(&store, "k", "one").await;
    let current = claim(&store, "k", "two").await;
    assert!(
        store
            .begin_turn(&stale, "t1", &[inbox_id], true)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !store
            .append_journal_batch(&stale, "t1", 1, vec![steered("s1")], true)
            .await
            .unwrap()
    );
    let fenced = store
        .commit_turn(&stale, commit("t1", &["hi"], vec![inbox_id]), TTL)
        .await;
    assert!(matches!(fenced, Err(CommitError::Fenced)));
    assert!(
        !store
            .dead_letter(&stale, vec![inbox_id], "gave up".to_owned(), None)
            .await
            .unwrap()
    );
    assert_eq!(store.release_with_backoff(&stale, 1.0).await.unwrap(), 0);
    store.release(&stale).await.unwrap();
    assert_eq!(store.pending_events(&current).await.unwrap().len(), 1);
    assert_eq!(
        store
            .session_status(A, "k")
            .await
            .unwrap()
            .unwrap()
            .lease_owner,
        Some("two".to_owned())
    );
}

pub async fn commits_number_history_and_consume_their_events(make: Make) {
    let store = store(make);
    let first = accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    store
        .commit_turn(&lease, commit("t1", &["a", "b"], vec![first]), TTL)
        .await
        .unwrap();
    let second = accept(&store, "k", "e2").await;
    assert_eq!(store.pending_events(&lease).await.unwrap().len(), 1);
    store
        .commit_turn(&lease, commit("t2", &["c"], vec![second]), TTL)
        .await
        .unwrap();
    assert_eq!(store.pending_events(&lease).await.unwrap(), []);

    let entries = store.read_history(A, "k").await.unwrap().unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| (entry.seq, entry.turn.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "t1"), (1, "t1"), (2, "t2")]
    );
    assert_eq!(
        texts(&store.history(&lease).await.unwrap()),
        texts(&[
            Message::user_text("a"),
            Message::user_text("b"),
            Message::user_text("c")
        ])
    );
    let status = store.session_status(A, "k").await.unwrap().unwrap();
    assert_eq!((status.pending_events, status.history_entries), (0, 3));
    assert_eq!(store.read_history(A, "none").await.unwrap(), None);
}

pub async fn a_commit_saves_provider_state_and_queues_its_turn_end(make: Make) {
    let store = store(make);
    let meta = json!({ "screen": 1 });
    let id = store
        .accept_event(
            A,
            "k",
            &with("e1", &json!({ "meta": meta })),
            LiveDetail::default(),
        )
        .await
        .unwrap()
        .inbox_id;
    let lease = claim(&store, "k", "one").await;
    let mut turn = commit("t1", &["hi"], vec![id]);
    turn.provider_state = Some(json!({ "cursor": 7 }));
    turn.turn_end = Some(json!({ "turn": "t1", "reply": "hello" }));
    store.commit_turn(&lease, turn, TTL).await.unwrap();

    accept(&store, "k", "e2").await;
    let NextTurn::Fresh { state, .. } = store.next_turn_or_release(&lease).await.unwrap() else {
        panic!("expected a new event");
    };
    assert_eq!(state, Some(json!({ "cursor": 7 })));
    let mut kept = commit("t2", &[], vec![]);
    kept.provider_state = None;
    store.commit_turn(&lease, kept, TTL).await.unwrap();
    let NextTurn::Fresh { state, .. } = store.next_turn_or_release(&lease).await.unwrap() else {
        panic!("expected the event still waiting");
    };
    assert_eq!(
        state,
        Some(json!({ "cursor": 7 })),
        "no new state keeps the old"
    );

    let ends = store.claim_turn_ends(10).await.unwrap();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].attempts, 1);
    assert_eq!(ends[0].agent, A);
    assert_eq!(
        ends[0].payload,
        json!({ "turn": "t1", "reply": "hello", "events": [{ "id": "e1", "meta": meta }] })
    );
    assert_eq!(
        store.claim_turn_ends(10).await.unwrap(),
        [],
        "claimed ends wait"
    );
    store.delete_turn_end(ends[0].id).await.unwrap();
}

pub async fn a_reset_turn_starts_the_conversation_over(make: Make) {
    let store = store(make);
    let first = accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    store
        .commit_turn(&lease, commit("t1", &["old"], vec![first]), TTL)
        .await
        .unwrap();
    let mut reset = commit("t2", &["new"], vec![]);
    reset.reset = true;
    store.commit_turn(&lease, reset, TTL).await.unwrap();
    assert_eq!(
        texts(&store.history(&lease).await.unwrap()),
        texts(&[Message::user_text("new")])
    );
    assert_eq!(store.read_history(A, "k").await.unwrap().unwrap().len(), 2);
    assert_eq!(
        texts(&store.conversation(A, "k").await.unwrap()),
        texts(&[Message::user_text("new")])
    );
}

pub async fn compaction_writes_a_checkpoint_the_history_starts_from(make: Make) {
    let store = store(make);
    let id = accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    store
        .commit_turn(&lease, commit("t1", &["a", "b"], vec![id]), TTL)
        .await
        .unwrap();
    let state = store.compaction_state(&lease).await.unwrap();
    assert!(state.due);
    assert_eq!(
        state
            .rows
            .iter()
            .map(|row| (row.seq, row.turn_id.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "t1"), (1, "t1")]
    );
    assert_eq!(state.checkpoint_tokens, 0);

    let checkpoint = Checkpoint {
        memory: vec!["likes Lisbon".to_owned()],
        commitments: vec!["send the list".to_owned()],
        ..Checkpoint::default()
    };
    store
        .commit_compaction(
            &lease,
            "c1".to_owned(),
            vec![Message::user_text("flushed")],
            1,
            checkpoint.clone(),
        )
        .await
        .unwrap();
    let history = store.history(&lease).await.unwrap();
    assert_eq!(
        texts(&history),
        texts(&[
            Message::user_text(checkpoint.render()),
            Message::user_text("flushed")
        ])
    );
    assert_eq!(
        texts(&store.conversation(A, "k").await.unwrap()),
        texts(&[
            Message::user_text("a"),
            Message::user_text("b"),
            Message::user_text("flushed")
        ]),
        "the conversation keeps what the checkpoint replaced"
    );
    let state = store.compaction_state(&lease).await.unwrap();
    assert_eq!(state.rows.len(), 1);
    assert_eq!(state.open_commitments, vec!["send the list".to_owned()]);
    assert!(state.checkpoint_tokens > 0);

    let fenced_lease = Lease {
        epoch: lease.epoch - 1,
        ..lease.clone()
    };
    let fenced = store
        .commit_compaction(
            &fenced_lease,
            "c2".to_owned(),
            vec![],
            5,
            Checkpoint::default(),
        )
        .await;
    assert!(matches!(fenced, Err(CommitError::Fenced)));
}

pub async fn notes_are_written_under_the_lease_and_follow_forks_and_deletes(make: Make) {
    let store = store(make);
    assert_eq!(store.notes(A, "k").await.unwrap(), Notes::default());
    let id = accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    let notes = Notes {
        profile: vec!["Ana, data engineer".to_owned()],
        notes: vec!["Remote only".to_owned()],
        turns_since_review: 3,
    };
    store.set_notes(&lease, notes.clone()).await.unwrap();
    assert_eq!(store.notes(A, "k").await.unwrap(), notes);
    let stale = Lease {
        epoch: lease.epoch - 1,
        ..lease.clone()
    };
    assert!(matches!(
        store.set_notes(&stale, Notes::default()).await,
        Err(CommitError::Fenced)
    ));
    assert_eq!(store.notes(A, "k").await.unwrap(), notes);

    store
        .commit_turn(&lease, commit("t1", &["a"], vec![id]), TTL)
        .await
        .unwrap();
    store.release(&lease).await.unwrap();
    let fork = Fork {
        agent: A,
        key: "k",
        into_agent: A,
        into_key: "f",
        through_turn: None,
    };
    store.fork(fork).await.unwrap();
    assert_eq!(store.notes(A, "f").await.unwrap(), notes);
    assert_eq!(
        store.delete_session(A, "k").await.unwrap(),
        Deleted::Deleted
    );
    assert_eq!(store.notes(A, "k").await.unwrap(), Notes::default());
    assert_eq!(store.notes(A, "f").await.unwrap(), notes);
}

fn timer(id: &str, due_at: &str) -> Timer {
    serde_json::from_value(json!({ "id": id, "due_at": due_at, "text": id })).unwrap()
}

const NONE: [&str; 0] = [];
const LONG_AGO: &str = "2026-01-01T09:00:00Z";
const FAR_AHEAD: &str = "2199-01-01T09:00:00Z";

async fn fire(store: &Store, due: &DueTimer) -> Result<Option<Accepted>, AcceptError> {
    store.fire_timer(due.clone(), LiveDetail::default()).await
}

async fn pending(store: &Store, key: &str) -> i64 {
    let status = store.session_status(A, key).await.unwrap();
    status.map_or(0, |status| status.pending_events)
}

async fn timer_ids(store: &Store, key: &str) -> Vec<String> {
    let timers = store.timers(A, key).await.unwrap();
    timers.into_iter().map(|timer| timer.id).collect()
}

pub async fn timers_are_replaced_by_id_listed_soonest_first_and_capped(make: Make) {
    let store = store(make);
    assert_eq!(timer_ids(&store, "k").await, NONE);
    let late = timer("late", "2199-01-02T09:00:00+01:00");
    store.set_timer(A, "k", late.clone()).await.unwrap();
    store
        .set_timer(A, "k", timer("soon", FAR_AHEAD))
        .await
        .unwrap();
    assert_eq!(timer_ids(&store, "k").await, ["soon", "late"]);
    assert_eq!(store.timers(A, "k").await.unwrap()[1], late);
    let status = store.session_status(A, "k").await.unwrap().unwrap();
    assert_eq!(status.pending_events, 0);

    let sooner = timer("late", "2198-01-01T09:00:00Z");
    store.set_timer(A, "k", sooner).await.unwrap();
    assert_eq!(timer_ids(&store, "k").await, ["late", "soon"]);
    assert_eq!(store.due_timers(10).await.unwrap(), []);

    for extra in 2..MAX_TIMERS {
        store
            .set_timer(A, "k", timer(&format!("t{extra}"), FAR_AHEAD))
            .await
            .unwrap();
    }
    assert!(matches!(
        store.set_timer(A, "k", timer("more", FAR_AHEAD)).await,
        Err(SetTimerError::Full)
    ));
    store
        .set_timer(A, "k", timer("soon", FAR_AHEAD))
        .await
        .unwrap();

    assert!(store.delete_timer(A, "k", "soon").await.unwrap());
    assert!(!store.delete_timer(A, "k", "soon").await.unwrap());
    store
        .set_timer(A, "k", timer("more", FAR_AHEAD))
        .await
        .unwrap();
}

pub async fn a_due_timer_leaves_with_its_event_or_not_at_all(make: Make) {
    let store = store(make);
    let first = timer("check", LONG_AGO);
    store.set_timer(A, "k", first.clone()).await.unwrap();
    let due = DueTimer {
        agent: A.to_owned(),
        key: "k".to_owned(),
        timer: first.clone(),
    };
    assert_eq!(
        store.due_timers(10).await.unwrap(),
        std::slice::from_ref(&due)
    );
    assert_eq!(
        store.due_timers(10).await.unwrap(),
        std::slice::from_ref(&due)
    );

    let again = timer("check", FAR_AHEAD);
    store.set_timer(A, "k", again.clone()).await.unwrap();
    assert_eq!(fire(&store, &due).await.unwrap(), None);
    assert_eq!(store.timers(A, "k").await.unwrap(), [again]);
    assert_eq!(pending(&store, "k").await, 0);

    store.set_timer(A, "k", first).await.unwrap();
    assert!(!fire(&store, &due).await.unwrap().unwrap().duplicate);
    assert_eq!(timer_ids(&store, "k").await, NONE);
    assert_eq!(pending(&store, "k").await, 1);
    assert_eq!(fire(&store, &due).await.unwrap(), None);

    assert_eq!(
        store.delete_session(A, "k").await.unwrap(),
        Deleted::Deleted
    );
    assert_eq!(fire(&store, &due).await.unwrap(), None);
    assert!(store.session_status(A, "k").await.unwrap().is_none());
}

/// A timer that repeats every hour from long ago until `until`.
fn hourly(id: &str, until: &str) -> Timer {
    let mut hourly = timer(id, LONG_AGO);
    let repeat = json!({ "every_minutes": 60, "from": LONG_AGO, "until": until });
    hourly.repeat = Some(serde_json::from_value(repeat).unwrap());
    hourly
}

pub async fn a_repeating_timer_goes_off_once_for_all_it_missed(make: Make) {
    let store = make(HashMap::new());
    let due = |timer: &Timer| DueTimer {
        agent: A.to_owned(),
        key: "k".to_owned(),
        timer: timer.clone(),
    };
    let first = hourly("digest", FAR_AHEAD);
    store.set_timer(A, "k", first.clone()).await.unwrap();
    assert!(fire(&store, &due(&first)).await.unwrap().is_some());
    assert!(fire(&store, &due(&first)).await.unwrap().is_none());
    assert_eq!(store.due_timers(10).await.unwrap(), []);

    let next = store.timers(A, "k").await.unwrap().remove(0);
    let ahead = next.due_at - time::OffsetDateTime::now_utc();
    assert!(
        ahead.is_positive() && ahead <= time::Duration::HOUR,
        "{ahead}"
    );
    assert_eq!(next.repeat, first.repeat);

    let last = hourly("digest", LONG_AGO);
    store.set_timer(A, "k", last.clone()).await.unwrap();
    assert!(fire(&store, &due(&last)).await.unwrap().is_some());
    assert_eq!(timer_ids(&store, "k").await, NONE);
}

pub async fn a_repeating_timer_set_again_keeps_the_time_it_is_due(make: Make) {
    let store = make(HashMap::new());
    let overdue = hourly("digest", FAR_AHEAD);
    store.set_timer(A, "k", overdue.clone()).await.unwrap();
    let mut again = overdue.clone();
    again.due_at += time::Duration::days(36_500);
    "Send the digest, short".clone_into(&mut again.text);
    store.set_timer(A, "k", again.clone()).await.unwrap();
    let held = store.timers(A, "k").await.unwrap();
    assert_eq!(
        (held[0].due_at, &held[0].text),
        (overdue.due_at, &again.text)
    );
    assert_eq!(store.due_timers(10).await.unwrap().len(), 1);

    again.repeat = hourly("digest", "2198-01-01T00:00:00Z").repeat;
    store.set_timer(A, "k", again.clone()).await.unwrap();
    assert_eq!(store.timers(A, "k").await.unwrap(), [again]);
    assert_eq!(store.due_timers(10).await.unwrap(), []);
}

pub async fn a_timer_waits_for_room_in_the_inbox(make: Make) {
    let store = store(make);
    let check = timer("check", LONG_AGO);
    store.set_timer(A, "k", check.clone()).await.unwrap();
    for number in 0..100 {
        accept(&store, "k", &format!("e{number}")).await;
    }
    let due = DueTimer {
        agent: A.to_owned(),
        key: "k".to_owned(),
        timer: check.clone(),
    };
    assert!(matches!(
        fire(&store, &due).await,
        Err(AcceptError::Full { .. })
    ));
    assert_eq!(store.timers(A, "k").await.unwrap(), [check]);
}

pub async fn spending_adds_up_within_a_day(make: Make) {
    let store = store(make);
    store.add_spend(A, "nobody", 20_000, 5).await.unwrap();
    assert_eq!(store.spent(A, "nobody", 20_000).await.unwrap(), 0);

    for key in ["k", "other"] {
        accept(&store, key, "e1").await;
    }
    assert_eq!(store.spent(A, "k", 20_000).await.unwrap(), 0);
    store.add_spend(A, "k", 20_000, 5).await.unwrap();
    store.add_spend(A, "k", 20_000, 7).await.unwrap();
    assert_eq!(store.spent(A, "k", 20_000).await.unwrap(), 12);
    assert_eq!(store.spent(A, "other", 20_000).await.unwrap(), 0);

    assert_eq!(store.spent(A, "k", 20_001).await.unwrap(), 0);
    store.add_spend(A, "k", 20_001, 3).await.unwrap();
    assert_eq!(store.spent(A, "k", 20_001).await.unwrap(), 3);
}

pub async fn each_session_offers_one_due_timer_at_a_time(make: Make) {
    let store = store(make);
    for (key, id, due_at) in [
        ("a", "a2", "2026-01-03T09:00:00Z"),
        ("a", "a1", "2026-01-02T09:00:00Z"),
        ("b", "b1", LONG_AGO),
        ("c", "c1", "2026-01-04T09:00:00Z"),
        ("d", "d1", FAR_AHEAD),
    ] {
        store.set_timer(A, key, timer(id, due_at)).await.unwrap();
    }
    let ids =
        |due: Vec<DueTimer>| -> Vec<String> { due.into_iter().map(|due| due.timer.id).collect() };
    assert_eq!(ids(store.due_timers(10).await.unwrap()), ["b1", "a1", "c1"]);
    assert_eq!(ids(store.due_timers(2).await.unwrap()), ["b1", "a1"]);

    assert_eq!(
        store.delete_session(A, "b").await.unwrap(),
        Deleted::Deleted
    );
    assert_eq!(ids(store.due_timers(10).await.unwrap()), ["a1", "c1"]);
}

pub async fn a_failed_compaction_backs_off(make: Make) {
    let store = store(make);
    accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    assert_eq!(
        store.record_compaction_failure(&lease, 60.0).await.unwrap(),
        1
    );
    assert!(!store.compaction_state(&lease).await.unwrap().due);
    assert_eq!(
        store.record_compaction_failure(&lease, 60.0).await.unwrap(),
        2
    );
    store
        .commit_compaction(&lease, "c".to_owned(), vec![], -1, Checkpoint::default())
        .await
        .unwrap();
    assert!(store.compaction_state(&lease).await.unwrap().due);
}

pub async fn a_failed_turn_backs_the_session_off(make: Make) {
    let store = store(make);
    accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    assert_eq!(store.release_with_backoff(&lease, 60.0).await.unwrap(), 1);
    assert!(try_claim(&store, "k", "two", TTL).await.is_none());
    assert_eq!(store.sessions_needing_work(10).await.unwrap(), []);
    assert_eq!(
        store
            .session_status(A, "k")
            .await
            .unwrap()
            .unwrap()
            .lease_owner,
        None
    );
}

pub async fn a_paused_session_is_left_alone_until_the_pause_is_over(make: Make) {
    let store = store(make);
    accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    store.release_for(&lease, TTL).await.unwrap();
    accept(&store, "k", "e2").await;
    assert!(try_claim(&store, "k", "two", TTL).await.is_none());
    assert_eq!(store.sessions_needing_work(10).await.unwrap(), []);

    accept(&store, "other", "e1").await;
    let lease = claim(&store, "other", "one").await;
    store.release_for(&lease, Duration::ZERO).await.unwrap();
    let lease = claim(&store, "other", "two").await;
    assert_eq!(store.failed_attempts(&lease).await.unwrap(), 0);
}

pub async fn cancel_requests_reach_the_owner_and_its_heartbeat(make: Make) {
    let store = store(make);
    assert_eq!(
        store.request_cancel(A, "k", None).await.unwrap(),
        CancelRequest::SessionNotFound
    );
    accept(&store, "k", "e1").await;
    assert_eq!(
        store.request_cancel(A, "k", None).await.unwrap(),
        CancelRequest::NotRunning
    );
    let lease = claim(&store, "k", "one").await;
    start_turn(&store, &lease, "t1").await;
    assert_eq!(
        store.request_cancel(A, "k", Some("t0")).await.unwrap(),
        CancelRequest::NotRunning
    );
    assert_eq!(store.requested_cancel("one", A, "k").await.unwrap(), None);
    assert_eq!(
        store.request_cancel(A, "k", Some("t1")).await.unwrap(),
        CancelRequest::Requested("t1".to_owned())
    );
    assert_eq!(
        store.requested_cancel("one", A, "k").await.unwrap(),
        Some("t1".to_owned())
    );
    assert_eq!(store.requested_cancel("two", A, "k").await.unwrap(), None);
    let running = vec![
        (A.to_owned(), "k".to_owned()),
        (A.to_owned(), "gone".to_owned()),
    ];
    assert_eq!(
        store.heartbeat("one", TTL, running.clone()).await.unwrap(),
        vec![(A.to_owned(), "k".to_owned(), "t1".to_owned())]
    );
    assert_eq!(store.heartbeat("two", TTL, running).await.unwrap(), []);
    store
        .commit_turn(&lease, commit("t1", &[], vec![]), TTL)
        .await
        .unwrap();
    assert_eq!(store.requested_cancel("one", A, "k").await.unwrap(), None);
}

pub async fn the_lane_follows_the_most_urgent_pending_event(make: Make) {
    let store = store(make);
    assert_eq!(store.pending_lane(A, "k").await.unwrap(), Lane::Interactive);
    store
        .accept_event(
            A,
            "k",
            &with("bg", &json!({ "priority": "background" })),
            LiveDetail::default(),
        )
        .await
        .unwrap();
    assert_eq!(store.pending_lane(A, "k").await.unwrap(), Lane::Background);
    accept(&store, "k", "fg").await;
    assert_eq!(store.pending_lane(A, "k").await.unwrap(), Lane::Interactive);
}

pub async fn sessions_needing_work_come_oldest_event_first(make: Make) {
    let store = store(make);
    accept(&store, "b", "e1").await;
    accept(&store, "a", "e2").await;
    accept(&store, "c", "e3").await;
    let keys = |sessions: Vec<(String, String)>| {
        sessions.into_iter().map(|(_, key)| key).collect::<Vec<_>>()
    };
    assert_eq!(
        keys(store.sessions_needing_work(10).await.unwrap()),
        vec!["b", "a", "c"]
    );
    assert_eq!(
        keys(store.sessions_needing_work(1).await.unwrap()),
        vec!["b"]
    );
    claim(&store, "a", "one").await;
    assert_eq!(
        keys(store.sessions_needing_work(10).await.unwrap()),
        vec!["b", "c"]
    );
}

pub async fn dead_letters_consume_events_and_release_the_session(make: Make) {
    let store = store(make);
    let id = accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    start_turn(&store, &lease, "t1").await;
    assert!(
        store
            .dead_letter(
                &lease,
                vec![id],
                "gave up".to_owned(),
                Some(json!({ "turn": "t1", "error": "boom" }))
            )
            .await
            .unwrap()
    );
    let status = store.session_status(A, "k").await.unwrap().unwrap();
    assert_eq!((status.pending_events, status.lease_owner), (0, None));
    let lease = claim(&store, "k", "two").await;
    assert!(matches!(
        store.next_turn_or_release(&lease).await.unwrap(),
        NextTurn::Idle { released: true }
    ));
    let ends = store.claim_turn_ends(10).await.unwrap();
    assert_eq!(
        ends[0].payload,
        json!({ "turn": "t1", "error": "boom", "events": [{ "id": "e1", "meta": null }] })
    );
}

pub async fn the_live_feed_pages_and_reports_pruned_gaps(make: Make) {
    let store = store(make);
    assert!(
        store
            .append_live_batch(A, "k", vec![json!(1)], false)
            .await
            .is_err()
    );
    accept(&store, "k", "e1").await;
    assert_eq!(
        store.append_live_batch(A, "k", vec![], true).await.unwrap(),
        None
    );
    let last = store
        .append_live_batch(A, "k", vec![json!({ "n": 1 }), json!({ "n": 2 })], true)
        .await
        .unwrap();
    assert_eq!(last, Some(3));
    let page = store.live_since(A, "k", 1, 1).await.unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!((page[0].seq, page[0].event.clone()), (2, json!({ "n": 1 })));
    assert_eq!(store.live_gap(A, "k", 1).await.unwrap(), None);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let pruned = store
        .prune(Retention {
            inbox: None,
            live: Some(Duration::ZERO),
        })
        .await
        .unwrap();
    assert_eq!((pruned.inbox, pruned.live), (0, 3));
    assert_eq!(store.live_gap(A, "k", 1).await.unwrap(), Some((2, 3)));
    assert_eq!(store.live_gap(A, "k", 0).await.unwrap(), None);
    assert_eq!(store.live_gap(A, "k", 3).await.unwrap(), None);
    assert_eq!(store.received_seq(A, "k", "e1").await.unwrap(), None);
    store
        .append_live_batch(A, "k", vec![json!({ "n": 3 })], false)
        .await
        .unwrap();
    assert_eq!(store.live_gap(A, "k", 1).await.unwrap(), Some((2, 3)));
}

pub async fn forks_copy_history_up_to_a_turn(make: Make) {
    let store = store(make);
    let fork = |into: &'static str, through: Option<&'static str>| Fork {
        agent: A,
        key: "k",
        into_agent: A,
        into_key: into,
        through_turn: through,
    };
    assert!(matches!(
        store.fork(fork("f", None)).await,
        Err(ForkError::NoSession)
    ));
    let id = accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    store
        .commit_turn(&lease, commit("t1", &["a", "b"], vec![id]), TTL)
        .await
        .unwrap();
    store
        .commit_turn(&lease, commit("t2", &["c"], vec![]), TTL)
        .await
        .unwrap();
    assert!(matches!(
        store.fork(fork("f", Some("t9"))).await,
        Err(ForkError::NoTurn)
    ));
    assert_eq!(store.fork(fork("first", Some("t1"))).await.unwrap(), 2);
    assert_eq!(store.fork(fork("all", None)).await.unwrap(), 3);
    assert!(matches!(
        store.fork(fork("all", None)).await,
        Err(ForkError::Exists)
    ));
    let copied = store.read_history(A, "first").await.unwrap().unwrap();
    assert_eq!(copied.len(), 2);
    let status = store.session_status(A, "first").await.unwrap().unwrap();
    assert_eq!(
        (
            status.pending_events,
            status.history_entries,
            status.lease_owner
        ),
        (0, 2, None)
    );
    let id = accept(&store, "first", "e1").await;
    let lease = claim(&store, "first", "one").await;
    store
        .commit_turn(&lease, commit("t3", &["d"], vec![id]), TTL)
        .await
        .unwrap();
    let seqs: Vec<i64> = store
        .read_history(A, "first")
        .await
        .unwrap()
        .unwrap()
        .iter()
        .map(|entry| entry.seq)
        .collect();
    assert_eq!(seqs, vec![0, 1, 2]);
}

pub async fn deleting_a_session_waits_for_its_lease_and_frees_its_event_ids(make: Make) {
    let store = store(make);
    assert_eq!(
        store.delete_session(A, "k").await.unwrap(),
        Deleted::NotFound
    );
    let id = accept(&store, "k", "e1").await;
    let lease = claim(&store, "k", "one").await;
    let mut turn = commit("t1", &["a"], vec![id]);
    turn.turn_end = Some(json!({ "turn": "t1" }));
    store.commit_turn(&lease, turn, TTL).await.unwrap();
    assert_eq!(
        store.delete_session(A, "k").await.unwrap(),
        Deleted::Running
    );
    store.release(&lease).await.unwrap();
    assert_eq!(
        store.delete_session(A, "k").await.unwrap(),
        Deleted::Deleted
    );
    assert_eq!(store.session_status(A, "k").await.unwrap(), None);
    assert_eq!(store.claim_turn_ends(10).await.unwrap(), []);
    let again = store
        .accept_event(A, "k", &event("e1", "other text"), LiveDetail::default())
        .await
        .unwrap();
    assert!(!again.duplicate);
    let status = store.session_status(A, "k").await.unwrap().unwrap();
    assert_eq!(
        (
            status.pending_events,
            status.history_entries,
            status.live_seq
        ),
        (1, 0, 1)
    );
}

pub async fn retention_prunes_consumed_events(make: Make) {
    let store = store(make);
    let id = accept(&store, "k", "e1").await;
    accept(&store, "k", "e2").await;
    let lease = claim(&store, "k", "one").await;
    store
        .commit_turn(&lease, commit("t1", &["a"], vec![id]), TTL)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let pruned = store
        .prune(Retention {
            inbox: Some(Duration::ZERO),
            live: None,
        })
        .await
        .unwrap();
    assert_eq!((pruned.inbox, pruned.live), (1, 0));
    assert_eq!(store.pending_events(&lease).await.unwrap().len(), 1);
    let again = store
        .accept_event(A, "k", &event("e1", "e1"), LiveDetail::default())
        .await
        .unwrap();
    assert!(!again.duplicate, "a pruned event id can arrive again");
}

pub async fn retention_prunes_only_old_rows_in_every_session(make: Make) {
    let store = store(make);
    let a1 = accept(&store, "a", "a1").await;
    let a2 = accept(&store, "a", "a2").await;
    let b1 = accept(&store, "b", "b1").await;
    accept(&store, "c", "c1").await;
    let a = claim(&store, "a", "one").await;
    store
        .commit_turn(&a, commit("t1", &["x"], vec![a1]), TTL)
        .await
        .unwrap();
    let b = claim(&store, "b", "one").await;
    store
        .commit_turn(&b, commit("t1", &["x"], vec![b1]), TTL)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_secs(2)).await;
    store
        .commit_turn(&a, commit("t2", &["y"], vec![a2]), TTL)
        .await
        .unwrap();
    let a3 = accept(&store, "a", "a3").await;
    store
        .commit_turn(&a, commit("t3", &["z"], vec![a3]), TTL)
        .await
        .unwrap();
    accept(&store, "b", "b2").await;
    store
        .append_live_batch(A, "c", vec![json!({ "n": 1 })], false)
        .await
        .unwrap();
    let pruned = store
        .prune(Retention {
            inbox: Some(Duration::from_secs(1)),
            live: Some(Duration::from_secs(1)),
        })
        .await
        .unwrap();
    assert_eq!((pruned.inbox, pruned.live), (2, 4));

    for (key, kept) in [("a", vec![3]), ("b", vec![2]), ("c", vec![2])] {
        let seqs: Vec<i64> = store
            .live_since(A, key, 0, 10)
            .await
            .unwrap()
            .iter()
            .map(|event| event.seq)
            .collect();
        assert_eq!(seqs, kept, "live feed of {key}");
    }
    assert_eq!(store.pending_events(&b).await.unwrap().len(), 1);
    for (key, id, kept) in [
        ("a", "a1", false),
        ("a", "a2", true),
        ("a", "a3", true),
        ("b", "b1", false),
        ("b", "b2", true),
        ("c", "c1", true),
    ] {
        let accepted = store
            .accept_event(A, key, &event(id, id), LiveDetail::default())
            .await
            .unwrap();
        assert_eq!(accepted.duplicate, kept, "{key}/{id}");
    }
}

pub async fn listeners_hear_events_and_cancels(make: Make) {
    let store = store(make);
    let mut listener = store.listen().await.unwrap();
    accept(&store, "k", "e1").await;
    let mut heard = HashSet::new();
    for _ in 0..2 {
        let notified = tokio::time::timeout(Duration::from_secs(5), listener.next())
            .await
            .unwrap()
            .unwrap();
        heard.insert(format!("{notified:?}"));
    }
    assert_eq!(
        heard,
        HashSet::from([
            format!("{:?}", Notified::Inbox(format!("{A}/k"))),
            format!("{:?}", Notified::Live(format!("{A}/k/1"))),
        ])
    );
    let lease = claim(&store, "k", "one").await;
    start_turn(&store, &lease, "t1").await;
    store.request_cancel(A, "k", None).await.unwrap();
    let notified = tokio::time::timeout(Duration::from_secs(5), listener.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(notified, Notified::Cancel(format!("{A}/k")));
    store.notify_live(A, "k", 9).await.unwrap();
    let notified = tokio::time::timeout(Duration::from_secs(5), listener.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(notified, Notified::Live(format!("{A}/k/9")));
}
