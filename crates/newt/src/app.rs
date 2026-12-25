//! The server the `newt` binary runs, as a library: [`Newt`] reads
//! server.toml, builds in the mods it is given, and serves. A newt with
//! mods is a binary of a few lines:
//!
//! ```no_run
//! # async fn run() -> anyhow::Result<()> {
//! newt::app::Newt::from_env()?.serve().await
//! # }
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, bail};
use newt_mcp::home::{HomeBackend, HomeServer};
use newt_otlp::{OtlpConfig, OtlpSink};
use newt_server::budget::Budgets;
use newt_server::http::{self, AppState};
use newt_server::live;
use newt_server::observe::events::{ServerEventKind, TurnEvents};
use newt_server::observe::jsonl::JsonlSink;
use newt_server::runner::capabilities::MemoryLevel;
use newt_server::runner::dry_run::DryRun;
use newt_server::runner::failures::GiveUpAfter;
use newt_server::runner::{Runner, RunnerConfig};
use newt_server::store::database;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use crate::config::ServerConfig;
use crate::models::Routes;
use crate::mods::{Mod, Slots, StoreSettings, valid_name};

const EVENT_BUFFER: usize = 1024;

type Install = Box<dyn FnOnce(toml::Table, &mut Slots) -> anyhow::Result<()> + Send>;

/// A newt server: its config and the mods built into it.
pub struct Newt {
    config: ServerConfig,
    started: Instant,
    mods: Vec<(&'static str, Install)>,
    /// Connect to every agent core before serving, instead of when a turn
    /// needs it.
    check_agents: bool,
}

impl std::fmt::Debug for Newt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Newt")
            .field(
                "mods",
                &self.mods.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl Newt {
    /// Starts logging (`RUST_LOG`, `info` by default) and reads the config
    /// at `NEWT_CONFIG`, or `server.toml` in the working directory.
    pub fn from_env() -> anyhow::Result<Self> {
        let _already_set = tracing_subscriber::fmt()
            .with_env_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
            )
            .try_init();
        let path = std::env::var_os("NEWT_CONFIG")
            .map_or_else(|| PathBuf::from("server.toml"), PathBuf::from);
        Ok(Self::new(ServerConfig::load(&path)?))
    }

    /// A newt that does not start unless its agent cores answer.
    pub(crate) fn for_chat(config: ServerConfig) -> Self {
        Self {
            check_agents: true,
            ..Self::new(config)
        }
    }

    fn new(config: ServerConfig) -> Self {
        Self {
            config,
            started: Instant::now(),
            mods: Vec::new(),
            check_agents: false,
        }
    }

    /// Builds `module` into the server. Mods install in the order given,
    /// when the server starts.
    #[must_use]
    pub fn with<M: Mod>(mut self, module: M) -> Self {
        self.mods.push(installer(module));
        self
    }

    /// Runs the server until ctrl-c or SIGTERM, then stops it: no new
    /// turns, running ones get their grace, observers flush.
    pub async fn serve(self) -> anyhow::Result<()> {
        let address = self.config.server.listen;
        let listener = TcpListener::bind(address)
            .await
            .with_context(|| format!("binding {address}"))?;
        Box::pin(self.serve_until(listener, shutdown_signal())).await
    }

    /// [`serve`](Self::serve) on `listener`, stopping when `stop` completes.
    #[expect(clippy::too_many_lines, reason = "startup reads top to bottom")]
    pub(crate) async fn serve_until(
        self,
        listener: TcpListener,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        let Self {
            mut config,
            started,
            mods,
            check_agents,
        } = self;
        let missing = config.missing_secrets();
        if !missing.is_empty() {
            bail!("unset environment variables: {}", missing.join(", "));
        }
        for (name, route) in &config.routes {
            tracing::info!(
                route = %name,
                protocol = ?route.protocol,
                base_url = %route.base_url,
                max_concurrent = route.max_concurrent,
                "route configured"
            );
        }

        let mut slots = install_mods(mods, std::mem::take(&mut config.mods))?;
        if let (Some(policy), Some(_)) = (&slots.failures, config.runner.give_up_after) {
            bail!(
                "[runner] give_up_after is set, but mod `{}` decides when a failed turn is given up; drop give_up_after",
                policy.by
            );
        }
        if let Some(path) = config.events.jsonl.clone() {
            let (sink, writer) = JsonlSink::spawn(path, EVENT_BUFFER);
            slots.observe(sink.capturing_content(config.events.capture_content));
            slots.on_stop(async move {
                writer.await.context("event writer panicked")??;
                Ok(())
            });
        }
        trace_export(&config, &mut slots)?;

        let boot_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        tracing::info!(
            boot_ms,
            listen = %listener.local_addr()?,
            agents = config.agents.len(),
            routes = config.routes.len(),
            event_log = config.events.jsonl.is_some(),
            "newt ready"
        );

        let access = agent_access(&config)?;
        let database = open_store(&config, &mut slots, access.max_pending).await?;
        let store = database.store.clone();
        let (live_topics, listener_task) = live::spawn_listener(store.clone())
            .await
            .context("subscribing to store notifications")?;
        let backend = HomeBackend::new(access.homes, config.models.keys().cloned());
        if check_agents {
            for agent in config.agents.keys() {
                backend.check(agent).await.map_err(anyhow::Error::msg)?;
            }
        }
        let Slots {
            observers,
            history,
            failures,
            capabilities,
            providers,
            stores,
            on_stop,
            ..
        } = slots;
        drop(stores);
        let routes = Routes::with_providers(&config, &providers)?;
        drop(providers);
        let budgets = Arc::new(budgets(&config));
        let mut runner = Runner::builder(store.clone(), backend, routes)
            .config(RunnerConfig {
                max_sessions: config.runner.max_sessions,
                reserved_interactive: config.runner.reserved_interactive(),
                max_waiting: config.runner.max_waiting(),
                cache_key_buckets: config.runner.cache_key_buckets,
                private_image_urls: config.runner.private_image_urls,
                retention: config.retention.retention(),
                journal: config.database.durability != Some(newt_server::store::Durability::Glass),
                ..RunnerConfig::default()
            })
            .live(live_topics.clone())
            .live_stream(access.live_stream.clone())
            .live_meta(access.live_meta.clone())
            .timers(access.timers)
            .budgets(Arc::clone(&budgets))
            .dry_run(access.dry_run.clone())
            .memory(access.memory);
        if let Some(policy) = failures {
            runner = runner.failures(policy.part);
        }
        if let Some(attempts) = config.runner.give_up_after {
            runner = runner.failures(Arc::new(GiveUpAfter { attempts }));
        }
        if let Some(policy) = history {
            runner = runner.history(policy.part);
        }
        for observer in observers {
            runner = runner.observe(observer);
        }
        for source in capabilities {
            runner = runner.capability(source);
        }
        let runner = runner.build();
        runner
            .observers()
            .server(ServerEventKind::ServerReady { boot_ms });
        let loops = runner.spawn_loops();
        let shutdown = CancellationToken::new();
        let state = AppState {
            store,
            tokens: Arc::new(access.tokens),
            live: live_topics,
            shutdown: shutdown.clone(),
            observers: runner.observers(),
            live_meta: Arc::new(access.live_meta),
            live_stream: Arc::new(access.live_stream),
            budgets,
            dry_run: Arc::new(access.dry_run.into_keys().collect()),
            metrics: runner.metrics(),
        };

        let stopping = runner.clone();
        axum::serve(listener, http::router(state))
            .with_graceful_shutdown(async move {
                stop.await;
                shutdown.cancel();
                stopping.shutdown().await;
            })
            .await
            .context("serving http")?;
        drop(runner);
        loops.await.context("runner loops panicked")?;

        futures_util::future::try_join_all(on_stop).await?;
        listener_task.abort();
        database.close().await;
        Ok(())
    }
}

/// A mod's name and its install, which reads its section first.
fn installer<M: Mod>(module: M) -> (&'static str, Install) {
    let install: Install = Box::new(move |section, slots| {
        let config = toml::Value::Table(section)
            .try_into::<M::Config>()
            .with_context(|| format!("[mods.{}]", M::NAME))?;
        module
            .install(config, slots)
            .with_context(|| format!("installing mod `{}`", M::NAME))
    });
    (M::NAME, install)
}

/// Runs each mod's install with its section, in order, and refuses a
/// section no mod reads.
fn install_mods(
    mods: Vec<(&'static str, Install)>,
    mut sections: BTreeMap<String, toml::Table>,
) -> anyhow::Result<Slots> {
    let mut slots = Slots::default();
    let mut installed = HashSet::new();
    for (name, install) in mods {
        if !valid_name(name) {
            bail!("mod name `{name}` must be lowercase letters, digits, `-` and `_`");
        }
        if !installed.insert(name) {
            bail!("mod `{name}` is built in twice");
        }
        slots.installing(name);
        install(sections.remove(name).unwrap_or_default(), &mut slots)?;
        tracing::info!(module = name, "mod installed");
    }
    if let Some(name) = sections.keys().next() {
        let mut built_in: Vec<_> = installed.into_iter().collect();
        built_in.sort_unstable();
        bail!(
            "server.toml has [mods.{name}], but no mod `{name}` is built into this newt (built in: {})",
            if built_in.is_empty() {
                "none".to_owned()
            } else {
                built_in.join(", ")
            }
        );
    }
    Ok(slots)
}

/// Opens the store `[database]` names: a mod's, or one newt has itself.
async fn open_store(
    config: &ServerConfig,
    slots: &mut Slots,
    max_pending: HashMap<String, usize>,
) -> anyhow::Result<database::Opened> {
    let Some(name) = &config.database.module else {
        return database::open(&config.database, max_pending).await;
    };
    let Some(open) = slots.stores.remove(name.as_str()) else {
        let offered: Vec<_> = slots.stores.keys().copied().collect();
        bail!(
            "[database] mod = \"{name}\", but no mod `{name}` built into this newt offers a store (offering one: {})",
            if offered.is_empty() {
                "none".to_owned()
            } else {
                offered.join(", ")
            }
        );
    };
    let store = open(StoreSettings {
        durability: config.database.durability,
        max_pending,
    })
    .await
    .with_context(|| format!("opening the store of mod `{name}`"))?;
    tracing::info!(module = %name, "store opened");
    Ok(database::Opened::new(store))
}

/// Exports turns as OTLP traces when `[tracing]` is set, with the trace
/// hooks mods gave.
fn trace_export(config: &ServerConfig, slots: &mut Slots) -> anyhow::Result<()> {
    let hooks = newt_otlp::Hooks {
        enricher: slots.enricher.as_ref().map(|slot| Arc::clone(&slot.part)),
        redactor: slots.redactor.as_ref().map(|slot| Arc::clone(&slot.part)),
    };
    let Some(tracing) = &config.tracing else {
        return Ok(());
    };
    let headers = tracing
        .headers_env
        .as_deref()
        .map(|variable| config.headers(variable))
        .transpose()?
        .unwrap_or_default();
    let otlp = OtlpConfig {
        endpoint: tracing.endpoint.clone(),
        headers,
        profile: tracing.profile,
        capture_content: tracing.capture_content,
        service_name: tracing.service_name.clone(),
    };
    tracing::info!(endpoint = %otlp.endpoint, profile = ?otlp.profile, "exporting traces");
    let (sink, exporter) = OtlpSink::spawn(otlp, hooks, EVENT_BUFFER);
    slots.observe(TurnEvents(sink));
    slots.on_stop(async move {
        exporter.await.context("trace exporter panicked")?;
        Ok(())
    });
    Ok(())
}

struct AgentAccess {
    tokens: HashMap<String, String>,
    homes: BTreeMap<String, HomeServer>,
    live_meta: HashSet<String>,
    live_stream: HashSet<String>,
    max_pending: HashMap<String, usize>,
    memory: HashMap<String, MemoryLevel>,
    timers: HashSet<String>,
    dry_run: HashMap<String, DryRun>,
}

fn agent_access(config: &ServerConfig) -> anyhow::Result<AgentAccess> {
    let mut access = AgentAccess {
        tokens: HashMap::new(),
        homes: BTreeMap::new(),
        live_meta: HashSet::new(),
        live_stream: HashSet::new(),
        max_pending: HashMap::new(),
        memory: HashMap::new(),
        timers: HashSet::new(),
        dry_run: HashMap::new(),
    };
    for (name, agent) in &config.agents {
        let token = config.secret(&agent.token_env)?;
        if token.trim().is_empty() {
            bail!("environment variable {} is empty", agent.token_env);
        }
        access.homes.insert(
            name.clone(),
            HomeServer {
                url: agent.mcp.clone(),
                token: token.clone(),
            },
        );
        if agent.live_meta {
            access.live_meta.insert(name.clone());
        }
        if agent.live_stream {
            access.live_stream.insert(name.clone());
        }
        access
            .max_pending
            .insert(name.clone(), agent.max_pending_events);
        if agent.timers {
            access.timers.insert(name.clone());
        }
        if let Some(answers) = agent.dry_run.clone() {
            access.dry_run.insert(name.clone(), DryRun { answers });
        }
        access.memory.insert(name.clone(), agent.memory);
        access.tokens.insert(name.clone(), token);
    }
    Ok(access)
}

fn budgets(config: &ServerConfig) -> Budgets {
    let agents = config.agents.iter();
    let models = config.models.iter();
    Budgets {
        per_day: agents
            .filter_map(|(name, agent)| Some((name.clone(), agent.max_dollars_per_day?)))
            .collect(),
        prices: models
            .filter_map(|(name, model)| Some((name.clone(), model.price?)))
            .collect(),
    }
}

pub(crate) async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "could not listen for ctrl-c");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::error!(%error, "could not listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received");
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::sync::Mutex;

    use newt_core::commit::{HistoryPolicy, TurnRecord};
    use newt_core::message::Message;
    use serde::Deserialize;

    use super::*;

    struct KeepNothing;

    impl HistoryPolicy for KeepNothing {
        fn commit(&self, _turn: TurnRecord<'_>) -> Vec<Message> {
            Vec::new()
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Settings {
        #[serde(default = "default_greeting")]
        greeting: String,
    }

    fn default_greeting() -> String {
        "hello".to_owned()
    }

    static READ: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// Records the greeting it read and sets the history slot.
    struct Greeter;

    impl Mod for Greeter {
        const NAME: &'static str = "greeter";
        type Config = Settings;

        fn install(self, config: Settings, slots: &mut Slots) -> anyhow::Result<()> {
            READ.lock().unwrap().push(config.greeting);
            slots.history(KeepNothing)
        }
    }

    /// Sets the history slot too.
    struct Trimmer;

    impl Mod for Trimmer {
        const NAME: &'static str = "trimmer";
        type Config = toml::Table;

        fn install(self, _config: toml::Table, slots: &mut Slots) -> anyhow::Result<()> {
            slots.history(KeepNothing)
        }
    }

    struct Badly;

    impl Mod for Badly {
        const NAME: &'static str = "Badly";
        type Config = toml::Table;

        fn install(self, _config: toml::Table, _slots: &mut Slots) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn sections(raw: &str) -> BTreeMap<String, toml::Table> {
        toml::from_str(raw).unwrap()
    }

    fn error(result: anyhow::Result<Slots>) -> String {
        format!("{:#}", result.err().unwrap())
    }

    #[test]
    fn a_mod_reads_its_section_and_one_without_a_section_reads_its_defaults() {
        let given = install_mods(
            vec![installer(Greeter)],
            sections("[greeter]\ngreeting = \"hi there\"\n"),
        )
        .unwrap();
        let defaulted = install_mods(vec![installer(Greeter)], BTreeMap::new()).unwrap();

        assert_eq!(given.history.as_ref().unwrap().by, "greeter");
        assert!(defaulted.history.is_some());
        let read = READ.lock().unwrap();
        assert!(read.contains(&"hi there".to_owned()), "{read:?}");
        assert!(read.contains(&"hello".to_owned()), "{read:?}");
    }

    #[test]
    fn a_section_no_mod_reads_is_refused_with_the_mods_built_in() {
        let message = error(install_mods(
            vec![installer(Trimmer)],
            sections("[greeter]\ngreeting = \"hi\"\n"),
        ));

        assert!(message.contains("[mods.greeter]"), "{message}");
        assert!(message.contains("built in: trimmer"), "{message}");
    }

    #[test]
    fn settings_a_mod_cannot_read_name_its_section() {
        let message = error(install_mods(
            vec![installer(Greeter)],
            sections("[greeter]\ngreting = \"typo\"\n"),
        ));

        assert!(message.contains("[mods.greeter]"), "{message}");
        assert!(message.contains("greting"), "{message}");
    }

    #[test]
    fn two_mods_setting_one_slot_are_refused_by_name() {
        let message = error(install_mods(
            vec![installer(Greeter), installer(Trimmer)],
            BTreeMap::new(),
        ));

        assert!(message.contains("`greeter` and `trimmer`"), "{message}");
        assert!(message.contains("history"), "{message}");
    }

    /// Offers newt's kv store over the in-memory engine.
    struct InMemory;

    impl Mod for InMemory {
        const NAME: &'static str = "in-memory";
        type Config = toml::Table;

        fn install(self, _config: toml::Table, slots: &mut Slots) -> anyhow::Result<()> {
            slots.kv_engine(|| Ok(newt_server::store::kv::memory::Memory::default()))
        }
    }

    /// Answers every call with the route's model and key.
    struct Echo {
        said: String,
    }

    impl crate::mods::Model for Echo {
        fn stream(
            &self,
            _request: &newt_core::prompt::ModelRequest<'_>,
            _cancel: &CancellationToken,
            _on_event: &mut (dyn FnMut(newt_core::provider::StreamEvent) + Send),
        ) -> impl Future<
            Output = Result<newt_core::provider::ModelResponse, newt_core::provider::ProviderError>,
        > + Send {
            std::future::ready(Err(newt_core::provider::ProviderError::Protocol(
                self.said.clone(),
            )))
        }
    }

    struct EchoMod;

    impl Mod for EchoMod {
        const NAME: &'static str = "echo";
        type Config = toml::Table;

        fn install(self, _config: toml::Table, slots: &mut Slots) -> anyhow::Result<()> {
            slots.provider(|route| {
                Ok(Echo {
                    said: format!("{} via {}", route.model, route.name),
                })
            })
        }
    }

    fn config(extra: &str) -> ServerConfig {
        toml::from_str(&format!("server = {{ listen = \"127.0.0.1:0\" }}\n{extra}")).unwrap()
    }

    #[tokio::test]
    async fn a_database_naming_a_mod_opens_the_store_it_offers() {
        let config = config("database = { mod = \"in-memory\" }\n");
        let mut slots = install_mods(vec![installer(InMemory)], BTreeMap::new()).unwrap();

        let opened = open_store(&config, &mut slots, HashMap::new())
            .await
            .unwrap();

        let event: newt_server::store::InboundEvent =
            serde_json::from_value(serde_json::json!({ "id": "e1", "text": "hi" })).unwrap();
        opened
            .store
            .accept_event(
                "assistant",
                "s",
                &event,
                newt_server::store::LiveDetail::default(),
            )
            .await
            .unwrap();
        let status = opened.store.session_status("assistant", "s").await.unwrap();
        assert_eq!(status.unwrap().pending_events, 1);
    }

    #[tokio::test]
    async fn a_database_naming_a_mod_that_offers_no_store_is_refused() {
        let config = config("database = { mod = \"in-memry\" }\n");
        let mut slots = install_mods(vec![installer(InMemory)], BTreeMap::new()).unwrap();

        let message = format!(
            "{:#}",
            open_store(&config, &mut slots, HashMap::new())
                .await
                .err()
                .unwrap()
        );

        assert!(message.contains("in-memry"), "{message}");
        assert!(message.contains("offering one: in-memory"), "{message}");
    }

    const ECHO_ROUTE: &str = r#"
database = { mod = "in-memory" }

[routes.local]
protocol = "echo"
model = "small"
base_url = "http://localhost:1"
key_env = "PATH"
max_concurrent = 1

[models.default]
chain = ["local"]
"#;

    #[tokio::test]
    async fn a_route_on_a_mods_protocol_calls_the_provider_it_offers() {
        let config = config(ECHO_ROUTE);
        let slots = install_mods(vec![installer(EchoMod)], BTreeMap::new()).unwrap();
        let routes = Routes::with_providers(&config, &slots.providers).unwrap();

        let request = newt_core::prompt::ModelRequest {
            model: "default",
            prompt: newt_core::prompt::Prompt {
                system: "",
                tools: &[],
                history: &[],
                scratch: &[],
            },
            effort: None,
            max_output_tokens: 16,
            cache_key: "k",
            lane: newt_core::prompt::Lane::Interactive,
        };
        let answer = newt_core::provider::Model::stream(
            &routes,
            &request,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await;

        assert!(
            format!("{:?}", answer.err().unwrap()).contains("small via local"),
            "the provider got the route's model and name"
        );
    }

    #[test]
    fn a_route_on_a_protocol_no_mod_offers_is_refused() {
        let config = config(ECHO_ROUTE);
        let slots = install_mods(vec![installer(InMemory)], BTreeMap::new()).unwrap();

        let message = format!(
            "{:#}",
            Routes::with_providers(&config, &slots.providers)
                .err()
                .unwrap()
        );

        assert!(message.contains("protocol `echo`"), "{message}");
    }

    #[test]
    fn a_mod_built_in_twice_or_with_a_bad_name_is_refused() {
        let twice = error(install_mods(
            vec![installer(Trimmer), installer(Trimmer)],
            BTreeMap::new(),
        ));
        let badly = error(install_mods(vec![installer(Badly)], BTreeMap::new()));

        assert!(twice.contains("built in twice"), "{twice}");
        assert!(badly.contains("`Badly`"), "{badly}");
    }
}
