mod types;

pub use types::{
    Agent, Database, Events, Listen, ModelChain, Protocol, RetentionDays, Route, RouteProtocol,
    Runner, Tracing,
};

use anyhow::{Context, bail};
use newt_server::runner::cache_keys::Buckets;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub server: Listen,
    pub database: Database,
    #[serde(default)]
    pub events: Events,
    #[serde(default)]
    pub runner: Runner,
    #[serde(default)]
    pub retention: RetentionDays,
    #[serde(default)]
    pub routes: BTreeMap<String, Route>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelChain>,
    #[serde(default)]
    pub agents: BTreeMap<String, Agent>,
    #[serde(default)]
    pub tracing: Option<Tracing>,
    /// Each built-in mod's settings, by mod name: `[mods.<name>]`.
    #[serde(default)]
    pub mods: BTreeMap<String, toml::Table>,
    /// What stands in for environment variables that are not set, by name.
    #[serde(skip)]
    pub(crate) fallback_secrets: BTreeMap<String, String>,
}

impl ServerConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        Self::parse(&raw).with_context(|| format!("invalid config {}", path.display()))
    }

    pub(crate) fn parse(raw: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(raw)?;
        config.check_routes()?;
        config.check_model_chains()?;
        config.check_agents()?;
        config.database.check()?;
        if config.runner.cache_key_buckets == Buckets::Fixed(0) {
            bail!("runner cache_key_buckets must be at least 1");
        }
        if config.runner.max_sessions == 0 {
            bail!("runner max_sessions must be at least 1");
        }
        if config
            .runner
            .give_up_after
            .is_some_and(|attempts| attempts < 1)
        {
            bail!("runner give_up_after must be at least 1");
        }
        if config.runner.max_waiting() == 0 {
            bail!("runner max_waiting must be at least 1");
        }
        if config.runner.reserved_interactive() >= config.runner.max_sessions
            && config.runner.max_sessions > 1
        {
            bail!("runner reserved_interactive must be less than max_sessions");
        }
        if let Some(tracing) = &config.tracing
            && !is_http_url(&tracing.endpoint)
        {
            bail!("tracing endpoint must start with http:// or https://");
        }
        Ok(config)
    }

    /// The value of an environment variable the config names, or what stands
    /// in for it.
    pub(crate) fn secret(&self, variable: &str) -> anyhow::Result<String> {
        std::env::var(variable)
            .ok()
            .or_else(|| self.fallback_secrets.get(variable).cloned())
            .with_context(|| format!("environment variable {variable} is not set"))
    }

    /// The `name=value` pairs in environment variable `variable`.
    pub(crate) fn headers(&self, variable: &str) -> anyhow::Result<Vec<(String, String)>> {
        parse_headers(&self.secret(variable)?)
            .map_err(|error| anyhow::anyhow!("{variable}: {error}"))
    }

    pub fn missing_secrets(&self) -> Vec<&str> {
        let route_keys = self.routes.values().flat_map(|route| {
            std::iter::once(route.key_env.as_str()).chain(route.headers_env.as_deref())
        });
        let agent_tokens = self.agents.values().map(|agent| agent.token_env.as_str());
        let tracing_headers = self
            .tracing
            .iter()
            .filter_map(|tracing| tracing.headers_env.as_deref());
        route_keys
            .chain(agent_tokens)
            .chain(tracing_headers)
            .filter(|name| {
                std::env::var_os(name).is_none() && !self.fallback_secrets.contains_key(*name)
            })
            .collect()
    }

    fn check_routes(&self) -> anyhow::Result<()> {
        for (name, route) in &self.routes {
            if !is_http_url(&route.base_url) {
                bail!("route `{name}` base_url must start with http:// or https://");
            }
            if route.max_concurrent == 0 {
                bail!("route `{name}` max_concurrent must be at least 1");
            }
            if !route.replay_reasoning
                && route.protocol != RouteProtocol::Builtin(Protocol::OpenaiResponses)
            {
                bail!("route `{name}` replay_reasoning applies only to openai-responses routes");
            }
            if let RouteProtocol::Mod(module) = &route.protocol
                && route.api_key_header.is_some()
            {
                bail!(
                    "route `{name}` api_key_header applies only to built-in protocols; mod `{module}` decides how it sends the key"
                );
            }
        }
        Ok(())
    }

    fn check_agents(&self) -> anyhow::Result<()> {
        for (name, agent) in &self.agents {
            if agent.max_pending_events == 0 {
                bail!("agent `{name}` max_pending_events must be at least 1");
            }
            if let Some(budget) = agent.max_dollars_per_day {
                if !budget.is_finite() || budget <= 0.0 {
                    bail!("agent `{name}` max_dollars_per_day must be more than 0");
                }
                if let Some((model, _)) =
                    self.models.iter().find(|(_, model)| model.price.is_none())
                {
                    bail!(
                        "agent `{name}` has max_dollars_per_day, so every model needs a price, and `{model}` has none; add price = {{ input = ..., cached = ..., output = ... }} to [models.{model}], in dollars per million tokens"
                    );
                }
            }
            if let Err(error) = newt_mcp::mcp::McpServer::check_url(&agent.mcp) {
                bail!("agent `{name}`: mcp {error}");
            }
        }
        Ok(())
    }

    fn check_model_chains(&self) -> anyhow::Result<()> {
        for (model, chain) in &self.models {
            if chain.chain.is_empty() {
                bail!("model `{model}` has an empty chain");
            }
            if let Some(price) = chain.price
                && [price.input, price.cached, price.output]
                    .iter()
                    .any(|price| !price.is_finite() || *price < 0.0)
            {
                bail!("model `{model}` price must be numbers of 0 or more");
            }
            if let Some(missing) = chain
                .chain
                .iter()
                .find(|route| !self.routes.contains_key(*route))
            {
                bail!("model `{model}` names unknown route `{missing}`");
            }
        }
        Ok(())
    }
}

/// Headers written `name=value,name=value`, as in an environment variable.
pub fn parse_headers(raw: &str) -> Result<Vec<(String, String)>, String> {
    raw.split(',')
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            pair.split_once('=')
                .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
                .filter(|(name, _)| !name.is_empty())
                .ok_or_else(|| "headers must look like name=value,name=value".to_owned())
        })
        .collect()
}

fn is_http_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

#[cfg(test)]
mod props;

#[cfg(test)]
mod regressions;

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use super::*;

    const EXAMPLE: &str = include_str!("../../../../server.example.toml");

    #[test]
    fn malformed_headers_are_rejected() {
        assert!(parse_headers("Authorization").is_err());
        assert_eq!(parse_headers("").unwrap(), Vec::new());
        assert_eq!(
            parse_headers(" a = 1 ,b=2").unwrap(),
            vec![
                ("a".to_owned(), "1".to_owned()),
                ("b".to_owned(), "2".to_owned())
            ]
        );
    }

    #[test]
    fn the_example_config_parses() {
        let config = ServerConfig::parse(EXAMPLE).unwrap();
        assert_eq!(config.models["default"].chain, vec!["openai", "anthropic"]);
        assert_eq!(
            config.routes["anthropic"].protocol,
            RouteProtocol::Builtin(Protocol::AnthropicMessages)
        );
        assert!(config.agents.contains_key("assistant"));
    }

    #[test]
    fn a_chain_naming_an_unknown_route_is_rejected() {
        let raw = r#"
            server = { listen = "127.0.0.1:0" }
            database = { url_env = "X" }
            [models.default]
            chain = ["missing"]
        "#;
        let error = ServerConfig::parse(raw).unwrap_err().to_string();
        assert!(error.contains("unknown route `missing`"), "{error}");
    }

    #[test]
    fn a_route_with_zero_concurrency_is_rejected() {
        let raw = r#"
            server = { listen = "127.0.0.1:0" }
            database = { url_env = "X" }
            [routes.local]
            protocol = "openai-responses"
            model = "m"
            base_url = "http://localhost:3456"
            key_env = "K"
            max_concurrent = 0
        "#;
        let error = ServerConfig::parse(raw).unwrap_err().to_string();
        assert!(error.contains("max_concurrent"), "{error}");
    }

    #[test]
    fn give_up_after_is_optional_and_must_be_at_least_one() {
        let base = r#"
            server = { listen = "127.0.0.1:0" }
            database = { url_env = "X" }
        "#;
        assert_eq!(
            ServerConfig::parse(base).unwrap().runner.give_up_after,
            None
        );
        let three = format!("{base}\nrunner = {{ give_up_after = 3 }}");
        assert_eq!(
            ServerConfig::parse(&three).unwrap().runner.give_up_after,
            Some(3)
        );
        let zero = format!("{base}\nrunner = {{ give_up_after = 0 }}");
        let error = ServerConfig::parse(&zero).unwrap_err().to_string();
        assert!(error.contains("give_up_after"), "{error}");
    }

    #[test]
    fn a_route_on_a_mods_protocol_refuses_api_key_header() {
        let raw = r#"
            server = { listen = "127.0.0.1:0" }
            database = { url_env = "X" }
            [routes.local]
            protocol = "my-provider"
            model = "m"
            base_url = "http://localhost:3456"
            key_env = "K"
            api_key_header = "api-key"
            max_concurrent = 1
        "#;
        let error = ServerConfig::parse(raw).unwrap_err().to_string();
        assert!(error.contains("api_key_header"), "{error}");
    }

    #[test]
    fn replay_reasoning_off_is_rejected_outside_openai_responses() {
        let raw = r#"
            server = { listen = "127.0.0.1:0" }
            database = { url_env = "X" }
            [routes.local]
            protocol = "anthropic-messages"
            model = "m"
            base_url = "http://localhost:3456"
            key_env = "K"
            max_concurrent = 1
            replay_reasoning = false
        "#;
        let error = ServerConfig::parse(raw).unwrap_err().to_string();
        assert!(error.contains("replay_reasoning"), "{error}");
    }

    #[test]
    fn missing_secrets_lists_unset_route_keys_route_headers_and_agent_tokens() {
        let raw = r#"
            server = { listen = "127.0.0.1:0" }
            database = { url_env = "X" }
            [routes.local]
            protocol = "openai-responses"
            model = "m"
            base_url = "http://localhost:3456"
            key_env = "NEWT_TEST_SURELY_UNSET_ROUTE_KEY"
            headers_env = "NEWT_TEST_SURELY_UNSET_ROUTE_HEADERS"
            max_concurrent = 1
            [agents.demo]
            mcp = "http://localhost:4000/mcp"
            token_env = "NEWT_TEST_SURELY_UNSET_AGENT_TOKEN"
        "#;
        let config = ServerConfig::parse(raw).unwrap();
        assert_eq!(
            config.missing_secrets(),
            vec![
                "NEWT_TEST_SURELY_UNSET_ROUTE_KEY",
                "NEWT_TEST_SURELY_UNSET_ROUTE_HEADERS",
                "NEWT_TEST_SURELY_UNSET_AGENT_TOKEN"
            ]
        );
    }

    #[test]
    fn an_agent_is_a_home_mcp_server_reached_over_http_or_stdio() {
        let with = |agent: &str| {
            ServerConfig::parse(&format!(
                r#"
                server = {{ listen = "127.0.0.1:0" }}
                database = {{ url_env = "X" }}
                [agents.demo]
                token_env = "T"
                {agent}
                "#
            ))
            .map(|_| ())
            .map_err(|error| format!("{error:#}"))
        };
        assert_eq!(with(r#"mcp = "http://localhost:4000/mcp""#), Ok(()));
        assert_eq!(with(r#"mcp = "stdio:node ./agent/server.js""#), Ok(()));
        assert!(
            with(r#"mcp = "localhost:4000/mcp""#)
                .unwrap_err()
                .contains("must start with https://, http:// or stdio:")
        );
        assert!(with("").is_err(), "an agent needs its home server");
        assert!(
            with("mcp = \"http://localhost:4000/mcp\"\nmodel = \"default\"").is_err(),
            "the home names the model, not server.toml"
        );
    }

    #[test]
    fn max_pending_events_defaults_to_100_and_must_be_positive() {
        let agent = |extra: &str| {
            let raw = format!(
                "server = {{ listen = \"127.0.0.1:0\" }}\ndatabase = {{ url_env = \"X\" }}\n\
                 [routes.r]\nprotocol = \"openai-chat\"\nmodel = \"m\"\nbase_url = \"http://localhost:1\"\nkey_env = \"K\"\nmax_concurrent = 1\n\
                 [models.default]\nchain = [\"r\"]\n\
                 [agents.demo]\nmcp = \"http://localhost:4000/mcp\"\ntoken_env = \"T\"\n{extra}"
            );
            ServerConfig::parse(&raw)
        };
        assert_eq!(agent("").unwrap().agents["demo"].max_pending_events, 100);
        assert_eq!(
            agent("max_pending_events = 7").unwrap().agents["demo"].max_pending_events,
            7
        );
        let error = agent("max_pending_events = 0").unwrap_err().to_string();
        assert!(
            error.contains("max_pending_events must be at least 1"),
            "{error}"
        );
    }

    #[test]
    fn reserved_interactive_is_a_quarter_of_the_slots_and_less_than_all_of_them() {
        let runner = |max_sessions: usize, reserved: Option<usize>| Runner {
            max_sessions,
            reserved_interactive: reserved,
            ..Runner::default()
        };
        assert_eq!(runner(64, None).reserved_interactive(), 16);
        assert_eq!(runner(8, None).reserved_interactive(), 2);
        assert_eq!(runner(2, None).reserved_interactive(), 1);
        assert_eq!(runner(1, None).reserved_interactive(), 0);
        assert_eq!(runner(8, Some(5)).reserved_interactive(), 5);

        let raw = |extra: &str| {
            format!(
                "server = {{ listen = \"127.0.0.1:0\" }}\ndatabase = {{ url_env = \"X\" }}\n[runner]\nmax_sessions = 4\n{extra}"
            )
        };
        assert!(ServerConfig::parse(&raw("reserved_interactive = 3")).is_ok());
        let error = ServerConfig::parse(&raw("reserved_interactive = 4"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("reserved_interactive must be less than max_sessions"),
            "{error}"
        );
    }

    #[test]
    fn max_waiting_is_four_per_slot_unless_set_and_never_zero() {
        let runner = |max_sessions: usize, waiting: Option<usize>| Runner {
            max_sessions,
            max_waiting: waiting,
            ..Runner::default()
        };
        assert_eq!(runner(64, None).max_waiting(), 256);
        assert_eq!(runner(2, Some(5)).max_waiting(), 5);
        let raw = "server = { listen = \"127.0.0.1:0\" }\ndatabase = { url_env = \"X\" }\n[runner]\nmax_waiting = 0\n";
        let error = ServerConfig::parse(raw).unwrap_err().to_string();
        assert!(error.contains("max_waiting must be at least 1"), "{error}");
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let raw = r#"
            server = { listen = "127.0.0.1:0", port = 1 }
            database = { url_env = "X" }
        "#;
        assert!(ServerConfig::parse(raw).is_err());
    }
}
