//! A client for the session API of a running newt, for the tools that try an
//! agent: [`replay`](crate::replay), `newt eval` and `newt chat`.

use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use newt_core::message::{Message, Part, Role};
use reqwest::{RequestBuilder, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

const POLL: Duration = Duration::from_millis(300);
const TURN_TIMEOUT: Duration = Duration::from_mins(5);

/// Tries to delete a session whose turn is being cancelled, [`POLL`] apart.
const DISCARD_TRIES: usize = 30;

/// A session on a newt server: `{agent}/{key}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRef {
    pub agent: String,
    pub key: String,
}

impl std::fmt::Display for SessionRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}/{}", self.agent, self.key)
    }
}

impl std::str::FromStr for SessionRef {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text.split_once('/') {
            Some((agent, key)) if !agent.is_empty() && !key.is_empty() && !key.contains('/') => {
                Ok(Self {
                    agent: agent.to_owned(),
                    key: key.to_owned(),
                })
            }
            _ => Err(format!("`{text}` is not agent/key")),
        }
    }
}

/// One turn of a session's history: the events it read and what it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub id: String,
    pub events: Vec<String>,
    pub did: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Status {
    pub lease_owner: Option<String>,
    pub pending_events: i64,
    pub history_entries: i64,
    pub live_seq: i64,
}

impl Status {
    /// No events wait and no turn runs, so everything done so far is in
    /// history.
    pub fn is_idle(&self) -> bool {
        self.pending_events == 0 && self.lease_owner.is_none()
    }
}

#[derive(Debug, Deserialize)]
struct Entry {
    turn: String,
    entry: Message,
}

#[derive(Debug, Deserialize)]
struct History {
    entries: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
struct Agent {
    dry_run: bool,
}

/// Splits history into turns, in order. A user message's text is an event;
/// an assistant's text and tool calls are what the turn did.
fn turns(entries: Vec<Entry>) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    for Entry { turn, entry } in entries {
        if turns.last().is_none_or(|last| last.id != turn) {
            turns.push(Turn {
                id: turn,
                events: Vec::new(),
                did: Vec::new(),
            });
        }
        let Some(current) = turns.last_mut() else {
            continue;
        };
        for part in entry.parts {
            match (&entry.role, part) {
                (Role::User, Part::Text { text }) => current.events.push(text),
                (Role::Assistant, Part::Text { text }) => current.did.push(text),
                (Role::Assistant, Part::ToolCall(call)) => {
                    current
                        .did
                        .push(format!("{}({})", call.name, call.arguments));
                }
                _ => {}
            }
        }
    }
    turns
}

fn is_conflict(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<reqwest::Error>()
        .is_some_and(|error| error.status() == Some(StatusCode::CONFLICT))
}

/// A running newt, and the token of the agents whose sessions are used.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    token: String,
}

impl Client {
    pub fn new(base_url: &str, token: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url: base_url.trim_end_matches('/').to_owned(),
            token: token.into(),
        }
    }

    fn url(&self, session: &SessionRef, path: &str) -> String {
        format!(
            "{}/v1/agents/{}/sessions/{}{path}",
            self.base_url, session.agent, session.key
        )
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, url: String) -> anyhow::Result<Option<T>> {
        let response = self.http.get(&url).bearer_auth(&self.token).send().await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response.error_for_status().with_context(|| url.clone())?;
        Ok(Some(response.json().await?))
    }

    async fn send(&self, request: RequestBuilder) -> anyhow::Result<()> {
        let response = request.bearer_auth(&self.token).send().await?;
        if let Err(error) = response.error_for_status_ref() {
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(error).context(body));
        }
        Ok(())
    }

    /// Whether the agent is on a dry run.
    pub async fn is_dry_run(&self, agent: &str) -> anyhow::Result<bool> {
        let found: Option<Agent> = self
            .get(format!("{}/v1/agents/{agent}", self.base_url))
            .await?;
        let found =
            found.context("this newt does not know dry runs; it needs newt 2.9 or later")?;
        Ok(found.dry_run)
    }

    /// The session's turns, oldest first; none when it does not exist.
    pub async fn turns(&self, session: &SessionRef) -> anyhow::Result<Vec<Turn>> {
        let history: Option<History> = self.get(self.url(session, "/history")).await?;
        Ok(history.map_or_else(Vec::new, |history| turns(history.entries)))
    }

    pub async fn status(&self, session: &SessionRef) -> anyhow::Result<Option<Status>> {
        self.get(self.url(session, "")).await
    }

    /// Copies `from` through its turn `through`, or all of it, into a new
    /// session.
    pub async fn fork(
        &self,
        from: &SessionRef,
        into: &SessionRef,
        through: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut body = json!({ "into": into.key, "agent": into.agent });
        if let Some(turn) = through {
            body["through_turn"] = turn.into();
        }
        self.send(self.http.post(self.url(from, "/fork")).json(&body))
            .await
            .with_context(|| format!("copying {from}"))
    }

    pub async fn send_event(
        &self,
        session: &SessionRef,
        id: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        self.post_event(
            session,
            &json!({ "id": id, "text": text, "policy": "queue" }),
        )
        .await
    }

    /// Sends the person's approval of the calls the live feed asked about
    /// (`approval_needed`).
    pub async fn approve(
        &self,
        session: &SessionRef,
        id: &str,
        approvals: &[String],
    ) -> anyhow::Result<()> {
        let event = json!({
            "id": id,
            "text": "Approved.",
            "policy": "queue",
            "meta": { "newt/approved": approvals },
        });
        self.post_event(session, &event).await
    }

    async fn post_event(&self, session: &SessionRef, event: &Value) -> anyhow::Result<()> {
        self.send(self.http.post(self.url(session, "/events")).json(event))
            .await
            .with_context(|| format!("sending an event to {session}"))
    }

    async fn delete(&self, session: &SessionRef) -> anyhow::Result<()> {
        self.send(self.http.delete(self.url(session, "")))
            .await
            .with_context(|| format!("deleting {session}"))
    }

    /// Deletes a session even while a turn runs, by cancelling the turn.
    pub async fn discard(&self, session: &SessionRef) -> anyhow::Result<()> {
        for _ in 0..DISCARD_TRIES {
            match self.delete(session).await {
                Err(error) if is_conflict(&error) => {
                    let cancelled = self
                        .send(self.http.post(self.url(session, "/cancel")))
                        .await;
                    if let Err(error) = cancelled
                        && !is_conflict(&error)
                    {
                        return Err(error.context(format!("cancelling the turn of {session}")));
                    }
                    tokio::time::sleep(POLL).await;
                }
                done => return done,
            }
        }
        self.delete(session).await
    }

    /// Waits until the session has no pending events and no turn running.
    pub async fn wait_until_idle(&self, session: &SessionRef) -> anyhow::Result<Status> {
        let started = Instant::now();
        loop {
            tokio::time::sleep(POLL).await;
            if let Some(status) = self.status(session).await?
                && status.is_idle()
            {
                return Ok(status);
            }
            if started.elapsed() > TURN_TIMEOUT {
                bail!(
                    "the turn of {session} did not finish within {} s",
                    TURN_TIMEOUT.as_secs()
                );
            }
        }
    }

    /// The live feed's frames past the one numbered `after`, to read as they
    /// arrive.
    pub async fn live(
        &self,
        session: &SessionRef,
        after: i64,
    ) -> anyhow::Result<reqwest::Response> {
        let url = self.url(session, &format!("/live?cursor={after}"));
        let request = self.http.get(&url).bearer_auth(&self.token);
        Ok(request.send().await?.error_for_status()?)
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use super::{Entry, Turn, turns};
    use serde_json::json;

    #[test]
    fn history_splits_into_turns_of_events_and_what_was_done() {
        let entries: Vec<Entry> = serde_json::from_value(json!([
            { "turn": "t1", "entry": { "role": "user", "parts": [{ "type": "text", "text": "add milk" }] } },
            { "turn": "t1", "entry": { "role": "assistant", "parts": [
                { "type": "tool_call", "id": "c1", "name": "send_message", "arguments": { "text": "Added." } }
            ] } },
            { "turn": "t1", "entry": { "role": "user", "parts": [
                { "type": "tool_result", "call_id": "c1", "content": "sent", "is_error": false }
            ] } },
            { "turn": "t2", "entry": { "role": "user", "parts": [{ "type": "text", "text": "thanks" }] } },
            { "turn": "t2", "entry": { "role": "assistant", "parts": [{ "type": "text", "text": "Any time." }] } }
        ]))
        .unwrap();
        assert_eq!(
            turns(entries),
            [
                Turn {
                    id: "t1".into(),
                    events: vec!["add milk".into()],
                    did: vec![r#"send_message({"text":"Added."})"#.into()],
                },
                Turn {
                    id: "t2".into(),
                    events: vec!["thanks".into()],
                    did: vec!["Any time.".into()],
                },
            ]
        );
    }
}
