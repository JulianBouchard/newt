//! Sessions that write at the same moment share Postgres statements, and each
//! gets its own answer: its frames numbered on their own, its journal fenced
//! by its own lease, its bad data refused alone.
#![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

use std::time::Duration;

use futures_util::future::join_all;
use newt_core::journal::JournalEntry;
use newt_core::message::Message;
use newt_server::sessions::Lease;
use newt_server::store::{InboundEvent, LiveDetail, Store};
use serde_json::{Value, json};
use sqlx::PgPool;

const AGENT: &str = "assistant";
const SESSIONS: usize = 40;

async fn leases(store: &Store) -> Vec<Lease> {
    let mut leases = Vec::new();
    for session in 0..SESSIONS {
        let key = format!("s{session}");
        let event: InboundEvent =
            serde_json::from_value(json!({ "id": "e1", "text": "hi" })).unwrap();
        store
            .accept_event(AGENT, &key, &event, LiveDetail::default())
            .await
            .unwrap();
        let (lease, _) = store
            .claim(AGENT, &key, "newt-1", Duration::from_secs(30))
            .await
            .unwrap();
        leases.push(lease.unwrap());
    }
    leases
}

fn steered(text: &str) -> JournalEntry {
    JournalEntry::Steered {
        id: text.to_owned(),
        message: Message::user_text(text),
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn frames_appended_together_are_numbered_per_session(pool: PgPool) {
    let store = Store::postgres(pool);
    leases(&store).await;

    let appended = join_all((0..SESSIONS * 2).map(|append| {
        let key = format!("s{}", append % SESSIONS);
        let frames = vec![json!({ "append": append }), json!({ "append": append })];
        store.append_live_batch(AGENT, &key, frames, append % 2 == 0)
    }))
    .await;

    for (append, last) in appended.into_iter().enumerate() {
        let first_of_session = append < SESSIONS;
        assert_eq!(last.unwrap(), Some(if first_of_session { 3 } else { 5 }));
    }
    let live = store.live_since(AGENT, "s7", 1, 100).await.unwrap();
    let frames: Vec<(i64, &Value)> = live
        .iter()
        .map(|frame| (frame.seq, &frame.event["append"]))
        .collect();
    let (early, late) = (json!(7), json!(7 + SESSIONS));
    assert_eq!(frames, [(2, &early), (3, &early), (4, &late), (5, &late)]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_session_that_lost_its_lease_is_refused_among_others_that_hold_theirs(pool: PgPool) {
    let store = Store::postgres(pool);
    let mut leases = leases(&store).await;
    leases[5].epoch -= 1;

    for durable in [false, true] {
        let first_seq = if durable { 3 } else { 1 };
        let written = join_all(leases.iter().map(|lease| {
            let entries = vec![steered("a"), steered("b")];
            store.append_journal_batch(lease, "t1", first_seq, entries, durable)
        }))
        .await;

        for (session, held) in written.into_iter().enumerate() {
            assert_eq!(held.unwrap(), session != 5, "session {session}");
        }
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_frame_postgres_refuses_fails_alone(pool: PgPool) {
    let store = Store::postgres(pool);
    leases(&store).await;

    let appended = join_all((0..SESSIONS).map(|session| {
        let text = if session == 5 { "\u{0}" } else { "fine" };
        store.append_live_batch(AGENT, &format!("s{session}"), vec![json!(text)], false)
    }))
    .await;

    for (session, last) in appended.into_iter().enumerate() {
        assert_eq!(last.is_err(), session == 5, "session {session}");
    }
}
