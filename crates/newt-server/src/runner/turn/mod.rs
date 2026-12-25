mod ending;
mod preparation;

use std::panic::AssertUnwindSafe;

use crate::backend::Backend;
use crate::live::{Channel, Watch};
use crate::observe::counters::Counter;
use crate::observe::events::ServerEventKind;
use crate::runner::journal::TurnJournal;
use crate::runner::sinks::{LiveSink, TeeSink, Unanswered, announce};
use crate::runner::steering::SessionSteering;
use crate::runner::{Inner, elapsed_ms};
use crate::sessions::Lease;
use crate::store::live_topic;
use crate::store::turn_start::NextTurn;
use ending::{Ending, finish_turn};
use futures_util::FutureExt;
use newt_core::journal::{Journal, JournalEntry};
use newt_core::provider::Model;
use newt_core::turn::{TurnDeps, TurnInput, TurnSettings, run_turn};
use preparation::{Ready, TurnPlan, apply_choice, approved, event_messages, ready_turn};

pub(crate) async fn run_session<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    agent: &str,
    key: &str,
) -> anyhow::Result<()> {
    let ttl = inner.config.lease_ttl;
    let started = std::time::Instant::now();
    let changes = inbox_watch(inner, agent, key);
    let (claimed, pool_wait_ms) = inner.store.claim(agent, key, &inner.owner, ttl).await?;
    inner.emit(ServerEventKind::SessionClaimed {
        session: format!("{agent}/{key}"),
        claimed: claimed.is_some(),
        claim_ms: elapsed_ms(started),
        pool_wait_ms,
    });
    let Some(lease) = claimed else {
        return Ok(());
    };
    let result = match AssertUnwindSafe(session_loop(inner, &lease, changes))
        .catch_unwind()
        .await
    {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("the session task panicked")),
    };
    if let Err(error) = &result {
        tracing::error!(%error, agent, key, "session failed, releasing its lease");
        retry_later(inner, &lease, "newt could not run the session, see its log").await?;
    }
    result
}

/// How often a session past its budget is looked at again, in case the
/// budget was raised.
const BUDGET_CHECK: std::time::Duration = std::time::Duration::from_mins(5);

/// Releases the lease and has the session wait before its next turn. Returns
/// how many attempts have failed in a row.
async fn back_off<B: Backend, M: Model>(inner: &Inner<B, M>, lease: &Lease) -> anyhow::Result<i32> {
    let attempts = inner
        .store
        .release_with_backoff(lease, inner.config.backoff_base.as_secs_f64())
        .await?;
    inner.metrics.count(Counter::Retries);
    Ok(attempts)
}

/// Releases the lease for a later attempt, and tells the session's live feed
/// why there is no answer yet.
async fn retry_later<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    lease: &Lease,
    error: &str,
) -> anyhow::Result<()> {
    let attempts = back_off(inner, lease).await?;
    if attempts == 0 {
        tracing::warn!(agent = %lease.agent, key = %lease.key, "lease lost, its new owner answers the events");
        return Ok(());
    }
    let what = Unanswered::Retrying { attempts, error };
    announce(&inner.store, &inner.notifications, lease, what).await;
    Ok(())
}

async fn session_loop<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    lease: &Lease,
    first_changes: Watch,
) -> anyhow::Result<()> {
    let (agent, key) = (lease.agent.as_str(), lease.key.as_str());
    let lease = lease.clone();
    let mut changes = first_changes;
    let mut first = true;
    loop {
        if inner.stopping.is_cancelled() {
            inner.store.release(&lease).await?;
            return Ok(());
        }
        let plan = match inner.store.next_turn_or_release(&lease).await? {
            NextTurn::Idle { released: true } => return Ok(()),
            NextTurn::Idle { released: false } => {
                tracing::warn!(agent, key, "lease moved while the session was idle");
                return Ok(());
            }
            NextTurn::Resume {
                open,
                events,
                state,
            } => {
                tracing::info!(agent, key, turn = %open.turn_id, "resuming an interrupted turn");
                TurnPlan {
                    events,
                    turn_id: open.turn_id,
                    replay: open.entries,
                    next_seq: open.next_seq,
                    fresh: false,
                    state,
                }
            }
            NextTurn::Fresh { events, state } => TurnPlan {
                turn_id: uuid::Uuid::now_v7().to_string(),
                events,
                replay: Vec::new(),
                next_seq: 1,
                fresh: true,
                state,
            },
        };
        if std::mem::take(&mut first)
            && lease.taken_over
            && ending::given_up_before_running(inner, &lease, &plan).await?
        {
            return Ok(());
        }
        if let Some(wait) = inner.budgets.wait(&inner.store, agent, key).await? {
            tracing::info!(
                agent,
                key,
                "the session has spent its budget for today; its events wait"
            );
            inner
                .store
                .release_for(&lease, wait.min(BUDGET_CHECK))
                .await?;
            return Ok(());
        }
        if !run_one_turn(inner, &lease, plan, changes).await? {
            return Ok(());
        }
        changes = inbox_watch(inner, agent, key);
    }
}

/// A watch on the session's inbox notifications, made before the read that
/// plans a turn so steering hears every event that read did not see.
fn inbox_watch<B: Backend, M: Model>(inner: &Inner<B, M>, agent: &str, key: &str) -> Watch {
    inner
        .notifications
        .watch(Channel::Inbox, live_topic(agent, key))
}

/// The turn's journal, written in order beside the turn, or none when the
/// runner keeps no journal.
fn turn_journal<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    lease: &Lease,
    plan: &TurnPlan,
    cancel: &tokio_util::sync::CancellationToken,
) -> (TurnJournal, tokio::task::JoinHandle<()>) {
    if !inner.config.journal {
        return (TurnJournal::off(), tokio::spawn(async {}));
    }
    TurnJournal::spawn(
        inner.store.clone(),
        lease.clone(),
        plan.turn_id.clone(),
        plan.next_seq,
        cancel.clone(),
    )
}

/// Offers the turn the events that arrive while it runs, without those it
/// already has.
fn steering<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    lease: &Lease,
    plan: &TurnPlan,
    consumed: &[i64],
    changes: Watch,
) -> SessionSteering {
    let steered_before = plan.replay.iter().filter_map(|entry| match entry {
        JournalEntry::Steered { id, .. } => id.parse::<i64>().ok(),
        _ => None,
    });
    SessionSteering::new(
        inner.store.clone(),
        lease.clone(),
        inner.images.clone(),
        consumed.iter().copied().chain(steered_before),
        inbox_watch(inner, &lease.agent, &lease.key),
        changes,
    )
}

async fn run_one_turn<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    lease: &Lease,
    plan: TurnPlan,
    changes: Watch,
) -> anyhow::Result<bool> {
    let (ready, (events, lane)) = tokio::join!(
        ready_turn(inner, lease, &plan),
        event_messages(&inner.images, &plan.events)
    );
    let Some(Ready {
        mut prepared,
        mut history,
        consumed,
    }) = ready?
    else {
        return Ok(false);
    };
    let (reset, new_choice) = apply_choice(&plan.replay, &mut prepared, &mut history)?;
    let steering = steering(inner, lease, &plan, &consumed, changes);
    let turn_cancel = inner.turns.child_token();
    let _cancellable =
        inner
            .running_turns
            .track(&lease.agent, &lease.key, &plan.turn_id, turn_cancel.clone());
    let (journal, journal_writer) = turn_journal(inner, lease, &plan, &turn_cancel);
    if let Some(choice) = new_choice {
        journal.append(choice.journal_entry()?);
    }
    let (live, live_writer) = LiveSink::spawn(
        inner.store.clone(),
        inner.notifications.clone(),
        lease.agent.clone(),
        lease.key.clone(),
        inner.agents.get(&lease.agent).live_stream,
    );
    let session = format!("{}/{}", lease.agent, lease.key);
    let cache_key = inner.cache_keys.key(&lease.agent, &lease.key);
    let count_model_call = || inner.cache_keys.record_call(&lease.agent, &cache_key);

    let kept: &dyn newt_core::commit::HistoryPolicy = match prepared.settings.history {
        Some(kept) => kept.policy(),
        None => &*inner.hooks.history,
    };
    inner.metrics.count(Counter::TurnsStarted);
    let capabilities = inner.capabilities(lease, &plan.turn_id, &prepared);
    let tee = TeeSink {
        live: &live,
        observers: &inner.hooks.observers,
        on_model_call: Some(&count_model_call),
    };
    let meter = inner.meter(lease, &prepared, &tee);
    let result = run_turn(
        &TurnDeps {
            model: &inner.model,
            host: &inner.host(lease, &prepared),
            steering: &steering,
            journal: &journal,
            history: kept,
            sink: &meter,
            cancel: &turn_cancel,
        },
        TurnInput {
            session: &session,
            cache_key: &cache_key,
            turn: &plan.turn_id,
            system: &prepared.system,
            external_tools: &prepared.tools,
            history: &history,
            context: prepared.context.clone(),
            events,
            capabilities: &capabilities.list(),
            replay: plan.replay,
            approved: approved(&plan.events),
        },
        &TurnSettings {
            streams_text: inner.agents.get(&lease.agent).live_stream,
            ..prepared.settings.turn(lane, reset)
        },
    )
    .await;
    meter.settle(&inner.store, lease).await;
    drop(live);
    live_writer.await?;
    drop(journal);
    journal_writer.await?;

    let ending = Ending::of(lease, plan.state, &prepared, reset);
    let committed = finish_turn(inner, lease, plan.turn_id, consumed, result, ending).await?;
    if committed {
        if let Err(error) =
            crate::runner::compaction::compact_if_over_budget(inner, lease, &prepared).await
        {
            tracing::error!(%error, agent = %lease.agent, key = %lease.key, "could not compact the session after its turn");
            back_off(inner, lease).await?;
            return Ok(false);
        }
        crate::runner::notes_review::count_turn_and_review_notes(inner, lease, &prepared).await;
    }
    Ok(committed)
}
