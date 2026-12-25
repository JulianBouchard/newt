use newt_core::provider::Model;

use super::{Runner, SWEEP_LIMIT};
use crate::backend::Backend;
use crate::observe::counters::Counter;
use crate::store::timers::DueTimer;
use crate::store::{AcceptError, LiveDetail};

impl<B: Backend, M: Model + 'static> Runner<B, M> {
    /// Fires every timer that is due. Each round takes one timer of each
    /// session, so it goes on until a round fires none.
    pub(super) async fn fire_due_timers(&self) {
        loop {
            let due = match self.inner.store.due_timers(SWEEP_LIMIT).await {
                Ok(due) => due,
                Err(error) => {
                    tracing::error!(%error, "sweep could not list due timers");
                    return;
                }
            };
            let mut fired = false;
            for timer in due {
                fired |= self.fire(timer).await;
            }
            if !fired {
                return;
            }
        }
    }

    async fn fire(&self, due: DueTimer) -> bool {
        let (agent, key, id) = (due.agent.clone(), due.key.clone(), due.timer.id.clone());
        let detail = LiveDetail {
            meta: self.inner.live_meta.contains(&agent),
            text: self.inner.live_stream.contains(&agent),
        };
        match self.inner.store.fire_timer(due, detail).await {
            Ok(Some(accepted)) => {
                if !accepted.duplicate {
                    self.inner.metrics.count(Counter::EventsAccepted);
                    tracing::info!(agent, key, timer = id, "timer went off");
                }
                return true;
            }
            Ok(None) => {}
            Err(AcceptError::Full { .. }) => {
                tracing::warn!(
                    agent,
                    key,
                    timer = id,
                    "the inbox is full; the timer goes off once it has room"
                );
            }
            Err(error) => {
                tracing::error!(%error, agent, key, timer = id, "could not fire a timer; the next sweep tries again");
            }
        }
        false
    }
}
