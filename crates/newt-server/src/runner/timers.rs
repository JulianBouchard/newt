use newt_core::provider::Model;

use super::{Runner, SWEEP_LIMIT};
use crate::backend::Backend;
use crate::observe::counters::Counter;
use crate::store::timers::DueTimer;
use crate::store::{AcceptError, LiveDetail};

impl<B: Backend, M: Model + 'static> Runner<B, M> {
    /// Accepts the event of every timer that is due. The timer goes only
    /// once its event is in, and the event's id is the same each time, so a
    /// crash in between, or another instance firing it too, adds it once.
    pub(super) async fn fire_due_timers(&self) {
        let due = match self.inner.store.due_timers(SWEEP_LIMIT).await {
            Ok(due) => due,
            Err(error) => {
                tracing::error!(%error, "sweep could not list due timers");
                return;
            }
        };
        for timer in due {
            self.fire(timer).await;
        }
    }

    async fn fire(&self, due: DueTimer) {
        let (agent, key, id) = (due.agent.clone(), due.key.clone(), due.timer.id.clone());
        let detail = LiveDetail {
            meta: self.inner.live_meta.contains(&agent),
            text: self.inner.live_stream.contains(&agent),
        };
        let accepted = self
            .inner
            .store
            .accept_event(&agent, &key, &due.timer.event(), detail)
            .await;
        match accepted {
            Ok(accepted) => {
                if !accepted.duplicate {
                    self.inner.metrics.count(Counter::EventsAccepted);
                    tracing::info!(agent, key, timer = id, "timer went off");
                }
                if let Err(error) = self.inner.store.timer_fired(due).await {
                    tracing::error!(%error, agent, key, timer = id, "could not delete a timer that went off; the next sweep tries again");
                }
            }
            Err(AcceptError::Full { .. }) => {
                tracing::warn!(
                    agent,
                    key,
                    timer = id,
                    "the inbox is full; the timer goes off once it has room"
                );
            }
            Err(error) => {
                tracing::error!(%error, agent, key, timer = id, "could not accept a timer's event; the next sweep tries again");
            }
        }
    }
}
