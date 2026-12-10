//! Schedule parsing and next-run computation (`cron/jobs.py` "Schedule Parsing", `compute_next_run`,
//! grace windows; `cron/jobs_time.py` per-job `timezone` / `grace_minutes` knobs).

use chrono::{Duration, NaiveDateTime, Timelike};
use chrono_tz::Tz;
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

use crate::clock::{
    Clock, Dt, PyDateTime, Zone, elapsed_seconds, ensure_aware, fromisoformat, isoformat,
    parse_aware,
};
use crate::{CronError, Result};

pub const ONESHOT_GRACE_SECONDS: i64 = 120;
pub const MIN_GRACE_SECONDS: i64 = 120;
pub const MAX_GRACE_SECONDS: i64 = 7200;
pub const MIN_GRACE_MINUTES: i64 = 0;
pub const MAX_GRACE_MINUTES: i64 = 24 * 60;
/// A recurring dispatch within this many seconds of schedule renders "on time".
pub const LATE_DISPATCH_TOLERANCE_SECONDS: f64 = 300.0;

/// `normalize_repeat_value`: `'forever'`-family → None, `'once'`-family → 1, numeric → int,
/// 0/negative → None.
pub fn normalize_repeat_value(repeat: &Value) -> Result<Option<i64>> {
    let n = match repeat {
        Value::Null => return Ok(None),
        Value::String(s) => {
            let lower = s.trim().to_lowercase();
            match lower.as_str() {
                "forever" | "infinite" | "inf" | "none" | "" => return Ok(None),
                "once" | "one" | "1x" => return Ok(Some(1)),
                _ => lower.parse::<i64>().map_err(|_| {
                    CronError::Invalid(format!(
                        "Invalid repeat value {}: use an integer, 'forever', or 'once'.",
                        py_repr_str(s)
                    ))
                })?,
            }
        }
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        other => {
            return Err(CronError::Invalid(format!(
                "Invalid repeat value {other}: use an integer, 'forever', or 'once'."
            )));
        }
    };
    Ok((n > 0).then_some(n))
}

/// Python `repr()` of a str (single quotes unless the text holds one).
pub(crate) fn py_repr_str(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

static DURATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d*)\s*(m|min|mins|minute|minutes|h|hr|hrs|hour|hours|d|day|days)$").unwrap()
});

/// `parse_duration`: "30m" → 30, "2h" → 120, "1d" → 1440, bare "hour" → 60 (minutes).
pub fn parse_duration(s: &str) -> Result<i64> {
    let s = s.trim().to_lowercase();
    let Some(caps) = DURATION_RE.captures(&s) else {
        return Err(CronError::Invalid(format!(
            "Invalid duration: '{s}'. Use format like '30m', '2h', '1d', or a bare unit like 'hour' (defaults to 1)."
        )));
    };
    let value: i64 = if caps[1].is_empty() {
        1
    } else {
        caps[1]
            .parse()
            .map_err(|_| CronError::Invalid(format!("Invalid duration: '{s}'.")))?
    };
    let mult = match &caps[2][..1] {
        "m" => 1,
        "h" => 60,
        _ => 1440,
    };
    Ok(value * mult)
}

fn weekday_dow(tok: &str) -> Option<&'static str> {
    Some(match tok {
        "sunday" | "sun" => "0",
        "monday" | "mon" => "1",
        "tuesday" | "tue" | "tues" => "2",
        "wednesday" | "wed" | "weds" => "3",
        "thursday" | "thu" | "thur" | "thurs" => "4",
        "friday" | "fri" => "5",
        "saturday" | "sat" => "6",
        _ => return None,
    })
}

fn dayspec_dow(tok: &str) -> Option<&'static str> {
    Some(match tok {
        "day" | "daily" | "everyday" => "*",
        "weekday" | "weekdays" => "1-5",
        "weekend" | "weekends" => "0,6",
        _ => return None,
    })
}

static CLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,2})(?::(\d{2}))?(am|pm)?$").unwrap());

/// `_parse_clock_time`: `9am`/`9:30am`/`14:00`/`7`/`noon`/`midnight` → (hour, minute).
pub fn parse_clock_time(text: &str) -> Option<(u32, u32)> {
    let t: String = text.trim().to_lowercase().replace(' ', "");
    match t.as_str() {
        "" => return None,
        "noon" | "midday" => return Some((12, 0)),
        "midnight" => return Some((0, 0)),
        _ => {}
    }
    let caps = CLOCK_RE.captures(&t)?;
    let mut hour: u32 = caps[1].parse().ok()?;
    let minute: u32 = caps.get(2).map_or(Some(0), |m| m.as_str().parse().ok())?;
    if let Some(mer) = caps.get(3) {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12 + if mer.as_str() == "pm" { 12 } else { 0 };
    }
    (hour <= 23 && minute <= 59).then_some((hour, minute))
}

/// `_natural_every_to_cron`: `"monday 9am"`, `"weekday at 9am"`, `"monday, wednesday at 9am"` → cron.
pub fn natural_every_to_cron(rest: &str) -> Option<String> {
    let lowered = rest.to_lowercase().replace(',', " ");
    let tokens: Vec<&str> = lowered.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    let (dow, idx) = match dayspec_dow(tokens[0]) {
        Some(d) => (d.to_owned(), 1),
        None => {
            let mut days: Vec<&str> = Vec::new();
            let mut idx = tokens.len();
            for (i, tok) in tokens.iter().enumerate() {
                if *tok == "and" {
                    continue;
                }
                match weekday_dow(tok) {
                    Some(d) => {
                        if !days.contains(&d) {
                            days.push(d);
                        }
                    }
                    None => {
                        idx = i;
                        break;
                    }
                }
            }
            if days.is_empty() {
                return None;
            }
            (days.join(","), idx)
        }
    };
    let mut time_tokens = &tokens[idx..];
    if time_tokens.first() == Some(&"at") {
        time_tokens = &time_tokens[1..];
    }
    if time_tokens.is_empty() {
        return None;
    }
    let (hour, minute) = parse_clock_time(&time_tokens.join(" "))?;
    Some(format!("{minute} {hour} * * {dow}"))
}

/// Parse a croniter expression with croner. croniter puts optional seconds (and then year) AFTER
/// the five standard fields; croner puts seconds first, so 6/7-field forms are reordered.
/// ponytail: croner's grammar and error text stand in for croniter's; exotic croniter-only syntax
/// (`R` random fields, `H` hashing) is rejected. Upgrade path: a croniter-grammar front end.
pub fn parse_cron(expr: &str) -> std::result::Result<Cron, String> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    let pattern = match parts.len() {
        5 => parts.join(" "),
        6 => format!("{} {}", parts[5], parts[..5].join(" ")),
        7 => format!("{} {} {}", parts[5], parts[..5].join(" "), parts[6]),
        _ => return Err(format!("[{expr}] is not acceptable")),
    };
    CronParser::builder()
        .seconds(Seconds::Optional)
        .year(Year::Optional)
        .sloppy_ranges(true)
        .build()
        .parse(&pattern)
        .map_err(|e| format!("[{expr}] is not acceptable, {e}"))
}

/// Next wall-clock occurrence strictly after `base` (croniter `get_next` on a naive start).
pub fn cron_next_wall(cron: &Cron, base: NaiveDateTime) -> Option<NaiveDateTime> {
    cron.find_next_occurrence(&base, false)
        .ok()
        .map(|t| t.with_nanosecond(0).unwrap_or(t))
}

fn cron_schedule(expr: &str, display: &str, label: &str) -> Result<Map<String, Value>> {
    parse_cron(expr)
        .map_err(|e| CronError::Invalid(format!("Invalid {label} '{display}': {e}")))?;
    Ok(obj(
        json!({"kind": "cron", "expr": expr, "display": display}),
    ))
}

fn interval_schedule(minutes: i64) -> Map<String, Value> {
    obj(json!({"kind": "interval", "minutes": minutes, "display": format!("every {minutes}m")}))
}

pub(crate) fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

static CRON_FIELD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z\d*\-,/]+$").unwrap());
static ISO_DATE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}").unwrap());

/// `parse_schedule`: `{"kind": "once"|"interval"|"cron", ...}`. An offset-less timestamp is the
/// wall clock of `job_zone` when the job pins one, else of the profile zone.
pub fn parse_schedule(
    schedule: &str,
    job_zone: Option<Tz>,
    clock: &Clock,
) -> Result<Map<String, Value>> {
    let schedule = schedule.trim();
    let original = schedule;
    let lower = schedule.to_lowercase();
    let is_every = lower.starts_with("every ");
    let rest = if is_every {
        schedule[6..].trim().to_owned()
    } else {
        lower.clone()
    };
    if let Some(expr) = natural_every_to_cron(&rest) {
        return cron_schedule(&expr, original, "schedule");
    }
    if is_every {
        return Ok(interval_schedule(parse_duration(&rest)?));
    }
    let parts: Vec<&str> = schedule.split_whitespace().collect();
    if parts.len() >= 5 && parts[..5].iter().all(|p| CRON_FIELD_RE.is_match(p)) {
        return cron_schedule(schedule, schedule, "cron expression");
    }
    if schedule.contains('T') || ISO_DATE_RE.is_match(schedule) {
        let dt = match fromisoformat(schedule) {
            Ok(PyDateTime::Aware(a)) => a,
            Ok(PyDateTime::Naive(n)) => {
                let zone = job_zone.map_or_else(|| clock.profile_zone(), Zone::Iana);
                zone.attach(n, 0)
            }
            Err(e) => {
                return Err(CronError::Invalid(format!(
                    "Invalid timestamp '{schedule}': {e}"
                )));
            }
        };
        return Ok(obj(json!({
            "kind": "once",
            "run_at": isoformat(&dt),
            "display": format!("once at {}", dt.format("%Y-%m-%d %H:%M")),
        })));
    }
    if lower.starts_with("in ") {
        let duration = schedule[3..].trim();
        let minutes = parse_duration(duration).map_err(|_| {
            CronError::Invalid(format!(
                "Invalid duration '{duration}' after 'in '. Use e.g. 'in 30m', 'in 2h'."
            ))
        })?;
        let now = clock.now();
        let run_at = crate::clock::seconds_after(&now, (minutes * 60) as f64, clock.profile_zone());
        return Ok(obj(json!({
            "kind": "once",
            "run_at": isoformat(&run_at),
            "display": format!("once in {duration}"),
        })));
    }
    if let Ok(minutes) = parse_duration(schedule) {
        return Ok(interval_schedule(minutes));
    }
    Err(CronError::Invalid(format!(
        "Invalid schedule '{original}'. Use:\n  - Interval: '30m', 'every 30m', 'every 2h' (recurring)\n  - One-shot delay: 'in 30m', 'in 2h' (fires once)\n  - Weekly/daily: 'every monday 9am', 'weekdays at 9am' (recurring)\n  - Cron: '0 9 * * *' (cron expression)\n  - Timestamp: '2026-02-03T14:00:00' (one-shot at time)"
    )))
}

// --- per-job knobs (cron/jobs_time.py) ---

/// `normalize_timezone`: canonical IANA key, `None` for absent/blank.
pub fn normalize_timezone(value: &Value) -> Result<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => {
            let name = s.trim();
            if name.is_empty() {
                return Ok(None);
            }
            Zone::iana(name).map(|tz| Some(tz.name().to_owned())).ok_or_else(|| {
                CronError::Invalid(format!(
                    "Unknown timezone {}. Use an IANA key from `zoneinfo.available_timezones()`, e.g. 'Asia/Hong_Kong'.",
                    py_repr_str(name)
                ))
            })
        }
        other => Err(CronError::Invalid(format!(
            "timezone must be an IANA name such as 'Asia/Hong_Kong', not {}.",
            py_type_name(other)
        ))),
    }
}

pub(crate) fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

pub(crate) fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => py_repr_str(s),
        other => other.to_string(),
    }
}

/// `normalize_grace_minutes`: 0..=1440 whole minutes; `None` = computed window. Bools rejected.
pub fn normalize_grace_minutes(value: &Value) -> Result<Option<i64>> {
    let whole = |v: &Value| {
        CronError::Invalid(format!(
            "grace_minutes must be a whole number of minutes, not {}.",
            py_repr(v)
        ))
    };
    let minutes = match value {
        Value::Null => return Ok(None),
        Value::Bool(_) => return Err(CronError::Invalid(
            "grace_minutes must be a whole number of minutes (0 = never catch up), not a boolean."
                .into(),
        )),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(None);
            }
            if !t
                .trim_start_matches(['+', '-'])
                .bytes()
                .all(|b| b.is_ascii_digit())
                || t.trim_start_matches(['+', '-']).is_empty()
            {
                return Err(whole(value));
            }
            t.parse::<i64>().map_err(|_| whole(value))?
        }
        Value::Number(n) => match n.as_i64() {
            Some(i) => i,
            None => {
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.fract() != 0.0 || !f.is_finite() {
                    return Err(whole(value));
                }
                f as i64
            }
        },
        _ => return Err(whole(value)),
    };
    if !(MIN_GRACE_MINUTES..=MAX_GRACE_MINUTES).contains(&minutes) {
        return Err(CronError::Invalid(format!(
            "grace_minutes must be between {MIN_GRACE_MINUTES} and {MAX_GRACE_MINUTES} (0 = never catch up), got {minutes}."
        )));
    }
    Ok(Some(minutes))
}

/// `zone_for_job` on a bare `timezone` value: never fails (a corrupt value → profile zone).
pub fn zone_for_value(value: Option<&Value>) -> Option<Tz> {
    let name = value?.as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let tz = Zone::iana(name);
    if tz.is_none() {
        tracing::warn!(
            "Job timezone {name:?} is invalid; falling back to the profile setting. Fix or clear it with `hermes cron edit`."
        );
    }
    tz
}

/// The zone a job's schedule is expressed in, `None` to inherit the profile's.
pub fn zone_for_job(job: &Map<String, Value>) -> Option<Tz> {
    zone_for_value(job.get("timezone"))
}

/// `grace_seconds_override`: tolerant read of a stored `grace_minutes`.
pub fn grace_seconds_override(value: Option<&Value>) -> Option<i64> {
    normalize_grace_minutes(value.unwrap_or(&Value::Null))
        .ok()
        .flatten()
        .map(|m| m * 60)
}

/// `prune_inherited_knobs`: a cleared knob is stored by dropping its key (0 grace survives).
pub fn prune_inherited_knobs(record: &mut Map<String, Value>) {
    if record.contains_key("timezone") && !crate::jobs::truthy(record.get("timezone")) {
        record.remove("timezone");
    }
    if matches!(record.get("grace_minutes"), Some(Value::Null)) {
        record.remove("grace_minutes");
    }
}

/// `oneshot_instant`: a naive `run_at` is the pinned zone's wall clock, else the host's.
pub fn oneshot_instant(value: &str, zone: Option<Tz>, clock: &Clock) -> Option<Dt> {
    match fromisoformat(value).ok()? {
        PyDateTime::Naive(n) if zone.is_some() => Some(Zone::Iana(zone?).attach(n, 0)),
        dt => Some(ensure_aware(
            dt,
            zone.map_or_else(|| clock.profile_zone(), Zone::Iana),
        )),
    }
}

/// `_recoverable_oneshot_run_at`: the one-shot `run_at` while still within its grace window.
pub fn recoverable_oneshot_run_at(
    schedule: &Value,
    now: &Dt,
    last_run_at: Option<&str>,
    zone: Option<Tz>,
    clock: &Clock,
) -> Option<String> {
    if schedule.get("kind").and_then(Value::as_str) != Some("once")
        || last_run_at.is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    let run_at = schedule.get("run_at")?.as_str()?;
    let at = oneshot_instant(run_at, zone, clock)?;
    (elapsed_seconds(now, &at) <= ONESHOT_GRACE_SECONDS as f64).then(|| run_at.to_owned())
}

/// `compute_next_run`: next run as an ISO string, `None` when there is none. `job_zone` is the
/// job's pin; recurring kinds anchor on `last_run_at` (else now).
pub fn compute_next_run(
    schedule: &Value,
    last_run_at: Option<&str>,
    job_zone: Option<Tz>,
    clock: &Clock,
) -> Option<String> {
    let now = clock.now();
    let kind = schedule.get("kind")?.as_str()?;
    if kind == "once" {
        return recoverable_oneshot_run_at(schedule, &now, last_run_at, job_zone, clock);
    }
    let profile = clock.profile_zone();
    let base = last_run_at
        .filter(|s| !s.is_empty())
        .and_then(|s| parse_aware(s, profile))
        .unwrap_or(now);
    match kind {
        "interval" => {
            let minutes = schedule.get("minutes").filter(|v| !v.is_null())?.as_f64()?;
            let next = base.to_utc() + Duration::microseconds((minutes * 60e6).round() as i64);
            Some(isoformat(&next.with_timezone(&profile.offset_at(&next))))
        }
        "cron" => {
            let expr = schedule.get("expr")?.as_str().filter(|e| !e.is_empty())?;
            let Ok(cron) = parse_cron(expr) else {
                tracing::warn!("Cannot compute next run for cron schedule {expr:?}");
                return None;
            };
            let zone = job_zone
                .or(clock.configured_zone())
                .map_or(Zone::Fixed(*base.offset()), Zone::Iana);
            next_cron_after(&cron, &base, zone).map(|d| isoformat(&d))
        }
        _ => None,
    }
}

/// The earliest occurrence of `cron` in `zone`'s wall clock strictly after `base`, trying both
/// folds of each candidate (the DST fall-back guard of `compute_next_run`).
pub fn next_cron_after(cron: &Cron, base: &Dt, zone: Zone) -> Option<Dt> {
    let base_wall = zone.convert(base).naive_local();
    let mut next_wall = cron_next_wall(cron, base_wall)?;
    for _ in 0..2 {
        for fold in [0, 1] {
            let candidate = zone.attach(next_wall, fold);
            if candidate.to_utc() > base.to_utc() {
                return Some(candidate);
            }
        }
        next_wall = cron_next_wall(cron, next_wall)?;
    }
    Some(zone.attach(next_wall, 0))
}

/// `_schedule_cadence_seconds`: approximate period, `None` when unknown.
pub fn schedule_cadence_seconds(schedule: &Value, clock: &Clock) -> Option<f64> {
    match schedule.get("kind")?.as_str()? {
        "interval" => {
            let m = schedule.get("minutes")?.as_f64()?;
            (m != 0.0).then_some(m * 60.0)
        }
        "cron" => {
            let cron = parse_cron(schedule.get("expr")?.as_str()?).ok()?;
            let now = clock.now().naive_local();
            let first = cron_next_wall(&cron, now)?;
            let second = cron_next_wall(&cron, first)?;
            let gap = (second - first).num_seconds() as f64;
            (gap > 0.0).then_some(gap)
        }
        _ => None,
    }
}

/// `_compute_grace_seconds`: half the period clamped to [120s, 2h], or the job's
/// `grace_minutes` (floored at 120s).
pub fn compute_grace_seconds(
    schedule: &Value,
    grace_minutes: Option<&Value>,
    clock: &Clock,
) -> i64 {
    if let Some(over) = grace_seconds_override(grace_minutes) {
        return over.max(MIN_GRACE_SECONDS);
    }
    match schedule_cadence_seconds(schedule, clock) {
        Some(p) if p != 0.0 => MIN_GRACE_SECONDS.max(((p as i64) / 2).min(MAX_GRACE_SECONDS)),
        _ => MIN_GRACE_SECONDS,
    }
}

/// `_classify_dispatch_lateness`.
pub fn classify_dispatch_lateness(lateness: f64, grace: i64) -> &'static str {
    if lateness > grace as f64 {
        "catch_up"
    } else if lateness > LATE_DISPATCH_TOLERANCE_SECONDS {
        "late"
    } else {
        "on_time"
    }
}

/// `_cron_next_run_matches_expr`: whether `dt`'s own wall clock is an occurrence of the expr.
/// Anything uncheckable reports a match.
pub fn cron_next_run_matches_expr(schedule: &Value, dt: &Dt) -> bool {
    if schedule.get("kind").and_then(Value::as_str) != Some("cron") {
        return true;
    }
    let Some(expr) = schedule
        .get("expr")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
    else {
        return true;
    };
    let Ok(cron) = parse_cron(expr) else {
        return true;
    };
    let wall = dt.naive_local();
    let wall = wall.with_nanosecond(0).unwrap_or(wall);
    cron.is_time_matching(&wall).unwrap_or(true)
}

pub const STALE_CRON_MATCH: &str = "match";
pub const STALE_CRON_TIMEZONE_MIGRATION: &str = "timezone_migration";
pub const STALE_CRON_EXPR_EDIT: &str = "expr_edit";

/// `_classify_stale_cron_next_run`.
pub fn classify_stale_cron_next_run(schedule: &Value, raw: &Dt, normalized: &Dt) -> &'static str {
    if cron_next_run_matches_expr(schedule, normalized) {
        return STALE_CRON_MATCH;
    }
    if raw.naive_local() != normalized.naive_local() && cron_next_run_matches_expr(schedule, raw) {
        return STALE_CRON_TIMEZONE_MIGRATION;
    }
    STALE_CRON_EXPR_EDIT
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn clock_at(day: u32, hour: u32, minute: u32) -> Clock {
        let t = Utc
            .with_ymd_and_hms(2026, 10, day, hour, minute, 0)
            .unwrap();
        Clock::with_now(Some(chrono_tz::UTC), move || t)
    }

    #[test]
    fn natural_phrases() {
        assert_eq!(
            natural_every_to_cron("monday 9am").as_deref(),
            Some("0 9 * * 1")
        );
        assert_eq!(
            natural_every_to_cron("weekdays at 9:30am").as_deref(),
            Some("30 9 * * 1-5")
        );
        assert_eq!(
            natural_every_to_cron("monday, wednesday and friday at noon").as_deref(),
            Some("0 12 * * 1,3,5")
        );
        assert_eq!(
            natural_every_to_cron("day at 14:00").as_deref(),
            Some("0 14 * * *")
        );
        assert_eq!(natural_every_to_cron("2h"), None);
        assert_eq!(natural_every_to_cron("monday 13pm"), None);
        assert_eq!(parse_clock_time("12am"), Some((0, 0)));
        assert_eq!(parse_clock_time("12pm"), Some((12, 0)));
        assert_eq!(parse_clock_time("7"), Some((7, 0)));
    }

    #[test]
    fn six_field_cron_takes_seconds_last_like_croniter() {
        let c = clock_at(24, 8, 7);
        let s = parse_schedule("0 9 * * * 30", None, &c).unwrap();
        assert_eq!(
            compute_next_run(&Value::Object(s), None, None, &c).as_deref(),
            Some("2026-10-24T09:00:30+00:00")
        );
    }

    #[test]
    fn repeat_values() {
        assert_eq!(normalize_repeat_value(&json!("forever")).unwrap(), None);
        assert_eq!(normalize_repeat_value(&json!("once")).unwrap(), Some(1));
        assert_eq!(normalize_repeat_value(&json!("3")).unwrap(), Some(3));
        assert_eq!(normalize_repeat_value(&json!(0)).unwrap(), None);
        assert_eq!(normalize_repeat_value(&json!(-2)).unwrap(), None);
        let err = normalize_repeat_value(&json!("twice"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Invalid repeat value 'twice': use an integer, 'forever', or 'once'."
        );
    }

    #[test]
    fn grace_minutes_validation() {
        assert_eq!(normalize_grace_minutes(&json!(0)).unwrap(), Some(0));
        assert_eq!(normalize_grace_minutes(&json!("15")).unwrap(), Some(15));
        assert_eq!(normalize_grace_minutes(&json!("")).unwrap(), None);
        assert!(normalize_grace_minutes(&json!(true)).is_err());
        assert!(normalize_grace_minutes(&json!(1.5)).is_err());
        assert!(normalize_grace_minutes(&json!(1441)).is_err());
        assert!(normalize_grace_minutes(&json!("abc")).is_err());
    }

    #[test]
    fn timezone_validation() {
        assert_eq!(
            normalize_timezone(&json!(" Asia/Hong_Kong "))
                .unwrap()
                .as_deref(),
            Some("Asia/Hong_Kong")
        );
        assert_eq!(normalize_timezone(&json!("")).unwrap(), None);
        assert_eq!(
            normalize_timezone(&json!("Mars/Base"))
                .unwrap_err()
                .to_string(),
            "Unknown timezone 'Mars/Base'. Use an IANA key from `zoneinfo.available_timezones()`, e.g. 'Asia/Hong_Kong'."
        );
        assert!(normalize_timezone(&json!(5)).is_err());
    }
}
