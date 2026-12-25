//! How the commands that talk to a running newt reach it.

use anyhow::Context;
use newt_providers::sse::SseParser;
use newt_server::client::{Client, SessionRef};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// A client for the newt at `url`, with the agent's token from the
/// environment variable `token_env`, or for the defaults of both.
pub(crate) fn connect(url: Option<&str>, token_env: Option<&str>) -> anyhow::Result<Client> {
    let token_env = token_env.unwrap_or("NEWT_TOKEN");
    let token = std::env::var(token_env)
        .with_context(|| format!("environment variable {token_env} is not set"))?;
    Ok(Client::new(url.unwrap_or("http://127.0.0.1:7878"), token))
}

/// A session's live feed, read frame by frame.
pub(crate) struct LiveFeed {
    response: reqwest::Response,
    parser: SseParser,
    /// The number of the last frame read.
    pub(crate) seen: i64,
}

impl LiveFeed {
    /// The frames past the one numbered `after`.
    pub(crate) async fn open(
        client: &Client,
        session: &SessionRef,
        after: i64,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            response: client.live(session, after).await?,
            parser: SseParser::default(),
            seen: after,
        })
    }

    /// Waits for the next frames. Safe to drop while it waits.
    pub(crate) async fn next<Frame: DeserializeOwned>(&mut self) -> anyhow::Result<Vec<Frame>> {
        let chunk = self
            .response
            .chunk()
            .await?
            .context("newt ended the live feed")?;
        let mut frames = Vec::new();
        for event in self.parser.feed(&chunk)? {
            let frame: Value = serde_json::from_str(&event.data)?;
            if frame["type"] == "gap" {
                self.seen = frame["to"].as_i64().unwrap_or(self.seen);
                continue;
            }
            self.seen += 1;
            frames.push(serde_json::from_value(frame)?);
        }
        Ok(frames)
    }
}
