//! A newt mod that posts each dead-lettered turn to a webhook, as JSON:
//! `{"agent", "session", "attempts", "reason"}`. It decides when to give up
//! as `[runner] give_up_after` does, so it takes the failure policy slot.
//!
//! ```toml
//! [mods.dead-letter-webhook]
//! url_env = "DEAD_LETTER_WEBHOOK_URL"
//! give_up_after = 5
//! ```
//!
//! The policy runs on the runner's task and must not wait, so it queues each
//! alert and a task of its own posts them. Alerts still queued when newt
//! stops are posted before it exits.

use anyhow::Context;
use newt::mods::{AfterFailure, FailedTurn, FailurePolicy, GiveUpAfter, Mod, Slots};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// The mod, as `newt build` and [`newt::app::Newt::with`] take it.
pub fn newt_mod() -> DeadLetterWebhook {
    DeadLetterWebhook
}

#[derive(Debug)]
pub struct DeadLetterWebhook;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The variable holding the webhook's URL, which may carry a secret.
    url_env: String,
    /// Failed attempts before a turn is dead-lettered.
    #[serde(default = "newts_give_up_after")]
    give_up_after: i32,
}

fn newts_give_up_after() -> i32 {
    GiveUpAfter::default().attempts
}

/// Alerts waiting to be posted. A full queue drops the new alert with a
/// warning rather than hold up the runner.
const QUEUE: usize = 256;

impl Mod for DeadLetterWebhook {
    const NAME: &'static str = "dead-letter-webhook";
    type Config = Settings;

    fn install(self, settings: Settings, slots: &mut Slots) -> anyhow::Result<()> {
        let url = std::env::var(&settings.url_env)
            .with_context(|| format!("environment variable {} is not set", settings.url_env))?;
        let (alerts, queued) = mpsc::channel(QUEUE);
        let posting = tokio::spawn(post_alerts(reqwest::Client::new(), url, queued));
        slots.failures(Alerting {
            decide: GiveUpAfter {
                attempts: settings.give_up_after,
            },
            alerts,
        })?;
        slots.on_stop(async move {
            posting.await?;
            Ok(())
        });
        Ok(())
    }
}

/// What the webhook receives for one dead-lettered turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub agent: String,
    pub session: String,
    pub attempts: i32,
    pub reason: String,
}

/// Decides as [`GiveUpAfter`] and queues an alert for each turn it gives up
/// on.
#[derive(Debug)]
struct Alerting {
    decide: GiveUpAfter,
    alerts: mpsc::Sender<Alert>,
}

impl FailurePolicy for Alerting {
    fn on_failure(&self, failure: &FailedTurn<'_>) -> AfterFailure {
        let after = self.decide.on_failure(failure);
        if let AfterFailure::DeadLetter { reason } = &after {
            let alert = Alert {
                agent: failure.agent.to_owned(),
                session: failure.session.to_owned(),
                attempts: failure.attempts,
                reason: reason.clone(),
            };
            if self.alerts.try_send(alert).is_err() {
                tracing::warn!(
                    session = failure.session,
                    "dead-letter alert dropped: the webhook queue is full"
                );
            }
        }
        after
    }
}

/// Posts alerts until the policy is dropped, which happens once the runner
/// stops; then the queue drains and the task ends.
async fn post_alerts(client: reqwest::Client, url: String, mut queued: mpsc::Receiver<Alert>) {
    while let Some(alert) = queued.recv().await {
        let posted = client
            .post(&url)
            .json(&alert)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status);
        if let Err(error) = posted {
            tracing::warn!(%error, session = alert.session, "dead-letter alert not posted");
        }
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::extract::State;
    use newt::mods::TurnError;
    use newt::newt_core::provider::ProviderError;

    use super::*;

    fn policy() -> (Alerting, mpsc::Receiver<Alert>) {
        let (alerts, queued) = mpsc::channel(QUEUE);
        let policy = Alerting {
            decide: GiveUpAfter { attempts: 2 },
            alerts,
        };
        (policy, queued)
    }

    #[test]
    fn a_turn_given_up_on_is_alerted_and_one_run_again_is_not() {
        let (policy, mut queued) = policy();
        let error = TurnError::Provider(ProviderError::Protocol("bad gateway".to_owned()));

        let first = policy.on_failure(&FailedTurn::new("assistant", "ana", &error, 1));
        let second = policy.on_failure(&FailedTurn::new("assistant", "ana", &error, 2));

        assert_eq!(first, AfterFailure::Retry);
        assert!(matches!(second, AfterFailure::DeadLetter { .. }));
        let alert = queued.try_recv().unwrap();
        assert_eq!((alert.session.as_str(), alert.attempts), ("ana", 2));
        assert!(alert.reason.contains("bad gateway"), "{}", alert.reason);
        assert!(
            queued.try_recv().is_err(),
            "one alert, for the turn given up on"
        );
    }

    #[tokio::test]
    async fn queued_alerts_are_posted_before_the_task_ends() {
        let received = Arc::new(Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route(
                "/hook",
                axum::routing::post(
                    async |State(received): State<Arc<Mutex<Vec<Alert>>>>,
                           Json(alert): Json<Alert>| {
                        received.lock().unwrap().push(alert);
                    },
                ),
            )
            .with_state(Arc::clone(&received));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (alerts, queued) = mpsc::channel(QUEUE);
        let posting = tokio::spawn(post_alerts(reqwest::Client::new(), url, queued));

        for session in ["ana", "bo"] {
            alerts
                .send(Alert {
                    agent: "assistant".to_owned(),
                    session: session.to_owned(),
                    attempts: 5,
                    reason: "cancelled".to_owned(),
                })
                .await
                .unwrap();
        }
        drop(alerts);
        posting.await.unwrap();

        let sessions: Vec<String> = received
            .lock()
            .unwrap()
            .iter()
            .map(|alert| alert.session.clone())
            .collect();
        assert_eq!(sessions, ["ana", "bo"]);
    }
}
