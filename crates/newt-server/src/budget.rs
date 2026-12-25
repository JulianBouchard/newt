//! What each session of an agent may spend on models in a day, and what it
//! has spent. A session past its budget takes no new events and starts no
//! turns until the next day, UTC; the turn that crosses it still finishes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use newt_core::event::{Event, EventKind};
use newt_core::provider::Usage;
use newt_core::sink::EventSink;

use crate::observe::cache_card::Prices;
use crate::sessions::Lease;
use crate::store::{Store, StoreError};

const DAY: u64 = 86_400;
const MICROS: f64 = 1_000_000.0;

/// The agents with a budget, in dollars a day for each session, and what
/// each model costs.
#[derive(Debug, Clone, Default)]
pub struct Budgets {
    pub per_day: HashMap<String, f64>,
    pub prices: HashMap<String, Prices>,
}

impl Budgets {
    /// Dollars the session has spent today, for an agent with a budget.
    pub(crate) async fn spent(
        &self,
        store: &Store,
        agent: &str,
        key: &str,
    ) -> Result<Option<f64>, StoreError> {
        if !self.per_day.contains_key(agent) {
            return Ok(None);
        }
        let micros = store.spent(agent, key, today().0).await?;
        Ok(Some(dollars(micros)))
    }

    /// How long until the session may spend again; `None` when it may now.
    pub(crate) async fn wait(
        &self,
        store: &Store,
        agent: &str,
        key: &str,
    ) -> Result<Option<Duration>, StoreError> {
        let Some(budget) = self.per_day.get(agent) else {
            return Ok(None);
        };
        let (day, left) = today();
        let spent = dollars(store.spent(agent, key, day).await?);
        Ok((spent >= *budget).then_some(left))
    }

    /// Counts what the calls of one turn cost, when the agent has a budget.
    pub(crate) fn meter<'a>(&self, agent: &str, model: &str, sink: &'a dyn EventSink) -> Meter<'a> {
        let budgeted = self.per_day.contains_key(agent);
        Meter {
            sink,
            price: self.prices.get(model).copied().filter(|_| budgeted),
            micros: AtomicI64::new(0),
        }
    }
}

/// Passes a turn's events on and adds up what its model calls cost.
pub(crate) struct Meter<'a> {
    sink: &'a dyn EventSink,
    price: Option<Prices>,
    micros: AtomicI64,
}

impl EventSink for Meter<'_> {
    fn emit(&self, event: Event) {
        if let (Some(price), EventKind::ModelCallFinished { usage, .. }) = (self.price, &event.kind)
        {
            self.micros.fetch_add(cost(price, usage), Ordering::Relaxed);
        }
        self.sink.emit(event);
    }
}

impl Meter<'_> {
    /// Adds the turn's cost to the session's day. A failure is logged and
    /// the cost lost, as the turn itself went well.
    pub(crate) async fn settle(&self, store: &Store, lease: &Lease) {
        let micros = self.micros.load(Ordering::Relaxed);
        if micros == 0 {
            return;
        }
        let added = store.add_spend(&lease.agent, &lease.key, today().0, micros);
        if let Err(error) = added.await {
            tracing::error!(%error, agent = %lease.agent, key = %lease.key, micros, "could not count what a turn cost");
        }
    }
}

/// Days since 1970 in UTC, and how much of today is left.
fn today() -> (i32, Duration) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let day = i32::try_from(now / DAY).unwrap_or(i32::MAX);
    (day, Duration::from_secs(DAY - now % DAY))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a call costs far less than 2^63 millionths of a dollar"
)]
fn cost(price: Prices, usage: &Usage) -> i64 {
    let dollars = price.dollars(
        usage.input_tokens,
        usage.cache_read_tokens,
        usage.output_tokens + usage.reasoning_tokens,
    );
    (dollars * MICROS).ceil() as i64
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a day's spend is far below 2^52 millionths of a dollar"
)]
fn dollars(micros: i64) -> f64 {
    micros as f64 / MICROS
}
