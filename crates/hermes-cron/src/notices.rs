//! Operator-facing copy and output filters for cron runs: failure notices
//! (`cron/scheduler_failure_copy.py`, `scheduler._summarize_cron_failure_for_delivery`), the
//! silence matcher (`gateway/response_filters.is_autonomous_silence_response`), the
//! `[CRON_FAILURE]` verdict and persisted-error scrubbing (`cron/jobs_error_text.py`).

use std::sync::{LazyLock, OnceLock};

use regex::Regex;
use serde_json::Value;

use crate::store::Job;

/// `MAX_PERSISTED_ERROR_CHARS`.
pub const MAX_PERSISTED_ERROR_CHARS: usize = 2000;
pub const SILENT_MARKER: &str = "[SILENT]";
pub const CRON_FAILURE_MARKER: &str = "[CRON_FAILURE]";
pub const BLOCKED_CONFIG_MARKER: &str = "[blocked_config]";
pub const BLOCKED_CONFIG_SILENT_MARKER: &str = "[blocked_config:silent]";

type Redactor = Box<dyn Fn(&str) -> String + Send + Sync>;
static REDACTOR: OnceLock<Redactor> = OnceLock::new();

/// Install the process redactor (`agent.redact.redact_sensitive_text(force=True,
/// redact_url_credentials=True)`), e.g. from the agent crate at startup. First install wins.
pub fn set_redactor(f: impl Fn(&str) -> String + Send + Sync + 'static) {
    let _ = REDACTOR.set(Box::new(f));
}

static SECRET_SHAPES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (Regex::new(r"(?i)(\bbearer\s+)[A-Za-z0-9._~+/=-]{8,}").unwrap(), "${1}***"),
        (Regex::new(r"(://)[^/\s:@]+:[^/\s@]+@").unwrap(), "${1}***:***@"),
        (
            Regex::new(r"(?i)([?&](?:api[_-]?key|access_token|token|secret|password|key|sig|signature)=)[^&\s]+").unwrap(),
            "${1}***",
        ),
        (
            Regex::new(r"\b(sk-[A-Za-z0-9_-]{8,}|sk-ant-[A-Za-z0-9_-]{8,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{30,}|hf_[A-Za-z0-9]{20,})").unwrap(),
            "***",
        ),
    ]
});

/// `redact_sensitive_text(text, force=True, redact_url_credentials=True)`.
/// ponytail: without an installed redactor only the common credential shapes are masked.
/// Upgrade path: the agent crate calls [`set_redactor`] with the full upstream port.
pub fn redact(text: &str) -> String {
    if let Some(r) = REDACTOR.get() {
        return r(text);
    }
    SECRET_SHAPES.iter().fold(text.to_owned(), |t, (re, rep)| {
        re.replace_all(&t, *rep).into_owned()
    })
}

/// `sanitize_persisted_error`: scrubbed and bounded text for jobs.json / executions.db.
pub fn sanitize_persisted_error(error: Option<&str>) -> Option<String> {
    let e = error?;
    if e.is_empty() {
        return Some(String::new());
    }
    Some(redact(e).chars().take(MAX_PERSISTED_ERROR_CHARS).collect())
}

/// `scrub_retained_stamps`: re-scrub `last_failure` / `last_fire_error` details in place.
pub fn scrub_retained_stamps(job: &mut Job) {
    for key in ["last_failure", "last_fire_error"] {
        if let Some(Value::Object(stamp)) = job.get_mut(key)
            && let Some(d) = stamp.get("detail").filter(|d| crate::jobs::truthy(Some(d)))
        {
            let text = match d {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            stamp.insert(
                "detail".into(),
                Value::String(sanitize_persisted_error(Some(&text)).unwrap_or_default()),
            );
        }
    }
}

// --- silence ---

const SILENT_MARKERS: [&str; 10] = [
    "[SILENT]", "SILENT", "NO_REPLY", "NO REPLY", "[静默]", "静默", "[沉默]", "沉默", "[审核]",
    "审核",
];
const MARKER_LENGTH_CAP: usize = 64;

fn is_format_char(c: char) -> bool {
    matches!(c as u32, 0xAD | 0x600..=0x605 | 0x61C | 0x6DD | 0x70F | 0x180E | 0x200B..=0x200F
        | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB)
}

fn strip_format(text: &str) -> String {
    text.chars().filter(|c| !is_format_char(*c)).collect()
}

fn is_edge_punct(c: char) -> bool {
    "!\"#%&'()*,-./:;?@\\_{}".contains(c) || "。，、！？；：「」『』（）【】《》〈〉…—·".contains(c)
}

fn canonical(text: &str) -> String {
    let joined = strip_format(text)
        .trim()
        .to_uppercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\s+").unwrap());
    static CLOSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+\]").unwrap());
    CLOSE
        .replace_all(&OPEN.replace_all(&joined, "["), "]")
        .into_owned()
}

fn strip_edge_punct(text: &str) -> &str {
    text.trim_matches(is_edge_punct).trim()
}

/// `is_intentional_silence_response`: exactly a silence marker.
pub fn is_intentional_silence_response(text: &str) -> bool {
    let stripped = text.trim();
    let n = stripped.chars().count();
    if n == 0 || n > MARKER_LENGTH_CAP {
        return false;
    }
    let dep = strip_edge_punct(stripped);
    [stripped, dep]
        .iter()
        .map(|f| canonical(f))
        .any(|c| SILENT_MARKERS.contains(&c.as_str()))
}

fn strip_code_wrap(text: &str) -> String {
    let mut t = text.trim().to_owned();
    if t.starts_with("```") && t.ends_with("```") && t.len() >= 6 {
        let inner = &t[3..t.len() - 3];
        let inner = match inner.split_once('\n') {
            Some((_, rest)) => rest,
            None => inner,
        };
        t = inner.trim().to_owned();
    }
    while t.len() >= 2 && t.starts_with('`') && t.ends_with('`') {
        t = t.trim_matches('`').trim().to_owned();
    }
    t
}

fn strip_leading_code_span(text: &str) -> String {
    if !text.starts_with('`') {
        return text.to_owned();
    }
    let run = text.len() - text.trim_start_matches('`').len();
    let ticks = "`".repeat(run);
    match text[run..].find(&ticks) {
        Some(close) if !text[run..run + close].contains('\n') => {
            text[run..run + close].trim().to_owned()
        }
        _ => text.to_owned(),
    }
}

fn within_one_edit(a: &[char], b: &[char]) -> bool {
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    if a.len() == b.len() {
        let diffs: Vec<usize> = (0..a.len()).filter(|&i| a[i] != b[i]).collect();
        return diffs.len() <= 1
            || (diffs.len() == 2
                && diffs[1] == diffs[0] + 1
                && a[diffs[0]] == b[diffs[1]]
                && a[diffs[1]] == b[diffs[0]]);
    }
    let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
    (0..long.len()).any(|i| {
        let mut l = long.to_vec();
        l.remove(i);
        l == short
    })
}

/// `_is_damaged_silent_marker`: `[SLENT]`, `[ SILENT ]`, `[SIL` (truncated) and kin.
fn is_damaged_silent_marker(text: &str) -> bool {
    static SHAPE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\[\s*([^\s\[\]]*)\s*(\]?)$").unwrap());
    let form = strip_format(text).to_lowercase();
    let form = strip_code_wrap(&form);
    let form = strip_edge_punct(&form);
    if form.chars().count() > MARKER_LENGTH_CAP {
        return false;
    }
    let Some(caps) = SHAPE.captures(form) else {
        return false;
    };
    let letters: Vec<char> = caps[1].chars().collect();
    let closed = !caps[2].is_empty();
    let silent: Vec<char> = "silent".chars().collect();
    (!closed && silent.starts_with(&letters)) || within_one_edit(&letters, &silent)
}

/// `is_autonomous_silence_response`: the cron/webhook loose silence rule.
pub fn is_silence_response(text: &str) -> bool {
    let stripped = strip_format(text);
    let stripped = stripped.trim();
    if stripped.is_empty() {
        return false;
    }
    let lines: Vec<&str> = stripped.lines().filter(|l| !l.trim().is_empty()).collect();
    let first = lines.first().copied().unwrap_or(stripped);
    let last = lines.last().copied().unwrap_or(stripped);
    let lead = canonical(&strip_leading_code_span(stripped));
    SILENT_MARKERS
        .iter()
        .filter(|m| m.starts_with('['))
        .any(|m| lead.starts_with(m))
        || is_damaged_silent_marker(stripped)
        || [stripped, first, last].iter().any(|c| {
            is_intentional_silence_response(c)
                || is_intentional_silence_response(&strip_code_wrap(c))
        })
}

/// `_cron_failure_marker_error`: only an exact standalone first line declares failure.
pub fn cron_failure_marker_error(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim_end() != CRON_FAILURE_MARKER {
        return None;
    }
    let evidence = lines.collect::<Vec<_>>().join("\n").trim().to_owned();
    Some(if evidence.is_empty() {
        "Cron agent reported failure.".into()
    } else {
        evidence
    })
}

// --- failure copy ---

fn output_dir_display(home: &str, job_id: &str) -> String {
    format!("{home}/cron/output/{job_id}/")
}

pub fn generic_failure_notice(home: &str, job_name: &str, job_id: &str, cleaned: &str) -> String {
    format!(
        "⚠️ Cron '{job_name}' failed: {cleaned}. See the full run with `hermes cron runs {job_id}` (output saved under {}); run it again with `hermes cron run {job_id}`, edit it with `hermes cron edit {job_id}`, or pause it with `hermes cron pause {job_id}`.",
        output_dir_display(home, job_id)
    )
}

pub fn delivery_failed_notice(
    home: &str,
    job_name: &str,
    job_id: &str,
    reason: &str,
    uncertain: bool,
) -> String {
    let outcome = if uncertain {
        "its result may not have been delivered"
    } else {
        "delivering its result failed"
    };
    format!(
        "⚠️ Cron '{job_name}' ran, but {outcome}: {reason}. The output is saved under {}; see `hermes cron runs {job_id}`, or change where it goes with `hermes cron edit {job_id} --deliver <target>`.",
        output_dir_display(home, job_id)
    )
}

pub fn script_timeout_notice(home: &str, job_name: &str, job_id: &str) -> String {
    format!(
        "⚠️ Cron '{job_name}' failed: its script timed out. No model was invoked. Check the script's output under {} or `hermes cron runs {job_id}`, then run it again with `hermes cron run {job_id}`.",
        output_dir_display(home, job_id)
    )
}

pub fn inactivity_notice(home: &str, job_name: &str, job_id: &str) -> String {
    format!(
        "⚠️ Cron '{job_name}' failed: the job stalled — it stopped doing anything for too long and was cut off. Check what it was doing in the saved output under {} (`hermes cron runs {job_id}`), then run it again with `hermes cron run {job_id}`.",
        output_dir_display(home, job_id)
    )
}

pub fn script_failed_notice(home: &str, job_name: &str, job_id: &str, detail: &str) -> String {
    let mut detail = detail.trim().to_owned();
    if !detail.is_empty() && !detail.ends_with(['.', '!', '?']) {
        detail.push('.');
    }
    let head = if detail.is_empty() {
        format!(
            "⚠️ Cron '{job_name}' failed: its script or monitor source did not finish successfully. No model was invoked."
        )
    } else {
        format!("⚠️ Cron '{job_name}' failed: {detail} No model was invoked.")
    };
    format!(
        "{head} The captured output is in {} (`hermes cron runs {job_id}`) and may contain credentials the script printed — read it there, then fix the script or source and retry with `hermes cron run {job_id}` (or pause it: `hermes cron pause {job_id}`).",
        output_dir_display(home, job_id)
    )
}

const SOURCE_FAILURE_PREFIXES: [&str; 18] = [
    "script exited with code",
    "script execution failed",
    "script not found",
    "script path is not a file",
    "script cancelled",
    "blocked: script path",
    "interpreter must be ",
    "interpreter not found:",
    "interpreter path is not a file:",
    "interpreter is not executable:",
    "unable to resolve interpreter path",
    "cannot run .sh/.bash script",
    "monitor_url fetch failed",
    "monitor_url must be http(s):",
    "monitor_url blocked:",
    "monitor_url redirect without a location header",
    "monitor_url exceeded ",
    "monitor job has neither",
];

static PATH_DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)^(Script not found|Script path is not a file|Interpreter not found|Interpreter path is not a file|Interpreter is not executable): (.*?)(?:\. Cron scripts .*)?$").unwrap()
});
static PLAIN_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:[A-Za-z]:)?[\w.~+\\/-]*[\\/])?(?:[\w.+-]+\.(?:py|sh|bash)|pythonw?(?:\d+(?:\.\d+)*)?(?:\.exe)?)$").unwrap()
});
static FIXED_DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:monitor_url exceeded \d+ redirects|monitor_url redirect without a Location header|monitor_url blocked: private/internal or unsafe destination \(intranet monitors need security\.allow_private_urls: true\))$").unwrap()
});
static RUNNER_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(Script exited with code -?\d+|Script timed out after \d+s|Script cancelled)")
        .unwrap()
});

/// `_vetted_detail`: the part of a runner failure known to carry no captured output.
fn vetted_detail(text: &str) -> String {
    if let Some(c) = PATH_DIAGNOSTIC.captures(text) {
        let value = &c[2];
        return if value.chars().count() <= 200 && PLAIN_PATH.is_match(value) {
            format!("{}: {value}", &c[1])
        } else {
            c[1].to_owned()
        };
    }
    if FIXED_DIAGNOSTIC.is_match(text) {
        text.to_owned()
    } else {
        String::new()
    }
}

/// `script_failure_summary`.
pub fn script_failure_summary(text: &str) -> String {
    let d = vetted_detail(text);
    if !d.is_empty() {
        return d;
    }
    RUNNER_HEAD.captures(text.trim()).map_or_else(
        || "The script did not finish successfully.".into(),
        |c| c[1].to_owned(),
    )
}

/// `source_failure_notice`: notice for a script/monitor runner failure.
pub fn source_failure_notice(
    home: &str,
    job_name: &str,
    job_id: &str,
    text: &str,
) -> Option<String> {
    let lower = text.to_lowercase();
    if lower.starts_with("script timed out") {
        return Some(script_timeout_notice(home, job_name, job_id));
    }
    if !SOURCE_FAILURE_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return None;
    }
    Some(script_failed_notice(
        home,
        job_name,
        job_id,
        &vetted_detail(text),
    ))
}

pub fn blocked_config_notice(job_name: &str, reason: &str) -> String {
    let mut reason = reason.trim_end().to_owned();
    if !reason.is_empty() && !reason.ends_with(['.', '!', '?']) {
        reason.push('.');
    }
    format!(
        "⛔ Cron '{job_name}' did not run: {reason} Nothing was charged. Hermes will try again at the next scheduled time and will not repeat this alert; check with `hermes cron doctor`."
    )
}

/// `_summarize_cron_failure_for_delivery`. `provider_notice` is the caller's classification of
/// a provider error (the shared LLM error classifier lives outside this crate); `None` falls
/// through to the generic notice.
pub fn summarize_failure(
    home: &str,
    job: &Job,
    error: Option<&str>,
    provider_notice: Option<String>,
) -> String {
    let job_id = crate::jobs::text(job, "id");
    let name = crate::jobs::text(job, "name");
    let job_name = if !name.is_empty() {
        name
    } else if !job_id.is_empty() {
        job_id.clone()
    } else {
        "cron job".into()
    };
    let job_id = if job_id.is_empty() {
        job_name.clone()
    } else {
        job_id
    };
    let text = error
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .unwrap_or("unknown error");
    if let Some(n) = source_failure_notice(home, &job_name, &job_id, text) {
        return n;
    }
    static IDLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"idle for \d+s\s*\(limit \d+s\)").unwrap());
    if IDLE.is_match(&text.to_lowercase()) {
        return inactivity_notice(home, &job_name, &job_id);
    }
    if !crate::jobs::truthy(job.get("no_agent"))
        && let Some(n) = provider_notice
    {
        return n;
    }
    static WRAP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(RuntimeError|Exception|ValueError|HTTPStatusError):\s*").unwrap()
    });
    static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    let bounded: String = text.chars().take(2000).collect();
    let cleaned = WRAP.replace(&bounded, "");
    let cleaned = WS.replace_all(&cleaned, " ");
    let mut cleaned = cleaned.trim().trim_end_matches('.').to_owned();
    if cleaned.chars().count() > 180 {
        cleaned = format!(
            "{}...",
            cleaned.chars().take(177).collect::<String>().trim_end()
        );
    }
    generic_failure_notice(home, &job_name, &job_id, &cleaned)
}

/// `_failure_streak_nudge`: review nudge once a recurring job keeps failing (`+1` = this run).
pub fn failure_streak_nudge(job: &Job, threshold: i64) -> String {
    if !crate::jobs::is_recurring(job) || threshold <= 0 {
        return String::new();
    }
    let streak = job
        .get("failure_streak")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        + 1;
    if streak < threshold {
        return String::new();
    }
    let name = crate::jobs::text(job, "name");
    let id = crate::jobs::text(job, "id");
    let job_ref = if !name.is_empty() {
        name
    } else if !id.is_empty() {
        id
    } else {
        "this job".into()
    };
    format!(
        "\nThis job has failed {streak} runs in a row — worth a review. Fix its prompt/config, or pause it with `hermes cron pause {job_ref}` (resume/remove also available) to stop the noise."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_rules() {
        for s in [
            "[SILENT]",
            " [silent] ",
            "NO_REPLY",
            "*NO_REPLY*",
            "[ SILENT ]",
            "[SLENT]",
            "[SIL",
            "`[SILENT]`",
            "[SILENT] No changes detected",
            "Report body\n\n[SILENT]",
            "[\u{200b}SILENT]",
        ] {
            assert!(is_silence_response(s), "{s:?} should be silence");
        }
        for s in [
            "Silent retry succeeded",
            "The marker [SILENT] is documented here",
            "[URGENT]",
            "[SILVER]",
            "",
            "Here is the report",
        ] {
            assert!(!is_silence_response(s), "{s:?} should deliver");
        }
    }

    #[test]
    fn failure_marker() {
        assert_eq!(
            cron_failure_marker_error("[CRON_FAILURE]\nchild died").as_deref(),
            Some("child died")
        );
        assert_eq!(
            cron_failure_marker_error("[CRON_FAILURE]").as_deref(),
            Some("Cron agent reported failure.")
        );
        assert_eq!(cron_failure_marker_error("ok\n[CRON_FAILURE]"), None);
    }

    #[test]
    fn source_failures_never_echo_captured_output() {
        let n = source_failure_notice(
            "~/.hermes",
            "j",
            "id1",
            "Script exited with code 1: curl -u me:pw",
        )
        .unwrap();
        assert!(!n.contains("pw"));
        let n =
            source_failure_notice("~/.hermes", "j", "id1", "Script not found: watch.sh").unwrap();
        assert!(n.contains("Script not found: watch.sh."));
        assert!(source_failure_notice("~/.hermes", "j", "id1", "HTTP 500").is_none());
    }

    #[test]
    fn default_redaction_masks_common_shapes() {
        let r = redact("key sk-abcdefghijklmnop and https://u:p@host/x?token=abc");
        assert!(
            !r.contains("sk-abcdefghijklmnop") && !r.contains("u:p@") && !r.contains("token=abc")
        );
    }
}
