//! `/api/jobs*` cron admin (upstream `api_server.py` cron handlers + `api_server_cron_jobs.py`).

use super::ApiState;
use crate::util::{self, json_response};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use hermes_cron::{CreateJob, CronError, Job};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

const MAX_NAME_LENGTH: usize = 200;
const MAX_PROMPT_LENGTH: usize = 5000;
const UPDATE_ALLOWED: [&str; 9] = [
    "name", "schedule", "prompt", "deliver", "skills", "skill", "repeat", "enabled", "timezone",
];

fn e(msg: &str, status: u16) -> Response {
    json_response(status, json!({"error": msg}), &[])
}

fn cron_error(err: &CronError) -> Response {
    e(&util::redact(&err.to_string()), 500)
}

/// `_cron_request_guard`: auth → (drain) → job id format.
fn guard(
    st: &ApiState,
    headers: &HeaderMap,
    job_id: Option<&str>,
    drain: bool,
) -> Option<Response> {
    if let Some(r) = st.check_auth(headers) {
        return Some(r);
    }
    if drain && let Some(r) = st.draining_response() {
        return Some(r);
    }
    let id = job_id?;
    let ok = id.len() == 12 && id.bytes().all(|b| matches!(b, b'a'..=b'f' | b'0'..=b'9'));
    (!ok).then(|| e("Invalid job ID format", 400))
}

/// `_validate_cron_prompt`.
fn validate_prompt(prompt: &str) -> Option<Response> {
    if prompt.chars().count() > MAX_PROMPT_LENGTH {
        return Some(e(
            &format!("Prompt must be ≤ {MAX_PROMPT_LENGTH} characters"),
            400,
        ));
    }
    if !prompt.is_empty() {
        let scan = hermes_tools::cronjob::scan_cron_prompt(prompt);
        if !scan.is_empty() {
            return Some(e(&scan, 400));
        }
    }
    None
}

/// `job_response`.
fn job_response(r: hermes_cron::Result<Option<Job>>, invalid_400: bool) -> Response {
    match r {
        Ok(Some(job)) => json_response(200, json!({"job": job}), &[]),
        Ok(None) => e("Job not found", 404),
        Err(CronError::Invalid(m)) if invalid_400 => e(&m, 400),
        Err(err) => cron_error(&err),
    }
}

/// GET /api/jobs.
pub async fn list(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = guard(&st, &headers, None, false) {
        return r;
    }
    let inc = matches!(
        q.get("include_disabled")
            .map(|s| s.to_lowercase())
            .as_deref(),
        Some("true" | "1")
    );
    match st.cron.list_jobs(inc) {
        Ok(jobs) => json_response(200, json!({"jobs": jobs}), &[]),
        Err(err) => cron_error(&err),
    }
}

/// POST /api/jobs.
pub async fn create(State(st): State<ApiState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = guard(&st, &headers, None, false) {
        return r;
    }
    let body: Map<String, Value> = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(m)) => m,
        Ok(_) => {
            return cron_error(&CronError::Store(
                "'list' object has no attribute 'get'".into(),
            ));
        }
        Err(er) => return cron_error(&CronError::Store(er.to_string())),
    };
    let text = |k: &str| {
        body.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let name = text("name");
    let schedule = text("schedule");
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if name.is_empty() {
        return e("Name is required", 400);
    }
    if name.chars().count() > MAX_NAME_LENGTH {
        return e(&format!("Name must be ≤ {MAX_NAME_LENGTH} characters"), 400);
    }
    if schedule.is_empty() {
        return e("Schedule is required", 400);
    }
    if let Some(r) = validate_prompt(&prompt) {
        return r;
    }
    let repeat = body.get("repeat").cloned().unwrap_or(Value::Null);
    if !repeat.is_null() && !repeat.as_i64().is_some_and(|n| n >= 1) {
        return e("Repeat must be a positive integer", 400);
    }
    let deliver = body
        .get("deliver")
        .map(hermes_core::pyjson::py_str)
        .unwrap_or_else(|| "local".into());
    let o = CreateJob {
        prompt: Some(prompt),
        schedule,
        name: Some(name),
        repeat,
        deliver: Some(deliver),
        origin: Some(json!({"platform": "api_server", "source": "api_server"})),
        skills: body
            .get("skills")
            .filter(|v| hermes_core::config::truthy(v))
            .cloned(),
        paused: util::coerce_bool(body.get("paused"), false),
        paused_reason: body
            .get("paused_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        timezone: body.get("timezone").cloned().unwrap_or(Value::Null),
        ..Default::default()
    };
    match st.cron.create_job(o) {
        Ok(job) => json_response(200, json!({"job": job}), &[]),
        Err(CronError::Invalid(m)) => e(&m, 400),
        Err(err) => cron_error(&err),
    }
}

/// GET /api/jobs/{id}.
pub async fn get_one(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = guard(&st, &headers, Some(&id), false) {
        return r;
    }
    job_response(st.cron.get_job(&id), false)
}

/// PATCH /api/jobs/{id}.
pub async fn update(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = guard(&st, &headers, Some(&id), false) {
        return r;
    }
    let body = match serde_json::from_slice::<Value>(&body) {
        Ok(v) => v,
        Err(er) => return e(&er.to_string(), 400),
    };
    let Value::Object(body) = body else {
        return e("Request body must be a JSON object", 400);
    };
    let sanitized: Job = body
        .into_iter()
        .filter(|(k, _)| UPDATE_ALLOWED.contains(&k.as_str()))
        .collect();
    if sanitized.is_empty() {
        return e("No valid fields to update", 400);
    }
    for k in ["name", "prompt", "schedule"] {
        if sanitized.get(k).is_some_and(|v| !v.is_string()) {
            let mut c = k.to_string();
            c[..1].make_ascii_uppercase();
            return e(&format!("{c} must be a string"), 400);
        }
    }
    if sanitized
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|n| n.chars().count() > MAX_NAME_LENGTH)
    {
        return e(&format!("Name must be ≤ {MAX_NAME_LENGTH} characters"), 400);
    }
    if let Some(p) = sanitized.get("prompt").and_then(Value::as_str)
        && let Some(r) = validate_prompt(p)
    {
        return r;
    }
    job_response(st.cron.update_job(&id, sanitized), true)
}

/// DELETE /api/jobs/{id}.
pub async fn delete(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = guard(&st, &headers, Some(&id), false) {
        return r;
    }
    match st.cron.remove_job(&id, false) {
        Ok(true) => json_response(200, json!({"ok": true}), &[]),
        Ok(false) => e("Job not found", 404),
        Err(err) => cron_error(&err),
    }
}

/// POST /api/jobs/{id}/pause.
pub async fn pause(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = guard(&st, &headers, Some(&id), false) {
        return r;
    }
    job_response(st.cron.pause_job(&id, None, false), false)
}

/// POST /api/jobs/{id}/resume.
pub async fn resume(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = guard(&st, &headers, Some(&id), false) {
        return r;
    }
    job_response(st.cron.resume_job(&id), false)
}

/// POST /api/jobs/{id}/run.
pub async fn run(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = guard(&st, &headers, Some(&id), true) {
        return r;
    }
    let mut extra = None;
    if let Ok(Value::Object(b)) = serde_json::from_slice::<Value>(&body)
        && let Some(p) = b.get("prompt").filter(|v| !v.is_null())
    {
        let p = hermes_core::pyjson::py_str(p);
        if let Some(r) = validate_prompt(&p) {
            return r;
        }
        extra = Some(p).filter(|s| !s.is_empty());
    }
    job_response(st.cron.trigger_job(&id, extra.as_deref()), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_length_cap() {
        let r = validate_prompt(&"x".repeat(MAX_PROMPT_LENGTH + 1)).unwrap();
        assert_eq!(r.status(), 400);
        assert!(validate_prompt("hello").is_none());
    }
}
