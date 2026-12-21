//! Mods: crates that add behaviour to newt without forking it. A mod
//! names its section in server.toml, reads its settings from it, and puts
//! its parts into [`Slots`]. [`Newt::with`](crate::app::Newt::with) builds
//! it into the server.
//!
//! Everything a mod implements is re-exported here, each slot's trait with
//! the types it works with, so a mod depends on `newt` alone and imports
//! from `newt::mods`. Anything deeper is under [`crate::newt_core`],
//! [`crate::newt_server`] and [`crate::newt_otlp`]. A store checks itself
//! against newt's with [`storage_contract!`].

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::Arc;

use anyhow::bail;
use newt_server::store::database;

use crate::models::DynModel;
use serde::de::DeserializeOwned;

pub use crate::models::RouteSettings;
pub use futures_util::future::BoxFuture;
pub use newt_core::capability::{Capability, StepResult};
pub use newt_core::commit::{HistoryPolicy, KeepAllToolCalls, Retained, TurnRecord};
pub use newt_core::event::Event;
pub use newt_core::message::{Message, Part, ToolCall};
pub use newt_core::prompt::{ModelRequest, ToolSpec};
pub use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
pub use newt_core::sink::EventSink;
pub use newt_core::tools::{Retention, ToolDef, ToolOutput};
pub use newt_core::turn::TurnError;
pub use newt_otlp::{Enricher, Redactor};
pub use newt_server::observe::events::{Observer, ServerEvent, ServerEventKind};
pub use newt_server::runner::capabilities::{CapabilitySource, TurnScope};
pub use newt_server::runner::failures::{AfterFailure, FailedTurn, FailurePolicy, GiveUpAfter};
pub use newt_server::storage_contract;
pub use newt_server::store::kv::{Batch, Engine, Entries, Entry, KvStore, Read, Write};
pub use newt_server::store::{Durability, Storage, Store, StoreError};
pub use tokio_util::sync::CancellationToken;

/// A piece of behaviour built into newt.
pub trait Mod: Send + 'static {
    /// Its section in server.toml: `[mods.<NAME>]`. Lowercase letters,
    /// digits, `-` and `_`.
    const NAME: &'static str;

    /// Its settings, read from its section; a mod with no section reads an
    /// empty one, so settings without a default must be set.
    type Config: DeserializeOwned;

    /// Puts its parts into the slots. It runs inside the server's Tokio
    /// runtime, before the server opens its store, so it may spawn tasks.
    fn install(self, config: Self::Config, slots: &mut Slots) -> anyhow::Result<()>;
}

/// What `[database]` gives the store it opens.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StoreSettings {
    /// `[database] durability`, or `None` for the store's own default.
    pub durability: Option<Durability>,
    /// Each agent's `max_pending_events`: events waiting in its inbox past
    /// this are refused.
    pub max_pending: HashMap<String, usize>,
}

pub(crate) type OpenStore =
    Box<dyn FnOnce(StoreSettings) -> BoxFuture<'static, anyhow::Result<Store>> + Send>;

pub(crate) type OpenProvider =
    Box<dyn Fn(RouteSettings) -> anyhow::Result<Box<dyn DynModel>> + Send + Sync>;

/// Where mods put their parts. Observers, capabilities and stop work add
/// up across mods; the history policy, the failure policy and each trace
/// hook have one owner, and a second mod setting one is an error. A store
/// or a provider is offered under the mod's name and used where server.toml
/// names it: `[database] mod = "<name>"`, a route's `protocol = "<name>"`.
#[derive(Default)]
pub struct Slots {
    installing: &'static str,
    pub(crate) observers: Vec<Arc<dyn Observer>>,
    pub(crate) history: Option<Owned<dyn HistoryPolicy>>,
    pub(crate) failures: Option<Owned<dyn FailurePolicy>>,
    pub(crate) capabilities: Vec<Arc<dyn CapabilitySource>>,
    pub(crate) enricher: Option<Owned<dyn Enricher>>,
    pub(crate) redactor: Option<Owned<dyn Redactor>>,
    pub(crate) stores: BTreeMap<&'static str, OpenStore>,
    pub(crate) providers: BTreeMap<&'static str, OpenProvider>,
    pub(crate) on_stop: Vec<BoxFuture<'static, anyhow::Result<()>>>,
}

/// A slot's part and the mod that put it there.
pub(crate) struct Owned<T: ?Sized> {
    pub(crate) by: &'static str,
    pub(crate) part: Arc<T>,
}

impl std::fmt::Debug for Slots {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Slots")
            .field("installing", &self.installing)
            .finish_non_exhaustive()
    }
}

impl Slots {
    pub(crate) const fn installing(&mut self, name: &'static str) {
        self.installing = name;
    }

    /// Tells `observer` every turn event and server event. It runs on the
    /// session's task, so slow work goes to a queue of its own.
    pub fn observe(&mut self, observer: impl Observer + 'static) {
        self.observers.push(Arc::new(observer));
    }

    /// Decides what of each turn becomes history, for agents whose server
    /// sets no `history` of its own.
    pub fn history(&mut self, policy: impl HistoryPolicy + 'static) -> anyhow::Result<()> {
        let by = self.installing;
        set_once(&mut self.history, "history", by, Arc::new(policy))
    }

    /// Decides whether a failed turn runs again or is dead-lettered, in
    /// place of `[runner] give_up_after`.
    pub fn failures(&mut self, policy: impl FailurePolicy + 'static) -> anyhow::Result<()> {
        let by = self.installing;
        set_once(&mut self.failures, "failures", by, Arc::new(policy))
    }

    /// Adds a capability to every turn: tools, system prompt text, an
    /// opening, a look at each step. Its tool names must not clash with
    /// any other tool of the turn.
    pub fn capability(&mut self, source: impl CapabilitySource + 'static) {
        self.capabilities.push(Arc::new(source));
    }

    /// Adds attributes to every exported trace span of a session.
    pub fn trace_enricher(&mut self, enricher: impl Enricher + 'static) -> anyhow::Result<()> {
        let by = self.installing;
        set_once(&mut self.enricher, "trace_enricher", by, Arc::new(enricher))
    }

    /// Rewrites content before it leaves in a trace.
    pub fn trace_redactor(&mut self, redactor: impl Redactor + 'static) -> anyhow::Result<()> {
        let by = self.installing;
        set_once(&mut self.redactor, "trace_redactor", by, Arc::new(redactor))
    }

    /// Offers a store, opened when `[database] mod` names this mod. It
    /// must pass newt-server's storage contract.
    pub fn storage<F, Opening>(&mut self, open: F) -> anyhow::Result<()>
    where
        F: FnOnce(StoreSettings) -> Opening + Send + 'static,
        Opening: Future<Output = anyhow::Result<Store>> + Send + 'static,
    {
        let by = self.installing;
        if self.stores.contains_key(by) {
            bail!("mod `{by}` offers a store twice");
        }
        let open: OpenStore = Box::new(move |settings| Box::pin(open(settings)));
        self.stores.insert(by, open);
        Ok(())
    }

    /// Offers newt's own key-value store over a key-value engine, opened
    /// when `[database] mod` names this mod. Its durability defaults to
    /// `relaxed`, as for redb and sled.
    pub fn kv_engine<E: Engine>(
        &mut self,
        open: impl FnOnce() -> anyhow::Result<E> + Send + 'static,
    ) -> anyhow::Result<()> {
        self.storage(move |settings| async move {
            let opened = database::open_kv(
                open()?,
                settings.max_pending,
                settings.durability.unwrap_or(Durability::Relaxed),
            );
            Ok(opened.store)
        })
    }

    /// Offers a model provider, built for each route whose `protocol`
    /// names this mod. newt admits each call to the route's
    /// `max_concurrent` and tries again on a retryable error that came
    /// before any streamed event; `request.model` is the route's `model`.
    pub fn provider<M: Model + 'static>(
        &mut self,
        open: impl Fn(RouteSettings) -> anyhow::Result<M> + Send + Sync + 'static,
    ) -> anyhow::Result<()> {
        let by = self.installing;
        if self.providers.contains_key(by) {
            bail!("mod `{by}` offers a provider twice");
        }
        let open: OpenProvider =
            Box::new(move |route| Ok(Box::new(open(route)?) as Box<dyn DynModel>));
        self.providers.insert(by, open);
        Ok(())
    }

    /// Runs `work` after the server stops serving and its turns end, once
    /// the runner and its observers are dropped.
    pub fn on_stop(&mut self, work: impl Future<Output = anyhow::Result<()>> + Send + 'static) {
        self.on_stop.push(Box::pin(work));
    }
}

fn set_once<T: ?Sized>(
    slot: &mut Option<Owned<T>>,
    name: &str,
    by: &'static str,
    part: Arc<T>,
) -> anyhow::Result<()> {
    if let Some(owner) = slot {
        bail!(
            "mods `{}` and `{by}` both set the {name} slot; only one mod may",
            owner.by
        );
    }
    *slot = Some(Owned { by, part });
    Ok(())
}

/// Whether `name` can head a `[mods.<name>]` section.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}
