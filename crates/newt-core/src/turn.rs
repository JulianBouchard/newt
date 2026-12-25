//! One turn: model calls and tool calls until the model ends the turn, then what it
//! commits to history.

use std::collections::{HashMap, HashSet};

use crate::approval::Approvals;
use crate::capability::Capability;
use crate::commit::{CommitRules, HistoryPolicy, committed_messages};
use crate::event::{Event, EventKind, FailureReason};
use crate::journal::Journal;
use crate::message::Message;
use crate::prompt::{LayerFingerprint, Prompt, ToolSpec};
use crate::provider::Model;
use crate::steering::Steering;
use crate::tools::{Extensions, Retention, ToolHost};

mod call;
mod coalesce;
mod drive;
mod ending;
mod setup;
mod state;
mod types;

use drive::{Finish, drive};
pub(crate) use ending::Ending;
use setup::{tool_table, turn_context, turn_started, with_capability_text};
use state::TurnState;
pub use types::{
    CallReport, Compaction, TurnDeps, TurnError, TurnFailure, TurnInput, TurnOutcome, TurnSettings,
};

impl<'a> TurnContext<'a> {
    /// The capability whose tool this is.
    pub(crate) fn owner(&self, name: &str) -> Option<&'a dyn Capability> {
        self.owners.get(name).map(|&index| self.capabilities[index])
    }
}

pub(crate) struct TurnIds<'a> {
    pub(crate) session: &'a str,
    pub(crate) cache_key: &'a str,
    pub(crate) turn: &'a str,
    pub(crate) started: time::OffsetDateTime,
}

pub(crate) struct TurnContext<'a> {
    pub(crate) ids: TurnIds<'a>,
    system: &'a str,
    history: &'a [Message],
    specs: &'a [ToolSpec],
    pub(crate) retention: &'a HashMap<String, Retention>,
    pub(crate) tool_extensions: &'a HashMap<String, Extensions>,
    pub(crate) ends_turn: &'a HashSet<String>,
    pub(crate) idempotent: &'a HashSet<String>,
    pub(crate) needs_approval: &'a HashSet<String>,
    pub(crate) approvals: Approvals,
    pub(crate) ending: Ending<'a>,
    /// The capabilities that offer at least one tool this turn.
    pub(crate) capabilities: &'a [&'a dyn Capability],
    /// Which of `capabilities` owns each of their tools.
    pub(crate) owners: &'a HashMap<String, usize>,
    prefix_fingerprint: LayerFingerprint,
    history_fingerprint: LayerFingerprint,
}

#[expect(
    clippy::result_large_err,
    reason = "a failed turn is rare and must hand back what it committed"
)]
pub async fn run_turn<M: Model, H: ToolHost, S: Steering, J: Journal>(
    deps: &TurnDeps<'_, M, H, S, J>,
    input: TurnInput<'_>,
    settings: &TurnSettings<'_>,
) -> Result<TurnOutcome, TurnFailure> {
    let sink = deps.sink;
    let ending = Ending::of(settings);
    let tools = match tool_table(
        input.external_tools,
        input.capabilities,
        ending,
        settings.builtin_tools,
    ) {
        Ok(table) => table,
        Err(error) => return Err(TurnFailure::before_start(error, input.events)),
    };
    let system = with_capability_text(input.system, &tools.capabilities);
    let layers = Prompt {
        system: &system,
        tools: &tools.specs,
        history: input.history,
        scratch: &[],
    };
    let started = turn_started(&input, settings, ending);
    let context = TurnContext {
        ids: TurnIds {
            session: input.session,
            cache_key: input.cache_key,
            turn: input.turn,
            started: started.at,
        },
        system: &system,
        history: input.history,
        specs: &tools.specs,
        retention: &tools.retention,
        tool_extensions: &tools.extensions,
        ends_turn: &tools.ends_turn,
        idempotent: &tools.idempotent,
        needs_approval: &tools.needs_approval,
        approvals: Approvals::new(input.approved),
        ending,
        capabilities: &tools.capabilities,
        owners: &tools.owners,
        prefix_fingerprint: layers.prefix_fingerprint(),
        history_fingerprint: layers.history_fingerprint(),
    };
    sink.emit(started);
    let turn_context = turn_context(&tools.capabilities, input.context).await;
    let mut state = TurnState::new(turn_context, input.events, input.replay);

    let result = drive(deps, &context, settings, &mut state).await;
    if settings.streams_text && result.as_ref().is_err_and(TurnError::is_cancelled) {
        state.keep_unfinished();
    }
    let (result, committed) = keep_history(deps.history, &mut state, &tools.retention, result);
    let ids = &context.ids;
    match result {
        Ok(Finish {
            end,
            reply,
            checkpoint,
        }) => {
            sink.emit(Event::now(EventKind::TurnCompleted {
                session: ids.session.to_owned(),
                turn: ids.turn.to_owned(),
                model_calls: u32::try_from(state.calls.len()).unwrap_or(u32::MAX),
                committed_messages: committed.len(),
            }));
            Ok(TurnOutcome {
                committed,
                end,
                reply,
                checkpoint,
                calls: state.calls,
                steered: state.steered,
            })
        }
        Err(error) => {
            sink.emit(Event::now(EventKind::TurnFailed {
                session: ids.session.to_owned(),
                turn: ids.turn.to_owned(),
                error: error.to_string(),
                committed_messages: committed.len(),
                reason: error.is_cancelled().then_some(FailureReason::Cancelled),
            }));
            Err(TurnFailure {
                error,
                committed,
                calls: state.calls,
                steered: state.steered,
                effects: state.effects,
            })
        }
    }
}

/// The turn's history as its policy keeps it. A policy that keeps a tool
/// call apart from its result fails the turn, which then commits nothing.
fn keep_history(
    history: &dyn HistoryPolicy,
    state: &mut TurnState,
    retention: &HashMap<String, Retention>,
    result: Result<Finish, TurnError>,
) -> (Result<Finish, TurnError>, Vec<Message>) {
    let rules = CommitRules {
        retention,
        summaries: &state.summaries,
        harness_notes: &state.harness_notes,
    };
    match (
        committed_messages(history, std::mem::take(&mut state.scratch), &rules),
        result,
    ) {
        (Ok(committed), result) => (result, committed),
        (Err(broken), Ok(_)) => (Err(TurnError::History(broken)), Vec::new()),
        (Err(broken), Err(error)) => {
            tracing::error!(%broken, %error, "the history policy broke a failed turn's history; committing none of it");
            (Err(error), Vec::new())
        }
    }
}
