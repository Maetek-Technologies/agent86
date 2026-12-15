//! When scheduled work fires, beyond Python: the schedule forms and their
//! arithmetic, pure ([docs/scheduling.md](../../docs/scheduling.md), decisions 3
//! and 5).
//!
//! Three forms, and no cron parser (the codebase keeps its dependencies lean, and
//! a new form never changes stored jobs):
//!
//! - [`Schedule::At`]: one instant, given in RFC 3339 with an offset.
//! - [`Schedule::Every`]: an interval in whole seconds, counted from the job's
//!   creation, so every fire lies on one grid however late a tick runs.
//! - [`Schedule::DailyAt`]: a wall-clock `HH:MM` in a time zone (the system's
//!   when none is named, else an IANA name, `UTC`, or a fixed offset such as
//!   `+05:30`), optionally only on some weekdays.
//!
//! A `daily_at` time that a DST change skips or repeats is resolved as jiff's
//! `Disambiguation::Compatible` (RFC 5545's rule, and Temporal's default): a
//! skipped time is moved forward by the gap's length (02:30 on a day whose 02:00
//! to 03:00 is skipped fires at 03:30), and a repeated time fires once, at its
//! first occurrence.
//!
//! The arithmetic is shared by the binary's job store and, later, by session
//! timers, so nothing here reads a clock, a file, or the configuration: every
//! function is given `now`, and the system time zone is read only by
//! [`Zone::resolve`] when a schedule names none.

use jiff::civil::{Time, Weekday};
use jiff::tz::{Offset, TimeZone};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::fmt;

/// The longest `every` interval: a year, which also keeps every grid sum far from
/// overflow.
pub const MAX_EVERY_S: u64 = 366 * 24 * 60 * 60;

/// A problem with a schedule, worded for the model or the user who wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleError(pub String);

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScheduleError {}

fn error(text: impl Into<String>) -> ScheduleError {
    ScheduleError(text.into())
}

/// When a job fires, as stored in `schedule.json` (`{"kind": "daily_at", ...}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    /// Once, at this instant.
    At {
        #[serde(with = "timestamp_text")]
        at: Timestamp,
    },
    /// Every `every_s` seconds, the first one interval after the job's creation.
    Every { every_s: u64 },
    /// At `time` each day (or each of `days`) in `tz`.
    DailyAt {
        #[serde(with = "time_text")]
        time: Time,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tz: Option<Zone>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        days: Option<Vec<Day>>,
    },
}

/// What a due check decided ([`Schedule::due`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Due {
    /// The next fire is still ahead.
    NotYet,
    /// Fire now, once; `next` is the fire after this one (`None` for a one-shot).
    Fire { next: Option<Timestamp> },
    /// A one-shot missed by more than the grace window: never fire it.
    Missed,
}

impl Schedule {
    /// Whether the job fires once and is done.
    pub fn is_one_shot(&self) -> bool {
        matches!(self, Self::At { .. })
    }

    /// Check what parsing cannot: an interval within `min_every_s` (the tick, since
    /// nothing fires between ticks) and [`MAX_EVERY_S`], a time zone that exists,
    /// and a non-empty, repeat-free list of days.
    pub fn validate(&self, min_every_s: u64) -> Result<(), ScheduleError> {
        match self {
            Self::At { .. } => Ok(()),
            Self::Every { every_s } => {
                if *every_s < min_every_s.max(1) {
                    Err(error(format!(
                        "every_s must be at least {} (how often scheduled jobs are checked)",
                        min_every_s.max(1)
                    )))
                } else if *every_s > MAX_EVERY_S {
                    Err(error(format!(
                        "every_s must be at most {MAX_EVERY_S} (a year)"
                    )))
                } else {
                    Ok(())
                }
            }
            Self::DailyAt { tz, days, .. } => {
                if let Some(zone) = tz {
                    zone.resolve()?;
                }
                if let Some(days) = days {
                    if days.is_empty() {
                        return Err(error(
                            "days must name at least one day; leave it out for every day",
                        ));
                    }
                    for (n, day) in days.iter().enumerate() {
                        if days[..n].contains(day) {
                            return Err(error(format!("days names {} twice", day.as_str())));
                        }
                    }
                }
                Ok(())
            }
        }
    }

    /// The first fire of a job created at `created`: the instant itself for `at`
    /// (even when already past, so the grace window decides), one interval later
    /// for `every`, and the first matching time strictly after `created` for
    /// `daily_at`.
    pub fn first_fire(&self, created: Timestamp) -> Result<Timestamp, ScheduleError> {
        match self {
            Self::At { at } => Ok(*at),
            Self::Every { every_s } => add_seconds(created, *every_s),
            Self::DailyAt { .. } => self
                .daily_after(created)?
                .ok_or_else(|| error("no time matches this schedule")),
        }
    }

    /// The first fire strictly after both `fire` (the one just due) and `now`, or
    /// `None` for a one-shot. An `every` job stays on `fire`'s grid, so a tick
    /// that comes late, or after a night asleep, skips the missed fires rather
    /// than queuing them (decision 5).
    pub fn advance_after(
        &self,
        fire: Timestamp,
        now: Timestamp,
    ) -> Result<Option<Timestamp>, ScheduleError> {
        let floor = fire.max(now);
        match self {
            Self::At { .. } => Ok(None),
            Self::Every { every_s } => {
                let every = *every_s as i64;
                if every <= 0 {
                    return Err(error("every_s must be positive"));
                }
                let behind = floor.as_second() - fire.as_second();
                let steps = behind / every + 1;
                let next = fire
                    .as_second()
                    .checked_add(steps.checked_mul(every).ok_or_else(out_of_range)?)
                    .ok_or_else(out_of_range)?;
                let next = Timestamp::from_second(next).map_err(|_| out_of_range())?;
                // A fire with a fraction of a second keeps it, so the grid holds.
                let next = Timestamp::new(next.as_second(), fire.subsec_nanosecond())
                    .map_err(|_| out_of_range())?;
                Ok(Some(next))
            }
            Self::DailyAt { .. } => self.daily_after(floor),
        }
    }

    /// The catch-up rule (decision 5), for a job whose next fire is `next_fire`: a
    /// recurring job that is due fires once and advances past `now`; a one-shot
    /// fires if it is late by no more than `grace_s`, and is missed otherwise.
    pub fn due(
        &self,
        next_fire: Timestamp,
        now: Timestamp,
        grace_s: u64,
    ) -> Result<Due, ScheduleError> {
        if next_fire > now {
            return Ok(Due::NotYet);
        }
        if self.is_one_shot() {
            let late = now.as_second() - next_fire.as_second();
            return Ok(if late as u64 <= grace_s {
                Due::Fire { next: None }
            } else {
                Due::Missed
            });
        }
        Ok(Due::Fire {
            next: self.advance_after(next_fire, now)?,
        })
    }

    /// The first `daily_at` occurrence strictly after `after`.
    fn daily_after(&self, after: Timestamp) -> Result<Option<Timestamp>, ScheduleError> {
        let Self::DailyAt { time, tz, days } = self else {
            return Ok(None);
        };
        let zone = match tz {
            Some(zone) => zone.resolve()?,
            None => TimeZone::system(),
        };
        let mut date = after.to_zoned_datetime(zone.clone()).date();
        // The same weekday comes round within a week, and today's time may already
        // have passed, so eight days always reach a match.
        for _ in 0..8 {
            let wanted = days
                .as_ref()
                .is_none_or(|days| days.iter().any(|day| day.weekday() == date.weekday()));
            if wanted {
                let fire = date
                    .to_datetime(*time)
                    .to_zoned_datetime(zone.clone())
                    .map_err(|e| error(format!("no such local time: {e}")))?
                    .timestamp();
                if fire > after {
                    return Ok(Some(fire));
                }
            }
            date = date.tomorrow().map_err(|_| out_of_range())?;
        }
        Ok(None)
    }
}

fn add_seconds(at: Timestamp, seconds: u64) -> Result<Timestamp, ScheduleError> {
    let second = at
        .as_second()
        .checked_add(i64::try_from(seconds).map_err(|_| out_of_range())?)
        .ok_or_else(out_of_range)?;
    Timestamp::new(second, at.subsec_nanosecond()).map_err(|_| out_of_range())
}

fn out_of_range() -> ScheduleError {
    error("the next fire is out of range")
}

/// A day of the week, written `mon` to `sun`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Day {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Day {
    /// Every day, Monday first.
    pub const ALL: [Day; 7] = [
        Day::Mon,
        Day::Tue,
        Day::Wed,
        Day::Thu,
        Day::Fri,
        Day::Sat,
        Day::Sun,
    ];

    /// The day as written in `schedule.json` and tool arguments.
    pub fn as_str(self) -> &'static str {
        match self {
            Day::Mon => "mon",
            Day::Tue => "tue",
            Day::Wed => "wed",
            Day::Thu => "thu",
            Day::Fri => "fri",
            Day::Sat => "sat",
            Day::Sun => "sun",
        }
    }

    /// Parse `mon` to `sun`, without regard to case.
    pub fn parse(text: &str) -> Result<Day, ScheduleError> {
        let lower = text.trim().to_ascii_lowercase();
        Day::ALL
            .into_iter()
            .find(|day| day.as_str() == lower)
            .ok_or_else(|| {
                error(format!(
                    "unknown day {text:?}; use mon, tue, wed, thu, fri, sat, or sun"
                ))
            })
    }

    fn weekday(self) -> Weekday {
        match self {
            Day::Mon => Weekday::Monday,
            Day::Tue => Weekday::Tuesday,
            Day::Wed => Weekday::Wednesday,
            Day::Thu => Weekday::Thursday,
            Day::Fri => Weekday::Friday,
            Day::Sat => Weekday::Saturday,
            Day::Sun => Weekday::Sunday,
        }
    }
}

/// A `daily_at` time zone as written: an IANA name (`Europe/Paris`), `UTC`, or a
/// fixed offset (`+05:30`, `-04:00`). Kept as text, so a stored job names the zone
/// it was given and follows that zone's rules as the system's database changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Zone(pub String);

impl Zone {
    /// The time zone this names, or why it names none.
    pub fn resolve(&self) -> Result<TimeZone, ScheduleError> {
        let name = self.0.trim();
        if name.eq_ignore_ascii_case("utc") || name == "Z" {
            return Ok(TimeZone::UTC);
        }
        if name.starts_with(['+', '-']) {
            return parse_offset(name).map(Offset::to_time_zone);
        }
        TimeZone::get(name).map_err(|_| {
            error(format!(
                "unknown time zone {name:?}; use an IANA name such as Europe/Paris, UTC, or an offset such as +05:30"
            ))
        })
    }
}

fn parse_offset(text: &str) -> Result<Offset, ScheduleError> {
    let bad = || error(format!("bad offset {text:?}; write it as +HH:MM or -HH:MM"));
    let (sign, rest) = text.split_at(1);
    let (hours, minutes) = rest.split_once(':').ok_or_else(bad)?;
    if hours.len() != 2 || minutes.len() != 2 {
        return Err(bad());
    }
    let hours: i32 = hours.parse().map_err(|_| bad())?;
    let minutes: i32 = minutes.parse().map_err(|_| bad())?;
    if hours > 23 || minutes > 59 {
        return Err(bad());
    }
    let seconds = (hours * 60 + minutes) * 60;
    Offset::from_seconds(if sign == "-" { -seconds } else { seconds }).map_err(|_| bad())
}

/// Parse a wall-clock `HH:MM` (24-hour).
pub fn parse_hhmm(text: &str) -> Result<Time, ScheduleError> {
    let bad = || error(format!("bad time {text:?}; write it as HH:MM, 24-hour"));
    let (hours, minutes) = text.trim().split_once(':').ok_or_else(bad)?;
    if hours.is_empty() || hours.len() > 2 || minutes.len() != 2 {
        return Err(bad());
    }
    let hours: i8 = hours.parse().map_err(|_| bad())?;
    let minutes: i8 = minutes.parse().map_err(|_| bad())?;
    Time::new(hours, minutes, 0, 0).map_err(|_| bad())
}

/// Parse an RFC 3339 instant, which must carry an offset (`Z` or `+02:00`), so it
/// never depends on the machine's zone.
pub fn parse_instant(text: &str) -> Result<Timestamp, ScheduleError> {
    text.trim().parse::<Timestamp>().map_err(|_| {
        error(format!(
            "bad time {text:?}; write it as RFC 3339 with an offset, such as 2026-12-15T09:00:00Z"
        ))
    })
}

/// Serde for a [`Timestamp`] as RFC 3339 text that must carry an offset; shared
/// with the job store.
pub mod timestamp_text {
    use jiff::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(at: &Timestamp, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(at)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
        let text = String::deserialize(deserializer)?;
        super::parse_instant(&text).map_err(serde::de::Error::custom)
    }
}

/// Serde for an optional [`Timestamp`], as [`timestamp_text`] writes it.
pub mod optional_timestamp_text {
    use jiff::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        at: &Option<Timestamp>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match at {
            Some(at) => serializer.collect_str(at),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Timestamp>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| super::parse_instant(&text).map_err(serde::de::Error::custom))
            .transpose()
    }
}

mod time_text {
    use jiff::civil::Time;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(time: &Time, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:02}:{:02}", time.hour(), time.minute()))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Time, D::Error> {
        let text = String::deserialize(deserializer)?;
        super::parse_hhmm(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ts(text: &str) -> Timestamp {
        parse_instant(text).unwrap()
    }

    fn daily(time: &str, tz: &str, days: Option<&[Day]>) -> Schedule {
        Schedule::DailyAt {
            time: parse_hhmm(time).unwrap(),
            tz: Some(Zone(tz.to_owned())),
            days: days.map(<[Day]>::to_vec),
        }
    }

    #[test]
    fn the_forms_round_trip_through_their_stored_shape() {
        let cases = [
            (
                Schedule::At {
                    at: ts("2026-12-15T09:00:00Z"),
                },
                json!({"kind": "at", "at": "2026-12-15T09:00:00Z"}),
            ),
            (
                Schedule::Every { every_s: 900 },
                json!({"kind": "every", "every_s": 900}),
            ),
            (
                daily("09:05", "Europe/Paris", Some(&[Day::Mon, Day::Fri])),
                json!({"kind": "daily_at", "time": "09:05", "tz": "Europe/Paris", "days": ["mon", "fri"]}),
            ),
            (
                Schedule::DailyAt {
                    time: parse_hhmm("7:30").unwrap(),
                    tz: None,
                    days: None,
                },
                json!({"kind": "daily_at", "time": "07:30"}),
            ),
        ];
        for (schedule, stored) in cases {
            assert_eq!(serde_json::to_value(&schedule).unwrap(), stored);
            let back: Schedule = serde_json::from_value(stored).unwrap();
            assert_eq!(back, schedule);
        }
    }

    #[test]
    fn an_instant_is_normalized_to_utc_and_needs_an_offset() {
        let schedule: Schedule =
            serde_json::from_value(json!({"kind": "at", "at": "2026-12-15T10:00:00+01:00"}))
                .unwrap();
        assert_eq!(
            serde_json::to_value(&schedule).unwrap()["at"],
            "2026-12-15T09:00:00Z"
        );
        assert!(parse_instant("2026-12-15T09:00:00").is_err());
        assert!(
            serde_json::from_value::<Schedule>(json!({"kind": "at", "at": "tomorrow"})).is_err()
        );
    }

    #[test]
    fn times_days_and_zones_parse_or_say_why_not() {
        assert_eq!(parse_hhmm("00:00").unwrap(), Time::midnight());
        assert_eq!(parse_hhmm(" 23:59 ").unwrap().minute(), 59);
        for bad in ["24:00", "9", "09:5", "09:60", "-1:00", "nine", "123:00"] {
            assert!(parse_hhmm(bad).is_err(), "{bad}");
        }
        assert_eq!(Day::parse("WED").unwrap(), Day::Wed);
        assert!(Day::parse("wednesday").unwrap_err().0.contains("mon, tue"));
        for good in ["UTC", "utc", "Z", "+05:30", "-04:00", "America/New_York"] {
            assert!(Zone(good.to_owned()).resolve().is_ok(), "{good}");
        }
        for bad in ["Mars/Olympus", "+5:30", "+24:00", "-04", "+04:60"] {
            assert!(Zone(bad.to_owned()).resolve().is_err(), "{bad}");
        }
    }

    #[test]
    fn validation_checks_intervals_zones_and_days() {
        assert!(Schedule::Every { every_s: 59 }.validate(60).is_err());
        assert!(Schedule::Every { every_s: 60 }.validate(60).is_ok());
        assert!(Schedule::Every { every_s: 0 }.validate(0).is_err());
        assert!(Schedule::Every {
            every_s: MAX_EVERY_S + 1
        }
        .validate(60)
        .is_err());
        assert!(daily("09:00", "Nowhere/Land", None).validate(60).is_err());
        assert!(daily("09:00", "UTC", Some(&[])).validate(60).is_err());
        let twice = daily("09:00", "UTC", Some(&[Day::Mon, Day::Tue, Day::Mon]))
            .validate(60)
            .unwrap_err();
        assert_eq!(twice.0, "days names mon twice");
        assert!(daily("09:00", "UTC", Some(&[Day::Sun]))
            .validate(60)
            .is_ok());
    }

    #[test]
    fn a_one_shot_fires_at_its_instant_within_the_grace_window() {
        let at = ts("2026-12-15T09:00:00Z");
        let job = Schedule::At { at };
        assert_eq!(job.first_fire(ts("2026-12-14T00:00:00Z")).unwrap(), at);
        assert_eq!(
            job.due(at, ts("2026-12-15T08:59:59Z"), 300).unwrap(),
            Due::NotYet
        );
        assert_eq!(job.due(at, at, 300).unwrap(), Due::Fire { next: None });
        assert_eq!(
            job.due(at, ts("2026-12-15T09:05:00Z"), 300).unwrap(),
            Due::Fire { next: None }
        );
        assert_eq!(
            job.due(at, ts("2026-12-15T09:05:01Z"), 300).unwrap(),
            Due::Missed
        );
        assert_eq!(job.advance_after(at, at).unwrap(), None);
    }

    #[test]
    fn an_interval_stays_on_its_grid_and_catches_up_once() {
        let created = ts("2026-12-14T10:00:00Z");
        let job = Schedule::Every { every_s: 900 };
        let first = job.first_fire(created).unwrap();
        assert_eq!(first, ts("2026-12-14T10:15:00Z"));
        // On time: the next is one interval on.
        assert_eq!(
            job.due(first, ts("2026-12-14T10:15:20Z"), 0).unwrap(),
            Due::Fire {
                next: Some(ts("2026-12-14T10:30:00Z"))
            }
        );
        // Late by hours: one fire, then the first grid point after now.
        assert_eq!(
            job.due(first, ts("2026-12-14T13:07:00Z"), 0).unwrap(),
            Due::Fire {
                next: Some(ts("2026-12-14T13:15:00Z"))
            }
        );
        // Exactly on a later grid point: strictly after now.
        assert_eq!(
            job.advance_after(first, ts("2026-12-14T11:00:00Z"))
                .unwrap(),
            Some(ts("2026-12-14T11:15:00Z"))
        );
        // A fire still ahead of now (a manual run) advances one interval.
        assert_eq!(
            job.advance_after(first, ts("2026-12-14T10:00:00Z"))
                .unwrap(),
            Some(ts("2026-12-14T10:30:00Z"))
        );
    }

    #[test]
    fn a_daily_time_fires_next_today_or_tomorrow_in_its_zone() {
        let job = daily("09:00", "America/New_York", None);
        // 13:00Z is 08:00 in New York (EST, -05:00): today at 09:00 local.
        assert_eq!(
            job.first_fire(ts("2026-12-14T13:00:00Z")).unwrap(),
            ts("2026-12-14T14:00:00Z")
        );
        // Exactly at the time: strictly after, so tomorrow.
        assert_eq!(
            job.first_fire(ts("2026-12-14T14:00:00Z")).unwrap(),
            ts("2026-12-15T14:00:00Z")
        );
        // A late tick catches up once and moves to the next day.
        assert_eq!(
            job.due(ts("2026-12-14T14:00:00Z"), ts("2026-12-16T03:00:00Z"), 0)
                .unwrap(),
            Due::Fire {
                next: Some(ts("2026-12-16T14:00:00Z"))
            }
        );
        let fixed = daily("09:00", "+05:30", None);
        assert_eq!(
            fixed.first_fire(ts("2026-12-14T00:00:00Z")).unwrap(),
            ts("2026-12-14T03:30:00Z")
        );
    }

    #[test]
    fn days_limit_a_daily_time_to_those_weekdays() {
        // 2026-12-18 is a Friday.
        let weekdays = daily(
            "09:00",
            "UTC",
            Some(&[Day::Mon, Day::Tue, Day::Wed, Day::Thu, Day::Fri]),
        );
        let friday_fire = ts("2026-12-18T09:00:00Z");
        assert_eq!(
            weekdays.advance_after(friday_fire, friday_fire).unwrap(),
            Some(ts("2026-12-21T09:00:00Z")),
            "Friday's fire is followed by Monday's"
        );
        let sunday = daily("09:00", "UTC", Some(&[Day::Sun]));
        // From a Sunday after 09:00, a week on.
        assert_eq!(
            sunday.first_fire(ts("2026-12-20T10:00:00Z")).unwrap(),
            ts("2026-12-27T09:00:00Z")
        );
        // From a Sunday before 09:00, the same day.
        assert_eq!(
            sunday.first_fire(ts("2026-12-20T08:00:00Z")).unwrap(),
            ts("2026-12-20T09:00:00Z")
        );
        // The weekday is the zone's, not UTC's: Monday 01:00 in Tokyo is
        // Sunday 16:00 UTC.
        let tokyo = daily("01:00", "Asia/Tokyo", Some(&[Day::Mon]));
        assert_eq!(
            tokyo.first_fire(ts("2026-12-20T00:00:00Z")).unwrap(),
            ts("2026-12-20T16:00:00Z")
        );
    }

    #[test]
    fn a_time_skipped_by_dst_moves_forward_by_the_gap() {
        // New York skips 02:00 to 03:00 on 2026-03-08.
        let job = daily("02:30", "America/New_York", None);
        let before = ts("2026-03-08T05:00:00Z"); // 00:00 EST
        let fire = job.first_fire(before).unwrap();
        // 02:30 does not exist; compatible gives 03:30 EDT, which is 07:30Z.
        assert_eq!(fire, ts("2026-03-08T07:30:00Z"));
        // The next day is back to an ordinary 02:30 EDT.
        assert_eq!(
            job.advance_after(fire, fire).unwrap(),
            Some(ts("2026-03-09T06:30:00Z"))
        );
    }

    #[test]
    fn a_time_repeated_by_dst_fires_once_at_its_first_occurrence() {
        // New York repeats 01:00 to 02:00 on 2026-11-01.
        let job = daily("01:30", "America/New_York", None);
        let fire = job.first_fire(ts("2026-11-01T04:00:00Z")).unwrap(); // 00:00 EDT
                                                                        // The first 01:30 is EDT (-04:00), 05:30Z; the second would be 06:30Z.
        assert_eq!(fire, ts("2026-11-01T05:30:00Z"));
        let next = job.advance_after(fire, ts("2026-11-01T06:31:00Z")).unwrap();
        assert_eq!(
            next,
            Some(ts("2026-11-02T06:30:00Z")),
            "not again at 06:30Z"
        );
        assert_eq!(
            job.advance_after(fire, fire).unwrap(),
            Some(ts("2026-11-02T06:30:00Z")),
            "the second occurrence is not a fire"
        );
    }
}
