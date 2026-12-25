//! `set_timer` and `cancel_timer`: the agent wakes its own session later.

use futures_util::future::BoxFuture;
use newt_core::capability::Capability;
use newt_core::message::ToolCall;
use newt_core::prompt::ToolSpec;
use newt_core::tools::{Retention, ToolDef, ToolOutput};
use serde::Deserialize;
use serde_json::json;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

pub const SET_TIMER: &str = "set_timer";
pub const CANCEL_TIMER: &str = "cancel_timer";

const NOTE_LIMIT: usize = 1000;

/// A timer the agent set for itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTimer {
    pub id: String,
    pub due_at: OffsetDateTime,
    pub note: String,
}

/// Where one session's timers are kept. Errors are written for the agent.
pub trait TimerStore: Send + Sync {
    /// The timers the agent set that have not gone off, soonest first.
    ///
    /// # Errors
    ///
    /// Why they could not be read.
    fn list(&self) -> BoxFuture<'_, Result<Vec<AgentTimer>, String>>;

    /// # Errors
    ///
    /// Why the timer could not be set.
    fn set(&self, timer: AgentTimer) -> BoxFuture<'_, Result<(), String>>;

    /// Cancels a timer; false when there is none with this id.
    ///
    /// # Errors
    ///
    /// Why it could not be cancelled.
    fn cancel(&self, id: String) -> BoxFuture<'_, Result<bool, String>>;
}

/// The timer tools over one session. Every turn opens with the time and the
/// timers still set, so the agent needs no tool to list them.
pub struct Timers<S> {
    store: S,
    turn: String,
}

impl<S> std::fmt::Debug for Timers<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Timers")
    }
}

impl<S: TimerStore> Timers<S> {
    /// `turn` is the running turn's id.
    pub const fn new(store: S, turn: String) -> Self {
        Self { store, turn }
    }

    async fn set(&self, call: &ToolCall) -> ToolOutput {
        let timer = match crate::parse::<SetTimer>(call)
            .and_then(|args| args.timer(short_id(&self.turn, &call.id), OffsetDateTime::now_utc()))
        {
            Ok(timer) => timer,
            Err(message) => return ToolOutput::error(message),
        };
        let done = format!("Timer {} set for {}.", timer.id, told(timer.due_at));
        match self.store.set(timer).await {
            Ok(()) => ToolOutput {
                summary: Some(done.clone()),
                ..ToolOutput::ok(done)
            },
            Err(message) => ToolOutput::error(message),
        }
    }

    async fn cancel(&self, call: &ToolCall) -> ToolOutput {
        let id = match crate::parse::<CancelTimer>(call) {
            Ok(CancelTimer { id }) => id,
            Err(message) => return ToolOutput::error(message),
        };
        match self.store.cancel(id.clone()).await {
            Ok(true) => {
                let done = format!("Timer {id} cancelled.");
                ToolOutput {
                    summary: Some(done.clone()),
                    ..ToolOutput::ok(done)
                }
            }
            Ok(false) => ToolOutput::error(format!("No timer {id}; it may have gone off already.")),
            Err(message) => ToolOutput::error(message),
        }
    }

    async fn open(&self) -> String {
        let now = format!("It is {}.", told(OffsetDateTime::now_utc()));
        match self.store.list().await {
            Ok(timers) if timers.is_empty() => now,
            Ok(timers) => {
                let listed: Vec<String> = timers
                    .iter()
                    .map(|timer| {
                        format!("- {} at {}: {}", timer.id, told(timer.due_at), timer.note)
                    })
                    .collect();
                format!("{now} Timers you have set:\n{}", listed.join("\n"))
            }
            Err(message) => format!("{now} {message}"),
        }
    }
}

impl<S: TimerStore> Capability for Timers<S> {
    fn tools(&self) -> Vec<ToolDef> {
        let durable = |name: &str, description: String, input_schema| {
            ToolDef::new(
                ToolSpec {
                    name: name.to_owned(),
                    description,
                    input_schema,
                },
                Retention::Durable,
            )
        };
        vec![
            durable(
                SET_TIMER,
                format!(
                    "Wake yourself in this conversation later, for something you said you would do or check. When the timer goes off you get your note back as a new event, once. Give exactly one of `at` and `in_minutes`. Write the note for someone who has forgotten today: what to check, why, and what would make it pointless, at most {NOTE_LIMIT} characters. For something that repeats, set the next timer when this one goes off."
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "note": { "type": "string" },
                        "at": { "type": "string", "description": "Date and time with the UTC offset that place has on that day, such as 2027-01-04T09:00:00+01:00." },
                        "in_minutes": { "type": "integer", "minimum": 1 },
                    },
                    "required": ["note"],
                }),
            ),
            durable(
                CANCEL_TIMER,
                "Cancel a timer you set, once what it was for is done or no longer matters."
                    .to_owned(),
                json!({
                    "type": "object",
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"],
                }),
            ),
        ]
    }

    fn opening(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move { Some(self.open().await) })
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match call.name.as_str() {
                CANCEL_TIMER => self.cancel(call).await,
                _ => self.set(call).await,
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetTimer {
    note: String,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    in_minutes: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelTimer {
    id: String,
}

impl SetTimer {
    fn timer(self, id: String, now: OffsetDateTime) -> Result<AgentTimer, String> {
        if self.note.trim().is_empty() {
            return Err("A timer needs a note: what to do when it goes off.".to_owned());
        }
        if self.note.chars().count() > NOTE_LIMIT {
            return Err(format!("A note holds at most {NOTE_LIMIT} characters."));
        }
        let due_at = match (&self.at, self.in_minutes) {
            (Some(at), None) => OffsetDateTime::parse(at, &Rfc3339).map_err(|_| {
                format!("`{at}` is not a date and time like 2027-01-04T09:00:00+01:00.")
            })?,
            (None, Some(minutes)) => now
                .checked_add(Duration::minutes(i64::from(minutes)))
                .ok_or_else(|| format!("{minutes} minutes from now is too far ahead."))?,
            _ => return Err("Give exactly one of `at` and `in_minutes`.".to_owned()),
        };
        if due_at <= now {
            return Err(format!(
                "{} is in the past; it is {} now.",
                told(due_at),
                told(now)
            ));
        }
        Ok(AgentTimer {
            id,
            due_at,
            note: self.note,
        })
    }
}

/// An id the agent can repeat, the same each time the same call runs, so a
/// call that runs again after a crash sets one timer. Call ids alone repeat
/// from turn to turn with some providers.
fn short_id(turn: &str, call: &str) -> String {
    let bytes = turn.bytes().chain(call.bytes());
    let hash = bytes.fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!("{hash:08x}")
}

fn told(at: OffsetDateTime) -> String {
    let minute = at.replace_nanosecond(0).unwrap_or(at);
    let written = minute
        .format(&Rfc3339)
        .unwrap_or_else(|_| minute.to_string());
    format!("{} {written}", at.weekday())
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::sync::Mutex;

    use serde_json::Value;
    use time::macros::datetime;

    use super::*;

    #[derive(Default)]
    struct Kept(Mutex<Vec<AgentTimer>>);

    impl TimerStore for Kept {
        fn list(&self) -> BoxFuture<'_, Result<Vec<AgentTimer>, String>> {
            Box::pin(std::future::ready(Ok(self.0.lock().unwrap().clone())))
        }

        fn set(&self, timer: AgentTimer) -> BoxFuture<'_, Result<(), String>> {
            let mut kept = self.0.lock().unwrap();
            kept.retain(|held| held.id != timer.id);
            kept.push(timer);
            Box::pin(std::future::ready(Ok(())))
        }

        fn cancel(&self, id: String) -> BoxFuture<'_, Result<bool, String>> {
            let mut kept = self.0.lock().unwrap();
            let before = kept.len();
            kept.retain(|held| held.id != id);
            Box::pin(std::future::ready(Ok(kept.len() < before)))
        }
    }

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: "call_1".to_owned(),
            name: name.to_owned(),
            arguments,
        }
    }

    fn timer(arguments: Value) -> Result<AgentTimer, String> {
        let now = datetime!(2026-12-25 14:00 UTC);
        serde_json::from_value::<SetTimer>(arguments)
            .unwrap()
            .timer("a".to_owned(), now)
    }

    #[test]
    fn a_timer_is_due_at_a_date_or_after_some_minutes() {
        let dated = timer(json!({ "note": "n", "at": "2027-01-04T09:00:00+01:00" })).unwrap();
        assert_eq!(dated.due_at, datetime!(2027-01-04 08:00 UTC));
        assert!(timer(json!({ "note": "n", "in_minutes": u32::MAX })).is_err());
        let relative = timer(json!({ "note": "n", "in_minutes": 90 })).unwrap();
        assert_eq!(relative.due_at, datetime!(2026-12-25 15:30 UTC));
    }

    #[test]
    fn a_timer_without_one_clear_time_ahead_or_a_note_is_refused() {
        for (arguments, why) in [
            (json!({ "note": "n" }), "exactly one"),
            (
                json!({ "note": "n", "at": "2027-01-04T09:00:00Z", "in_minutes": 5 }),
                "exactly one",
            ),
            (
                json!({ "note": "n", "at": "2027-01-04T09:00:00" }),
                "is not a date",
            ),
            (
                json!({ "note": "n", "at": "2026-12-25T14:30:00+01:00" }),
                "in the past; it is Friday 2026-12-25T14:00:00Z",
            ),
            (json!({ "note": " ", "in_minutes": 5 }), "needs a note"),
            (
                json!({ "note": "n".repeat(NOTE_LIMIT + 1), "in_minutes": 5 }),
                "at most",
            ),
        ] {
            let refusal = timer(arguments).unwrap_err();
            assert!(refusal.contains(why), "{refusal}");
        }
    }

    #[tokio::test]
    async fn the_same_call_run_twice_sets_one_timer_and_the_next_turn_opens_with_it() {
        let timers = Timers::new(Kept::default(), "t1".to_owned());
        let set = call(
            SET_TIMER,
            json!({ "note": "Ask how the interview went", "at": "2199-01-04T09:00:00Z" }),
        );
        let output = timers.call(&set).await;
        assert!(!output.is_error, "{}", output.content);
        timers.call(&set).await;

        let opening = timers.opening().await.unwrap();
        let id = short_id("t1", "call_1");
        assert_eq!(opening.lines().count(), 2, "{opening}");
        assert!(
            opening.ends_with(&format!(
                "- {id} at Friday 2199-01-04T09:00:00Z: Ask how the interview went"
            )),
            "{opening}"
        );

        let cancel = call(CANCEL_TIMER, json!({ "id": id }));
        assert!(!timers.call(&cancel).await.is_error);
        assert!(timers.call(&cancel).await.is_error);
        assert_eq!(timers.opening().await.unwrap().lines().count(), 1);
    }

    #[test]
    fn a_call_id_used_again_in_another_turn_is_another_timer() {
        assert_ne!(short_id("t1", "call_0"), short_id("t2", "call_0"));
    }
}
