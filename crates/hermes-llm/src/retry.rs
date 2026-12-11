//! Retry timing: `Retry-After`, reset windows in headers and error text, jittered backoff
//! (`agent/retry_utils.py`, `agent/provider_error_resets.py`, `extract_api_error_context`).

use regex::{Captures, Regex};
use serde_json::Value;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Upper bound for a provider-declared wait honoured inline.
pub const RETRY_AFTER_CAP_S: f64 = 600.0;
/// Longest wait shown live before handing off to fallback.
pub const LIVE_RETRY_WAIT_CAP_S: f64 = 60.0;
const ZAI_LONG_BACKOFF: [f64; 4] = [30.0, 60.0, 90.0, 120.0];
const ZAI_SHORT_ATTEMPTS: u32 = 3;

pub(crate) fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// `parse_retry_after_seconds` for one header value: seconds or HTTP-date, clamped at 0.
pub fn parse_retry_after(value: &str) -> Option<f64> {
    let t = value.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(n) = t.parse::<f64>() {
        return n.is_finite().then_some(n.max(0.0));
    }
    let when = chrono::DateTime::parse_from_rfc2822(t).ok()?;
    Some(((when.timestamp_millis() as f64 / 1000.0) - now()).max(0.0))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// `Retry-After` from response headers.
pub fn retry_after_from_headers(headers: &[(String, String)]) -> Option<f64> {
    header(headers, "retry-after").and_then(parse_retry_after)
}

fn json_retry_after(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().map(|f| f.max(0.0)),
        Value::String(s) => parse_retry_after(s),
        _ => None,
    }
}

/// `provider_retry_after_seconds`: header, else body `retry_after` (nested under `error` first); `None` when 0.
pub fn provider_retry_after_seconds(
    headers: &[(String, String)],
    body: Option<&Value>,
) -> Option<f64> {
    let mut v = retry_after_from_headers(headers);
    if v.is_none()
        && let Some(b) = body.filter(|b| b.is_object())
    {
        let nested = b.get("error").filter(|e| e.is_object());
        v = json_retry_after(nested.unwrap_or(b).get("retry_after"));
        if v.is_none() && nested.is_some() {
            v = json_retry_after(b.get("retry_after"));
        }
    }
    v.filter(|s| *s > 0.0)
}

static QUOTA_RESET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)quotaResetDelay[:\s"]+(\d+(?:\.\d+)?)(ms|s)"#).unwrap());
static RETRY_AFTER_SECS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)retry\s+(?:after\s+)?(\d+(?:\.\d+)?)\s*(?:sec|secs|seconds|s\b)").unwrap()
});
static RESETS_IN_FIELD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)resets_in_seconds\W{1,4}(\d+(?:\.\d+)?)").unwrap());
static RESETS_AT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:resets?|try\s+again|retry|available(?:\s+again)?)\s+(?:at|on)\s+(?:(\d{4}-\d{2}-\d{2}[t ]\d{1,2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:z|[+-]\d{2}:?\d{2})?)|(\d{1,2})(?::(\d{2}))?\s*(am|pm|a\.m\.|p\.m\.)?(?:\s*\(?(utc|gmt|z)\)?)?)",
    )
    .unwrap()
});
static RESETS_IN_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:resets?|try\s+again|retry|available(?:\s+again)?)\s+(?:in|after)\s+")
        .unwrap()
});

/// `_RESETS_IN_RE` grammar (`resets in 1h 30m`, `try again in 2 days`) applied at `start`.
fn resets_in_at(text: &str, start: usize) -> Option<f64> {
    static UNITS: LazyLock<[(Regex, f64, bool); 5]> = LazyLock::new(|| {
        let r = |names: &str| Regex::new(&format!(r"(?i)^(\d+(?:\.\d+)?)\s*(?:{names})")).unwrap();
        [
            (r("days|day|d"), 86400.0, true),
            (r("hours|hour|hrs|hr|h"), 3600.0, true),
            (r("minutes|minute|mins|min|m"), 60.0, true),
            (r("seconds|second|secs|sec|s"), 1.0, false),
            (r("milliseconds|msec|ms"), 0.001, false),
        ]
    });
    let mut pos = start;
    let mut total = 0.0;
    let mut any = false;
    for (re, mult, sep) in UNITS.iter() {
        let rest = &text[pos..];
        let Some(c) = re.captures(rest) else { continue };
        let end = c.get(0).unwrap().end();
        // Python `(?![a-z])` under IGNORECASE: the unit must not run into a letter.
        if rest[end..].starts_with(|ch: char| ch.is_ascii_alphabetic()) {
            continue;
        }
        total += c[1].parse::<f64>().unwrap_or(0.0) * mult;
        any = true;
        pos += end;
        if *sep {
            let after = &text[pos..];
            let t = after.trim_start();
            let t = t.strip_prefix(',').unwrap_or(t).trim_start();
            pos += after.len() - t.len();
        }
    }
    any.then_some(total)
}

fn resets_at_seconds(c: &Captures) -> Option<f64> {
    use chrono::{Local, TimeZone, Utc};
    let n = now();
    if let Some(iso) = c.get(1) {
        let s = iso.as_str().to_ascii_uppercase().replace(' ', "T");
        let ts = chrono::DateTime::parse_from_rfc3339(&s)
            .map(|d| d.timestamp_millis() as f64 / 1000.0)
            .ok()
            .or_else(|| {
                let fixed = regex::Regex::new(r"([+-]\d{2})(\d{2})$")
                    .unwrap()
                    .replace(&s, "$1:$2")
                    .into_owned();
                chrono::DateTime::parse_from_rfc3339(&fixed)
                    .ok()
                    .map(|d| d.timestamp_millis() as f64 / 1000.0)
            })
            .or_else(|| {
                [
                    "%Y-%m-%dT%H:%M:%S%.f",
                    "%Y-%m-%dT%H:%M:%S",
                    "%Y-%m-%dT%H:%M",
                ]
                .iter()
                .find_map(|f| {
                    chrono::NaiveDateTime::parse_from_str(&s, f)
                        .ok()
                        .and_then(|d| Local.from_local_datetime(&d).single())
                        .map(|d| d.timestamp_millis() as f64 / 1000.0)
                })
            })?;
        return Some((ts - n).max(0.0));
    }
    let (minute, meridiem) = (c.get(3), c.get(4));
    if minute.is_none() && meridiem.is_none() {
        return None;
    }
    let mut hour: u32 = c.get(2)?.as_str().parse().ok()?;
    if let Some(m) = meridiem {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12
            + if m.as_str().to_ascii_lowercase().starts_with('p') {
                12
            } else {
                0
            };
    }
    let min: u32 = minute.map_or(Some(0), |m| m.as_str().parse().ok())?;
    if hour > 23 || min > 59 {
        return None;
    }
    let secs_until = |now_h: u32, now_m: u32, now_s: f64| {
        let target = (hour * 3600 + min * 60) as f64;
        let cur = (now_h * 3600 + now_m * 60) as f64 + now_s;
        if target <= cur {
            target + 86400.0 - cur
        } else {
            target - cur
        }
    };
    use chrono::Timelike;
    Some(if c.get(5).is_some() {
        let t = Utc::now();
        secs_until(
            t.hour(),
            t.minute(),
            t.second() as f64 + t.nanosecond() as f64 / 1e9,
        )
    } else {
        let t = Local::now();
        secs_until(
            t.hour(),
            t.minute(),
            t.second() as f64 + t.nanosecond() as f64 / 1e9,
        )
    })
}

/// `reset_delay_from_message`: seconds until reset parsed from free-text provider errors.
pub fn reset_delay_from_message(message: &str) -> Option<f64> {
    if message.is_empty() {
        return None;
    }
    if let Some(c) = QUOTA_RESET.captures(message) {
        let v: f64 = c[1].parse().ok()?;
        return Some(if c[2].eq_ignore_ascii_case("ms") {
            v / 1000.0
        } else {
            v
        });
    }
    if let Some(c) = RETRY_AFTER_SECS.captures(message) {
        return c[1].parse().ok();
    }
    if let Some(c) = RESETS_IN_FIELD.captures(message) {
        return c[1].parse().ok();
    }
    for m in RESETS_IN_HEAD.find_iter(message) {
        if let Some(s) = resets_in_at(message, m.end()) {
            return Some(s);
        }
    }
    for c in RESETS_AT.captures_iter(message) {
        // `(?![\d:])` after the match.
        let end = c.get(0).unwrap().end();
        if message[end..].starts_with(|ch: char| ch.is_ascii_digit() || ch == ':') {
            continue;
        }
        if let Some(s) = resets_at_seconds(&c) {
            return Some(s);
        }
    }
    None
}

/// `format_reset_window`: `~9h` / `~45 min` (ceilinged).
pub fn format_reset_window(seconds: f64) -> String {
    let s = seconds as i64;
    if s >= 3600 {
        format!("~{}h", (s + 3599) / 3600)
    } else {
        format!("~{} min", (s + 59) / 60)
    }
}

static JITTER_TICK: AtomicU64 = AtomicU64::new(0);

/// `jittered_backoff`: `min(base·2^(attempt-1), max) + U(0, ratio·delay)`; `attempt` is 1-based.
pub fn jittered_backoff(attempt: u32, base_delay: f64, max_delay: f64, jitter_ratio: f64) -> f64 {
    let tick = JITTER_TICK.fetch_add(1, Ordering::Relaxed) + 1;
    let exp = attempt.saturating_sub(1);
    let delay = if exp >= 63 || base_delay <= 0.0 {
        max_delay
    } else {
        (base_delay * 2f64.powi(exp as i32)).min(max_delay)
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    // splitmix64 over time ^ golden-ratio tick: decorrelated across concurrent sessions.
    let mut z = nanos ^ tick.wrapping_mul(0x9E37_79B9);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let unit = (z >> 11) as f64 / (1u64 << 53) as f64;
    delay + unit * jitter_ratio * delay
}

/// `jittered_backoff` with upstream defaults (5 s base, 120 s cap, 0.5 jitter).
pub fn default_backoff(attempt: u32) -> f64 {
    jittered_backoff(attempt, 5.0, 120.0, 0.5)
}

/// `is_zai_coding_overload_error`: 429 + Z.AI coding GLM-5.2 + code 1305 / "temporarily overloaded".
pub fn is_zai_coding_overload(
    status: Option<u16>,
    base_url: &str,
    model: &str,
    error_text: &str,
) -> bool {
    let t = error_text.to_ascii_lowercase();
    status == Some(429)
        && base_url
            .to_ascii_lowercase()
            .contains("api.z.ai/api/coding/paas/v4")
        && model.to_ascii_lowercase().contains("glm-5.2")
        && (t.contains("1305") || t.contains("temporarily overloaded"))
}

/// `adaptive_rate_limit_backoff` → `(wait, reason_label)`.
pub fn adaptive_rate_limit_backoff(
    attempt: u32,
    status: Option<u16>,
    base_url: &str,
    model: &str,
    error_text: &str,
    default_wait: f64,
) -> (f64, Option<&'static str>) {
    if !is_zai_coding_overload(status, base_url, model, error_text) {
        return (default_wait, None);
    }
    if attempt <= ZAI_SHORT_ATTEMPTS {
        return (default_wait, Some("zai_coding_overload_short"));
    }
    let idx = ((attempt - ZAI_SHORT_ATTEMPTS - 1) as usize).min(ZAI_LONG_BACKOFF.len() - 1);
    let b = ZAI_LONG_BACKOFF[idx];
    (
        jittered_backoff(1, b, b, 0.2),
        Some("zai_coding_overload_long"),
    )
}

/// `zai_coding_overload_retry_ceiling`.
pub fn zai_coding_overload_retry_ceiling() -> u32 {
    ZAI_SHORT_ATTEMPTS + ZAI_LONG_BACKOFF.len() as u32 + 1
}

/// `_parse_absolute_timestamp`: epoch seconds / epoch ms / ISO-8601 → epoch seconds.
pub fn parse_absolute_timestamp(v: &Value) -> Option<f64> {
    let from_num = |n: f64| (n > 0.0).then(|| if n > 1e12 { n / 1000.0 } else { n });
    match v {
        Value::Number(n) => from_num(n.as_f64()?),
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            if let Ok(n) = s.parse::<f64>() {
                return Some(if n > 1e12 { n / 1000.0 } else { n });
            }
            chrono::DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|d| d.timestamp_millis() as f64 / 1000.0)
                .or_else(|| {
                    use chrono::TimeZone;
                    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
                        .ok()
                        .and_then(|d| chrono::Local.from_local_datetime(&d).single())
                        .map(|d| d.timestamp_millis() as f64 / 1000.0)
                })
        }
        _ => None,
    }
}

fn duration_string_seconds(text: &str) -> Option<f64> {
    let raw = text.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return None;
    }
    if let Ok(n) = raw.parse::<f64>() {
        return Some(n);
    }
    static COMP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(\d+(?:\.\d+)?)(ms|h|m|s)").unwrap());
    let mut joined = String::new();
    let mut total = 0.0;
    for c in COMP.captures_iter(&raw) {
        joined.push_str(&c[0]);
        let mult = match &c[2] {
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            _ => 0.001,
        };
        total += c[1].parse::<f64>().ok()? * mult;
    }
    (joined == raw).then_some(total)
}

/// Structured rate-limit details of a provider error (`extract_api_error_context`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ErrorContext {
    pub reason: Option<String>,
    pub message: Option<String>,
    /// Epoch seconds when the provider says the window reopens.
    pub reset_at: Option<f64>,
    /// `anthropic-ratelimit-unified-status: allowed`.
    pub account_window_open: bool,
}

/// `extract_api_error_context` from a status error's JSON body, headers and display text.
pub fn error_context(
    body: Option<&Value>,
    headers: &[(String, String)],
    error_text: &str,
) -> ErrorContext {
    let mut ctx = ErrorContext::default();
    let payload = body
        .filter(|b| b.is_object())
        .map(|b| b.get("error").filter(|e| e.is_object()).unwrap_or(b));
    if let Some(p) = payload {
        let s = |k: &str| {
            p.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        ctx.reason = s("code").or_else(|| s("type")).or_else(|| s("error"));
        ctx.message = s("message")
            .or_else(|| s("error_description"))
            .or_else(|| s("error"));
        if let Some(r) = ["resets_at", "reset_at"]
            .iter()
            .find_map(|k| p.get(*k).filter(|v| !v.is_null() && *v != ""))
        {
            ctx.reset_at = parse_absolute_timestamp(r);
        } else if let Some(sec) = p.get("resets_in_seconds").and_then(Value::as_f64) {
            ctx.reset_at = Some(now() + sec);
        } else if let Some(h) = p
            .pointer("/metadata/headers")
            .and_then(Value::as_object)
            .and_then(|h| {
                h.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("x-ratelimit-reset"))
                    .map(|(_, v)| v)
            })
        {
            ctx.reset_at = parse_absolute_timestamp(h);
        }
    }
    let set = |ctx: &mut ErrorContext, secs: Option<f64>| {
        if ctx.reset_at.is_none()
            && let Some(s) = secs
        {
            ctx.reset_at = Some(now() + s);
        }
    };
    set(&mut ctx, retry_after_from_headers(headers));
    for src in [payload, body].into_iter().flatten() {
        set(&mut ctx, json_retry_after(src.get("retry_after")));
    }
    if !headers.is_empty() {
        if ctx.reset_at.is_none()
            && let Some(v) = header(headers, "x-ratelimit-reset").filter(|v| !v.is_empty())
        {
            ctx.reset_at = parse_absolute_timestamp(&Value::String(v.into()));
        }
        if ctx.reset_at.is_none() {
            for name in [
                "x-ratelimit-reset-requests",
                "x-ratelimit-reset-tokens",
                "anthropic-ratelimit-requests-reset",
                "anthropic-ratelimit-tokens-reset",
            ] {
                let Some(v) = header(headers, name).filter(|v| !v.trim().is_empty()) else {
                    continue;
                };
                let secs = duration_string_seconds(v).or_else(|| {
                    parse_absolute_timestamp(&Value::String(v.into())).map(|a| a - now())
                });
                if let Some(s) = secs.filter(|s| *s > 0.0) {
                    ctx.reset_at = Some(now() + s);
                    break;
                }
            }
        }
        let status = header(headers, "anthropic-ratelimit-unified-status")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if status == "allowed" {
            ctx.account_window_open = true;
        }
        if (status == "blocked" || status == "rejected") && ctx.reset_at.is_none() {
            let n = now();
            ctx.reset_at = [
                "anthropic-ratelimit-unified-5h-reset",
                "anthropic-ratelimit-unified-7d-reset",
            ]
            .iter()
            .filter_map(|h| {
                header(headers, h).and_then(|v| parse_absolute_timestamp(&Value::String(v.into())))
            })
            .filter(|u| *u > n)
            .min_by(|a, b| a.total_cmp(b));
        }
    }
    if ctx.message.is_none() && !error_text.trim().is_empty() {
        ctx.message = Some(error_text.trim().chars().take(500).collect());
    }
    if ctx.reset_at.is_none()
        && let Some(d) = ctx.message.as_deref().and_then(reset_delay_from_message)
    {
        ctx.reset_at = Some(now() + d);
    }
    ctx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_retry_after_forms() {
        // Go TestParseRetryAfter
        assert_eq!(parse_retry_after("3"), Some(3.0));
        assert_eq!(parse_retry_after("1.5"), Some(1.5));
        assert_eq!(parse_retry_after("0"), Some(0.0));
        assert_eq!(parse_retry_after("-5"), Some(0.0));
        assert_eq!(parse_retry_after("  7  "), Some(7.0));
        let future = (chrono::Utc::now() + chrono::Duration::seconds(90))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        assert!((parse_retry_after(&future).unwrap() - 90.0).abs() < 5.0);
        let past = (chrono::Utc::now() - chrono::Duration::hours(1))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        assert_eq!(parse_retry_after(&past), Some(0.0));
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(parse_retry_after(""), None);
    }

    #[test]
    fn reset_delays_from_messages() {
        assert_eq!(
            reset_delay_from_message("quotaResetDelay: \"1500ms\""),
            Some(1.5)
        );
        assert_eq!(
            reset_delay_from_message("Please retry after 20 seconds"),
            Some(20.0)
        );
        assert_eq!(
            reset_delay_from_message("{\"resets_in_seconds\": 42}"),
            Some(42.0)
        );
        assert_eq!(
            reset_delay_from_message("Your limit resets in 1h 30m."),
            Some(5400.0)
        );
        assert_eq!(
            reset_delay_from_message("try again in 2 days"),
            Some(172800.0)
        );
        assert_eq!(reset_delay_from_message("resets in 5 requests"), None);
        assert_eq!(reset_delay_from_message("resets at 5 requests"), None);
        let at = reset_delay_from_message("Limit resets at 3:00 PM UTC").unwrap();
        assert!((0.0..=86400.0).contains(&at));
        assert_eq!(reset_delay_from_message("no hint here"), None);
    }

    #[test]
    fn backoff_bounds() {
        for attempt in 1..=10 {
            let d = jittered_backoff(attempt, 5.0, 120.0, 0.5);
            let base = (5.0 * 2f64.powi(attempt as i32 - 1)).min(120.0);
            assert!(d >= base && d <= base * 1.5, "attempt {attempt}: {d}");
        }
        assert_eq!(jittered_backoff(100, 5.0, 120.0, 0.0), 120.0);
    }

    #[test]
    fn zai_overload_schedule() {
        let t = "error 1305: temporarily overloaded";
        let url = "https://api.z.ai/api/coding/paas/v4";
        assert_eq!(
            adaptive_rate_limit_backoff(2, Some(429), url, "glm-5.2", t, 7.0),
            (7.0, Some("zai_coding_overload_short"))
        );
        let (w, l) = adaptive_rate_limit_backoff(4, Some(429), url, "glm-5.2", t, 7.0);
        assert!((30.0..=36.0).contains(&w) && l == Some("zai_coding_overload_long"));
        assert_eq!(
            adaptive_rate_limit_backoff(4, Some(429), url, "glm-5", t, 7.0).1,
            None
        );
        assert_eq!(zai_coding_overload_retry_ceiling(), 8);
    }

    #[test]
    fn error_context_precedence() {
        let body = serde_json::json!({"error": {"code": "rate_limit", "message": "slow down", "resets_in_seconds": 30}});
        let ctx = error_context(Some(&body), &[("Retry-After".into(), "999".into())], "");
        assert_eq!(ctx.reason.as_deref(), Some("rate_limit"));
        let wait = ctx.reset_at.unwrap() - now();
        assert!(
            (25.0..=31.0).contains(&wait),
            "body window beats Retry-After: {wait}"
        );
        let ctx = error_context(
            None,
            &[("x-ratelimit-reset-requests".into(), "1m30s".into())],
            "boom",
        );
        assert!((85.0..=91.0).contains(&(ctx.reset_at.unwrap() - now())));
        assert_eq!(ctx.message.as_deref(), Some("boom"));
        let ctx = error_context(
            None,
            &[(
                "anthropic-ratelimit-unified-status".into(),
                "allowed".into(),
            )],
            "",
        );
        assert!(ctx.account_window_open);
    }

    #[test]
    fn provider_retry_after_zero_is_none() {
        assert_eq!(
            provider_retry_after_seconds(&[("retry-after".into(), "0".into())], None),
            None
        );
        let body = serde_json::json!({"error": {"retry_after": 12}});
        assert_eq!(provider_retry_after_seconds(&[], Some(&body)), Some(12.0));
    }
}
