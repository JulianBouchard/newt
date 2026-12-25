//! Runs sessions: wakes them from the inbox, leases them, runs their turns
//! (`turn`) with the agent's backend, and keeps the background work going
//! (lease renewal, turn-end callbacks, retention, compaction).

pub mod cache_keys;
pub(crate) mod cancel;
pub mod capabilities;
mod compaction;
pub mod dry_run;
pub mod failures;
mod images;
pub mod journal;
mod maintenance;
mod notes_review;
mod public_net;
pub(crate) mod sinks;
pub(crate) mod steering;
mod timers;
mod turn;
mod wakeups;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use newt_core::capability::Capability;
use newt_core::provider::Model;
use newt_core::sink::EventSink;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::backend::{Backend, Prepared};
use crate::budget::{Budgets, Meter};
use crate::live::Topics;
use crate::observe::events::{Observer, Observers, ServerEventKind};
use crate::observe::metrics::Metrics;
use crate::runner::cache_keys::{Buckets, CacheKeys};
use crate::runner::cancel::RunningTurns;
use crate::runner::capabilities::{CapabilitySource, MemoryLevel, TurnCapabilities, TurnScope};
use crate::runner::dry_run::{DryRun, DryRunHost};
use crate::runner::failures::{FailurePolicy, GiveUpAfter};
use crate::runner::images::Images;
use crate::sessions::Lease;
use crate::store::Store;
use crate::store::retention::Retention;
use newt_core::commit::{HistoryPolicy, Retained};

const SWEEP_LIMIT: i64 = 100;
const FINAL_WAIT: Duration = Duration::from_secs(5);
const PRUNE_EVERY: Duration = Duration::from_hours(1);
const TURN_END_SWEEP: Duration = Duration::from_secs(2);
const TURN_END_BATCH: i64 = 20;
const TURN_END_MAX_ATTEMPTS: i32 = 30;

#[derive(Debug, Clone, Copy)]
pub struct RunnerConfig {
    pub lease_ttl: Duration,
    pub sweep_every: Duration,
    pub shutdown_grace: Duration,
    pub backoff_base: Duration,
    pub max_sessions: usize,
    /// Slots only interactive turns may use: background turns share the
    /// other `max_sessions - reserved_interactive`, and at least one.
    pub reserved_interactive: usize,
    /// Woken sessions that may wait for a slot at once. A wake past it is
    /// dropped and the session stays in the inbox for the next sweep.
    pub max_waiting: usize,
    pub cache_key_buckets: Buckets,
    pub retention: Retention,
    /// Each step of a turn is journaled, and a durable or outward call waits
    /// for the model response that asked for it to be on disk, so a crash
    /// resumes the turn where it stopped and never runs a call twice.
    /// Durability `glass` turns it off: a crash runs the turn again from its
    /// events.
    pub journal: bool,
    /// Whether an event's images may come from addresses inside newt's own
    /// network.
    pub private_image_urls: bool,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            lease_ttl: Duration::from_secs(30),
            sweep_every: Duration::from_secs(1),
            shutdown_grace: Duration::from_secs(8),
            backoff_base: Duration::from_secs(2),
            max_sessions: 16,
            reserved_interactive: default_reserved_interactive(16),
            max_waiting: default_max_waiting(16),
            cache_key_buckets: Buckets::Fixed(1),
            retention: Retention::default(),
            journal: true,
            private_image_urls: false,
        }
    }
}

/// A quarter of the slots, and at least one, but never all of them.
#[must_use]
pub fn default_reserved_interactive(max_sessions: usize) -> usize {
    (max_sessions / 4)
        .max(1)
        .min(max_sessions.saturating_sub(1))
}

/// Four waiting sessions per slot.
#[must_use]
pub fn default_max_waiting(max_sessions: usize) -> usize {
    max_sessions.saturating_mul(4).max(1)
}

type Session = (String, String);

pub struct Runner<B: Backend, M: Model + 'static> {
    inner: Arc<Inner<B, M>>,
}

impl<B: Backend, M: Model + 'static> Clone for Runner<B, M> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<B: Backend, M: Model + 'static> std::fmt::Debug for Runner<B, M> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Runner")
            .field("owner", &self.inner.owner)
            .finish_non_exhaustive()
    }
}

pub(crate) struct Inner<B, M> {
    pub(crate) store: Store,
    pub(crate) backend: B,
    pub(crate) model: M,
    pub(crate) owner: String,
    pub(crate) config: RunnerConfig,
    pub(crate) cache_keys: CacheKeys,
    pub(crate) hooks: Hooks,
    pub(crate) notifications: Topics,
    pub(crate) live_stream: HashSet<String>,
    pub(crate) live_meta: HashSet<String>,
    timers: HashSet<String>,
    dry_run: HashMap<String, DryRun>,
    budgets: Arc<Budgets>,
    images: Images,
    memory: HashMap<String, MemoryLevel>,
    slots: Slots,
    tasks: TaskTracker,
    pub(crate) stopping: CancellationToken,
    pub(crate) turns: CancellationToken,
    pub(crate) turn_ends: tokio::sync::Notify,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) running_turns: Arc<RunningTurns>,
}

pub(crate) fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl<B, M> Inner<B, M> {
    pub(crate) fn emit(&self, kind: ServerEventKind) {
        self.hooks.observers.server(kind);
    }

    pub(crate) fn memory_level(&self, agent: &str) -> MemoryLevel {
        self.memory.get(agent).copied().unwrap_or_default()
    }

    /// The capabilities that give a turn of the leased session its memory.
    fn memory(&self, lease: &Lease) -> Vec<Box<dyn Capability>> {
        self.memory_level(&lease.agent)
            .capabilities(&self.store, lease)
    }

    /// What a turn's calls go to: the host, or the answers of the agent's
    /// dry run.
    pub(crate) fn host<'a, H>(
        &'a self,
        lease: &Lease,
        prepared: &'a Prepared<H>,
    ) -> DryRunHost<'a, H> {
        DryRunHost {
            host: &prepared.host,
            dry_run: self.dry_run.get(&lease.agent),
            tools: &prepared.tools,
        }
    }

    /// What a turn of the leased session can do beyond the turn itself.
    pub(crate) fn capabilities<'a, H>(
        &self,
        lease: &Lease,
        turn: &str,
        prepared: &'a Prepared<H>,
    ) -> TurnCapabilities<'a>
    where
        H: newt_capabilities::skills::SkillSource,
    {
        prepared.capabilities(
            &self.hooks.capabilities,
            TurnScope {
                agent: &lease.agent,
                key: &lease.key,
                turn_id: turn,
            },
            self.memory(lease),
            self.timers(lease, turn),
        )
    }

    /// Passes a turn's events on to `sink`, counting what its calls cost.
    pub(crate) fn meter<'a, H>(
        &self,
        lease: &Lease,
        prepared: &Prepared<H>,
        sink: &'a dyn EventSink,
    ) -> Meter<'a> {
        self.budgets
            .meter(&lease.agent, &prepared.settings.model, sink)
    }

    /// The timer tools over the leased session, for an agent that has them.
    fn timers(&self, lease: &Lease, turn: &str) -> Option<Box<dyn Capability>> {
        self.timers
            .contains(&lease.agent)
            .then(|| capabilities::timers(&self.store, lease, turn))
    }
}

/// What a runner tells and asks as it works: the observers told every
/// event, what of a turn becomes history, what happens to a failed turn,
/// and what every turn can do besides its built-in capabilities.
#[derive(Clone)]
pub(crate) struct Hooks {
    pub(crate) observers: Observers,
    pub(crate) history: Arc<dyn HistoryPolicy>,
    pub(crate) failures: Arc<dyn FailurePolicy>,
    pub(crate) capabilities: Vec<Arc<dyn CapabilitySource>>,
}

/// The sessions running on this instance and the slots their turns take:
/// any turn takes one of `all`, a background turn one of `background` too.
struct Slots {
    running: Mutex<HashSet<Session>>,
    all: Semaphore,
    background: Semaphore,
}

impl Slots {
    fn new(config: RunnerConfig) -> Self {
        Self {
            running: Mutex::new(HashSet::new()),
            all: Semaphore::new(config.max_sessions.max(1)),
            background: Semaphore::new(
                config
                    .max_sessions
                    .saturating_sub(config.reserved_interactive)
                    .max(1),
            ),
        }
    }

    fn running(&self) -> MutexGuard<'_, HashSet<Session>> {
        match self.running.lock() {
            Ok(running) => running,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// A [`Runner`] being built: see [`Runner::builder`].
pub struct RunnerBuilder<B, M> {
    store: Store,
    backend: B,
    model: M,
    config: RunnerConfig,
    hooks: Hooks,
    notifications: Topics,
    live_stream: HashSet<String>,
    live_meta: HashSet<String>,
    timers: HashSet<String>,
    dry_run: HashMap<String, DryRun>,
    budgets: Arc<Budgets>,
    memory: HashMap<String, MemoryLevel>,
}

impl<B, M> std::fmt::Debug for RunnerBuilder<B, M> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunnerBuilder")
            .field("observers", &self.hooks.observers)
            .finish_non_exhaustive()
    }
}

impl<B: Backend, M: Model + 'static> RunnerBuilder<B, M> {
    #[must_use]
    pub const fn config(mut self, config: RunnerConfig) -> Self {
        self.config = config;
        self
    }

    /// Adds an observer, told every turn and server event.
    #[must_use]
    pub fn observe(mut self, observer: Arc<dyn Observer>) -> Self {
        self.hooks.observers.push(observer);
        self
    }

    /// What of each turn becomes history; [`Retained`] unless set.
    #[must_use]
    pub fn history(mut self, policy: Arc<dyn HistoryPolicy>) -> Self {
        self.hooks.history = policy;
        self
    }

    /// Whether a failed turn runs again or is dead-lettered;
    /// [`GiveUpAfter`] five attempts unless set.
    #[must_use]
    pub fn failures(mut self, policy: Arc<dyn FailurePolicy>) -> Self {
        self.hooks.failures = policy;
        self
    }

    /// Adds a capability to every turn, after the built-in ones.
    #[must_use]
    pub fn capability(mut self, source: Arc<dyn CapabilitySource>) -> Self {
        self.hooks.capabilities.push(source);
        self
    }

    /// The Postgres notifications the runner wakes and cancels on.
    #[must_use]
    pub fn live(mut self, notifications: Topics) -> Self {
        self.notifications = notifications;
        self
    }

    /// The agents whose model output streams on the live feed.
    #[must_use]
    pub fn live_stream(mut self, agents: HashSet<String>) -> Self {
        self.live_stream = agents;
        self
    }

    /// The agents whose `received` live frames carry the event's `meta`.
    #[must_use]
    pub fn live_meta(mut self, agents: HashSet<String>) -> Self {
        self.live_meta = agents;
        self
    }

    /// The agents that get the timer tools.
    #[must_use]
    pub fn timers(mut self, agents: HashSet<String>) -> Self {
        self.timers = agents;
        self
    }

    /// The agents on a dry run, and how their calls are answered.
    #[must_use]
    pub fn dry_run(mut self, agents: HashMap<String, DryRun>) -> Self {
        self.dry_run = agents;
        self
    }

    /// What sessions may spend; the same as the HTTP API's.
    #[must_use]
    pub fn budgets(mut self, budgets: Arc<Budgets>) -> Self {
        self.budgets = budgets;
        self
    }

    /// Each agent's memory; [`MemoryLevel::Remember`] for an agent left out.
    #[must_use]
    pub fn memory(mut self, levels: HashMap<String, MemoryLevel>) -> Self {
        self.memory = levels;
        self
    }

    pub fn build(self) -> Runner<B, M> {
        let Self {
            store,
            backend,
            model,
            config,
            hooks,
            notifications,
            live_stream,
            live_meta,
            timers,
            dry_run,
            budgets,
            memory,
        } = self;
        let owner = format!(
            "{}-{}-{}",
            std::env::var("HOSTNAME").unwrap_or_else(|_| "newt".to_owned()),
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        );
        Runner {
            inner: Arc::new(Inner {
                store,
                backend,
                model,
                owner,
                config,
                cache_keys: CacheKeys::new(config.cache_key_buckets),
                hooks,
                notifications,
                live_stream,
                live_meta,
                timers,
                dry_run,
                budgets,
                images: Images::new(config.private_image_urls),
                memory,
                slots: Slots::new(config),
                tasks: TaskTracker::new(),
                stopping: CancellationToken::new(),
                turns: CancellationToken::new(),
                turn_ends: tokio::sync::Notify::new(),
                metrics: Arc::new(Metrics::new(config.max_sessions.max(1))),
                running_turns: Arc::default(),
            }),
        }
    }
}

impl<B: Backend, M: Model + 'static> Runner<B, M> {
    /// Starts building a runner over its store, backend and model; anything
    /// not set keeps its default.
    pub fn builder(store: Store, backend: B, model: M) -> RunnerBuilder<B, M> {
        RunnerBuilder {
            store,
            backend,
            model,
            config: RunnerConfig::default(),
            hooks: Hooks {
                observers: Observers::default(),
                history: Arc::new(Retained),
                failures: Arc::new(GiveUpAfter::default()),
                capabilities: Vec::new(),
            },
            notifications: Topics::default(),
            live_stream: HashSet::new(),
            live_meta: HashSet::new(),
            timers: HashSet::new(),
            dry_run: HashMap::new(),
            budgets: Arc::default(),
            memory: HashMap::new(),
        }
    }

    /// The observers the runner tells about its events, for the HTTP API
    /// to tell about the events it accepts.
    pub fn observers(&self) -> Observers {
        self.inner.hooks.observers.clone()
    }

    /// The load figures this runner keeps, for `/healthz` and `/metrics`.
    pub fn metrics(&self) -> Arc<Metrics> {
        Arc::clone(&self.inner.metrics)
    }

    pub fn owner(&self) -> &str {
        &self.inner.owner
    }

    pub fn model(&self) -> &M {
        &self.inner.model
    }

    pub fn backend(&self) -> &B {
        &self.inner.backend
    }

    pub async fn shutdown(&self) {
        self.inner.stopping.cancel();
        self.inner.tasks.close();
        if tokio::time::timeout(self.inner.config.shutdown_grace, self.inner.tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!("turns still running at the end of the grace period, cancelling them");
            self.inner.turns.cancel();
            if tokio::time::timeout(FINAL_WAIT, self.inner.tasks.wait())
                .await
                .is_err()
            {
                tracing::error!("turns ignored cancellation; their leases will expire");
            }
        }
    }

    pub async fn idle(&self) {
        while !self.inner.slots.running().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
