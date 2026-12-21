//! A newt mod that tells the model what time it is. Every turn opens with
//! the date and time (models know neither), and a `clock_now` tool reads the
//! clock again during a long turn.
//!
//! ```toml
//! [mods.clock]
//! utc_offset = "+01:00"     # default "+00:00"
//! agents = ["assistant"]    # default: every agent
//! ```
//!
//! It is a capability, the slot for tools and prompt text: newt asks it for
//! one at the start of each turn, and it hands back a [`Clock`] read at that
//! moment.

use anyhow::Context;
use newt::mods::{
    BoxFuture, Capability, CapabilitySource, Mod, Retention, Slots, ToolCall, ToolDef, ToolOutput,
    ToolSpec, TurnScope,
};
use serde::Deserialize;
use time::format_description::FormatItem;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

/// The mod, as `newt build` and [`newt::app::Newt::with`] take it.
pub fn newt_mod() -> ClockMod {
    ClockMod
}

#[derive(Debug)]
pub struct ClockMod;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The offset the time is told in, such as `"-05:00"`.
    utc_offset: Option<String>,
    /// The agents whose turns get the clock; every agent when unset.
    agents: Option<Vec<String>>,
}

const OFFSET: &[FormatItem<'_>] = format_description!("[offset_hour]:[offset_minute]");
const OPENING: &[FormatItem<'_>] = format_description!(
    "It is [weekday], [day padding:none] [month repr:long] [year], [hour]:[minute] (UTC[offset_hour]:[offset_minute])."
);
const PRECISE: &[FormatItem<'_>] = format_description!(
    "[year]-[month]-[day]T[hour]:[minute]:[second][offset_hour]:[offset_minute]"
);

impl Mod for ClockMod {
    const NAME: &'static str = "clock";
    type Config = Settings;

    fn install(self, settings: Settings, slots: &mut Slots) -> anyhow::Result<()> {
        let offset = match &settings.utc_offset {
            Some(text) => UtcOffset::parse(text, OFFSET)
                .with_context(|| format!("utc_offset `{text}` is not like \"+01:00\""))?,
            None => UtcOffset::UTC,
        };
        slots.capability(Clocks {
            offset,
            agents: settings.agents,
        });
        Ok(())
    }
}

/// Hands each turn of the agents it serves a clock.
#[derive(Debug)]
struct Clocks {
    offset: UtcOffset,
    agents: Option<Vec<String>>,
}

impl CapabilitySource for Clocks {
    fn for_turn(&self, turn: TurnScope<'_>) -> Option<Box<dyn Capability>> {
        let serves = self
            .agents
            .as_ref()
            .is_none_or(|agents| agents.iter().any(|agent| agent == turn.agent));
        serves.then(|| {
            Box::new(Clock {
                offset: self.offset,
                started: OffsetDateTime::now_utc().to_offset(self.offset),
            }) as Box<dyn Capability>
        })
    }
}

/// The clock of one turn: the time it started, and the tool that reads it
/// again.
#[derive(Debug)]
pub struct Clock {
    offset: UtcOffset,
    started: OffsetDateTime,
}

impl Capability for Clock {
    fn tools(&self) -> Vec<ToolDef> {
        vec![ToolDef::new(
            ToolSpec {
                name: "clock_now".to_owned(),
                description: "The date and time now, to the second.".to_owned(),
                input_schema: serde_json::json!({ "type": "object", "properties": {} }),
            },
            Retention::Ephemeral,
        )]
    }

    fn opening(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(std::future::ready(self.started.format(OPENING).ok()))
    }

    fn journals(&self) -> bool {
        false
    }

    fn call<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        let now = OffsetDateTime::now_utc().to_offset(self.offset);
        Box::pin(std::future::ready(match now.format(PRECISE) {
            Ok(text) => ToolOutput::ok(text),
            Err(error) => ToolOutput::error(format!("could not read the clock: {error}")),
        }))
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use time::macros::datetime;

    use super::*;

    fn turn(agent: &str) -> TurnScope<'_> {
        TurnScope {
            agent,
            key: "ana",
            turn_id: "t1",
        }
    }

    #[tokio::test]
    async fn a_turn_opens_with_the_date_and_time_at_the_offset() {
        let clock = Clock {
            offset: UtcOffset::from_hms(-5, 0, 0).unwrap(),
            started: datetime!(2026-12-21 09:05 -5),
        };

        assert_eq!(
            clock.opening().await.unwrap(),
            "It is Monday, 21 December 2026, 09:05 (UTC-05:00)."
        );
    }

    #[test]
    fn only_the_agents_named_get_a_clock() {
        let clocks = Clocks {
            offset: UtcOffset::UTC,
            agents: Some(vec!["assistant".to_owned()]),
        };

        assert!(clocks.for_turn(turn("assistant")).is_some());
        assert!(clocks.for_turn(turn("billing")).is_none());
    }

    #[test]
    fn a_bad_offset_is_refused_by_name() {
        let settings = Settings {
            utc_offset: Some("CET".to_owned()),
            agents: None,
        };
        let mut slots = Slots::default();

        let error = ClockMod.install(settings, &mut slots).unwrap_err();

        assert!(error.to_string().contains("`CET`"), "{error}");
    }
}
