//! Job CRUD and run bookkeeping (`cron/jobs.py`): create/list/update/pause/resume/trigger/
//! re-arm/remove with upstream validation and messages, the fire claim, `mark_job_run`, the
//! one-shot dispatch claim and the pre-run advance. All methods are blocking.

use std::path::PathBuf;

use serde_json::{Map, Value, json};

use crate::clock::{Dt, elapsed_seconds, isoformat, parse_aware};
use crate::ledger::{self, FIRE_CLAIM_SKEW_SECONDS};
use crate::lifecycle;
use crate::notices::{sanitize_persisted_error, scrub_retained_stamps};
use crate::policy::{extra_fire, quota_hold, retry};
use crate::schedule::{
    ONESHOT_GRACE_SECONDS, compute_next_run, normalize_grace_minutes, normalize_repeat_value,
    normalize_timezone, parse_schedule, prune_inherited_knobs, py_repr, py_repr_str, zone_for_job,
    zone_for_value,
};
use crate::store::{CronStore, Job, JobsTxn};
use crate::{CronError, Result};

/// A fire_claim younger than this is a live run (heartbeat cadence is 60 s).
pub const FIRE_CLAIM_TTL_SECONDS: f64 = 300.0;
/// Fallback/floor of the one-shot `run_claim` TTL.
pub const ONESHOT_RUN_CLAIM_TTL_SECONDS: f64 = 1800.0;
pub const SKIP_MISSED_ON_RESUME: &str = "skip_missed_on_resume";
pub const SKIP_MISSED_RESUMED_AT: &str = "skip_missed_resumed_at";
pub const NOT_RUNNABLE_ERROR: &str = "Job is paused/disabled; resume it before running.";
pub const EMPTY_PAYLOAD_ERROR: &str = "Cron job has nothing to run: the prompt is blank and no script or skill(s) are set. Provide a prompt, a script, or at least one skill.";
const REARM_RECURRING_ERROR: &str =
    "Cannot re-arm recurring jobs: re-arm is one-shot-only; use plain resume or cron run.";
const PAYLOAD_FIELDS: [&str; 5] = ["prompt", "script", "skill", "skills", "no_agent"];

// --- record helpers -------------------------------------------------------------------------

/// Python truthiness of an optional JSON value.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python `str(value)` for a scalar.
pub(crate) fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// `_coerce_job_text`: `None` → `""`, else `str(value)`.
pub fn text(job: &Job, key: &str) -> String {
    match job.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(v) => py_str(v),
    }
}

fn opt_str(job: &Job, key: &str) -> Option<String> {
    job.get(key).and_then(Value::as_str).map(str::to_owned)
}

pub fn schedule_kind(job: &Job) -> Option<&str> {
    job.get("schedule")?.get("kind")?.as_str()
}

/// `is_recurring`: a cron/interval job.
pub fn is_recurring(job: &Job) -> bool {
    matches!(schedule_kind(job), Some("cron" | "interval"))
}

pub(crate) fn state_is(job: &Job, state: &str) -> bool {
    job.get("state").and_then(Value::as_str) == Some(state)
}

/// `job.get("name", job.get("id", "?"))` for log lines.
pub fn label(job: &Job) -> String {
    match job.get("name") {
        Some(v) => py_str(v),
        None => job.get("id").map_or_else(|| "?".into(), py_str),
    }
}

fn job_id(job: &Job) -> String {
    text(job, "id")
}

fn enabled(job: &Job) -> bool {
    job.get("enabled").is_none_or(|v| truthy(Some(v)))
}

/// `_normalize_skill_list`.
pub fn normalize_skill_list(skill: Option<&Value>, skills: Option<&Value>) -> Vec<String> {
    let raw: Vec<Value> = match skills {
        None | Some(Value::Null) => skill
            .filter(|s| truthy(Some(s)))
            .cloned()
            .into_iter()
            .collect(),
        Some(Value::String(s)) => vec![Value::String(s.clone())],
        Some(Value::Array(a)) => a.clone(),
        Some(Value::Object(o)) => o.keys().map(|k| Value::String(k.clone())).collect(),
        Some(other) => vec![other.clone()],
    };
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        let t = if truthy(Some(&item)) {
            py_str(&item)
        } else {
            String::new()
        };
        let t = t.trim().to_owned();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// `_apply_skill_fields`: canonical `skills` and legacy `skill` aligned.
pub fn apply_skill_fields(job: &Job) -> Job {
    let mut n = job.clone();
    let skills = normalize_skill_list(job.get("skill"), job.get("skills"));
    n.insert(
        "skill".into(),
        skills
            .first()
            .map_or(Value::Null, |s| Value::String(s.clone())),
    );
    n.insert("skills".into(), json!(skills));
    // Python assigns skills then skill: keep that order for keys that were absent.
    if !job.contains_key("skills") && !job.contains_key("skill") {
        let skill = n.shift_remove("skill").unwrap_or(Value::Null);
        n.insert("skill".into(), skill);
    }
    n
}

/// `job_payload_is_empty`.
pub fn job_payload_is_empty(job: &Job) -> bool {
    if !text(job, "prompt").trim().is_empty() || !text(job, "script").trim().is_empty() {
        return false;
    }
    if !normalize_skill_list(job.get("skill"), job.get("skills")).is_empty() {
        return false;
    }
    ["prompt", "script", "skill", "skills"]
        .iter()
        .any(|k| job.contains_key(*k))
}

fn schedule_display_for_job(job: &Job) -> String {
    let display = text(job, "schedule_display").trim().to_owned();
    if !display.is_empty() {
        return display;
    }
    match job.get("schedule") {
        Some(Value::Object(s)) => {
            for k in ["display", "value", "expr", "run_at"] {
                let t = match s.get(k) {
                    None | Some(Value::Null) => String::new(),
                    Some(v) => py_str(v),
                };
                if !t.trim().is_empty() {
                    return t.trim().to_owned();
                }
            }
            "?".into()
        }
        Some(Value::Null) | None => "?".into(),
        Some(other) => py_str(other),
    }
}

fn has_pause_marker(job: &Job) -> bool {
    text(job, "state").trim() == "paused" || truthy(job.get("paused_at"))
}

/// `is_job_runnable`: enabled and no pause marker.
pub fn is_job_runnable(job: &Job) -> bool {
    enabled(job) && !has_pause_marker(job)
}

/// `effective_job_state`: an enabled job never displays as paused.
pub fn effective_job_state(job: &Job) -> String {
    let stored = text(job, "state").trim().to_owned();
    if stored == "completed" || stored == "error" {
        return stored;
    }
    if !enabled(job) {
        if has_pause_marker(job) || stored == "paused" {
            return "paused".into();
        }
        return if stored.is_empty() {
            "paused".into()
        } else {
            stored
        };
    }
    if stored == "paused" || truthy(job.get("paused_at")) {
        return "scheduled".into();
    }
    if stored.is_empty() {
        "scheduled".into()
    } else {
        stored
    }
}

pub fn is_terminal_job(job: &Job) -> bool {
    state_is(job, "completed") || state_is(job, "error")
}

/// `_is_recoverable_error_job`: a recurring job stuck in `state=error`.
pub fn is_recoverable_error_job(job: &Job) -> bool {
    state_is(job, "error") && is_recurring(job)
}

/// `_normalize_job_record`: read-safe shape for listings.
pub fn normalize_job_record(job: &Job) -> Job {
    let mut n = apply_skill_fields(job);
    let id = match job.get("id") {
        None | Some(Value::Null) => "unknown".to_owned(),
        Some(v) => py_str(v),
    };
    n.insert("id".into(), Value::String(id.clone()));
    let prompt = text(&n, "prompt");
    n.insert("prompt".into(), Value::String(prompt.clone()));
    let mut name = text(&n, "name").trim().to_owned();
    if name.is_empty() {
        let skills = normalize_skill_list(n.get("skill"), n.get("skills"));
        let script = text(&n, "script").trim().to_owned();
        let source = [
            prompt,
            skills.first().cloned().unwrap_or_default(),
            script,
            id.clone(),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "cron job".into());
        name = source
            .chars()
            .take(50)
            .collect::<String>()
            .trim()
            .to_owned();
        if name.is_empty() {
            name = "cron job".into();
        }
    }
    n.insert("name".into(), Value::String(name));
    n.insert(
        "schedule_display".into(),
        Value::String(schedule_display_for_job(&n)),
    );
    n.insert("state".into(), Value::String(effective_job_state(&n)));
    n
}

/// `_job_output_dir` path check reused by removal.
fn position(jobs: &[Job], id: &str) -> Option<usize> {
    jobs.iter()
        .position(|j| j.get("id").and_then(Value::as_str) == Some(id))
}

// --- field normalizers ----------------------------------------------------------------------

/// `_normalize_job_optional_text`: non-str → None, stripped, empty → None.
pub fn optional_text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn normalize_base_url(v: &Value) -> Option<String> {
    v.as_str()
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn str_list(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .map(py_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn normalize_context_from(v: &Value) -> Option<Vec<String>> {
    let list = match v {
        Value::String(s) => vec![Value::String(s.clone())],
        Value::Array(a) => a.clone(),
        _ => return None,
    };
    Some(str_list(&list)).filter(|l| !l.is_empty())
}

fn normalize_failure_deliver(v: &Value) -> Option<String> {
    match v {
        Value::Array(a) => Some(str_list(a).join(",")).filter(|s| !s.is_empty()),
        other => optional_text(other),
    }
}

fn normalize_enabled_toolsets(v: &Value) -> Result<Option<Vec<String>>> {
    match v {
        Value::Null => Ok(None),
        Value::Array(a) => Ok(Some(str_list(a))),
        _ => Err(CronError::Invalid(
            "enabled_toolsets must be a list of toolset names (or [] for none).".into(),
        )),
    }
}

/// `_normalize_workdir`: absolute existing directory, `~` expanded.
pub fn normalize_workdir(v: &Value) -> Result<Option<String>> {
    let raw = match v {
        Value::Null => return Ok(None),
        other => py_str(other),
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let expanded = lifecycle::expand_user(raw);
    if !expanded.is_absolute() {
        return Err(CronError::Invalid(format!(
            "Cron workdir must be an absolute path (got {}). Cron jobs run detached from any shell cwd, so relative paths are ambiguous.",
            py_repr_str(raw)
        )));
    }
    let resolved = std::fs::canonicalize(&expanded).unwrap_or_else(|_| expanded.clone());
    if !resolved.exists() {
        return Err(CronError::Invalid(format!(
            "Cron workdir does not exist: {}",
            resolved.display()
        )));
    }
    if !resolved.is_dir() {
        return Err(CronError::Invalid(format!(
            "Cron workdir is not a directory: {}",
            resolved.display()
        )));
    }
    Ok(Some(resolved.display().to_string()))
}

const REASONING_LEVELS: [&str; 7] = ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/// `_normalize_reasoning_effort`: spelling-only validation.
pub fn normalize_reasoning_effort(v: &Value) -> Result<Option<String>> {
    if v.is_null() {
        return Ok(None);
    }
    let t = py_str(v).trim().to_lowercase();
    if t.is_empty() {
        return Ok(None);
    }
    if matches!(t.as_str(), "none" | "false" | "disabled") {
        return Ok(Some("none".into()));
    }
    if REASONING_LEVELS.contains(&t.as_str()) {
        return Ok(Some(t));
    }
    Err(CronError::Invalid(format!(
        "Invalid reasoning_effort {}. Valid levels: none, minimal, low, medium, high, xhigh, max, ultra (empty string clears the override).",
        py_repr(v)
    )))
}

fn tristate(v: &Value, msg: &str) -> Result<Option<bool>> {
    match v {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        _ => Err(CronError::Invalid(msg.into())),
    }
}

/// `normalize_catch_up`.
pub fn normalize_catch_up(v: &Value) -> Result<Option<bool>> {
    tristate(
        v,
        "catch_up must be true, false, or null (use the default).",
    )
}

/// `normalize_wrap_response`.
pub fn normalize_wrap_response(v: &Value) -> Result<Option<bool>> {
    tristate(
        v,
        "wrap_response must be true, false, or null (inherit cron.wrap_response).",
    )
}

fn opt_value<T: Into<Value>>(v: Option<T>) -> Value {
    v.map_or(Value::Null, Into::into)
}

/// `validate_schedule_knobs`: a valid zone, and `grace_minutes` only on cron schedules.
pub fn validate_schedule_knobs(schedule: &Value, timezone: &Value, grace: &Value) -> Result<()> {
    normalize_timezone(timezone)?;
    if normalize_grace_minutes(grace)?.is_none() {
        return Ok(());
    }
    let kind = schedule.get("kind");
    if kind.and_then(Value::as_str) != Some("cron") {
        return Err(CronError::Invalid(format!(
            "grace_minutes only applies to cron schedules (a fixed wall clock that can be missed); this job's schedule kind is {}.",
            kind.map_or_else(|| "None".into(), py_repr)
        )));
    }
    Ok(())
}

fn oneshot_past_grace_error(run_at: &str) -> CronError {
    CronError::Invalid(format!(
        "Requested one-shot time {run_at} is more than {ONESHOT_GRACE_SECONDS}s in the past and cannot be scheduled."
    ))
}

/// `_next_run_or_reject_past_oneshot`.
fn next_run_or_reject(
    store: &CronStore,
    schedule: &Value,
    label: &str,
    fallback: &str,
    what: &str,
    tz: Option<chrono_tz::Tz>,
) -> Result<Option<String>> {
    let next = compute_next_run(schedule, None, tz, store.clock());
    match schedule.get("kind").and_then(Value::as_str) {
        Some("once") if next.is_none() => {
            let run_at = schedule
                .get("run_at")
                .and_then(Value::as_str)
                .unwrap_or(fallback);
            tracing::warn!(
                "Rejecting one-shot cron job {what}'{label}': run_at {run_at} is outside the {ONESHOT_GRACE_SECONDS}s grace window"
            );
            Err(oneshot_past_grace_error(run_at))
        }
        // croniter raises CroniterBadDateError for an expression with no occurrence (Feb 31).
        Some("cron") if next.is_none() => {
            Err(CronError::Invalid("failed to find next date".into()))
        }
        _ => Ok(next),
    }
}

/// `_claim_is_live`: a well-formed claim aged within `[0, ttl)` whose owner is not provably dead.
pub fn claim_is_live(claim: Option<&Value>, now: &Dt, ttl: f64, store: &CronStore) -> bool {
    let Some(Value::Object(c)) = claim else {
        return false;
    };
    let Some(at) = c
        .get("at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let Some(at) = parse_aware(at, store.clock().profile_zone()) else {
        return false;
    };
    let age = elapsed_seconds(now, &at);
    (0.0..ttl).contains(&age) && !crate::procs::claim_owner_is_dead(c)
}

/// One-shot `run_claim` TTL from `HERMES_CRON_TIMEOUT`.
pub fn oneshot_run_claim_ttl_seconds(store: &CronStore) -> f64 {
    let t = store.settings().inactivity_timeout;
    if t <= 0.0 {
        ONESHOT_RUN_CLAIM_TTL_SECONDS
    } else {
        (t * ledger::CLAIM_TTL_INACTIVITY_HEADROOM).max(ONESHOT_RUN_CLAIM_TTL_SECONDS)
    }
}

/// Options of [`CronStore::create_job`] (upstream `create_job` keyword arguments). Loosely typed
/// fields take any JSON so validation and messages match upstream's.
#[derive(Debug, Clone, Default)]
pub struct CreateJob {
    pub prompt: Option<String>,
    pub schedule: String,
    pub name: Option<String>,
    pub repeat: Value,
    pub deliver: Option<String>,
    pub origin: Option<Value>,
    pub skill: Option<String>,
    pub skills: Option<Value>,
    pub model: Value,
    pub provider: Value,
    pub base_url: Value,
    pub script: Value,
    pub context_from: Value,
    pub enabled_toolsets: Value,
    pub workdir: Value,
    pub no_agent: bool,
    pub attach_to_session: Option<bool>,
    pub monitor_script: Value,
    pub monitor_url: Value,
    pub reasoning_effort: Value,
    pub failure_deliver: Value,
    pub catch_up: Value,
    pub paused: bool,
    pub paused_reason: Option<String>,
    pub pinned: bool,
    pub interpreter: Value,
    pub timezone: Value,
    pub grace_minutes: Value,
    pub wrap_response: Value,
}

/// Arguments of [`CronStore::mark_job_run`].
#[derive(Debug, Clone, Default)]
pub struct MarkRun {
    pub success: bool,
    pub error: Option<String>,
    pub delivery_error: Option<String>,
    pub status: Option<String>,
    pub expected_fire_owner: Option<String>,
    pub execution_id: Option<String>,
    pub model_unreachable: bool,
    pub storage_busy: bool,
    pub ladder_rung: bool,
    pub quota_hold_seconds: Option<f64>,
    pub recover_consumed_fire: bool,
    pub silent: bool,
}

/// Options of [`CronStore::claim_job_for_fire`].
#[derive(Debug, Clone)]
pub struct ClaimOpts {
    pub ttl_seconds: f64,
    pub force: bool,
    pub manual: bool,
    pub occurrence: Option<String>,
}

impl Default for ClaimOpts {
    fn default() -> Self {
        ClaimOpts {
            ttl_seconds: FIRE_CLAIM_TTL_SECONDS,
            force: false,
            manual: false,
            occurrence: None,
        }
    }
}

/// `cancel_run` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelResult {
    pub cancelled: bool,
    pub execution_id: Option<String>,
    pub detail: String,
}

/// Cancel markers (`cron/cancellation.py`): `<cron>/cancels/<execution_id>.cancel`.
pub mod cancel {
    use super::*;

    const DEFAULT_REASON: &str = "cancelled on request (hermes cron cancel)";
    const MARKER_TTL_SECONDS: u64 = 24 * 3600;

    fn marker(store: &CronStore, execution_id: &str) -> Option<PathBuf> {
        let id = execution_id.trim();
        (!id.is_empty() && !id.contains(['/', '\\']) && id != "." && id != "..").then(|| {
            store
                .cron_dir()
                .join("cancels")
                .join(format!("{id}.cancel"))
        })
    }

    /// `request_cancel`: first reason wins.
    pub fn request_cancel(
        store: &CronStore,
        execution_id: &str,
        reason: Option<&str>,
    ) -> Result<PathBuf> {
        let path = marker(store, execution_id).ok_or_else(|| {
            CronError::Invalid(format!(
                "Not a usable execution id: {}",
                py_repr_str(execution_id)
            ))
        })?;
        let dir = path.parent().expect("marker has a parent");
        std::fs::create_dir_all(dir)?;
        if !path.exists() {
            let body = reason.unwrap_or(DEFAULT_REASON).trim().to_owned();
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                use std::io::Write;
                let _ = f.write_all(body.as_bytes());
            }
        }
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let stale = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age.as_secs() > MARKER_TTL_SECONDS);
                if stale {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Ok(path)
    }

    pub fn cancel_requested(store: &CronStore, execution_id: &str) -> bool {
        marker(store, execution_id).is_some_and(|p| p.exists())
    }

    /// The recorded reason (default when empty/unreadable).
    pub fn cancel_reason(store: &CronStore, execution_id: &str) -> String {
        marker(store, execution_id)
            .and_then(|p| hermes_core::fsutil::read_utf8_sig(&p).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_REASON.into())
    }

    pub fn clear_cancel(store: &CronStore, execution_id: &str) {
        if let Some(p) = marker(store, execution_id) {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl CronStore {
    /// `_with_job`: run `f(txn, jobs, index)` on the first record with `id` under the jobs lock.
    fn with_job<T>(
        &self,
        id: &str,
        f: impl FnOnce(&mut JobsTxn<'_>, &mut Vec<Job>, usize) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut txn = self.lock_jobs()?;
        let mut jobs = txn.load()?;
        match position(&jobs, id) {
            Some(i) => f(&mut txn, &mut jobs, i).map(Some),
            None => Ok(None),
        }
    }

    /// `_main_model_pin`: `(provider, model)` of the main agent from config.yaml.
    /// ponytail: provider from `model.provider` rather than the runtime resolution ladder;
    /// upgrade path: let the caller pass the resolved route.
    fn main_model_pin(&self) -> (Option<String>, Option<String>) {
        let Ok(cfg) = hermes_core::config::Config::load(self.home()) else {
            return (None, None);
        };
        let model_cfg = cfg.get("model").cloned().unwrap_or(Value::Null);
        let model = match &model_cfg {
            Value::Object(m) => m
                .get("default")
                .filter(|v| truthy(Some(v)))
                .or_else(|| m.get("model"))
                .and_then(optional_text),
            other => optional_text(other),
        };
        let Some(model) = model else {
            return (None, None);
        };
        let provider = model_cfg
            .get("provider")
            .and_then(optional_text)
            .map(|p| p.to_lowercase());
        (provider, Some(model))
    }

    /// `create_job`: validate, compute the first run and append the record.
    pub fn create_job(&self, o: CreateJob) -> Result<Job> {
        if o.paused_reason.is_some() && !o.paused {
            return Err(CronError::Invalid(
                "paused_reason requires paused=True.".into(),
            ));
        }
        let tz_name = normalize_timezone(&o.timezone)?;
        let tz = tz_name.as_deref().and_then(crate::clock::Zone::iana);
        let parsed = Value::Object(parse_schedule(&o.schedule, tz, self.clock())?);
        let kind = parsed["kind"].as_str().unwrap_or("").to_owned();
        let mut repeat = normalize_repeat_value(&o.repeat)?;
        if kind == "once" && repeat.is_none() {
            repeat = Some(1);
        }
        let deliver = o.deliver.clone().unwrap_or_else(|| {
            if o.origin.as_ref().is_some_and(|v| truthy(Some(v))) {
                "origin"
            } else {
                "local"
            }
            .into()
        });
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        let now = self.now_iso();

        let mut model = optional_text(&o.model);
        let mut provider = optional_text(&o.provider);
        let base_url = normalize_base_url(&o.base_url);
        let script = optional_text(&o.script);
        let monitor_script = optional_text(&o.monitor_script);
        let monitor_url = optional_text(&o.monitor_url);
        let toolsets = normalize_enabled_toolsets(&o.enabled_toolsets)?;
        let workdir = normalize_workdir(&o.workdir)?;
        let context_from = normalize_context_from(&o.context_from);
        let failure_deliver = normalize_failure_deliver(&o.failure_deliver);
        let interpreter = optional_text(&o.interpreter);
        let grace = normalize_grace_minutes(&o.grace_minutes)?;
        let catch_up = normalize_catch_up(&o.catch_up)?;
        let wrap = normalize_wrap_response(&o.wrap_response)?;
        let skills_value = o.skills.clone();
        let skill_value = o.skill.clone().map(Value::String);
        let skills = normalize_skill_list(skill_value.as_ref(), skills_value.as_ref());
        let reasoning = normalize_reasoning_effort(&o.reasoning_effort)?;

        lifecycle::validate_job_mode_invariants(
            self.home(),
            self.display_home(),
            monitor_script.as_deref(),
            monitor_url.as_deref(),
            o.no_agent,
            script.as_deref(),
        )?;
        validate_schedule_knobs(&parsed, &opt_value(tz_name.clone()), &opt_value(grace))?;
        let prompt = o.prompt.clone().unwrap_or_default().trim().to_owned();
        if prompt.is_empty() && script.is_none() && skills.is_empty() {
            return Err(CronError::Invalid(EMPTY_PAYLOAD_ERROR.into()));
        }
        lifecycle::check_gateway_lifecycle(self.home(), &prompt, script.as_deref())?;
        let label_source = [
            Some(prompt.clone()).filter(|p| !p.is_empty()),
            skills.first().cloned(),
            script.clone().filter(|_| o.no_agent),
        ]
        .into_iter()
        .flatten()
        .next()
        .unwrap_or_else(|| "cron job".into());
        let name = o.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| {
            label_source
                .chars()
                .take(50)
                .collect::<String>()
                .trim()
                .to_owned()
        });
        if o.pinned && model.is_none() {
            (provider, model) = self.main_model_pin();
        }
        let next = next_run_or_reject(self, &parsed, &name, &o.schedule, "", tz)?;
        let display = parsed
            .get("display")
            .cloned()
            .unwrap_or_else(|| Value::String(o.schedule.clone()));
        let paused_reason = o.paused.then(|| {
            let r = o
                .paused_reason
                .clone()
                .unwrap_or_default()
                .trim()
                .to_owned();
            if r.is_empty() {
                "Created paused; awaiting operator approval.".to_owned()
            } else {
                r
            }
        });
        let mut job = crate::schedule::obj(json!({
            "id": id,
            "name": name,
            "prompt": prompt,
            "skills": skills,
            "skill": skills.first(),
            "model": model,
            "provider": provider,
            "base_url": base_url,
            "script": script,
            "no_agent": o.no_agent,
            "monitor_script": monitor_script,
            "monitor_url": monitor_url,
            "monitor_state": null,
            "context_from": context_from,
            "schedule": parsed,
            "schedule_display": display,
            "repeat": {"times": repeat, "completed": 0},
            "enabled": !o.paused,
            "state": if o.paused { "paused" } else { "scheduled" },
            "paused_at": if o.paused { Value::String(now.clone()) } else { Value::Null },
            "paused_reason": paused_reason,
            "created_at": now,
            "next_run_at": if o.paused { None } else { next },
            "last_run_at": null,
            "last_status": null,
            "last_error": null,
            "last_delivery_error": null,
            "last_delivery_unverified": null,
            "last_failure": null,
            "failure_streak": 0,
            "deliver": deliver,
            "origin": o.origin.clone().unwrap_or(Value::Null),
            "enabled_toolsets": toolsets,
            "workdir": workdir,
        }));
        let optional: [(&str, Value); 8] = [
            ("attach_to_session", opt_value(o.attach_to_session)),
            ("reasoning_effort", opt_value(reasoning)),
            ("failure_deliver", opt_value(failure_deliver)),
            ("interpreter", opt_value(interpreter)),
            ("timezone", opt_value(tz_name)),
            ("grace_minutes", opt_value(grace)),
            ("catch_up", opt_value(catch_up)),
            ("wrap_response", opt_value(wrap)),
        ];
        for (k, v) in optional {
            if !v.is_null() {
                job.insert(k.into(), v);
            }
        }
        let mut txn = self.lock_jobs()?;
        let mut jobs = txn.load()?;
        jobs.push(job.clone());
        txn.save(jobs, &[], false)?;
        Ok(job)
    }

    /// `get_job`: normalized record by exact id.
    pub fn get_job(&self, id: &str) -> Result<Option<Job>> {
        Ok(self
            .load_jobs()?
            .iter()
            .find(|j| j.get("id").and_then(Value::as_str) == Some(id))
            .map(normalize_job_record))
    }

    /// `resolve_job_ref`: exact id wins, then a unique case-insensitive name.
    pub fn resolve_job_ref(&self, r: &str) -> Result<Option<Job>> {
        if r.is_empty() {
            return Ok(None);
        }
        let jobs = self.load_jobs()?;
        if let Some(j) = jobs
            .iter()
            .find(|j| j.get("id").and_then(Value::as_str) == Some(r))
        {
            return Ok(Some(normalize_job_record(j)));
        }
        let lower = r.to_lowercase();
        let matches: Vec<Job> = jobs
            .iter()
            .filter(|j| text(j, "name").to_lowercase() == lower)
            .map(normalize_job_record)
            .collect();
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.into_iter().next()),
            n => {
                let ids: Vec<String> = matches.iter().map(job_id).collect();
                Err(CronError::Ambiguous {
                    message: format!(
                        "Job name '{r}' is ambiguous — matches {n} jobs: {}. Use the job ID instead.",
                        ids.join(", ")
                    ),
                    matches,
                })
            }
        }
    }

    /// `list_jobs`: normalized records (enabled only unless `include_disabled`) with
    /// `latest_execution` / `live_execution` attached.
    pub fn list_jobs(&self, include_disabled: bool) -> Result<Vec<Job>> {
        let mut jobs: Vec<Job> = self.load_jobs()?.iter().map(normalize_job_record).collect();
        if !include_disabled {
            jobs.retain(enabled);
        }
        let ids: Vec<String> = jobs.iter().map(job_id).collect();
        let latest = ledger::latest_executions(self, &ids).unwrap_or_default();
        let live = ledger::live_executions(self, &ids).unwrap_or_default();
        for job in &mut jobs {
            let id = job_id(job);
            job.insert(
                "latest_execution".into(),
                latest.get(&id).cloned().unwrap_or(Value::Null),
            );
            job.insert(
                "live_execution".into(),
                live.get(&id).cloned().unwrap_or(Value::Null),
            );
        }
        Ok(jobs)
    }

    fn reject_terminal_activation(job: &Job, updated: &Job, id: &str) -> Result<()> {
        let st = updated.get("state").and_then(Value::as_str);
        if is_terminal_job(job)
            && !is_recoverable_error_job(job)
            && (!matches!(st, Some("completed" | "error"))
                || updated.get("enabled") == Some(&Value::Bool(true))
                || updated.get("next_run_at").is_some_and(|v| !v.is_null()))
        {
            let name = job.get("name").map_or_else(|| id.to_owned(), py_str);
            return Err(CronError::Invalid(format!(
                "Cannot activate terminal cron job '{name}' through update_job; use cron resume --run-now or --at."
            )));
        }
        Ok(())
    }

    fn rederive_repeat(&self, job: &Job, updates: &mut Job) -> Result<()> {
        if !updates.contains_key("schedule") || updates.contains_key("repeat") {
            return Ok(());
        }
        if let Some(Value::String(s)) = updates.get("schedule").cloned() {
            let tz = zone_for_value(updates.get("timezone").or(job.get("timezone")));
            updates.insert(
                "schedule".into(),
                Value::Object(parse_schedule(&s, tz, self.clock())?),
            );
        }
        let old_kind = schedule_kind(job).map(str::to_owned);
        let new_kind = updates["schedule"]
            .get("kind")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if old_kind == new_kind {
            return Ok(());
        }
        let mut repeat = job
            .get("repeat")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let times = repeat.get("times").cloned().unwrap_or(Value::Null);
        if new_kind.as_deref() == Some("once") && times.is_null() {
            repeat.insert("times".into(), json!(1));
        } else if new_kind.as_deref() != Some("once")
            && old_kind.as_deref() == Some("once")
            && times == json!(1)
        {
            repeat.insert("times".into(), Value::Null);
        } else {
            return Ok(());
        }
        repeat.entry("completed").or_insert(json!(0));
        updates.insert("repeat".into(), Value::Object(repeat));
        Ok(())
    }

    fn normalize_updates(job: &Job, updates: &mut Job) -> Result<()> {
        let set = |u: &mut Job, k: &str, v: Value| {
            u.insert(k.into(), v);
        };
        if let Some(v) = updates.get("enabled_toolsets").cloned() {
            set(
                updates,
                "enabled_toolsets",
                opt_value(normalize_enabled_toolsets(&v)?),
            );
        }
        if let Some(v) = updates.get("workdir").cloned() {
            let cleared = matches!(&v, Value::Null | Value::Bool(false)) || v.as_str() == Some("");
            set(
                updates,
                "workdir",
                if cleared {
                    Value::Null
                } else {
                    opt_value(normalize_workdir(&v)?)
                },
            );
        }
        for k in ["monitor_script", "monitor_url", "interpreter"] {
            if let Some(v) = updates.get(k).cloned() {
                set(updates, k, opt_value(optional_text(&v)));
            }
        }
        if let Some(v) = updates.get("reasoning_effort").cloned() {
            set(
                updates,
                "reasoning_effort",
                opt_value(normalize_reasoning_effort(&v)?),
            );
        }
        if let Some(v) = updates.get("timezone").cloned() {
            set(updates, "timezone", opt_value(normalize_timezone(&v)?));
        }
        if let Some(v) = updates.get("grace_minutes").cloned() {
            set(
                updates,
                "grace_minutes",
                opt_value(normalize_grace_minutes(&v)?),
            );
        }
        if let Some(v) = updates.get("catch_up").cloned() {
            set(updates, "catch_up", opt_value(normalize_catch_up(&v)?));
        }
        if let Some(v) = updates.get("wrap_response").cloned() {
            set(
                updates,
                "wrap_response",
                opt_value(normalize_wrap_response(&v)?),
            );
        }
        if let Some(rp) = updates.get("repeat").cloned() {
            let completed = job
                .get("repeat")
                .and_then(|r| r.get("completed"))
                .cloned()
                .unwrap_or(json!(0));
            let repeat = match rp {
                Value::Object(mut m) => {
                    let times = normalize_repeat_value(m.get("times").unwrap_or(&Value::Null))?;
                    m.insert("times".into(), opt_value(times));
                    m.entry("completed").or_insert(completed);
                    Value::Object(m)
                }
                other => json!({"times": normalize_repeat_value(&other)?, "completed": completed}),
            };
            set(updates, "repeat", repeat);
        }
        Ok(())
    }

    fn apply_pin_update(&self, job: &Job, updates: &mut Job) {
        let Some(pinned) = updates.shift_remove("pinned") else {
            return;
        };
        if updates.contains_key("model") {
            return;
        }
        let (provider, model) = if truthy(Some(&pinned)) {
            if optional_text(job.get("model").unwrap_or(&Value::Null)).is_some() {
                return;
            }
            self.main_model_pin()
        } else {
            (None, None)
        };
        updates.insert("provider".into(), opt_value(provider));
        updates.insert("model".into(), opt_value(model));
    }

    /// `_apply_schedule_update`.
    fn apply_schedule_update(&self, updated: &mut Job, updates: &Job, id: &str) -> Result<()> {
        if let Some(Value::String(s)) = updated.get("schedule").cloned() {
            let parsed = parse_schedule(&s, zone_for_job(updated), self.clock())?;
            updated.insert("schedule".into(), Value::Object(parsed));
        }
        let schedule = updated["schedule"].clone();
        let display = updates
            .get("schedule_display")
            .cloned()
            .or_else(|| schedule.get("display").cloned())
            .or_else(|| updated.get("schedule_display").cloned())
            .unwrap_or(Value::Null);
        updated.insert("schedule_display".into(), display);
        if !state_is(updated, "paused") {
            let label = updated.get("name").map_or_else(|| id.to_owned(), py_str);
            let next = next_run_or_reject(
                self,
                &schedule,
                &label,
                &schedule.to_string(),
                "update ",
                zone_for_job(updated),
            )?;
            updated.insert("next_run_at".into(), opt_value(next));
        }
        Ok(())
    }

    fn fill_missing_next_run(&self, updated: &mut Job) -> Result<()> {
        if !enabled(updated) || state_is(updated, "paused") || truthy(updated.get("next_run_at")) {
            return Ok(());
        }
        let schedule = updated.get("schedule").cloned().unwrap_or(Value::Null);
        let next = compute_next_run(&schedule, None, zone_for_job(updated), self.clock());
        if next.is_none() && schedule.get("kind").and_then(Value::as_str) == Some("once") {
            let run_at = schedule
                .get("run_at")
                .map_or_else(|| "unknown".into(), py_str);
            return Err(CronError::Invalid(format!(
                "Requested one-shot time {run_at} is in the past (grace window: {ONESHOT_GRACE_SECONDS}s) and cannot be scheduled."
            )));
        }
        updated.insert("next_run_at".into(), opt_value(next));
        Ok(())
    }

    /// `update_job`: merge `updates` into the record, re-deriving schedule fields; `None` when
    /// the id is unknown.
    pub fn update_job(&self, id: &str, updates: Job) -> Result<Option<Job>> {
        if updates.contains_key("id") {
            return Err(CronError::Invalid(
                "Cron job field(s) cannot be updated: id".into(),
            ));
        }
        self.with_job(id, |txn, jobs, i| {
            let job = jobs[i].clone();
            let mut updates = updates;
            self.rederive_repeat(&job, &mut updates)?;
            Self::normalize_updates(&job, &mut updates)?;
            self.apply_pin_update(&job, &mut updates);
            let mut merged = job.clone();
            for (k, v) in &updates {
                merged.insert(k.clone(), v.clone());
            }
            let mut updated = apply_skill_fields(&merged);
            Self::reject_terminal_activation(&job, &updated, id)?;
            let has = |k: &str| updates.contains_key(k);
            if ["monitor_script", "monitor_url", "no_agent", "script"]
                .iter()
                .any(|k| has(k))
            {
                lifecycle::validate_job_mode_invariants(
                    self.home(),
                    self.display_home(),
                    optional_text(updated.get("monitor_script").unwrap_or(&Value::Null)).as_deref(),
                    optional_text(updated.get("monitor_url").unwrap_or(&Value::Null)).as_deref(),
                    truthy(updated.get("no_agent")),
                    optional_text(updated.get("script").unwrap_or(&Value::Null)).as_deref(),
                )?;
            }
            if PAYLOAD_FIELDS.iter().any(|k| has(k)) && job_payload_is_empty(&updated) {
                return Err(CronError::Invalid(EMPTY_PAYLOAD_ERROR.into()));
            }
            if has("timezone") || has("grace_minutes") {
                validate_schedule_knobs(
                    updated.get("schedule").unwrap_or(&Value::Null),
                    updated.get("timezone").unwrap_or(&Value::Null),
                    updated.get("grace_minutes").unwrap_or(&Value::Null),
                )?;
                prune_inherited_knobs(&mut updated);
            }
            if has("schedule") {
                self.apply_schedule_update(&mut updated, &updates, id)?;
                quota_hold::clear_state(&mut updated);
            } else if has("timezone") && !state_is(&updated, "paused") {
                let schedule = updated.get("schedule").cloned().unwrap_or(Value::Null);
                if let Some(next) =
                    compute_next_run(&schedule, None, zone_for_job(&updated), self.clock())
                {
                    updated.insert("next_run_at".into(), Value::String(next));
                }
            }
            if ["schedule", "next_run_at", "enabled", "state", "timezone"]
                .iter()
                .any(|k| has(k))
            {
                updated.shift_remove("pending_slot");
            }
            self.fill_missing_next_run(&mut updated)?;
            Self::reject_terminal_activation(&job, &updated, id)?;
            jobs[i] = updated.clone();
            txn.save(std::mem::take(jobs), &[], false)?;
            Ok(normalize_job_record(&updated))
        })
    }

    fn resolve_or_none(&self, r: &str) -> Result<Option<Job>> {
        self.resolve_job_ref(r)
    }

    /// `pause_job` (id or name). `skip_missed`: the first resume starts at the next future slot.
    pub fn pause_job(
        &self,
        r: &str,
        reason: Option<&str>,
        skip_missed: bool,
    ) -> Result<Option<Job>> {
        let Some(job) = self.resolve_or_none(r)? else {
            return Ok(None);
        };
        if is_terminal_job(&job) && !is_recoverable_error_job(&job) {
            return Err(CronError::Invalid(format!(
                "Cannot pause '{}': it has finished and has no scheduled runs left.",
                label(&job)
            )));
        }
        let mut u = crate::schedule::obj(json!({
            "enabled": false, "state": "paused", "paused_at": self.now_iso(), "paused_reason": reason,
        }));
        if skip_missed {
            u.insert(SKIP_MISSED_ON_RESUME.into(), Value::Bool(true));
        }
        self.update_job(&job_id(&job), u)
    }

    /// `resume_job` (id or name): a slot that elapsed while paused stays due (late/catch-up
    /// policy decides); one-shots and future instants recompute.
    pub fn resume_job(&self, r: &str) -> Result<Option<Job>> {
        let Some(job) = self.resolve_or_none(r)? else {
            return Ok(None);
        };
        let now = self.clock().now();
        let profile = self.clock().profile_zone();
        let stored = opt_str(&job, "next_run_at").filter(|s| !s.is_empty());
        let stored_dt = stored.as_deref().and_then(|s| parse_aware(s, profile));
        let skip = truthy(job.get(SKIP_MISSED_ON_RESUME));
        let schedule = job.get("schedule").cloned().unwrap_or(Value::Null);
        let next = if is_recurring(&job) && !skip && stored_dt.is_some_and(|d| d <= now) {
            tracing::info!(
                "Job '{}' resumed with occurrence {} that elapsed while paused kept due; the next tick fires it (late/catch-up) or logs the skip.",
                label(&job),
                stored.as_deref().unwrap_or("")
            );
            stored
        } else {
            compute_next_run(&schedule, None, zone_for_job(&job), self.clock())
        };
        let next_dt = next.as_deref().and_then(|s| parse_aware(s, profile));
        if schedule_kind(&job) == Some("once")
            && (next.is_none() || (skip && next_dt.is_some_and(|d| d <= now)))
        {
            let run_at = schedule
                .get("run_at")
                .map_or_else(|| "unknown".into(), py_str);
            return Err(CronError::Invalid(format!(
                "Cannot resume: one-shot time {run_at} is in the past (grace window: {}s) and will never fire.",
                if skip { 0 } else { ONESHOT_GRACE_SECONDS }
            )));
        }
        let mut u = crate::schedule::obj(json!({
            "enabled": true, "state": "scheduled", "paused_at": null, "paused_reason": null, "next_run_at": next,
        }));
        if skip {
            u.insert(SKIP_MISSED_ON_RESUME.into(), Value::Null);
            u.insert(
                SKIP_MISSED_RESUMED_AT.into(),
                Value::String(isoformat(&now)),
            );
        }
        self.update_job(&job_id(&job), u)
    }

    /// `trigger_job` (run-now on the next tick): an extra fire; `extra_prompt` applies once.
    pub fn trigger_job(&self, r: &str, extra_prompt: Option<&str>) -> Result<Option<Job>> {
        let Some(job) = self.resolve_or_none(r)? else {
            return Ok(None);
        };
        if is_terminal_job(&job) {
            let name = label(&job);
            return Err(CronError::Invalid(format!(
                "Cannot run: job '{name}' is {} (terminal). Create a new occurrence with 'hermes cron resume {name} --run-now' or '--at <ISO-8601>'.",
                text(&job, "state")
            )));
        }
        let at = self.now_iso();
        let mut u = crate::schedule::obj(json!({
            "enabled": true, "state": "scheduled", "paused_at": null, "paused_reason": null,
            "next_run_at": at, "manual_run_at": at,
        }));
        u.insert(
            extra_fire::RESTORE_KEY.into(),
            extra_fire::restore_target(&job),
        );
        u.insert(
            "manual_run_prompt".into(),
            opt_value(extra_prompt.filter(|p| !p.is_empty()).map(str::to_owned)),
        );
        if truthy(job.get(SKIP_MISSED_ON_RESUME)) {
            u.insert(SKIP_MISSED_ON_RESUME.into(), Value::Null);
        }
        self.update_job(&job_id(&job), u)
    }

    /// `rearm_oneshot`: re-arm a completed one-shot as a new occurrence.
    pub fn rearm_oneshot(&self, r: &str, run_at: &str) -> Result<Option<Job>> {
        let Some(job) = self.resolve_or_none(r)? else {
            return Ok(None);
        };
        let tz = zone_for_job(&job);
        let parsed = Value::Object(parse_schedule(run_at, tz, self.clock())?);
        if parsed["kind"] != "once" {
            return Err(CronError::Invalid(REARM_RECURRING_ERROR.into()));
        }
        let Some(next) = compute_next_run(&parsed, None, tz, self.clock()) else {
            return Err(oneshot_past_grace_error(
                parsed["run_at"].as_str().unwrap_or(run_at),
            ));
        };
        self.with_job(&job_id(&job), |txn, jobs, i| {
            let now = self.clock().now();
            let j = &mut jobs[i];
            if claim_is_live(
                j.get("run_claim"),
                &now,
                oneshot_run_claim_ttl_seconds(self),
                self,
            ) {
                return Err(CronError::Invalid(
                    "Cannot re-arm one-shot over a live run claim.".into(),
                ));
            }
            if claim_is_live(j.get("fire_claim"), &now, FIRE_CLAIM_TTL_SECONDS, self) {
                return Err(CronError::Invalid(
                    "Cannot re-arm one-shot over a live fire claim.".into(),
                ));
            }
            if schedule_kind(j) != Some("once") {
                return Err(CronError::Invalid(REARM_RECURRING_ERROR.into()));
            }
            let mut repeat = j
                .get("repeat")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            repeat.insert("completed".into(), json!(0));
            j.insert("schedule".into(), parsed.clone());
            j.insert(
                "schedule_display".into(),
                parsed
                    .get("display")
                    .cloned()
                    .unwrap_or_else(|| json!(run_at)),
            );
            j.insert("repeat".into(), Value::Object(repeat));
            j.insert("run_claim".into(), Value::Null);
            j.insert("fire_claim".into(), Value::Null);
            activate_job_record(j);
            j.insert("next_run_at".into(), Value::String(next.clone()));
            let out = normalize_job_record(j);
            txn.save(std::mem::take(jobs), &[], false)?;
            Ok(out)
        })
    }

    /// `remove_job` (id or name). `from_own_run`: the caller is that job's own run (the
    /// `cronjob` tool inside a cron session) — its final delivery stays allowed; any other
    /// removal cancels the job's live run.
    pub fn remove_job(&self, r: &str, from_own_run: bool) -> Result<bool> {
        let Some(job) = self.resolve_or_none(r)? else {
            return Ok(false);
        };
        let id = job_id(&job);
        {
            let mut txn = self.lock_jobs()?;
            let mut jobs = txn.load()?;
            let before = jobs.len();
            jobs.retain(|j| j.get("id").and_then(Value::as_str) != Some(id.as_str()));
            if jobs.len() == before {
                return Ok(false);
            }
            let out_dir = self.job_output_dir(&id)?;
            txn.save(jobs, std::slice::from_ref(&id), false)?;
            if from_own_run {
                self.mark_self_removed(&id);
            } else {
                self.cancel_job_run(&id, Some("job removed while running"))?;
            }
            if out_dir.exists() {
                std::fs::remove_dir_all(&out_dir)?;
            }
        }
        if let Err(e) = crate::notepad::clear_notepad(self, &id) {
            tracing::debug!("Failed to clear notepad for removed job {id}: {e}");
        }
        Ok(true)
    }

    /// `cancel_job_run`: stop the job's live run; its schedule is untouched.
    pub fn cancel_job_run(&self, id: &str, reason: Option<&str>) -> Result<CancelResult> {
        let Some(record) = ledger::cancellable_execution(self, id)? else {
            return Ok(CancelResult {
                cancelled: false,
                execution_id: None,
                detail: "No run of this job is in flight — nothing to cancel.".into(),
            });
        };
        let eid = record["id"].as_str().unwrap_or("").to_owned();
        cancel::request_cancel(self, &eid, reason)?;
        Ok(CancelResult {
            cancelled: true,
            execution_id: Some(eid),
            detail: "Cancel requested; the run stops at its next cancel check.".into(),
        })
    }

    fn set_alert_flag(&self, id: &str, field: &str, value: bool) -> Result<bool> {
        Ok(self
            .with_job(id, |txn, jobs, i| {
                let prior = truthy(jobs[i].get(field));
                if value {
                    jobs[i].insert(field.into(), Value::Bool(true));
                } else {
                    jobs[i].shift_remove(field);
                }
                if prior != value {
                    txn.save(std::mem::take(jobs), &[], false)?;
                }
                Ok(prior)
            })?
            .unwrap_or(false))
    }

    /// `mark_preflight_alerted`: true if it already was.
    pub fn mark_preflight_alerted(&self, id: &str) -> Result<bool> {
        self.set_alert_flag(id, "preflight_alerted", true)
    }

    pub fn clear_preflight_alerted(&self, id: &str) -> Result<()> {
        self.set_alert_flag(id, "preflight_alerted", false)
            .map(|_| ())
    }

    /// `note_fire_forward_failure`: durably record a fire that could not reach the runner.
    pub fn note_fire_forward_failure(&self, id: &str, detail: &str) -> Result<bool> {
        let at = self.now_iso();
        Ok(self
            .with_job(id, |txn, jobs, i| {
                let d: String = sanitize_persisted_error(Some(detail))
                    .unwrap_or_default()
                    .chars()
                    .take(500)
                    .collect();
                jobs[i].insert("last_fire_error".into(), json!({"at": at, "detail": d}));
                txn.save(std::mem::take(jobs), &[], false)?;
                Ok(true)
            })?
            .unwrap_or(false))
    }

    /// `mark_job_run`: record one completed run under the fire fence; false when the fence
    /// can't be taken, the job is missing, or `expected_fire_owner` lost the claim.
    pub fn mark_job_run(&self, id: &str, m: &MarkRun) -> Result<bool> {
        let Some(_fence) = self.fire_fence(id) else {
            return Ok(false);
        };
        let found = self.with_job(id, |txn, jobs, i| {
            let job = &mut jobs[i];
            if let Some(eid) = &m.execution_id
                && job
                    .get("canonical_completions")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(eid)))
                {
                    return Ok(true);
                }
            if let Some(owner) = &m.expected_fire_owner {
                let holder = job.get("fire_claim").and_then(|c| c.get("by")).and_then(Value::as_str);
                if holder != Some(owner.as_str()) {
                    tracing::warn!("mark_job_run: job_id {id} fire claim owner changed; discarding stale completion");
                    return Ok(false);
                }
            }
            let now = self.now_iso();
            let extra = extra_fire::is_extra(job);
            let held = if extra { extra_fire::held_markers(job) } else { Map::new() };
            record_run_outcome(job, m, &now);
            for (k, v) in held {
                job.insert(k, v);
            }
            if let Some(eid) = &m.execution_id {
                // ponytail: no admission journals in this port, so earlier completion ids are
                // never replayable (`replayable_completions` keeps none); the latest stays last.
                job.insert("canonical_completions".into(), json!([eid]));
            }
            if extra {
                extra_fire::settle(job, &now, self);
            } else {
                advance_after_run(job, &now, m.ladder_rung, self);
            }
            if !m.success && (m.model_unreachable || m.storage_busy) && !is_terminal_job(job) {
                let cause = if m.storage_busy { retry::STORAGE_BUSY_CAUSE } else { retry::MODEL_UNREACHABLE_CAUSE };
                retry::plan_retry(job, cause, self);
            } else {
                retry::clear_state(job);
            }
            match m.quota_hold_seconds.filter(|s| *s != 0.0) {
                Some(s) if !m.success && !is_terminal_job(job) => {
                    quota_hold::plan_hold(job, s, m.recover_consumed_fire, self);
                }
                _ => quota_hold::clear_state(job),
            }
            for j in jobs.iter_mut() {
                scrub_retained_stamps(j);
            }
            txn.save(std::mem::take(jobs), &[], false)?;
            Ok(true)
        })?;
        if found.is_none() {
            tracing::warn!("mark_job_run: job_id {id} not found, skipping save");
        }
        Ok(found.unwrap_or(false))
    }

    /// `claim_dispatch`: commit a finite one-shot's dispatch before its side effect.
    pub fn claim_dispatch(&self, id: &str) -> Result<bool> {
        let claimed = self.with_job(id, |txn, jobs, i| {
            let job = &mut jobs[i];
            let times = job.get("repeat").and_then(|r| r.get("times")).and_then(Value::as_i64);
            if schedule_kind(job) != Some("once") || times.is_none_or(|t| t <= 0) || extra_fire::is_extra(job) {
                return Ok(true);
            }
            let times = times.unwrap_or(0);
            let completed = job.get("repeat").and_then(|r| r.get("completed")).and_then(Value::as_i64).unwrap_or(0);
            let name = label(job);
            if completed >= times {
                if job.get("last_run_at").is_some_and(|v| !v.is_null()) {
                    complete_job_record(job);
                    txn.save(std::mem::take(jobs), &[], false)?;
                    tracing::info!("Job '{name}': dispatch limit reached ({completed}/{times}) — marking completed");
                    return Ok(false);
                }
                let removed = jobs.remove(i);
                txn.save(std::mem::take(jobs), &[id.to_owned()], false)?;
                write_wedged(self, &removed);
                tracing::info!("Job '{name}': dispatch limit reached ({completed}/{times}) — removing");
                return Ok(false);
            }
            if let Some(Value::Object(r)) = job.get_mut("repeat") {
                r.insert("completed".into(), json!(completed + 1));
            }
            txn.save(std::mem::take(jobs), &[], false)?;
            Ok(true)
        })?;
        Ok(claimed.unwrap_or(true))
    }

    /// `advance_next_runs`: pre-run advance of the recurring due set (at-most-once).
    pub fn advance_next_runs(&self, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut txn = self.lock_jobs()?;
        let mut jobs = txn.load()?;
        let now = self.now_iso();
        let mut advanced = 0;
        for job in &mut jobs {
            let id = job_id(job);
            if !ids.contains(&id)
                || (is_terminal_job(job) && !is_recoverable_error_job(job))
                || !is_recurring(job)
                || extra_fire::queued(job)
            {
                continue;
            }
            let next = compute_next_run(
                &job["schedule"],
                Some(&now),
                zone_for_job(job),
                self.clock(),
            );
            if let Some(n) = next
                && job.get("next_run_at").and_then(Value::as_str) != Some(n.as_str())
            {
                job.insert("next_run_at".into(), Value::String(n));
                advanced += 1;
            }
        }
        if advanced > 0 {
            txn.save(jobs, &[], false)?;
        }
        Ok(advanced)
    }

    /// `claim_job_for_fire(return_job=True)`: atomically claim one fire; the claimed record
    /// (with `_scheduled_instant`) when this caller won, `None` when it lost.
    pub fn claim_job_for_fire(&self, id: &str, o: &ClaimOpts) -> Result<Option<Job>> {
        let Some(_fence) = self.fire_fence(id) else {
            return Ok(None);
        };
        Ok(self
            .with_job(id, |txn, jobs, i| {
                let job = &mut jobs[i];
                if is_terminal_job(job) && !is_recoverable_error_job(job) {
                    return Ok(None);
                }
                if !o.force && !is_job_runnable(job) {
                    return Ok(None);
                }
                let now = self.clock().now();
                if claim_is_live(job.get("fire_claim"), &now, o.ttl_seconds, self) {
                    return Ok(None);
                }
                let manual_fire = o.force
                    || o.manual
                    || job.get("manual_run_at").unwrap_or(&Value::Null) == job.get("next_run_at").unwrap_or(&Value::Null);
                let mut instant = if manual_fire {
                    None
                } else {
                    ledger::scheduled_instant(job.get("next_run_at").and_then(Value::as_str))
                };
                if let Some(at) = instant.as_deref().and_then(|s| parse_aware(s, self.clock().profile_zone()))
                    && elapsed_seconds(&at, &now) >= FIRE_CLAIM_SKEW_SECONDS as f64 {
                        instant = None;
                    }
                if !manual_fire
                    && ledger::redelivered_occurrence_taken(self, job, o.occurrence.as_deref(), instant.as_deref())?
                {
                    return Ok(None);
                }
                if instant.is_some() && ledger::completed_occurrence(self, job, instant.as_deref()) {
                    if is_recurring(job)
                        && let Some(n) = compute_next_run(&job["schedule"], Some(&isoformat(&now)), zone_for_job(job), self.clock()) {
                            job.insert("next_run_at".into(), Value::String(n));
                            txn.save(std::mem::take(jobs), &[], false)?;
                        }
                    return Ok(None);
                }
                if o.force {
                    activate_job_record(job);
                }
                let token = uuid::Uuid::new_v4().simple().to_string();
                job.insert(
                    "fire_claim".into(),
                    json!({"at": isoformat(&now), "by": format!("{}:{token}", crate::procs::machine_id())}),
                );
                job.shift_remove("pending_slot");
                if let Some(slot) = extra_fire::pending_slot(job, &now, manual_fire, self) {
                    extra_fire::stamp_claim(job, &slot);
                } else if is_recurring(job)
                    && let Some(n) = compute_next_run(&job["schedule"], Some(&isoformat(&now)), zone_for_job(job), self.clock()) {
                        job.insert("next_run_at".into(), Value::String(n));
                    }
                let mut claimed = job.clone();
                claimed.insert("_scheduled_instant".into(), opt_value(instant));
                txn.save(std::mem::take(jobs), &[], false)?;
                Ok(Some(claimed))
            })?
            .flatten())
    }

    fn refresh_claim(&self, id: &str, key: &str, owner: &str, once_only: bool) -> Result<bool> {
        Ok(self
            .with_job(id, |txn, jobs, i| {
                if once_only && schedule_kind(&jobs[i]) != Some("once") {
                    return Ok(false);
                }
                let at = self.now_iso();
                match jobs[i].get_mut(key) {
                    Some(Value::Object(c))
                        if c.get("by").and_then(Value::as_str) == Some(owner) =>
                    {
                        c.insert("at".into(), Value::String(at));
                    }
                    _ => return Ok(false),
                }
                txn.save(std::mem::take(jobs), &[], false)?;
                Ok(true)
            })?
            .unwrap_or(false))
    }

    /// `heartbeat_fire_claim`: compare-and-refresh the fire claim of `owner`.
    pub fn heartbeat_fire_claim(&self, id: &str, owner: &str) -> Result<bool> {
        self.refresh_claim(id, "fire_claim", owner, false)
    }

    /// `heartbeat_run_claim`: compare-and-refresh a one-shot's run claim.
    pub fn heartbeat_run_claim(&self, id: &str, owner: &str) -> Result<bool> {
        self.refresh_claim(id, "run_claim", owner, true)
    }

    /// `clear_run_claim`: drop a one-shot's run claim after a dispatch failure (an outage
    /// marker survives).
    pub fn clear_run_claim(&self, id: &str) -> Result<bool> {
        Ok(self
            .with_job(id, |txn, jobs, i| {
                let job = &mut jobs[i];
                let claim = job.get("run_claim").cloned().unwrap_or(Value::Null);
                if schedule_kind(job) != Some("once")
                    || claim.is_null()
                    || claim == json!({"outage": true})
                {
                    return Ok(false);
                }
                let outage = claim.get("outage").is_some_and(|v| truthy(Some(v)));
                job.insert(
                    "run_claim".into(),
                    if outage {
                        json!({"outage": true})
                    } else {
                        Value::Null
                    },
                );
                txn.save(std::mem::take(jobs), &[], false)?;
                Ok(true)
            })?
            .unwrap_or(false))
    }

    /// `fire_claim_fence`: hold the job's fence while `owner` performs a side effect; the
    /// returned flag says whether `owner` still holds the claim (a self-removed record counts).
    pub fn fire_claim_fence(
        &self,
        id: &str,
        owner: &str,
    ) -> Result<Option<(crate::store::FireFence, bool)>> {
        let Some(fence) = self.fire_fence(id) else {
            return Ok(None);
        };
        let jobs = self.load_jobs()?;
        let owns = match jobs
            .iter()
            .find(|j| j.get("id").and_then(Value::as_str) == Some(id))
        {
            Some(j) => {
                j.get("fire_claim")
                    .and_then(|c| c.get("by"))
                    .and_then(Value::as_str)
                    == Some(owner)
            }
            None => self.self_removal_delivery_allowed_in(id, &jobs),
        };
        Ok(Some((fence, owns)))
    }

    /// `referenced_skill_names`: skills of every job (paused ones included).
    pub fn referenced_skill_names(&self) -> std::collections::BTreeSet<String> {
        let Ok(jobs) = self.load_jobs() else {
            return Default::default();
        };
        jobs.iter()
            .flat_map(|j| normalize_skill_list(j.get("skill"), j.get("skills")))
            .map(|s| s.trim().trim_start_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// `rewrite_skill_refs`: map consolidated skills onto their umbrella, drop pruned ones.
    pub fn rewrite_skill_refs(
        &self,
        consolidated: &Map<String, Value>,
        pruned: &[String],
    ) -> Result<Value> {
        let pruned: Vec<&String> = pruned
            .iter()
            .filter(|p| !consolidated.contains_key(*p))
            .collect();
        if consolidated.is_empty() && pruned.is_empty() {
            return Ok(json!({"rewrites": [], "jobs_updated": 0, "jobs_scanned": 0}));
        }
        let mut txn = self.lock_jobs()?;
        let mut jobs = txn.load()?;
        let mut rewrites = Vec::new();
        for job in &mut jobs {
            let before = normalize_skill_list(job.get("skill"), job.get("skills"));
            if before.is_empty() {
                continue;
            }
            let (mut mapped, mut dropped, mut new) = (Map::new(), Vec::new(), Vec::<String>::new());
            for name in &before {
                if let Some(target) = consolidated.get(name) {
                    mapped.insert(name.clone(), target.clone());
                    let t = target.as_str().unwrap_or("").to_owned();
                    if !t.is_empty() && !new.contains(&t) {
                        new.push(t);
                    }
                } else if pruned.contains(&name) {
                    dropped.push(name.clone());
                } else if !new.contains(name) {
                    new.push(name.clone());
                }
            }
            if mapped.is_empty() && dropped.is_empty() {
                continue;
            }
            job.insert("skills".into(), json!(new));
            job.insert("skill".into(), opt_value(new.first().cloned()));
            rewrites.push(json!({
                "job_id": job.get("id"), "job_name": if truthy(job.get("name")) { job["name"].clone() } else { job.get("id").cloned().unwrap_or(Value::Null) },
                "before": before, "after": new, "mapped": mapped, "dropped": dropped,
            }));
        }
        let scanned = jobs.len();
        let updated = rewrites.len();
        if updated > 0 {
            txn.save(jobs, &[], false)?;
            tracing::info!("Curator rewrote skill references in {updated} cron job(s)");
        }
        Ok(json!({"rewrites": rewrites, "jobs_updated": updated, "jobs_scanned": scanned}))
    }
}

/// `_complete_job_record`: terminal completion (record kept for listings).
pub(crate) fn complete_job_record(job: &mut Job) {
    job.insert("enabled".into(), Value::Bool(false));
    job.insert("state".into(), Value::String("completed".into()));
    job.insert("next_run_at".into(), Value::Null);
}

/// `_activate_job_record`.
pub(crate) fn activate_job_record(job: &mut Job) {
    job.insert("enabled".into(), Value::Bool(true));
    job.insert("state".into(), Value::String("scheduled".into()));
    job.insert("paused_at".into(), Value::Null);
    job.insert("paused_reason".into(), Value::Null);
    job.shift_remove(SKIP_MISSED_ON_RESUME);
}

/// `_record_run_outcome`.
fn record_run_outcome(job: &mut Job, m: &MarkRun, now: &str) {
    job.insert("last_run_at".into(), Value::String(now.into()));
    job.insert("last_run_silent".into(), Value::Bool(m.silent));
    for k in [
        "manual_run_at",
        "manual_run_restore_at",
        "manual_run_prompt",
    ] {
        job.shift_remove(k);
    }
    let delivery_failed = m
        .delivery_error
        .as_deref()
        .is_some_and(|e| !e.trim().is_empty());
    let status = m.status.clone().unwrap_or_else(|| {
        if !m.success {
            "error"
        } else if delivery_failed {
            "delivery_failed"
        } else {
            "ok"
        }
        .into()
    });
    job.insert("last_status".into(), Value::String(status.clone()));
    let cancelled = m.status.as_deref() == Some("cancelled");
    job.insert(
        "last_error".into(),
        if m.success || cancelled {
            Value::Null
        } else {
            opt_value(sanitize_persisted_error(m.error.as_deref()))
        },
    );
    if m.success {
        job.shift_remove("preflight_alerted");
        job.shift_remove("last_fire_error");
        job.insert("failure_streak".into(), json!(0));
    } else if !cancelled {
        let streak = job
            .get("failure_streak")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + 1;
        job.insert("failure_streak".into(), json!(streak));
        let detail = sanitize_persisted_error(m.error.as_deref())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| {
                m.status
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "run failed".into())
            });
        job.insert("last_failure".into(), json!({"at": now, "detail": detail}));
    }
    if delivery_failed || !(m.silent || m.status.as_deref() == Some("delivery_queued")) {
        job.insert(
            "last_delivery_error".into(),
            opt_value(sanitize_persisted_error(m.delivery_error.as_deref())),
        );
    }
    job.insert("fire_claim".into(), Value::Null);
    job.shift_remove("pending_slot");
    if job.get("run_claim").is_some_and(|v| !v.is_null()) {
        job.insert("run_claim".into(), Value::Null);
    }
}

/// `_advance_after_run`: bump `repeat.completed`, recompute `next_run_at`, retire at the limit.
fn advance_after_run(job: &mut Job, now: &str, ladder_rung: bool, store: &CronStore) {
    let kind = schedule_kind(job).map(str::to_owned);
    if let Some(Value::Object(repeat)) = job.get_mut("repeat")
        && !repeat.is_empty()
    {
        let times = repeat.get("times").and_then(Value::as_i64);
        let finite = times.is_some_and(|t| t > 0);
        let mut completed = repeat.get("completed").and_then(Value::as_i64).unwrap_or(0);
        if !ladder_rung && !(kind.as_deref() == Some("once") && finite && completed > 0) {
            completed += 1;
            repeat.insert("completed".into(), json!(completed));
        }
        if finite && completed >= times.unwrap_or(0) {
            complete_job_record(job);
            return;
        }
    }
    let next = compute_next_run(
        job.get("schedule").unwrap_or(&Value::Null),
        Some(now),
        zone_for_job(job),
        store.clock(),
    );
    match next {
        Some(n) => {
            job.insert("next_run_at".into(), Value::String(n));
            if !state_is(job, "paused") {
                job.insert("state".into(), Value::String("scheduled".into()));
            }
        }
        None if matches!(kind.as_deref(), Some("cron" | "interval")) => {
            job.insert("next_run_at".into(), Value::Null);
            job.insert("state".into(), Value::String("error".into()));
            if !truthy(job.get("last_error")) {
                job.insert(
                    "last_error".into(),
                    json!("Failed to compute next run for recurring schedule (is the 'croniter' package installed in the gateway's Python env?)"),
                );
            }
            tracing::error!(
                "Job '{}' ({}) could not compute next_run_at; leaving enabled and marking state=error so the job is not silently disabled.",
                label(job),
                kind.unwrap_or_default()
            );
        }
        None => complete_job_record(job),
    }
}

fn write_diagnostic(store: &CronStore, job: &Job, body: String, what: &str) -> bool {
    match store.save_job_output(&job_id(job), &body) {
        Ok(_) => true,
        Err(e) => {
            tracing::debug!(
                "Failed to write {what} diagnostic for job {:?}: {e}",
                job.get("id")
            );
            false
        }
    }
}

/// `write_wedged`: trace of a one-shot removed after a claimed dispatch never completed.
pub(crate) fn write_wedged(store: &CronStore, job: &Job) {
    if job.get("last_run_at").is_some_and(|v| !v.is_null()) {
        return;
    }
    let repeat = job.get("repeat").cloned().unwrap_or(Value::Null);
    let claim = job.get("run_claim").cloned().unwrap_or(Value::Null);
    let g = |v: &Value, k: &str, d: &str| v.get(k).map_or_else(|| d.to_owned(), py_str);
    let body = format!(
        "# Cron job removed without producing output\n\n- job id: {}\n- name: {}\n- dispatch claimed: {}/{}\n- run claimed at: {} by {}\n- removed at: {}\n\nThis one-shot job's dispatch was claimed, but the run never completed (`last_run_at` was never written) — the scheduler process was most likely killed or restarted mid-execution. The job has been removed to stop it re-firing; recreate it to run again.\n",
        job.get("id").map_or_else(|| "None".into(), py_str),
        job.get("name").map_or_else(|| "None".into(), py_str),
        g(&repeat, "completed", "?"),
        g(&repeat, "times", "?"),
        g(&claim, "at", "unknown"),
        g(&claim, "by", "unknown"),
        store.now_iso(),
    );
    if write_diagnostic(store, job, body, "wedged-oneshot") {
        tracing::warn!(
            "Job '{}': removed without a completed run — diagnostic written to its output directory",
            label(job)
        );
    }
}

/// `write_missed`: trace of a never-ran one-shot retired outside its grace window.
pub(crate) fn write_missed(store: &CronStore, job: &Job, next_run: &str) {
    let body = format!(
        "# Cron job removed before firing (run time outside grace window)\n\n- job id: {}\n- name: {}\n- scheduled run time: {next_run}\n- grace window: {ONESHOT_GRACE_SECONDS}s\n- removed at: {}\n\nThis one-shot's run time is more than the grace window in the past (scheduler down past the window, host asleep, or jobs.json edited), which is outside the 'will never fire' contract enforced at create/update/resume time. The job was removed without running; recreate it (or use the Run button) to schedule it again.\n",
        job.get("id").map_or_else(|| "None".into(), py_str),
        job.get("name").map_or_else(|| "None".into(), py_str),
        store.now_iso(),
    );
    write_diagnostic(store, job, body, "missed-oneshot");
}

// --- self-removal (a run that deletes its own record keeps its final delivery) ---

impl CronStore {
    fn self_removed(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<String>> {
        static SET: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
            std::sync::LazyLock::new(Default::default);
        SET.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn self_key(&self, id: &str) -> String {
        format!("{}::{id}", self.cron_dir().display())
    }

    pub(crate) fn mark_self_removed(&self, id: &str) {
        let k = self.self_key(id);
        self.self_removed().insert(k);
    }

    pub(crate) fn clear_self_removed(&self, id: &str) {
        let k = self.self_key(id);
        self.self_removed().remove(&k);
    }

    fn self_removal_delivery_allowed_in(&self, id: &str, jobs: &[Job]) -> bool {
        self.self_removed().contains(&self.self_key(id)) && position(jobs, id).is_none()
    }

    /// `self_removal_delivery_allowed`: the active run deleted exactly its own record.
    pub fn self_removal_delivery_allowed(&self, id: &str) -> bool {
        if !self.self_removed().contains(&self.self_key(id)) {
            return false;
        }
        self.load_jobs()
            .is_ok_and(|jobs| position(&jobs, id).is_none())
    }
}

// --- presentation helpers for the cronjob tool / CLI (cron/job_args.py) ---

/// `_repeat_display`.
pub fn repeat_display(job: &Job) -> String {
    let rep = job.get("repeat").cloned().unwrap_or(Value::Null);
    let times = rep.get("times").and_then(Value::as_i64);
    let completed = rep.get("completed").and_then(Value::as_i64).unwrap_or(0);
    match times {
        None => "forever".into(),
        Some(1) => {
            if completed == 0 {
                "once".into()
            } else {
                "1/1".into()
            }
        }
        Some(t) if completed != 0 => format!("{completed}/{t}"),
        Some(t) => format!("{t} times"),
    }
}

/// `_format_job`: the tool-facing summary of one record.
pub fn format_job(job: &Job) -> Job {
    let prompt = text(job, "prompt");
    let skills = normalize_skill_list(job.get("skill"), job.get("skills"));
    let id = match job.get("id") {
        Some(v) if truthy(Some(v)) => py_str(v),
        _ => "unknown".into(),
    };
    let name = [
        text(job, "name"),
        prompt.chars().take(50).collect(),
        skills.first().cloned().unwrap_or_default(),
        id.clone(),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_else(|| "cron job".into());
    let preview = if prompt.chars().count() > 100 {
        format!("{}...", prompt.chars().take(100).collect::<String>())
    } else {
        prompt.clone()
    };
    let g = |k: &str| job.get(k).cloned().unwrap_or(Value::Null);
    let mut out = crate::schedule::obj(json!({
        "job_id": id,
        "name": name,
        "skill": skills.first(),
        "skills": skills,
        "prompt_preview": preview,
        "model": g("model"),
        "provider": g("provider"),
        "pinned": !text(job, "model").trim().is_empty(),
        "base_url": g("base_url"),
        "schedule": job.get("schedule_display").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("?")),
        "repeat": repeat_display(job),
        "deliver": job.get("deliver").cloned().unwrap_or(json!("local")),
        "next_run_at": g("next_run_at"),
        "last_run_at": g("last_run_at"),
        "last_status": g("last_status"),
        "last_delivery_error": g("last_delivery_error"),
        "last_delivery_unverified": g("last_delivery_unverified"),
        "last_fire_error": g("last_fire_error"),
        "last_error": match job.get("last_error") {
            Some(Value::String(s)) if !s.is_empty() => Value::String(crate::notices::redact(s)),
            other => other.cloned().unwrap_or(Value::Null),
        },
        "enabled": job.get("enabled").cloned().unwrap_or(Value::Bool(true)),
        "state": effective_job_state(job),
        "paused_at": g("paused_at"),
        "paused_reason": g("paused_reason"),
    }));
    for k in [
        "script",
        "reasoning_effort",
        "monitor_script",
        "monitor_url",
        "monitor_state",
        "no_agent",
        "enabled_toolsets",
        "workdir",
        "interpreter",
        "timezone",
    ] {
        if truthy(job.get(k)) {
            out.insert(
                k.into(),
                if k == "no_agent" {
                    Value::Bool(true)
                } else {
                    job[k].clone()
                },
            );
        }
    }
    let refs: Vec<Value> = match job.get("context_from") {
        Some(Value::String(s)) => vec![Value::String(s.clone())],
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let is_self = |r: &Value| py_str(r).trim().to_lowercase() == "self" || Some(r) == job.get("id");
    if refs.iter().any(is_self) {
        out.insert("continuity".into(), Value::Bool(true));
    }
    let external: Vec<Value> = refs.iter().filter(|r| !is_self(r)).cloned().collect();
    if !external.is_empty() {
        out.insert("context_from".into(), Value::Array(external));
    }
    if let Some(Value::Bool(b)) = job.get("attach_to_session") {
        out.insert("attach_to_session".into(), Value::Bool(*b));
    }
    out
}

/// Path of a job's run outputs (for `hermes cron runs`).
pub fn output_dir_of(store: &CronStore, id: &str) -> Result<PathBuf> {
    store.job_output_dir(id)
}
