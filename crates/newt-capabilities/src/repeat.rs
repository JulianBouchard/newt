//! When a repeating timer goes off: at the times of a cron expression in a
//! time zone, or every so many minutes.

use croner::Cron;
use croner::parser::{CronParser, FixedTimeRule, Seconds, Year};
use jiff::{Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

const UTC: &str = "UTC";
/// The longest cron expression taken, in bytes.
const CRON_LIMIT: usize = 200;

/// Exactly one of `cron` and `every_minutes` says how it repeats.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repeat {
    /// Minute, hour, day of month, month and day of week.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// The IANA time zone `cron` is read in, UTC when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Counted from `from`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_minutes: Option<u32>,
    /// The earliest time it goes off.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub from: Option<OffsetDateTime>,
    /// The latest time it goes off.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub until: Option<OffsetDateTime>,
}

impl Repeat {
    /// The first time after `after`; `None` once there is none left. What it
    /// answers depends on nothing else, so setting the same timer again does
    /// not move it.
    ///
    /// # Errors
    ///
    /// What is wrong with the repeat, in words for whoever wrote it.
    pub fn next(&self, after: OffsetDateTime) -> Result<Option<OffsetDateTime>, String> {
        let next = match (&self.cron, self.every_minutes) {
            (Some(cron), None) => self.next_match(cron, after)?,
            (None, Some(minutes)) => Some(self.next_step(minutes, after)?),
            _ => {
                return Err("a repeat needs exactly one of `cron` and `every_minutes`".to_owned());
            }
        };
        Ok(next.filter(|next| self.until.is_none_or(|until| *next <= until)))
    }

    fn next_match(
        &self,
        cron: &str,
        after: OffsetDateTime,
    ) -> Result<Option<OffsetDateTime>, String> {
        let parsed = parse(cron)?;
        let (start, inclusive) = match self.from {
            Some(from) if from > after => (from, true),
            _ => (after, false),
        };
        let start = zoned(start, self.timezone.as_deref().unwrap_or(UTC))?;
        // The one error left after parsing is a search that found nothing.
        Ok(parsed
            .find_next_occurrence(&start, inclusive)
            .ok()
            .and_then(|next| {
                OffsetDateTime::from_unix_timestamp(next.timestamp().as_second()).ok()
            }))
    }

    fn next_step(&self, minutes: u32, after: OffsetDateTime) -> Result<OffsetDateTime, String> {
        if self.timezone.is_some() {
            return Err("`timezone` goes with `cron`, not with `every_minutes`".to_owned());
        }
        if minutes == 0 {
            return Err("`every_minutes` must be at least 1".to_owned());
        }
        let from = self
            .from
            .ok_or("`every_minutes` needs a `from` to count from")?;
        if from > after {
            return Ok(from);
        }
        let step = Duration::minutes(i64::from(minutes));
        let steps = (after - from).whole_seconds() / step.whole_seconds() + 1;
        let ahead = step.whole_seconds().saturating_mul(steps);
        from.checked_add(Duration::seconds(ahead))
            .ok_or_else(|| "`every_minutes` is too long".to_owned())
    }
}

impl std::fmt::Display for Repeat {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(cron) = &self.cron {
            let zone = self.timezone.as_deref().unwrap_or(UTC);
            write!(formatter, "`{cron}` {zone}")?;
        }
        if let Some(minutes) = self.every_minutes {
            write!(formatter, "every {minutes} minutes")?;
        }
        if let Some(until) = self.until.and_then(|until| until.format(&Rfc3339).ok()) {
            write!(formatter, " until {until}")?;
        }
        Ok(())
    }
}

fn parse(cron: &str) -> Result<Cron, String> {
    if cron.len() > CRON_LIMIT {
        return Err(format!("`cron` holds at most {CRON_LIMIT} bytes"));
    }
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .fixed_time_rule(FixedTimeRule::NoWildcard)
        .build()
        .parse(cron)
        .map_err(|error| format!("`{cron}` is not a cron expression like `0 9 * * 1-5`: {error}"))
}

fn zoned(at: OffsetDateTime, zone: &str) -> Result<ZonedDateTime, String> {
    Timestamp::new(at.unix_timestamp(), 0)
        .and_then(|at| at.in_tz(zone))
        .map_err(|_| format!("`{zone}` is not a time zone like Europe/Lisbon"))
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use serde_json::{Value, json};
    use time::macros::datetime;

    use super::*;

    fn repeat(body: Value) -> Repeat {
        serde_json::from_value(body).unwrap()
    }

    /// The next three times after `after`.
    fn three(repeat: &Repeat, after: OffsetDateTime) -> Vec<OffsetDateTime> {
        std::iter::successors(repeat.next(after).unwrap(), |last| {
            repeat.next(*last).unwrap()
        })
        .take(3)
        .collect()
    }

    #[test]
    fn cron_keeps_its_wall_clock_time_when_the_clocks_change() {
        let nine = repeat(json!({ "cron": "0 9 * * *", "timezone": "Europe/Lisbon" }));
        assert_eq!(
            three(&nine, datetime!(2027-03-26 12:00 UTC)),
            [
                datetime!(2027-03-27 09:00 UTC),
                datetime!(2027-03-28 08:00 UTC),
                datetime!(2027-03-29 08:00 UTC),
            ]
        );
    }

    #[test]
    fn a_time_the_clocks_skip_or_repeat_goes_off_once() {
        let skipped = repeat(json!({ "cron": "30 1 * * *", "timezone": "Europe/Lisbon" }));
        assert_eq!(
            three(&skipped, datetime!(2027-03-27 12:00 UTC))[..2],
            [
                datetime!(2027-03-28 01:00 UTC),
                datetime!(2027-03-29 00:30 UTC),
            ]
        );
        assert_eq!(
            three(&skipped, datetime!(2027-10-30 12:00 UTC))[..2],
            [
                datetime!(2027-10-31 00:30 UTC),
                datetime!(2027-11-01 01:30 UTC),
            ]
        );
    }

    #[test]
    fn weekdays_only_and_utc_without_a_time_zone() {
        let weekdays = repeat(json!({ "cron": "0 9 * * 1-5" }));
        assert_eq!(
            three(&weekdays, datetime!(2026-12-24 09:00 UTC)),
            [
                datetime!(2026-12-25 09:00 UTC),
                datetime!(2026-12-28 09:00 UTC),
                datetime!(2026-12-29 09:00 UTC),
            ]
        );
    }

    #[test]
    fn every_so_many_minutes_keeps_its_rhythm_whenever_it_is_asked() {
        let fortnight = repeat(json!({ "every_minutes": 20160, "from": "2027-01-04T09:00:00Z" }));
        for (after, next) in [
            (
                datetime!(2026-12-25 00:00 UTC),
                datetime!(2027-01-04 09:00 UTC),
            ),
            (
                datetime!(2027-01-04 09:00 UTC),
                datetime!(2027-01-18 09:00 UTC),
            ),
            (
                datetime!(2027-02-02 10:11:12 UTC),
                datetime!(2027-02-15 09:00 UTC),
            ),
        ] {
            assert_eq!(fortnight.next(after).unwrap(), Some(next), "{after}");
        }
    }

    #[test]
    fn from_and_until_are_the_first_and_last_time_it_may_go_off() {
        let hourly = repeat(json!({
            "cron": "0 * * * *",
            "from": "2027-01-04T09:00:00Z",
            "until": "2027-01-04T10:00:00Z",
        }));
        assert_eq!(
            three(&hourly, datetime!(2026-12-25 14:00 UTC)),
            [
                datetime!(2027-01-04 09:00 UTC),
                datetime!(2027-01-04 10:00 UTC),
            ]
        );
    }

    #[test]
    fn a_date_that_never_comes_is_never() {
        let never = repeat(json!({ "cron": "0 0 30 2 *" }));
        assert_eq!(never.next(datetime!(2026-12-25 14:00 UTC)).unwrap(), None);
    }

    #[test]
    fn what_is_wrong_with_a_repeat_is_said() {
        for (body, why) in [
            (json!({}), "exactly one"),
            (
                json!({ "cron": "0 9 * * *", "every_minutes": 5 }),
                "exactly one",
            ),
            (json!({ "cron": "0 9 * *" }), "not a cron expression"),
            (json!({ "cron": "* * * * * *" }), "not a cron expression"),
            (json!({ "cron": "61 9 * * *" }), "not a cron expression"),
            (json!({ "cron": "0 9 * * *".repeat(50) }), "at most"),
            (
                json!({ "cron": "0 9 * * *", "timezone": "Lisbon" }),
                "not a time zone",
            ),
            (json!({ "every_minutes": 5 }), "needs a `from`"),
            (
                json!({ "every_minutes": 0, "from": "2027-01-04T09:00:00Z" }),
                "at least 1",
            ),
            (
                json!({ "every_minutes": 5, "from": "2027-01-04T09:00:00Z", "timezone": "UTC" }),
                "goes with `cron`",
            ),
        ] {
            let refusal = repeat(body)
                .next(datetime!(2026-12-25 14:00 UTC))
                .unwrap_err();
            assert!(refusal.contains(why), "{refusal}");
        }
    }
}
