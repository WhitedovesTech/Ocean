//! When a scheduled task is next due (`Schedule.ts`). A fixed time is a wall
//! time of the system's zone: one a clock change skips moves forward by the
//! gap, one it repeats is taken the first time.

use jiff::{Timestamp, ToSpan, civil, tz::TimeZone};
use serde_json::Value;

const MINUTE_MS: i64 = 60_000;
const MIN_INTERVAL_MS: f64 = 60_000.0;
/// How long past its time a fixed-time run is still sent.
const GRACE_MS: i64 = 10 * MINUTE_MS;
/// The farthest time JavaScript's `Date` holds.
const FARTHEST_MS: f64 = 8.64e15;

/// `H:MM` or `HH:MM`.
fn time_of_day(written: &str) -> Option<(i8, i8)> {
    let (hour, minute) = written.trim().split_once(':')?;
    let digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    if !matches!(hour.len(), 1 | 2) || minute.len() != 2 || !digits(hour) || !digits(minute) {
        return None;
    }
    let (hour, minute) = (hour.parse().ok()?, minute.parse().ok()?);
    (hour < 24 && minute < 60).then_some((hour, minute))
}

/// The name clients are shown. Windows calls its UTC zone `Etc/UTC`, which
/// Node reports as `UTC`.
pub fn zone_name(zone: &TimeZone) -> Option<&str> {
    zone.iana_name().map(|name| match name {
        "Etc/UTC" | "Etc/GMT" => "UTC",
        other => other,
    })
}

/// An instant as Node reads one: without an offset it is local time.
pub fn instant(written: &str, zone: &TimeZone) -> Option<i64> {
    if let Ok(found) = written.parse::<Timestamp>() {
        return Some(found.as_millisecond());
    }
    let local: civil::DateTime = written.parse().ok()?;
    let found = zone.to_ambiguous_timestamp(local).compatible().ok()?;
    Some(found.as_millisecond())
}

fn interval_ms(schedule: &Value) -> f64 {
    schedule["everyMs"]
        .as_f64()
        .unwrap_or(0.0)
        .max(MIN_INTERVAL_MS)
}

/// The days of the week named, Sunday being 0; none for every day.
fn weekdays(schedule: &Value) -> Vec<i64> {
    let mut days: Vec<i64> = schedule["weekdays"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect();
    days.sort_unstable();
    days.dedup();
    days
}

/// The next time after `from` that the schedule is due, in epoch milliseconds.
/// `due` is the slot an interval keeps its cadence from.
pub fn next_run(schedule: &Value, from: i64, due: Option<i64>, zone: &TimeZone) -> Option<i64> {
    match schedule["type"].as_str()? {
        "once" => instant(schedule["runAt"].as_str()?, zone).filter(|at| *at > from),
        "interval" => {
            let every = interval_ms(schedule);
            // Elapsed time, so a clock change moves nothing; slots already
            // passed are skipped.
            let next = match due {
                None => from as f64 + every,
                Some(due) if from < due => due as f64,
                Some(due) => from as f64 + (every - ((from - due) as f64 % every)),
            };
            (next.is_finite() && next.abs() <= FARTHEST_MS).then_some(next as i64)
        }
        "fixed_time" => {
            let (hour, minute) = time_of_day(schedule["timeOfDay"].as_str()?)?;
            let wanted = weekdays(schedule);
            let today = zone
                .to_datetime(Timestamp::from_millisecond(from).ok()?)
                .date();
            let weekday = i64::from(today.weekday().to_sunday_zero_offset());
            (-1..=7_i64).find_map(|offset| {
                if !wanted.is_empty() && !wanted.contains(&((weekday + offset + 7) % 7)) {
                    return None;
                }
                // The day and the time together, so the zone settles once.
                let day = today.checked_add(offset.days()).ok()?;
                let wall = day.at(hour, minute, 0, 0);
                let at = zone.to_ambiguous_timestamp(wall).compatible().ok()?;
                Some(at.as_millisecond()).filter(|at| *at > from)
            })
        }
        _ => None,
    }
}

/// Whether two schedules run at the same times, however they are written.
pub fn same(a: &Value, b: &Value, zone: &TimeZone) -> bool {
    let kind = a["type"].as_str();
    if kind != b["type"].as_str() {
        return false;
    }
    match kind {
        Some("interval") => interval_ms(a) == interval_ms(b),
        Some("webhook") => true,
        Some("once") => {
            let at = |schedule: &Value| instant(schedule["runAt"].as_str()?, zone);
            at(a).is_some() && at(a) == at(b)
        }
        _ => {
            let time = |schedule: &Value| time_of_day(schedule["timeOfDay"].as_str()?);
            let days = |schedule: &Value| {
                let days = weekdays(schedule);
                if days.len() == 7 { Vec::new() } else { days }
            };
            time(a).is_some() && time(a) == time(b) && days(a) == days(b)
        }
    }
}

/// Whether a fixed-time run is too late to send.
pub fn missed(schedule: &Value, due: i64, now: i64) -> bool {
    schedule["type"] == "fixed_time" && now.saturating_sub(due) > GRACE_MS
}

/// The fixed-time slot `now` is no more than the grace past. A server back after
/// missing one slot can still be on time for a later one.
pub fn current_slot(schedule: &Value, now: i64, zone: &TimeZone) -> Option<i64> {
    if schedule["type"] != "fixed_time" {
        return None;
    }
    // The search is strictly after its start.
    next_run(schedule, now.saturating_sub(GRACE_MS + 1), None, zone).filter(|slot| *slot <= now)
}
