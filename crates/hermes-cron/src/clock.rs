//! Time handling with Python `datetime` semantics: the profile zone (`hermes_time.now`),
//! `isoformat()` / `fromisoformat()` and the `replace(tzinfo=zone, fold=f)` wall-clock attach the
//! cron path relies on (`cron/jobs.py`, `cron/jobs_time.py`).

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{
    DateTime, Datelike, Duration, FixedOffset, Local, LocalResult, NaiveDate, NaiveDateTime,
    NaiveTime, Offset, TimeZone, Timelike, Utc,
};
use chrono_tz::Tz;

/// An aware instant as Python holds it: the instant plus the UTC offset it renders with.
pub type Dt = DateTime<FixedOffset>;

/// A zone the cron path converts into: an IANA zone (`ZoneInfo`) or a fixed offset (the
/// `datetime.now().astimezone()` server-local fallback, or a parsed `+02:00`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    Iana(Tz),
    Fixed(FixedOffset),
}

impl Zone {
    /// `ZoneInfo(name)`; `None` for an unknown key.
    pub fn iana(name: &str) -> Option<Tz> {
        Tz::from_str(name.trim()).ok()
    }

    /// Offset this zone has at the absolute instant `utc`.
    pub fn offset_at(&self, utc: &DateTime<Utc>) -> FixedOffset {
        match self {
            Zone::Iana(tz) => tz.offset_from_utc_datetime(&utc.naive_utc()).fix(),
            Zone::Fixed(off) => *off,
        }
    }

    /// `dt.astimezone(zone)`.
    pub fn convert(&self, dt: &Dt) -> Dt {
        let utc = dt.to_utc();
        utc.with_timezone(&self.offset_at(&utc))
    }

    /// `naive.replace(tzinfo=zone, fold=fold)` as an aware value: the wall clock is kept and the
    /// offset follows PEP 495 — an ambiguous wall clock takes its first (`fold=0`) or second
    /// (`fold=1`) occurrence; a wall clock in a gap renders with the offset before (`fold=0`) or
    /// after (`fold=1`) the transition, exactly like `zoneinfo`.
    pub fn attach(&self, naive: NaiveDateTime, fold: u8) -> Dt {
        let offset = match self {
            Zone::Fixed(off) => *off,
            Zone::Iana(tz) => match tz.from_local_datetime(&naive) {
                LocalResult::Single(dt) => dt.offset().fix(),
                LocalResult::Ambiguous(a, b) => {
                    if fold == 0 {
                        a.offset().fix()
                    } else {
                        b.offset().fix()
                    }
                }
                LocalResult::None => {
                    // Gap: the offsets a day either side are the pre- and post-transition ones.
                    let probe = if fold == 0 {
                        naive - Duration::days(1)
                    } else {
                        naive + Duration::days(1)
                    };
                    tz.offset_from_utc_datetime(&probe).fix()
                }
            },
        };
        offset
            .from_local_datetime(&naive)
            .single()
            .expect("fixed offsets are never ambiguous")
    }
}

impl fmt::Display for Zone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Zone::Iana(tz) => f.write_str(tz.name()),
            Zone::Fixed(off) => write!(f, "{off}"),
        }
    }
}

type NowFn = dyn Fn() -> DateTime<Utc> + Send + Sync;

/// The profile clock (`hermes_time.now`): the current instant rendered in the configured IANA
/// zone, else in the server's current local offset.
#[derive(Clone)]
pub struct Clock {
    now: Arc<NowFn>,
    zone: Option<Tz>,
}

impl fmt::Debug for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clock").field("zone", &self.zone).finish()
    }
}

impl Clock {
    /// Wall clock of this machine with the configured zone (`None` = server-local).
    pub fn system(zone: Option<Tz>) -> Self {
        Clock {
            now: Arc::new(Utc::now),
            zone,
        }
    }

    /// A clock driven by `now` (tests, replay).
    pub fn with_now(
        zone: Option<Tz>,
        now: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
    ) -> Self {
        Clock {
            now: Arc::new(now),
            zone,
        }
    }

    /// The configured zone (`hermes_time.get_timezone`), `None` when server-local.
    pub fn configured_zone(&self) -> Option<Tz> {
        self.zone
    }

    /// The zone `now()` renders in (`_hermes_now().tzinfo`).
    pub fn profile_zone(&self) -> Zone {
        match self.zone {
            Some(tz) => Zone::Iana(tz),
            None => Zone::Fixed(
                Local
                    .offset_from_utc_datetime(&(self.now)().naive_utc())
                    .fix(),
            ),
        }
    }

    /// `hermes_time.now()`.
    pub fn now(&self) -> Dt {
        let utc = (self.now)();
        utc.with_timezone(&self.profile_zone().offset_at(&utc))
    }

    pub fn now_utc(&self) -> DateTime<Utc> {
        (self.now)()
    }
}

/// `datetime.isoformat()`: microseconds only when non-zero, offset `+HH:MM[:SS]`.
pub fn isoformat(dt: &Dt) -> String {
    let mut out = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    );
    let micros = dt.nanosecond() / 1000 % 1_000_000;
    if micros != 0 {
        out.push_str(&format!(".{micros:06}"));
    }
    push_offset(&mut out, dt.offset().local_minus_utc());
    out
}

fn push_offset(out: &mut String, secs: i32) {
    let sign = if secs < 0 { '-' } else { '+' };
    let abs = secs.unsigned_abs();
    out.push_str(&format!("{sign}{:02}:{:02}", abs / 3600, abs / 60 % 60));
    if !abs.is_multiple_of(60) {
        out.push_str(&format!(":{:02}", abs % 60));
    }
}

/// `strftime('%Y-%m-%d %H:%M')` and friends are plain chrono formats; this is `'%Y-%m-%d_%H-%M-%S'`.
pub fn output_stamp(dt: &Dt) -> String {
    dt.format("%Y-%m-%d_%H-%M-%S").to_string()
}

/// Result of `datetime.fromisoformat`: aware or naive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PyDateTime {
    Aware(Dt),
    Naive(NaiveDateTime),
}

/// `datetime.fromisoformat` (3.11+ grammar): `YYYY-MM-DD` or `YYYYMMDD`, then optionally any
/// single separator and `HH[:MM[:SS[.ffffff]]]` (or the basic `HHMMSS` form), then optionally `Z`
/// or `±HH[:MM[:SS]]`. The error text mirrors Python's.
pub fn fromisoformat(input: &str) -> Result<PyDateTime, String> {
    let invalid = || format!("Invalid isoformat string: {input:?}");
    let s = input;
    let bytes = s.as_bytes();
    let digits = |from: usize, n: usize| -> Option<u32> {
        let part = s.get(from..from + n)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (date, mut pos) = if bytes.len() >= 10 && bytes[4] == b'-' && bytes[7] == b'-' {
        ((digits(0, 4), digits(5, 2), digits(8, 2)), 10)
    } else if bytes.len() >= 8 {
        ((digits(0, 4), digits(4, 2), digits(6, 2)), 8)
    } else {
        return Err(invalid());
    };
    let (Some(y), Some(m), Some(d)) = date else {
        return Err(invalid());
    };
    let date = NaiveDate::from_ymd_opt(y as i32, m, d).ok_or_else(|| match () {
        _ if !(1..=12).contains(&m) => "month must be in 1..12".to_owned(),
        _ => "day is out of range for month".to_owned(),
    })?;
    if pos == s.len() {
        return Ok(PyDateTime::Naive(date.and_time(NaiveTime::MIN)));
    }
    // Any single separator character.
    let sep_len = s[pos..].chars().next().map_or(1, char::len_utf8);
    pos += sep_len;
    let rest = &s[pos..];
    // Split off the offset (Z, +, -).
    let tz_at = rest.find(['Z', 'z', '+', '-']);
    let (time_part, tz_part) = match tz_at {
        Some(i) => (&rest[..i], Some(&rest[i..])),
        None => (rest, None),
    };
    let time = parse_time(time_part).ok_or_else(invalid)?;
    let hour_err = |h: u32| h > 23;
    if hour_err(time.0) {
        return Err("hour must be in 0..23".into());
    }
    if time.1 > 59 {
        return Err("minute must be in 0..59".into());
    }
    if time.2 > 59 {
        return Err("second must be in 0..59".into());
    }
    let naive = date.and_time(
        NaiveTime::from_hms_micro_opt(time.0, time.1, time.2, time.3).ok_or_else(invalid)?,
    );
    let Some(tz) = tz_part else {
        return Ok(PyDateTime::Naive(naive));
    };
    let offset_secs = if tz.eq_ignore_ascii_case("z") {
        0
    } else {
        let sign = if tz.starts_with('-') { -1 } else { 1 };
        let (h, m, sec, _) = parse_time(&tz[1..]).ok_or_else(invalid)?;
        if h > 23 || m > 59 || sec > 59 {
            return Err(invalid());
        }
        sign * (h * 3600 + m * 60 + sec) as i32
    };
    let off = FixedOffset::east_opt(offset_secs).ok_or_else(invalid)?;
    Ok(PyDateTime::Aware(
        off.from_local_datetime(&naive)
            .single()
            .ok_or_else(invalid)?,
    ))
}

/// `HH[:MM[:SS[.f+]]]` or `HH[MM[SS[.f+]]]` → (h, m, s, micros).
fn parse_time(t: &str) -> Option<(u32, u32, u32, u32)> {
    let (main, frac) = match t.find(['.', ',']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    };
    let fields: Vec<&str> = if main.contains(':') {
        main.split(':').collect()
    } else {
        if !main.is_ascii() || main.len() % 2 != 0 || main.is_empty() || main.len() > 6 {
            return None;
        }
        (0..main.len())
            .step_by(2)
            .map(|i| &main[i..i + 2])
            .collect()
    };
    if fields.is_empty() || fields.len() > 3 {
        return None;
    }
    let mut nums = [0u32; 3];
    for (i, f) in fields.iter().enumerate() {
        if f.len() != 2 || !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums[i] = f.parse().ok()?;
    }
    let micros = match frac {
        None => 0,
        Some(f) => {
            if fields.len() != 3 || f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let padded: String = f.chars().chain(std::iter::repeat('0')).take(6).collect();
            padded.parse().ok()?
        }
    };
    Some((nums[0], nums[1], nums[2], micros))
}

/// `_ensure_aware(dt, target)`: an aware value converted into `target`; a legacy naive value is
/// read as the server's *current* local offset (`datetime.now().astimezone().tzinfo`) first.
pub fn ensure_aware(dt: PyDateTime, target: Zone) -> Dt {
    match dt {
        PyDateTime::Aware(a) => target.convert(&a),
        PyDateTime::Naive(n) => {
            let local = Local
                .offset_from_utc_datetime(&Utc::now().naive_utc())
                .fix();
            target.convert(&Zone::Fixed(local).attach(n, 0))
        }
    }
}

/// `_parse_aware(value, zone)`: `None` for anything that is not a parseable ISO string.
pub fn parse_aware(value: &str, zone: Zone) -> Option<Dt> {
    fromisoformat(value).ok().map(|dt| ensure_aware(dt, zone))
}

/// `(later - earlier).total_seconds()` on absolute instants.
pub fn elapsed_seconds(later: &Dt, earlier: &Dt) -> f64 {
    let d = later.to_utc() - earlier.to_utc();
    d.num_microseconds()
        .map_or(d.num_seconds() as f64, |us| us as f64 / 1e6)
}

/// `_seconds_after`: `dt` plus real seconds, rendered in `zone`.
pub fn seconds_after(dt: &Dt, seconds: f64, zone: Zone) -> Dt {
    let later = dt.to_utc() + Duration::microseconds((seconds * 1e6).round() as i64);
    later.with_timezone(&zone.offset_at(&later))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fromisoformat_rejects_non_ascii_time() {
        assert!(fromisoformat("2026-01-01T1日").is_err());
        assert!(fromisoformat("2026-01-01T🙂").is_err());
    }

    #[test]
    fn isoformat_matches_python() {
        let off = FixedOffset::east_opt(3600).unwrap();
        let dt = off.with_ymd_and_hms(2026, 11, 1, 9, 0, 0).unwrap();
        assert_eq!(isoformat(&dt), "2026-11-01T09:00:00+01:00");
        let dt = dt + Duration::microseconds(1500);
        assert_eq!(isoformat(&dt), "2026-11-01T09:00:00.001500+01:00");
        let utc = Utc
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .unwrap()
            .fixed_offset();
        assert_eq!(isoformat(&utc), "2026-01-01T00:00:00+00:00");
    }

    #[test]
    fn fromisoformat_forms() {
        let aware = |s| match fromisoformat(s).unwrap() {
            PyDateTime::Aware(a) => isoformat(&a),
            PyDateTime::Naive(_) => panic!("naive {s}"),
        };
        assert_eq!(aware("2026-11-01T09:00:00Z"), "2026-11-01T09:00:00+00:00");
        assert_eq!(
            aware("2026-11-01T09:00:00+02:00"),
            "2026-11-01T09:00:00+02:00"
        );
        assert_eq!(aware("2026-11-01 09:00+0530"), "2026-11-01T09:00:00+05:30");
        assert_eq!(
            aware("2026-11-01T09:00:00.123+00:00"),
            "2026-11-01T09:00:00.123000+00:00"
        );
        assert!(matches!(
            fromisoformat("2026-11-01"),
            Ok(PyDateTime::Naive(_))
        ));
        assert!(matches!(
            fromisoformat("2026-11-01T09:00"),
            Ok(PyDateTime::Naive(_))
        ));
        assert!(fromisoformat("2026-11-01T99:00:00Z").is_err());
        assert!(fromisoformat("banana").is_err());
        assert!(fromisoformat("2026-13-01").is_err());
    }

    #[test]
    fn attach_follows_pep495_in_gap_and_fold() {
        let ny = Zone::Iana(chrono_tz::America::New_York);
        // Spring forward 2026-03-08 02:00 -> 03:00.
        let gap = NaiveDate::from_ymd_opt(2026, 3, 8)
            .unwrap()
            .and_hms_opt(2, 30, 0)
            .unwrap();
        assert_eq!(isoformat(&ny.attach(gap, 0)), "2026-03-08T02:30:00-05:00");
        assert_eq!(isoformat(&ny.attach(gap, 1)), "2026-03-08T02:30:00-04:00");
        // Fall back 2026-11-01 02:00 -> 01:00.
        let rep = NaiveDate::from_ymd_opt(2026, 11, 1)
            .unwrap()
            .and_hms_opt(1, 30, 0)
            .unwrap();
        assert_eq!(isoformat(&ny.attach(rep, 0)), "2026-11-01T01:30:00-04:00");
        assert_eq!(isoformat(&ny.attach(rep, 1)), "2026-11-01T01:30:00-05:00");
    }
}
