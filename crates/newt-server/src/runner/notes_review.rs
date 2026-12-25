//! The review `notes+` adds: every few turns, once a turn is committed, the
//! agent goes over the conversation again and brings its notes up to date.
//! It is a turn with the same prompt, so the provider's cache holds, but
//! only the notes it changes are kept: nothing it says is sent or becomes
//! history, and neither its servers' tools nor a mod's run.

use newt_core::journal::NoJournal;
use newt_core::message::ToolCall;
use newt_core::notes::Target;
use newt_core::prompt::Lane;
use newt_core::provider::Model;
use newt_core::steering::NoSteering;
use newt_core::tools::{CallContext, ToolHost, ToolOutput};
use newt_core::turn::{TurnDeps, TurnInput, TurnSettings, run_turn};

use crate::backend::{Backend, Prepared};
use crate::runner::Inner;
use crate::runner::capabilities::{MemoryLevel, TurnScope, refused_in_review};
use crate::sessions::Lease;

const TURNS_BETWEEN_REVIEWS: u32 = 10;
const MAX_MODEL_CALLS: u32 = 6;

const REVIEW_INSTRUCTION: &str = "Newt asks you to review your notes on this person. This is not a message from them, and nobody reads what you say now. Go over the conversation above and use the memory tool: add what they told you about themselves, how they want to be treated, standing decisions and promises you made, where your notes miss it; replace what has changed; remove what no longer holds. No other tool changes anything now. When the notes are right, which they may already be, end the turn.";

/// Answers for the agent's servers during a review.
struct NoServers;

impl ToolHost for NoServers {
    fn call(
        &self,
        call: &ToolCall,
        _context: &CallContext,
    ) -> impl Future<Output = ToolOutput> + Send {
        std::future::ready(refused_in_review(call))
    }
}

/// Counts a committed turn and reviews the session's notes when its agent
/// asks for that and enough turns have passed since the last review. The
/// turn is committed either way, so a review that fails is logged and left
/// for the next time.
pub(crate) async fn count_turn_and_review_notes<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    lease: &Lease,
    prepared: &Prepared<B::Host>,
) {
    if inner.memory_level(&lease.agent) != MemoryLevel::NotesPlus {
        return;
    }
    if let Err(error) = review_if_due(inner, lease, prepared).await {
        tracing::warn!(%error, agent = %lease.agent, key = %lease.key, "reviewing notes failed; the notes keep what it saved");
    }
}

async fn review_if_due<B: Backend, M: Model>(
    inner: &Inner<B, M>,
    lease: &Lease,
    prepared: &Prepared<B::Host>,
) -> anyhow::Result<()> {
    let mut notes = inner.store.notes(&lease.agent, &lease.key).await?;
    notes.turns_since_review += 1;
    let due = notes.turns_since_review >= TURNS_BETWEEN_REVIEWS && !inner.stopping.is_cancelled();
    if due {
        notes.turns_since_review = 0;
    }
    inner.store.set_notes(lease, notes.clone()).await?;
    if !due {
        return Ok(());
    }
    let history = inner.store.history(lease).await?;
    let turn = uuid::Uuid::now_v7().to_string();
    let scope = TurnScope {
        agent: &lease.agent,
        key: &lease.key,
        turn_id: &turn,
    };
    let capabilities = prepared
        .capabilities(
            &inner.hooks.capabilities,
            scope,
            inner.memory(lease),
            inner.timers(lease, &turn),
        )
        .for_review();
    tracing::info!(agent = %lease.agent, key = %lease.key, "reviewing notes");
    let meter = inner.budgets.meter(
        &lease.agent,
        &prepared.settings.model,
        &inner.hooks.observers,
    );
    let reviewed = run_turn(
        &TurnDeps {
            model: &inner.model,
            host: &NoServers,
            steering: &NoSteering,
            journal: &NoJournal,
            history: &*inner.hooks.history,
            sink: &meter,
            cancel: &inner.turns.child_token(),
        },
        TurnInput {
            session: &format!("{}/{}", lease.agent, lease.key),
            cache_key: &inner.cache_keys.key(&lease.agent, &lease.key),
            turn: &turn,
            system: &prepared.system,
            external_tools: &prepared.tools,
            history: &history,
            context: Some(format!(
                "{REVIEW_INSTRUCTION}\n\n{}\n\n{}",
                notes.listing(Target::Profile),
                notes.listing(Target::Notes)
            )),
            events: Vec::new(),
            capabilities: &capabilities.list(),
            replay: Vec::new(),
        },
        &TurnSettings {
            max_model_calls: MAX_MODEL_CALLS,
            recite: false,
            ..prepared.settings.turn(Lane::Background, false)
        },
    )
    .await;
    meter.settle(&inner.store, lease).await;
    reviewed.map_err(|failure| failure.error)?;
    Ok(())
}
