//! How the commands that talk to a running newt reach it.

use std::time::Duration;

use anyhow::Context;
use newt_providers::sse::SseParser;
use newt_server::client::{Client, SessionRef};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::Instant;

/// A client for the newt at `url`, with the agent's token from the
/// environment variable `token_env`, or for the defaults of both.
pub(crate) fn connect(url: Option<&str>, token_env: Option<&str>) -> anyhow::Result<Client> {
    let token_env = token_env.unwrap_or("NEWT_TOKEN");
    let token = std::env::var(token_env)
        .with_context(|| format!("environment variable {token_env} is not set"))?;
    Ok(Client::new(url.unwrap_or("http://127.0.0.1:7878"), token))
}

/// How long newt may be gone, as during a restart, before a feed gives up.
const GONE_LIMIT: Duration = Duration::from_secs(30);
const RECONNECT_EVERY: Duration = Duration::from_secs(1);

/// A session's live feed, read frame by frame. A dropped connection is made
/// again and goes on after the last frame read.
pub(crate) struct LiveFeed {
    client: Client,
    session: SessionRef,
    connection: Connection,
    /// The number of the last frame read.
    pub(crate) seen: i64,
}

enum Connection {
    Open(reqwest::Response, SseParser),
    Lost { since: Instant, retry_at: Instant },
}

impl Connection {
    fn open(response: reqwest::Response) -> Self {
        Self::Open(response, SseParser::default())
    }
}

impl LiveFeed {
    /// The frames past the one numbered `after`.
    pub(crate) async fn open(
        client: &Client,
        session: &SessionRef,
        after: i64,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            connection: Connection::open(client.live(session, after).await?),
            client: client.clone(),
            session: session.clone(),
            seen: after,
        })
    }

    pub(crate) const fn is_lost(&self) -> bool {
        matches!(self.connection, Connection::Lost { .. })
    }

    /// Waits for the next frames; none when the connection was lost or made
    /// again. Safe to drop while it waits.
    pub(crate) async fn next<Frame: DeserializeOwned>(&mut self) -> anyhow::Result<Vec<Frame>> {
        let (response, parser) = match &mut self.connection {
            Connection::Open(response, parser) => (response, parser),
            Connection::Lost { since, retry_at } => {
                tokio::time::sleep_until(*retry_at).await;
                match self.client.live(&self.session, self.seen).await {
                    Ok(response) => self.connection = Connection::open(response),
                    Err(error) if since.elapsed() > GONE_LIMIT => {
                        return Err(error.context("newt ended the live feed and is not back"));
                    }
                    Err(_) => *retry_at = Instant::now() + RECONNECT_EVERY,
                }
                return Ok(Vec::new());
            }
        };
        let Ok(Some(chunk)) = response.chunk().await else {
            let since = Instant::now();
            self.connection = Connection::Lost {
                since,
                retry_at: since,
            };
            return Ok(Vec::new());
        };
        let mut frames = Vec::new();
        for event in parser.feed(&chunk)? {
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

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn a_feed_goes_on_after_the_last_frame_when_its_connection_drops() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(&format!("http://{}", listener.local_addr().unwrap()), "t");
        let newt = tokio::spawn(async move {
            let mut asked = Vec::new();
            for word in ["one", "two"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                asked.push(request.lines().next().unwrap().to_owned());
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {{\"word\":\"{word}\"}}\n\n"
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
            asked
        });

        let session = "assistant/ana".parse().unwrap();
        let mut feed = LiveFeed::open(&client, &session, 4).await.unwrap();
        let mut words: Vec<Value> = Vec::new();
        while words.len() < 2 {
            words.extend(feed.next::<Value>().await.unwrap());
        }
        assert_eq!(words[0]["word"], "one");
        assert_eq!(words[1]["word"], "two");
        let asked = newt.await.unwrap();
        assert!(asked[0].contains("cursor=4"), "{asked:?}");
        assert!(asked[1].contains("cursor=5"), "{asked:?}");
    }
}
