#![expect(clippy::expect_used, reason = "tests fail loudly on setup errors")]

use super::ServerConfig;

#[test]
fn a_database_pool_of_zero_connections_is_refused_with_the_key_named() {
    let raw = r#"
        server = { listen = "127.0.0.1:0" }
        database = { url_env = "X", max_connections = 0 }
    "#;

    let error = ServerConfig::parse(raw)
        .expect_err("a pool of zero connections cannot serve anything")
        .to_string();

    assert!(error.contains("max_connections"), "{error}");
}

#[test]
fn a_budget_needs_a_price_for_every_model() {
    let parse = |price: &str, budget: &str| {
        ServerConfig::parse(&format!(
            r#"
            server = {{ listen = "127.0.0.1:0" }}
            database = {{ url_env = "X" }}
            [routes.r]
            protocol = "openai-responses"
            model = "m"
            base_url = "https://example.test/v1"
            key_env = "K"
            max_concurrent = 2
            [models.default]
            chain = ["r"]
            {price}
            [agents.demo]
            mcp = "http://localhost:4000/mcp"
            token_env = "T"
            {budget}
            "#
        ))
        .map_err(|error| error.to_string())
    };
    let price = "price = { input = 2, cached = 0.2, output = 10 }";
    let budget = "max_dollars_per_day = 1";
    for (price, budget) in [("", ""), (price, ""), (price, budget)] {
        parse(price, budget).expect("a valid config");
    }
    for (price, budget, named) in [
        ("", budget, "[models.default]"),
        (price, "max_dollars_per_day = 0", "max_dollars_per_day"),
        (price, "max_dollars_per_day = nan", "max_dollars_per_day"),
        (
            "price = { input = -1, cached = 0, output = 0 }",
            "",
            "price",
        ),
        ("price = { input = 1, output = 1 }", "", "cached"),
    ] {
        let error = parse(price, budget).expect_err("an invalid config");
        assert!(error.contains(named), "{error}");
    }
}
