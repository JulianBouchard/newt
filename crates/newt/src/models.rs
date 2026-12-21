use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::Context;
use futures_util::future::BoxFuture;
use newt_core::prompt::{Lane, ModelRequest};
use newt_core::provider::{Model, ModelResponse, ProviderError, StreamEvent};
use newt_providers::ProviderClient;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

use crate::config::{Route as RouteConfig, RouteProtocol, ServerConfig, env_headers};
use crate::mods::OpenProvider;

/// A [`Model`] behind a pointer: what each route calls, a protocol newt
/// speaks or a mod's provider.
pub(crate) trait DynModel: Send + Sync {
    fn stream_boxed<'a>(
        &'a self,
        request: &'a ModelRequest<'a>,
        cancel: &'a CancellationToken,
        on_event: &'a mut (dyn FnMut(StreamEvent) + Send),
    ) -> BoxFuture<'a, Result<ModelResponse, ProviderError>>;
}

impl<M: Model> DynModel for M {
    fn stream_boxed<'a>(
        &'a self,
        request: &'a ModelRequest<'a>,
        cancel: &'a CancellationToken,
        on_event: &'a mut (dyn FnMut(StreamEvent) + Send),
    ) -> BoxFuture<'a, Result<ModelResponse, ProviderError>> {
        Box::pin(Model::stream(self, request, cancel, on_event))
    }
}

/// The route a mod's provider is built for, from its `[routes.<name>]`.
#[derive(Clone)]
#[non_exhaustive]
pub struct RouteSettings {
    pub name: String,
    pub model: String,
    pub base_url: String,
    /// The value of the route's `key_env`.
    pub key: String,
    /// The headers from the route's `headers_env`.
    pub headers: Vec<(String, String)>,
}

impl std::fmt::Debug for RouteSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RouteSettings")
            .field("name", &self.name)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct Admission {
    all: Semaphore,
    background: Semaphore,
}

#[derive(Debug)]
pub struct Admitted<'a> {
    _background: Option<SemaphorePermit<'a>>,
    _slot: SemaphorePermit<'a>,
}

impl Admission {
    pub fn new(max_concurrent: u32) -> Self {
        let slots = usize::try_from(max_concurrent.max(1)).unwrap_or(usize::MAX);
        Self {
            all: Semaphore::new(slots),
            background: Semaphore::new(slots.saturating_sub(1).max(1)),
        }
    }

    pub async fn admit(&self, lane: Lane) -> Result<Admitted<'_>, ProviderError> {
        let background = match lane {
            Lane::Interactive => None,
            Lane::Background => Some(
                self.background
                    .acquire()
                    .await
                    .map_err(|_| ProviderError::Protocol("admission closed".to_owned()))?,
            ),
        };
        let slot = self
            .all
            .acquire()
            .await
            .map_err(|_| ProviderError::Protocol("admission closed".to_owned()))?;
        Ok(Admitted {
            _background: background,
            _slot: slot,
        })
    }

    pub fn available(&self) -> usize {
        self.all.available_permits()
    }
}

struct Route {
    client: Box<dyn DynModel>,
    model: String,
    admission: Admission,
}

impl std::fmt::Debug for Route {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Route")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub struct Routes {
    aliases: HashMap<String, Vec<Arc<Route>>>,
}

fn route_headers(
    pairs: Vec<(String, String)>,
    key_header: &str,
    variable: &str,
) -> anyhow::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        let header = HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("{variable}: `{name}` is not a valid header name"))?;
        anyhow::ensure!(
            !header.as_str().eq_ignore_ascii_case(key_header),
            "{variable}: `{name}` is the header that carries the route's key; set it with key_env"
        );
        let mut value = HeaderValue::from_str(&value).with_context(|| {
            format!("{variable}: the value of `{name}` is not a valid header value")
        })?;
        value.set_sensitive(true);
        headers.insert(header, value);
    }
    Ok(headers)
}

impl Routes {
    /// The routes and model chains of `config`, every route on a built-in
    /// protocol.
    pub fn from_config(config: &ServerConfig) -> anyhow::Result<Self> {
        Self::with_providers(config, &BTreeMap::new())
    }

    /// The routes and model chains of `config`, a route whose `protocol`
    /// names a mod on that mod's provider.
    pub(crate) fn with_providers(
        config: &ServerConfig,
        providers: &BTreeMap<&'static str, OpenProvider>,
    ) -> anyhow::Result<Self> {
        let mut routes = HashMap::new();
        for (name, route) in &config.routes {
            let key = std::env::var(&route.key_env)
                .with_context(|| format!("environment variable {} is not set", route.key_env))?;
            let headers = route
                .headers_env
                .as_deref()
                .map(env_headers)
                .transpose()
                .with_context(|| format!("route `{name}` headers_env"))?
                .unwrap_or_default();
            let client: Box<dyn DynModel> = match &route.protocol {
                RouteProtocol::Builtin(protocol) => {
                    Box::new(builtin_client(name, route, *protocol, key, headers)?)
                }
                RouteProtocol::Mod(module) => {
                    let open = providers.get(module.as_str()).with_context(|| {
                        format!(
                            "route `{name}`: protocol `{module}` is neither anthropic-messages, openai-responses nor openai-chat, nor a mod built into this newt that offers a provider"
                        )
                    })?;
                    open(RouteSettings {
                        name: name.clone(),
                        model: route.model.clone(),
                        base_url: route.base_url.clone(),
                        key,
                        headers,
                    })
                    .with_context(|| format!("route `{name}`: mod `{module}`"))?
                }
            };
            routes.insert(
                name.clone(),
                Arc::new(Route {
                    client,
                    model: route.model.clone(),
                    admission: Admission::new(route.max_concurrent),
                }),
            );
        }
        let aliases = config
            .models
            .iter()
            .map(|(alias, chain)| {
                let chain = chain
                    .chain
                    .iter()
                    .filter_map(|name| routes.get(name).cloned())
                    .collect();
                (alias.clone(), chain)
            })
            .collect();
        Ok(Self { aliases })
    }
}

fn builtin_client(
    name: &str,
    route: &RouteConfig,
    protocol: newt_providers::Protocol,
    key: String,
    headers: Vec<(String, String)>,
) -> anyhow::Result<ProviderClient> {
    let mut client = ProviderClient::new(protocol, &route.base_url, key)?;
    let key_header = route
        .api_key_header
        .as_deref()
        .unwrap_or(protocol.key_header());
    if let Some(header) = &route.api_key_header {
        client = client.with_api_key_header(header);
    }
    if let Some(variable) = &route.headers_env {
        client = client.with_headers(
            route_headers(headers, key_header, variable)
                .with_context(|| format!("route `{name}` headers_env"))?,
        );
    }
    if !route.replay_reasoning {
        client = client.without_reasoning_replay();
    }
    Ok(client)
}

const ATTEMPTS_PER_ROUTE: u32 = 2;
const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);

impl Route {
    async fn stream(
        &self,
        request: &ModelRequest<'_>,
        cancel: &CancellationToken,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        let _admitted = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            admitted = self.admission.admit(request.lane) => admitted?,
        };
        let routed = ModelRequest {
            model: &self.model,
            ..*request
        };
        self.client.stream_boxed(&routed, cancel, on_event).await
    }
}

impl Model for Routes {
    async fn stream(
        &self,
        request: &ModelRequest<'_>,
        cancel: &CancellationToken,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        let chain = self
            .aliases
            .get(request.model)
            .filter(|chain| !chain.is_empty())
            .ok_or_else(|| ProviderError::UnknownModel(request.model.to_owned()))?;
        let mut last_error = None;
        for route in chain {
            for attempt in 0..ATTEMPTS_PER_ROUTE {
                if attempt > 0 {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        () = tokio::time::sleep(RETRY_PAUSE * attempt) => {}
                    }
                }
                let mut streamed = false;
                let result = route
                    .stream(request, cancel, &mut |event| {
                        streamed = true;
                        on_event(event);
                    })
                    .await;
                match result {
                    Err(error) if !streamed && error.retryable() => {
                        tracing::warn!(model = %route.model, attempt, %error, "model call failed before streaming, trying again");
                        last_error = Some(error);
                    }
                    other => return other,
                }
            }
        }
        Err(last_error.unwrap_or_else(|| ProviderError::UnknownModel(request.model.to_owned())))
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::http::StatusCode;
    use newt_core::prompt::Prompt;

    use super::*;

    const OPENAI_STREAM: &str =
        include_str!("../../newt-providers/tests/fixtures/openai_tool_use.sse");

    fn headers(raw: &str, key_header: &str) -> anyhow::Result<HeaderMap> {
        route_headers(crate::config::parse_headers(raw).unwrap(), key_header, "H")
    }

    #[test]
    fn route_headers_are_parsed_and_marked_sensitive() {
        let headers = headers("x-gateway-token=tok, x-other = 2", "authorization").unwrap();
        assert_eq!(headers.get("x-gateway-token").unwrap(), "tok");
        assert_eq!(headers.get("x-other").unwrap(), "2");
        assert!(headers.values().all(HeaderValue::is_sensitive));
    }

    #[test]
    fn route_headers_refuse_the_header_that_carries_the_key() {
        let bearer = headers("Authorization=Bearer x", "authorization");
        assert!(bearer.unwrap_err().to_string().contains("key_env"));
        let custom = headers("api-key=x", "api-key");
        assert!(custom.unwrap_err().to_string().contains("key_env"));
        assert!(headers("authorization=x", "api-key").is_ok());
    }

    #[test]
    fn route_headers_reject_malformed_pairs() {
        assert!(crate::config::parse_headers("x-gateway-token").is_err());
        assert!(headers("bad name=x", "authorization").is_err());
    }

    async fn provider(status: StatusCode, body: &'static str) -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/responses",
            axum::routing::post(move || {
                let counted = Arc::clone(&counted);
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    (status, [("content-type", "text/event-stream")], body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, hits)
    }

    fn route(base: &str) -> Arc<Route> {
        Arc::new(Route {
            client: Box::new(
                ProviderClient::new(crate::config::Protocol::OpenaiResponses, base, "key").unwrap(),
            ),
            model: "upstream".to_owned(),
            admission: Admission::new(4),
        })
    }

    async fn call(routes: &Routes) -> Result<ModelResponse, ProviderError> {
        let request = ModelRequest {
            model: "default",
            prompt: Prompt {
                system: "Be brief.",
                tools: &[],
                history: &[],
                scratch: &[],
            },
            effort: None,
            max_output_tokens: 64,
            cache_key: "agent/0",
            lane: Lane::Interactive,
        };
        routes
            .stream(&request, &CancellationToken::new(), &mut |_| {})
            .await
    }

    #[tokio::test]
    async fn an_overloaded_route_is_retried_once_then_the_chain_falls_back() {
        let (overloaded, overloaded_hits) = provider(StatusCode::SERVICE_UNAVAILABLE, "busy").await;
        let (healthy, healthy_hits) = provider(StatusCode::OK, OPENAI_STREAM).await;
        let routes = Routes {
            aliases: HashMap::from([(
                "default".to_owned(),
                vec![route(&overloaded), route(&healthy)],
            )]),
        };

        call(&routes).await.unwrap();

        assert_eq!(overloaded_hits.load(Ordering::SeqCst), 2);
        assert_eq!(healthy_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_request_the_provider_rejects_is_not_retried() {
        let (rejecting, rejecting_hits) = provider(StatusCode::BAD_REQUEST, "bad request").await;
        let (healthy, healthy_hits) = provider(StatusCode::OK, OPENAI_STREAM).await;
        let routes = Routes {
            aliases: HashMap::from([(
                "default".to_owned(),
                vec![route(&rejecting), route(&healthy)],
            )]),
        };

        let error = call(&routes).await.unwrap_err();

        assert!(
            matches!(error, ProviderError::Status { status: 400, .. }),
            "{error:?}"
        );
        assert_eq!(rejecting_hits.load(Ordering::SeqCst), 1);
        assert_eq!(healthy_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn background_turns_never_take_the_last_slot() {
        let admission = Admission::new(2);
        let first = admission.admit(Lane::Background).await.unwrap();
        let second =
            tokio::time::timeout(Duration::from_millis(50), admission.admit(Lane::Background))
                .await;
        assert!(second.is_err(), "a second background call must wait");
        let interactive = tokio::time::timeout(
            Duration::from_millis(50),
            admission.admit(Lane::Interactive),
        )
        .await;
        assert!(
            interactive.is_ok(),
            "an interactive call gets the reserved slot"
        );
        assert_eq!(admission.available(), 0);
        drop(first);
    }
}
