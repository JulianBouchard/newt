//! Drives a store with the writes of real turns, with no model or tools, to
//! see what the store alone costs: every session posts at once, then runs
//! its turn's store calls back to back.
//!
//! ```text
//! cargo run --release -p newt-server --features redb,sled --example store_burst -- \
//!   redb|sled|postgres|pg-embedded SESSIONS ROUNDS [PATH]
//! ```
//!
//! Postgres reads its URL from the variable named by `NEWT_STORE_URL_ENV`;
//! `NEWT_STORE_DURABILITY` (`full` or `relaxed`) overrides the default, and
//! `NEWT_STORE_SECONDS` runs every session's turns back to back for that long
//! instead of `ROUNDS` rounds, each turn in a new session so history stays
//! as short as compaction keeps it.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use newt_core::journal::JournalEntry;
use newt_core::message::Message;
use newt_server::sessions::TurnCommit;
use newt_server::store::database::{self, Database};
use newt_server::store::turn_start::NextTurn;
use newt_server::store::{Durability, InboundEvent, LiveDetail, Store};
use serde_json::json;

const TTL: Duration = Duration::from_secs(60);

type Timings = Arc<Mutex<BTreeMap<&'static str, Vec<f64>>>>;

async fn timed<T>(timings: &Timings, name: &'static str, call: impl Future<Output = T>) -> T {
    let started = Instant::now();
    let out = call.await;
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    timings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(name)
        .or_default()
        .push(ms);
    out
}

async fn turn(store: Store, key: String, round: usize, timings: Timings) -> anyhow::Result<()> {
    let event: InboundEvent =
        serde_json::from_value(json!({ "id": format!("e{round}"), "text": "hello there" }))?;
    let agent = "bench";
    let started = Instant::now();
    timed(
        &timings,
        "1 accept",
        store.accept_event(agent, &key, &event, LiveDetail::default()),
    )
    .await?;
    let (lease, _) = timed(&timings, "2 claim", store.claim(agent, &key, "bench", TTL)).await?;
    let lease = lease.context("claimed")?;
    let NextTurn::Fresh { events, .. } =
        timed(&timings, "3 next turn", store.next_turn_or_release(&lease)).await?
    else {
        anyhow::bail!("expected a fresh turn");
    };
    let ids: Vec<i64> = events.iter().map(|event| event.inbox_id).collect();
    let turn_id = format!("t{round}");
    timed(
        &timings,
        "4 begin turn",
        store.begin_turn(&lease, &turn_id, &ids, true),
    )
    .await?;
    timings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry("turn start (1-4)")
        .or_default()
        .push(started.elapsed().as_secs_f64() * 1000.0);
    for step in 0..4_i32 {
        let entry = JournalEntry::Steered {
            id: format!("s{step}"),
            message: Message::user_text("a model response of a realistic length ".repeat(20)),
        };
        timed(
            &timings,
            "5 journal (relaxed)",
            store.append_journal_batch(&lease, &turn_id, step + 1, vec![entry], false),
        )
        .await?;
        timed(
            &timings,
            "6 live frames (relaxed)",
            store.append_live_batch(
                agent,
                &key,
                vec![json!({ "type": "text_delta", "text": "words ".repeat(10) })],
                true,
            ),
        )
        .await?;
    }
    let commit = TurnCommit {
        turn_id: turn_id.clone(),
        messages: (0..4)
            .map(|_| Message::user_text("x".repeat(800)))
            .collect(),
        consumed: ids,
        ..TurnCommit::default()
    };
    timed(&timings, "7 commit", store.commit_turn(&lease, commit, TTL)).await?;
    timed(&timings, "8 release", store.next_turn_or_release(&lease)).await?;
    timings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry("turn total (1-8)")
        .or_default()
        .push(started.elapsed().as_secs_f64() * 1000.0);
    Ok(())
}

fn percentile(values: &mut [f64], fraction: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "an index into a short list"
    )]
    let index = ((values.len() as f64 - 1.0) * fraction).round() as usize;
    values.get(index).copied().unwrap_or_default()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let backend = args.first().context("backend")?.clone();
    let sessions: usize = args.get(1).map_or(Ok(200), |raw| raw.parse())?;
    let rounds: usize = args.get(2).map_or(Ok(3), |raw| raw.parse())?;
    let seconds: Option<f64> = std::env::var("NEWT_STORE_SECONDS")
        .ok()
        .map(|raw| raw.parse())
        .transpose()?;
    let dir = tempfile_dir(args.get(3))?;
    let config = Database {
        url_env: (backend == "postgres")
            .then(|| std::env::var("NEWT_STORE_URL_ENV"))
            .transpose()?,
        embedded: (backend == "pg-embedded").then(|| dir.join("pg")),
        redb: (backend == "redb").then(|| dir.join("newt.redb")),
        sled: (backend == "sled").then(|| dir.join("newt.sled")),
        memory: false,
        module: None,
        durability: match std::env::var("NEWT_STORE_DURABILITY").as_deref() {
            Ok("full") => Some(Durability::Full),
            Ok("relaxed") => Some(Durability::Relaxed),
            _ => None,
        },
        max_connections: 20,
    };
    let opened = database::open(&config, HashMap::<String, usize>::new()).await?;
    let store = opened.store.clone();
    let timings: Timings = Arc::default();
    let wall = Instant::now();
    let turns = drive(&store, sessions, rounds, seconds, &timings).await?;
    let wall = wall.elapsed();
    let mut out = std::io::stdout().lock();
    #[expect(clippy::cast_precision_loss, reason = "a turn count")]
    let per_second = turns as f64 / wall.as_secs_f64();
    writeln!(
        out,
        "{backend}: {sessions} sessions, {turns} turns in {:.2} s: {per_second:.0} turns/s, {:.0} store calls/s",
        wall.as_secs_f64(),
        per_second * 14.0
    )?;
    writeln!(
        out,
        "{:<26}{:>8}{:>8}{:>8}{:>8}{:>8}",
        "ms", "p50", "p90", "p99", "max", "n"
    )?;
    let mut timings = timings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for (name, values) in &mut timings {
        writeln!(
            out,
            "{name:<26}{:>8.1}{:>8.1}{:>8.1}{:>8.1}{:>8}",
            percentile(values, 0.5),
            percentile(values, 0.9),
            percentile(values, 0.99),
            percentile(values, 1.0),
            values.len()
        )?;
    }
    #[cfg(any(feature = "redb", feature = "sled"))]
    writeln!(out, "{}", newt_server::store::kv::profile::report())?;
    drop(out);
    opened.close().await;
    Ok(())
}

/// Runs the turns: for `seconds` if given, each session turning back to
/// back in fresh session keys, otherwise `rounds` rounds of every session.
async fn drive(
    store: &Store,
    sessions: usize,
    rounds: usize,
    seconds: Option<f64>,
    timings: &Timings,
) -> anyhow::Result<usize> {
    if let Some(seconds) = seconds {
        let deadline = Instant::now() + Duration::from_secs_f64(seconds);
        let mut tasks = Vec::with_capacity(sessions);
        for session in 0..sessions {
            let (store, timings) = (store.clone(), Arc::clone(timings));
            let key = format!("s{}-{session}", std::process::id());
            tasks.push(tokio::spawn(async move {
                let mut round = 0;
                while Instant::now() < deadline {
                    turn(
                        store.clone(),
                        format!("{key}-{round}"),
                        round,
                        Arc::clone(&timings),
                    )
                    .await?;
                    round += 1;
                }
                anyhow::Ok(round)
            }));
        }
        let mut turns = 0;
        for task in tasks {
            turns += task.await??;
        }
        Ok(turns)
    } else {
        for round in 0..rounds {
            let mut tasks = Vec::with_capacity(sessions);
            for session in 0..sessions {
                tasks.push(tokio::spawn(turn(
                    store.clone(),
                    format!("s{}-{session}", std::process::id()),
                    round,
                    Arc::clone(timings),
                )));
            }
            for task in tasks {
                task.await??;
            }
        }
        Ok(sessions * rounds)
    }
}

fn tempfile_dir(path: Option<&String>) -> anyhow::Result<std::path::PathBuf> {
    if let Some(path) = path {
        return Ok(path.into());
    }
    let dir = std::env::temp_dir().join(format!("newt-store-burst-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}
