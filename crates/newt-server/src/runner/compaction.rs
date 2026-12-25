use std::time::Duration;

use newt_core::checkpoint::COMPACTION_INSTRUCTION;
use newt_core::journal::NoJournal;
use newt_core::provider::Model;
use newt_core::steering::NoSteering;
use newt_core::turn::{Compaction, TurnDeps, TurnInput, run_turn};

use crate::backend::{Backend, Prepared};
use crate::observe::events::ServerEventKind;
use crate::runner::Inner;
use crate::sessions::{CommitError, Lease};
use crate::store::checkpoints::LiveRow;

const COMPACTION_RETRY_BASE: Duration = Duration::from_mins(10);

pub(crate) async fn compact_if_over_budget<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    lease: &Lease,
    prepared: &Prepared<B::Host>,
) -> anyhow::Result<()> {
    let state = inner.store.compaction_state(lease).await?;
    let budget = i64::from(prepared.settings.history_budget);
    let tokens_before = state.tokens();
    if tokens_before <= budget || !state.due {
        return Ok(());
    }
    let Some(through_seq) = tail_cut(&state.rows, budget / 4) else {
        tracing::warn!(agent = %lease.agent, key = %lease.key, tokens_before, budget, "history is over budget but holds no whole turn to compact");
        return Ok(());
    };
    let history = inner.store.history(lease).await?;
    let turn_id = uuid::Uuid::now_v7().to_string();
    let session = format!("{}/{}", lease.agent, lease.key);
    let cancel = inner.turns.child_token();
    let meter = inner.budgets.meter(
        &lease.agent,
        &prepared.settings.model,
        &inner.hooks.observers,
    );
    tracing::info!(agent = %lease.agent, key = %lease.key, tokens_before, budget, "compacting session history");
    let capabilities = prepared.capabilities(
        &inner.hooks.capabilities,
        crate::runner::capabilities::TurnScope {
            agent: &lease.agent,
            key: &lease.key,
            turn_id: &turn_id,
        },
        inner.memory(lease),
        inner.timers(lease, &turn_id),
    );
    let result = run_turn(
        &TurnDeps {
            model: &inner.model,
            host: &inner.host(lease, prepared),
            steering: &NoSteering,
            journal: &NoJournal,
            history: &*inner.hooks.history,
            sink: &meter,
            cancel: &cancel,
        },
        TurnInput {
            session: &session,
            cache_key: &inner.cache_keys.key(&lease.agent, &lease.key),
            turn: &turn_id,
            system: &prepared.system,
            external_tools: &prepared.tools,
            history: &history,
            context: Some(COMPACTION_INSTRUCTION.to_owned()),
            events: Vec::new(),
            capabilities: &capabilities.list(),
            replay: Vec::new(),
        },
        &prepared.settings.compaction(Compaction {
            open_commitments: &state.open_commitments,
            max_checkpoint_chars: usize::try_from(budget).unwrap_or(usize::MAX),
        }),
    )
    .await;
    meter.settle(&inner.store, lease).await;
    let (outcome, mut checkpoint) = match result {
        Ok(mut outcome) => match outcome.checkpoint.take() {
            Some(checkpoint) => (outcome, checkpoint),
            None => return compaction_failed(inner, lease, "it ended without a checkpoint").await,
        },
        Err(failure) => return compaction_failed(inner, lease, &failure.error.to_string()).await,
    };
    if inner.memory_level(&lease.agent).keeps_notes() {
        checkpoint.notes = inner.store.notes(&lease.agent, &lease.key).await?;
    }
    match inner
        .store
        .commit_compaction(
            lease,
            turn_id.clone(),
            outcome.committed,
            through_seq,
            checkpoint,
        )
        .await
    {
        Ok(()) => {}
        Err(CommitError::Fenced) => {
            tracing::warn!(agent = %lease.agent, key = %lease.key, "lease lost before the checkpoint was saved");
            return Ok(());
        }
        Err(CommitError::Store(error)) => return Err(error.into()),
    }
    let tokens_after = inner.store.compaction_state(lease).await?.tokens();
    tracing::info!(agent = %lease.agent, key = %lease.key, tokens_before, tokens_after, "checkpoint saved");
    inner.emit(ServerEventKind::CompactionCompleted {
        session,
        turn: turn_id,
        tokens_before,
        tokens_after,
    });
    Ok(())
}

async fn compaction_failed<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    lease: &Lease,
    error: &str,
) -> anyhow::Result<()> {
    let failures = inner
        .store
        .record_compaction_failure(lease, COMPACTION_RETRY_BASE.as_secs_f64())
        .await?;
    tracing::error!(%error, failures, agent = %lease.agent, key = %lease.key, "compaction failed; history stays as it is and compaction waits before trying again");
    Ok(())
}

/// The last history row to compact so the turns after it fit in
/// `tail_budget` tokens, whole turns only; `None` when everything fits.
fn tail_cut(rows: &[LiveRow], tail_budget: i64) -> Option<i64> {
    let mut tail_tokens = 0;
    let mut tail_start = rows.len();
    let mut index = rows.len();
    while index > 0 {
        let turn = &rows[index - 1].turn_id;
        let mut start = index;
        let mut turn_tokens = 0;
        while start > 0 && rows[start - 1].turn_id == *turn {
            start -= 1;
            turn_tokens += rows[start].tokens;
        }
        if tail_tokens + turn_tokens > tail_budget {
            break;
        }
        tail_tokens += turn_tokens;
        tail_start = start;
        index = start;
    }
    tail_start
        .checked_sub(1)
        .and_then(|last_compacted| rows.get(last_compacted))
        .map(|row| row.seq)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::checkpoints::LiveRow;

    fn rows(turns: &[(&str, i64)]) -> Vec<LiveRow> {
        turns
            .iter()
            .enumerate()
            .map(|(seq, (turn_id, tokens))| LiveRow {
                seq: i64::try_from(seq).unwrap_or_default() + 10,
                turn_id: (*turn_id).to_owned(),
                tokens: *tokens,
            })
            .collect()
    }

    #[test]
    fn the_tail_keeps_whole_recent_turns_within_its_budget() {
        let history = rows(&[("a", 50), ("a", 50), ("b", 30), ("b", 30), ("c", 40)]);
        assert_eq!(tail_cut(&history, 100), Some(11), "turns b and c stay");
        assert_eq!(tail_cut(&history, 50), Some(13), "only turn c fits");
        assert_eq!(
            tail_cut(&history, 10),
            Some(14),
            "nothing fits, all is compacted"
        );
        assert_eq!(
            tail_cut(&history, 1000),
            None,
            "everything fits, nothing to compact"
        );
    }
}
