//! Status, profiles, cron, skills/toolsets, analytics and logs (upstream `web_routers/status.py`,
//! `profiles.py`, `cron.py`, `skills.py`, `tools.py`, `analytics.py`).

use super::auth::detail;
use super::{DashState, Q, load_config, missing, obj, ro_store, scoped, set_config};
use crate::util::ok_or_return;
use crate::util::{self, json_response};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post, put};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;

pub fn router() -> Router<DashState> {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/profiles", get(profiles).post(create_profile))
        .route("/api/profiles/active", get(active_profile).post(set_active))
        .route(
            "/api/profiles/{name}",
            axum::routing::patch(rename_profile).delete(delete_profile),
        )
        .route("/api/profiles/{name}/soul", get(get_soul).put(put_soul))
        .route("/api/profiles/{name}/description", put(put_description))
        .route("/api/profiles/{name}/describe-auto", post(describe_auto))
        .route("/api/profiles/{name}/model", put(put_profile_model))
        .route("/api/profiles/{name}/setup-command", get(setup_command))
        .route("/api/cron/jobs", get(cron_list).post(cron_create))
        .route("/api/cron/delivery-targets", get(cron_targets))
        .route("/api/cron/jobs/{id}", put(cron_update).delete(cron_delete))
        .route("/api/cron/jobs/{id}/{action}", post(cron_action))
        .route("/api/skills", get(skills).post(create_skill))
        .route("/api/skills/toggle", put(toggle_skill))
        .route("/api/skills/content", get(skill_content).put(update_skill))
        .route("/api/tools/toolsets", get(toolsets))
        .route("/api/tools/toolsets/{name}", put(toggle_toolset))
        .route("/api/analytics/usage", get(analytics_usage))
        .route("/api/analytics/models", get(analytics_models))
        .route("/api/logs", get(logs))
}

// ── status ───────────────────────────────────────────────────────────────────────────────

fn profile_names() -> Vec<String> {
    let r = hermes_core::home::Resolver::process();
    let mut v = vec!["default".to_string()];
    v.extend(
        r.list_profile_names()
            .into_iter()
            .filter(|n| n != "default"),
    );
    v
}

async fn status(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let raw = hermes_core::config::read_config_doc(&hermes_core::config::config_path(&home))
        .ok()
        .flatten()
        .unwrap_or_default();
    let config_version = hermes_core::config::config_version_stamp(&raw).unwrap_or(0);
    let pid = hermes_gateway::status::get_running_pid(&home);
    let runtime = hermes_gateway::status::read_runtime_status(&home).unwrap_or_default();
    let running = pid.is_some();
    let gw_state = if running {
        runtime
            .get("gateway_state")
            .cloned()
            .unwrap_or(json!("running"))
    } else {
        runtime
            .get("gateway_state")
            .filter(|s| s.as_str() == Some("stopped"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let platforms = runtime.get("platforms").cloned().unwrap_or(json!({}));
    let now = hermes_core::now();
    let active = ro_store(&home)
        .and_then(|s| {
            s.read(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE ended_at IS NULL AND started_at > ?1",
                    [now - 300.0],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .ok()
        })
        .unwrap_or(0);
    let mut out = json!({
        "version": env!("CARGO_PKG_VERSION"), "release_date": "",
        "hermes_home": home.display().to_string(),
        "config_path": hermes_core::config::config_path(&home).display().to_string(),
        "config_version": config_version, "latest_config_version": hermes_core::config::CONFIG_VERSION,
        "env_path": hermes_core::config::env_path(&home).display().to_string(),
        "gateway_running": running, "gateway_pid": pid, "gateway_state": gw_state,
        "gateway_platforms": platforms,
        "gateway_exit_reason": runtime.get("exit_reason").cloned().unwrap_or(Value::Null),
        "gateway_updated_at": runtime.get("updated_at").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
        "gateway_health_url": null,
        "active_agents": runtime.get("active_agents").cloned().unwrap_or(json!(0)),
        "active_sessions": active,
        "auth_required": st.auth.auth_required,
        "auth_providers": if st.auth.basic.is_some() { json!(["basic"]) } else { json!([]) },
    });
    out["profiles"] = json!(profile_names());
    json_response(200, out, &[])
}

// ── profiles ─────────────────────────────────────────────────────────────────────────────

fn profile_dir(name: &str) -> Result<PathBuf, Response> {
    let r = hermes_core::home::Resolver::process();
    let dir = if name == "default" {
        r.default_root()
    } else {
        r.profile_dir(name)
            .map_err(|e| detail(400, &e.to_string()))?
    };
    if !dir.is_dir() || hermes_core::home::named_profile_is_deleted(&dir) {
        return Err(detail(404, &format!("Profile '{name}' not found")));
    }
    Ok(dir)
}

/// `read_profile_meta`.
fn read_meta(dir: &std::path::Path) -> Map<String, Value> {
    std::fs::read_to_string(dir.join("profile.yaml"))
        .ok()
        .and_then(|s| hermes_core::yaml11::parse(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// `write_profile_meta` (keys written as JSON flow scalars, valid YAML; others kept).
fn write_meta(dir: &std::path::Path, update: &[(&str, Value)]) -> std::io::Result<()> {
    let mut m = read_meta(dir);
    for (k, v) in update {
        m.insert(k.to_string(), v.clone());
    }
    let text: String = m
        .iter()
        .map(|(k, v)| format!("{k}: {}\n", serde_json::to_string(v).unwrap_or_default()))
        .collect();
    hermes_core::fsutil::atomic_write(
        &dir.join("profile.yaml"),
        text.as_bytes(),
        hermes_core::fsutil::Mode::Preserve,
    )
}

fn profile_info(name: &str, dir: &std::path::Path) -> Value {
    let cfg = load_config(dir);
    let (model, provider) = match cfg.get("model") {
        Some(Value::Object(m)) => (m.get("default").cloned(), m.get("provider").cloned()),
        Some(Value::String(s)) => (Some(json!(s)), None),
        _ => (None, None),
    };
    let skills = dir.join("skills");
    let skill_count = walk_count(&skills, "SKILL.md");
    let meta = read_meta(dir);
    let mut v = json!({"name": name, "path": dir.display().to_string(), "is_default": name == "default",
        "model": model, "provider": provider, "has_env": dir.join(".env").is_file(), "skill_count": skill_count,
        "gateway_running": hermes_gateway::status::get_running_pid(dir).is_some(),
        "description": meta.get("description").and_then(Value::as_str).unwrap_or(""),
        "description_auto": util::coerce_bool(meta.get("description_auto"), false)});
    if let Some(d) = meta
        .get("display_name")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
    {
        v["display_name"] = json!(d);
    }
    v
}

fn walk_count(dir: &std::path::Path, file: &str) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.filter_map(Result::ok)
        .map(|e| e.path())
        .map(|p| {
            if p.is_dir() {
                walk_count(&p, file)
            } else {
                usize::from(p.file_name().and_then(|n| n.to_str()) == Some(file))
            }
        })
        .sum()
}

async fn profiles() -> Response {
    let rows: Vec<Value> = profile_names()
        .into_iter()
        .filter_map(|n| profile_dir(&n).ok().map(|d| profile_info(&n, &d)))
        .collect();
    json_response(200, json!({"profiles": rows}), &[])
}

async fn active_profile(State(st): State<DashState>) -> Response {
    let r = hermes_core::home::Resolver::process();
    let current = hermes_gateway::status::profile_label_for_home(&st.home)
        .unwrap_or_else(|| "default".into());
    json_response(
        200,
        json!({"active": r.active_profile(), "current": current}),
        &[],
    )
}

async fn set_active(body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let Some(name) = b.get("name").and_then(Value::as_str) else {
        return missing();
    };
    if let Err(r) = profile_dir(name) {
        return r;
    }
    match hermes_core::home::Resolver::process().set_active_profile(name) {
        Ok(()) => json_response(200, json!({"ok": true, "active": name}), &[]),
        Err(e) => detail(400, &e.to_string()),
    }
}

async fn create_profile(body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let Some(raw) = b.get("name").and_then(Value::as_str) else {
        return missing();
    };
    let name = match hermes_core::home::normalize_profile_name(raw) {
        Ok(n) => n,
        Err(e) => return detail(400, &e.to_string()),
    };
    if let Err(e) = hermes_core::home::validate_profile_name(&name) {
        return detail(400, &e.to_string());
    }
    let r = hermes_core::home::Resolver::process();
    let dir = match r.profile_dir(&name) {
        Ok(d) => d,
        Err(e) => return detail(400, &e.to_string()),
    };
    if dir.is_dir() && !hermes_core::home::named_profile_is_deleted(&dir) {
        return detail(409, &format!("Profile '{name}' already exists"));
    }
    let _ = hermes_core::home::clear_named_profile_deleted(&dir);
    if let Err(e) = hermes_core::home::ensure_hermes_home(&dir) {
        return detail(500, &e.to_string());
    }
    let mut warnings = Vec::new();
    if let Some(src) = b
        .get("clone_from")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        match profile_dir(src) {
            Ok(sdir) => {
                for f in ["config.yaml", ".env", "SOUL.md"] {
                    if sdir.join(f).is_file() && std::fs::copy(sdir.join(f), dir.join(f)).is_err() {
                        warnings.push(format!("Could not copy {f}"));
                    }
                }
            }
            Err(_) => warnings.push(format!("Profile '{src}' not found; created empty")),
        }
    }
    if let Some(d) = b
        .get("description")
        .and_then(Value::as_str)
        .filter(|d| !d.trim().is_empty())
    {
        let _ = write_meta(
            &dir,
            &[
                ("description", json!(d.trim())),
                ("description_auto", json!(false)),
            ],
        );
    }
    let mut out = json!({"ok": true, "name": name, "path": dir.display().to_string()});
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    json_response(200, out, &[])
}

async fn rename_profile(Path(name): Path<String>, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let Some(new) = b.get("new_name").and_then(Value::as_str) else {
        return missing();
    };
    if name == "default" {
        return detail(400, "The default profile cannot be renamed");
    }
    let src = ok_or_return!(profile_dir(&name));
    if hermes_gateway::status::get_running_pid(&src).is_some() {
        return detail(
            409,
            &format!("Profile '{name}' has a running gateway; stop it first"),
        );
    }
    let new = match hermes_core::home::normalize_profile_name(new)
        .and_then(|n| hermes_core::home::validate_profile_name(&n).map(|_| n))
    {
        Ok(n) => n,
        Err(e) => return detail(400, &e.to_string()),
    };
    let dst = match hermes_core::home::Resolver::process().profile_dir(&new) {
        Ok(d) => d,
        Err(e) => return detail(400, &e.to_string()),
    };
    if dst.exists() {
        return detail(409, &format!("Profile '{new}' already exists"));
    }
    if let Err(e) = std::fs::rename(&src, &dst) {
        return detail(500, &e.to_string());
    }
    let mut prev: Vec<Value> = read_meta(&dst)
        .get("previous_names")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !prev.contains(&json!(name)) {
        prev.push(json!(name));
    }
    let _ = write_meta(&dst, &[("previous_names", json!(prev))]);
    json_response(
        200,
        json!({"ok": true, "name": new, "path": dst.display().to_string()}),
        &[],
    )
}

async fn delete_profile(Path(name): Path<String>) -> Response {
    if name == "default" {
        return detail(400, "The default profile cannot be deleted");
    }
    let dir = ok_or_return!(profile_dir(&name));
    if hermes_gateway::status::get_running_pid(&dir).is_some() {
        return detail(
            409,
            &format!("Profile '{name}' has a running gateway; stop it first"),
        );
    }
    if let Err(e) = hermes_core::home::mark_named_profile_deleted(&dir, true) {
        return detail(500, &e.to_string());
    }
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => json_response(200, json!({"ok": true}), &[]),
        Err(e) => detail(500, &e.to_string()),
    }
}

async fn get_soul(Path(name): Path<String>) -> Response {
    let dir = ok_or_return!(profile_dir(&name));
    match std::fs::read_to_string(dir.join("SOUL.md")) {
        Ok(c) => json_response(200, json!({"content": c, "exists": true}), &[]),
        Err(_) => json_response(200, json!({"content": "", "exists": false}), &[]),
    }
}

async fn put_soul(Path(name): Path<String>, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let Some(content) = b.get("content").and_then(Value::as_str) else {
        return missing();
    };
    let dir = ok_or_return!(profile_dir(&name));
    match hermes_core::fsutil::atomic_write(
        &dir.join("SOUL.md"),
        content.as_bytes(),
        hermes_core::fsutil::Mode::Preserve,
    ) {
        Ok(()) => json_response(200, json!({"ok": true}), &[]),
        Err(e) => detail(500, &e.to_string()),
    }
}

async fn put_description(Path(name): Path<String>, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let Some(d) = b.get("description").and_then(Value::as_str) else {
        return missing();
    };
    let dir = ok_or_return!(profile_dir(&name));
    let d = d.trim();
    match write_meta(
        &dir,
        &[
            ("description", json!(d)),
            ("description_auto", json!(false)),
        ],
    ) {
        Ok(()) => json_response(
            200,
            json!({"ok": true, "description": d, "description_auto": false}),
            &[],
        ),
        Err(e) => detail(500, &e.to_string()),
    }
}

async fn describe_auto(Path(name): Path<String>) -> Response {
    let dir = ok_or_return!(profile_dir(&name));
    // ponytail: no auxiliary-LLM describer; the SOUL.md's first prose line is the description.
    let soul = std::fs::read_to_string(dir.join("SOUL.md")).unwrap_or_default();
    let line = soul
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.chars().take(160).collect::<String>());
    match line {
        Some(d) => {
            let _ = write_meta(
                &dir,
                &[("description", json!(d)), ("description_auto", json!(true))],
            );
            json_response(
                200,
                json!({"ok": true, "reason": "generated", "description": d, "description_auto": true}),
                &[],
            )
        }
        None => json_response(
            200,
            json!({"ok": false, "reason": "no_content", "description": null, "description_auto": false}),
            &[],
        ),
    }
}

async fn put_profile_model(Path(name): Path<String>, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let (Some(provider), Some(model)) = (
        b.get("provider").and_then(Value::as_str),
        b.get("model").and_then(Value::as_str),
    ) else {
        return missing();
    };
    let dir = ok_or_return!(profile_dir(&name));
    match set_config(
        &dir,
        "model",
        &json!({"default": model, "provider": provider}),
    ) {
        Ok(()) => json_response(
            200,
            json!({"ok": true, "provider": provider, "model": model}),
            &[],
        ),
        Err(r) => r,
    }
}

async fn setup_command(Path(name): Path<String>) -> Response {
    if let Err(r) = profile_dir(&name) {
        return r;
    }
    let cmd = if name == "default" {
        "hermes-rs setup".to_string()
    } else {
        format!("hermes-rs -p {name} setup")
    };
    json_response(200, json!({"command": cmd}), &[])
}

// ── cron ─────────────────────────────────────────────────────────────────────────────────

/// The profile home for `name` (this server's own label maps to its home).
fn cron_home(st: &DashState, name: &str) -> Result<std::path::PathBuf, Response> {
    let own = hermes_gateway::status::profile_label_for_home(&st.home)
        .unwrap_or_else(|| "default".into());
    if name == own {
        Ok(st.home.clone())
    } else {
        profile_dir(name)
    }
}

/// One owner cron mutation; `Job '<id>' not found` → 404 `Job not found`.
async fn cron_call(
    st: &DashState,
    q: &HashMap<String, String>,
    method: &str,
    params: Value,
) -> Response {
    let name = cron_profile(q);
    let home = ok_or_return!(cron_home(st, &name));
    match st.owner_rpc(&home, method, params).await {
        Ok(v) if method == "cron.remove" => json_response(200, v, &[]),
        Ok(Value::Object(job)) => json_response(200, cron_row(job, &name), &[]),
        Ok(other) => json_response(200, other, &[]),
        Err(r) => {
            let (parts, body) = r.into_parts();
            let bytes = axum::body::to_bytes(body, 1 << 16)
                .await
                .unwrap_or_default();
            let text = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v["detail"].as_str().map(str::to_string))
                .unwrap_or_default();
            if text.starts_with("Job '") && text.ends_with("' not found") {
                detail(404, "Job not found")
            } else {
                Response::from_parts(parts, axum::body::Body::from(bytes))
            }
        }
    }
}

fn cron_row(job: hermes_cron::Job, profile: &str) -> Value {
    let mut m = job;
    m.insert("profile".into(), json!(profile));
    m.insert("profile_name".into(), json!(profile));
    Value::Object(m)
}

fn cron_err(e: hermes_cron::CronError) -> Response {
    match e {
        hermes_cron::CronError::Invalid(m) => detail(400, &m),
        other => detail(500, &util::redact(&other.to_string())),
    }
}

fn cron_profile(q: &HashMap<String, String>) -> String {
    q.get("profile")
        .filter(|p| !p.is_empty())
        .cloned()
        .unwrap_or_else(|| "default".into())
}

async fn cron_list(State(st): State<DashState>, Query(q): Q) -> Response {
    let wanted = q.get("profile").map(String::as_str).unwrap_or("all");
    let own = hermes_gateway::status::profile_label_for_home(&st.home)
        .unwrap_or_else(|| "default".into());
    let mut names = if wanted == "all" {
        profile_names()
    } else {
        vec![wanted.to_string()]
    };
    if wanted == "all" && !names.contains(&own) {
        names.insert(0, own);
    }
    let mut out = Vec::new();
    for n in names {
        // Read-only store view (the owner performs every write).
        let store = match cron_home(&st, &n) {
            Ok(h) => hermes_cron::CronStore::open(&h),
            Err(r) if wanted != "all" => return r,
            Err(_) => continue,
        };
        match store.list_jobs(true) {
            Ok(jobs) => out.extend(jobs.into_iter().map(|j| cron_row(j, &n))),
            Err(e) if wanted != "all" => return cron_err(e),
            Err(_) => {}
        }
    }
    json_response(200, Value::Array(out), &[])
}

async fn cron_targets(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(cron_home(&st, &cron_profile(&q)));
    let mut targets = vec![
        json!({"id": "local", "name": "Local (save only)", "home_target_set": true, "home_env_var": null}),
    ];
    for (id, name, var) in [
        ("telegram", "Telegram", "TELEGRAM_HOME_CHANNEL"),
        ("discord", "Discord", "DISCORD_HOME_CHANNEL"),
        ("mattermost", "Mattermost", "MATTERMOST_HOME_CHANNEL"),
        ("slack", "Slack", "SLACK_HOME_CHANNEL"),
    ] {
        let token_var = match id {
            "telegram" => "TELEGRAM_BOT_TOKEN",
            "mattermost" => "MATTERMOST_TOKEN",
            "slack" => "SLACK_BOT_TOKEN",
            _ => "DISCORD_BOT_TOKEN",
        };
        let configured = std::env::var(token_var).is_ok()
            || hermes_core::config::get_env_value(&home, token_var).is_some();
        if configured {
            let set = std::env::var(var).is_ok()
                || hermes_core::config::get_env_value(&home, var).is_some();
            targets
                .push(json!({"id": id, "name": name, "home_target_set": set, "home_env_var": var}));
        }
    }
    json_response(200, json!({"targets": targets}), &[])
}

fn opt_str(b: &Map<String, Value>, k: &str) -> Value {
    b.get(k)
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or(Value::Null)
}

async fn cron_create(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let Some(schedule) = b.get("schedule").and_then(Value::as_str) else {
        return missing();
    };
    let non_empty = |k: &str| {
        b.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let params = json!({
        "prompt": b.get("prompt").and_then(Value::as_str),
        "schedule": schedule,
        "name": non_empty("name"),
        "deliver": non_empty("deliver"),
        "skills": b.get("skills").filter(|v| hermes_core::config::truthy(v)),
        "model": opt_str(&b, "model"),
        "provider": opt_str(&b, "provider"),
        "base_url": opt_str(&b, "base_url"),
        "script": opt_str(&b, "script"),
        "workdir": opt_str(&b, "workdir"),
        "enabled_toolsets": opt_str(&b, "enabled_toolsets"),
        "no_agent": util::coerce_bool(b.get("no_agent"), false),
        "origin": {"platform": "dashboard", "source": "dashboard"},
    });
    cron_call(&st, &q, "cron.create", params).await
}

async fn cron_update(
    State(st): State<DashState>,
    Path(id): Path<String>,
    Query(q): Q,
    body: Bytes,
) -> Response {
    let b = ok_or_return!(obj(&body));
    let Some(Value::Object(updates)) = b.get("updates").cloned() else {
        return missing();
    };
    cron_call(
        &st,
        &q,
        "cron.update",
        json!({"id": id, "updates": updates}),
    )
    .await
}

async fn cron_action(
    State(st): State<DashState>,
    Path((id, action)): Path<(String, String)>,
    Query(q): Q,
) -> Response {
    let method = match action.as_str() {
        "pause" => "cron.pause",
        "resume" => "cron.resume",
        "trigger" => "cron.trigger",
        _ => return detail(404, "Not Found"),
    };
    cron_call(&st, &q, method, json!({"id": id})).await
}

async fn cron_delete(State(st): State<DashState>, Path(id): Path<String>, Query(q): Q) -> Response {
    cron_call(&st, &q, "cron.remove", json!({"id": id})).await
}

// ── skills / toolsets ────────────────────────────────────────────────────────────────────

fn disabled_skills(cfg: &hermes_core::Config) -> Vec<String> {
    cfg.get("skills.disabled")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

async fn skills(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let cfg = load_config(&home);
    let disabled = disabled_skills(&cfg);
    let rows: Vec<Value> = crate::api::info::list_skills(&home, std::sync::Arc::new(cfg))
        .into_iter()
        .map(|s| {
            let name = s["name"].as_str().unwrap_or("").to_string();
            json!({"name": name, "description": s["description"], "category": s["category"].as_str().unwrap_or(""),
                "enabled": !disabled.contains(&name)})
        })
        .collect();
    json_response(200, Value::Array(rows), &[])
}

async fn toggle_skill(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let (Some(name), Some(enabled)) = (
        b.get("name").and_then(Value::as_str),
        b.get("enabled").and_then(Value::as_bool),
    ) else {
        return missing();
    };
    let mut disabled = disabled_skills(&load_config(&home));
    disabled.retain(|n| n != name);
    if !enabled && name != "hermes-agent" {
        disabled.push(name.to_string());
    }
    disabled.sort();
    match set_config(&home, "skills.disabled", &json!(disabled)) {
        Ok(()) => json_response(
            200,
            json!({"ok": true, "name": name, "enabled": enabled}),
            &[],
        ),
        Err(r) => r,
    }
}

fn skill_env(home: &std::path::Path) -> hermes_tools::skills::util::Env {
    crate::api::info::skills_env(home, std::sync::Arc::new(load_config(home)))
}

async fn skill_content(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let Some(name) = q.get("name") else {
        return missing();
    };
    let env = skill_env(&home);
    let Some(dir) = hermes_tools::skills::manage::find_skill(&env, name) else {
        return detail(404, &format!("Skill '{name}' not found"));
    };
    let md = if dir.is_file() {
        dir.clone()
    } else {
        dir.join("SKILL.md")
    };
    match std::fs::read_to_string(&md) {
        Ok(c) => json_response(
            200,
            json!({"name": name, "content": c, "path": md.display().to_string()}),
            &[],
        ),
        Err(_) => detail(404, &format!("Skill '{name}' not found")),
    }
}

fn manage(home: &std::path::Path, args: Value) -> Value {
    let out = hermes_tools::skills::manage::skill_manage(
        &skill_env(home),
        &args,
        hermes_tools::skills::manage::Flags {
            bypass_gate: true,
            replaying_bg: false,
        },
    );
    serde_json::from_str(&out).unwrap_or(json!({"success": false, "error": out}))
}

async fn create_skill(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let (Some(name), Some(content)) = (
        b.get("name").and_then(Value::as_str),
        b.get("content").and_then(Value::as_str),
    ) else {
        return missing();
    };
    let mut args = json!({"action": "create", "name": name, "content": content});
    if let Some(c) = b
        .get("category")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
    {
        args["category"] = json!(c);
    }
    let r = manage(&home, args);
    if r["success"] != true {
        return detail(
            400,
            r["error"].as_str().unwrap_or("Failed to create skill."),
        );
    }
    json_response(200, r, &[])
}

async fn update_skill(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let (Some(name), Some(content)) = (
        b.get("name").and_then(Value::as_str),
        b.get("content").and_then(Value::as_str),
    ) else {
        return missing();
    };
    let r = manage(
        &home,
        json!({"action": "edit", "name": name, "content": content}),
    );
    if r["success"] != true {
        let e = r["error"].as_str().unwrap_or("Failed to update skill.");
        return detail(
            if e.to_lowercase().contains("not found") {
                404
            } else {
                400
            },
            e,
        );
    }
    json_response(200, r, &[])
}

async fn toolsets(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let rows: Vec<Value> = crate::api::info::toolset_rows(&home, &load_config(&home), "cli")
        .into_iter()
        .map(|mut r| {
            r["platform"] = json!("cli");
            r["platform_label"] = json!("CLI");
            r
        })
        .collect();
    json_response(200, Value::Array(rows), &[])
}

async fn toggle_toolset(
    State(st): State<DashState>,
    Path(name): Path<String>,
    Query(q): Q,
    body: Bytes,
) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let Some(enabled) = b.get("enabled").and_then(Value::as_bool) else {
        return missing();
    };
    if !hermes_tools::toolsets::CONFIGURABLE_TOOLSETS
        .iter()
        .any(|(n, _, _)| *n == name)
    {
        return detail(404, &format!("Unknown toolset: {name}"));
    }
    let cfg = load_config(&home);
    let reg = hermes_tools::registry::Registry::new();
    let mut set = hermes_tools::toolsets::get_platform_tools(&reg, &cfg.tree, &home, "cli", false);
    if enabled {
        set.insert(name.clone());
    } else {
        set.remove(&name);
    }
    match set_config(&home, "platform_toolsets.cli", &json!(set)) {
        Ok(()) => json_response(
            200,
            json!({"ok": true, "name": name, "platform": "cli", "enabled": enabled}),
            &[],
        ),
        Err(r) => r,
    }
}

// ── analytics ────────────────────────────────────────────────────────────────────────────

fn days(q: &HashMap<String, String>) -> i64 {
    q.get("days")
        .and_then(|d| d.parse().ok())
        .unwrap_or(30)
        .clamp(1, 3650)
}

async fn analytics_usage(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let since = hermes_core::now() - days(&q) as f64 * 86400.0;
    let (daily, by_model, totals) = ro_store(&home)
        .and_then(|s| {
            s.read(|c| {
                let mut d = c.prepare(
                    "SELECT date(started_at,'unixepoch') AS day, SUM(COALESCE(input_tokens,0)), SUM(COALESCE(output_tokens,0)),
                     SUM(COALESCE(cache_read_tokens,0)), SUM(COALESCE(reasoning_tokens,0)), SUM(COALESCE(estimated_cost_usd,0)),
                     SUM(COALESCE(actual_cost_usd,0)), COUNT(*), SUM(COALESCE(api_call_count,0))
                     FROM sessions WHERE started_at >= ?1 GROUP BY day ORDER BY day",
                )?;
                let daily: Vec<Value> = d
                    .query_map([since], |r| {
                        Ok(json!({"day": r.get::<_, String>(0)?, "input_tokens": r.get::<_, i64>(1)?, "output_tokens": r.get::<_, i64>(2)?,
                            "cache_read_tokens": r.get::<_, i64>(3)?, "reasoning_tokens": r.get::<_, i64>(4)?,
                            "estimated_cost": r.get::<_, f64>(5)?, "actual_cost": r.get::<_, f64>(6)?,
                            "sessions": r.get::<_, i64>(7)?, "api_calls": r.get::<_, i64>(8)?}))
                    })?
                    .filter_map(Result::ok)
                    .collect();
                let mut m = c.prepare(
                    "SELECT COALESCE(model,''), SUM(COALESCE(input_tokens,0)), SUM(COALESCE(output_tokens,0)),
                     SUM(COALESCE(estimated_cost_usd,0)), COUNT(*), SUM(COALESCE(api_call_count,0))
                     FROM sessions WHERE started_at >= ?1 GROUP BY model ORDER BY 2+3 DESC",
                )?;
                let by_model: Vec<Value> = m
                    .query_map([since], |r| {
                        Ok(json!({"model": r.get::<_, String>(0)?, "input_tokens": r.get::<_, i64>(1)?, "output_tokens": r.get::<_, i64>(2)?,
                            "estimated_cost": r.get::<_, f64>(3)?, "sessions": r.get::<_, i64>(4)?, "api_calls": r.get::<_, i64>(5)?}))
                    })?
                    .filter_map(Result::ok)
                    .collect();
                Ok((daily, by_model))
            })
            .ok()
        })
        .map(|(d, m)| {
            let sum = |k: &str| d.iter().map(|r| r[k].as_f64().unwrap_or(0.0)).sum::<f64>();
            let t = json!({"total_input": sum("input_tokens") as i64, "total_output": sum("output_tokens") as i64,
                "total_cache_read": sum("cache_read_tokens") as i64, "total_reasoning": sum("reasoning_tokens") as i64,
                "total_estimated_cost": sum("estimated_cost"), "total_actual_cost": sum("actual_cost"),
                "total_sessions": sum("sessions") as i64, "total_api_calls": sum("api_calls") as i64});
            (d, m, t)
        })
        .unwrap_or_else(|| {
            (Vec::new(), Vec::new(), json!({"total_input": 0, "total_output": 0, "total_cache_read": 0, "total_reasoning": 0,
                "total_estimated_cost": 0.0, "total_actual_cost": 0.0, "total_sessions": 0, "total_api_calls": 0}))
        });
    // ponytail: skill usage analytics are not aggregated yet; the block keeps its shape.
    json_response(
        200,
        json!({"daily": daily, "by_model": by_model, "totals": totals,
            "skills": {"summary": {"total_skill_loads": 0, "total_skill_edits": 0, "total_skill_actions": 0, "distinct_skills_used": 0}, "top_skills": []}}),
        &[],
    )
}

async fn analytics_models(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let period = days(&q);
    let since = hermes_core::now() - period as f64 * 86400.0;
    let models: Vec<Value> = ro_store(&home)
        .and_then(|s| {
            s.read(|c| {
                let mut m = c.prepare(
                    "SELECT COALESCE(model,''), COALESCE(billing_provider,''), SUM(COALESCE(input_tokens,0)), SUM(COALESCE(output_tokens,0)),
                     SUM(COALESCE(estimated_cost_usd,0)), COUNT(*), SUM(COALESCE(api_call_count,0)), SUM(COALESCE(tool_call_count,0)),
                     MAX(started_at) FROM sessions WHERE started_at >= ?1 AND model IS NOT NULL GROUP BY model, billing_provider ORDER BY 9 DESC",
                )?;
                let v = m
                    .query_map([since], |r| {
                        Ok(json!({"model": r.get::<_, String>(0)?, "provider": r.get::<_, String>(1)?,
                            "input_tokens": r.get::<_, i64>(2)?, "output_tokens": r.get::<_, i64>(3)?,
                            "estimated_cost": r.get::<_, f64>(4)?, "sessions": r.get::<_, i64>(5)?,
                            "api_calls": r.get::<_, i64>(6)?, "tool_calls": r.get::<_, i64>(7)?,
                            "last_used_at": r.get::<_, f64>(8)?}))
                    })?
                    .filter_map(Result::ok)
                    .collect();
                Ok(v)
            })
            .ok()
        })
        .unwrap_or_default();
    let totals = json!({"input_tokens": models.iter().map(|m| m["input_tokens"].as_i64().unwrap_or(0)).sum::<i64>(),
        "output_tokens": models.iter().map(|m| m["output_tokens"].as_i64().unwrap_or(0)).sum::<i64>(),
        "estimated_cost": models.iter().map(|m| m["estimated_cost"].as_f64().unwrap_or(0.0)).sum::<f64>()});
    json_response(
        200,
        json!({"models": models, "totals": totals, "period_days": period}),
        &[],
    )
}

// ── logs ─────────────────────────────────────────────────────────────────────────────────

/// `LOG_FILES` (the files this backend writes).
pub const LOG_FILES: [(&str, &str); 3] = [
    ("agent", "agent.log"),
    ("errors", "errors.log"),
    ("gateway", "gateway.log"),
];
const LEVELS: [&str; 5] = ["DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL"];
/// `COMPONENT_PREFIXES` (the subset with in-scope loggers).
const COMPONENTS: [(&str, &[&str]); 3] = [
    (
        "gateway",
        &["gateway", "hermes_gateway", "hermes_platforms"],
    ),
    ("agent", &["agent", "hermes_agent", "hermes_llm"]),
    ("tools", &["tools", "hermes_tools"]),
];

fn level_of(line: &str) -> Option<usize> {
    LEVELS
        .iter()
        .position(|l| line.contains(&format!(" {l} ")) || line.contains(&format!("[{l}]")))
}

/// Filter + tail (`_read_tail` + search post-filter).
pub fn tail_lines(
    text: &str,
    lines: usize,
    min_level: Option<&str>,
    comp: Option<&[&str]>,
    search: Option<&str>,
) -> Vec<String> {
    let min = min_level.and_then(|l| LEVELS.iter().position(|x| x.eq_ignore_ascii_case(l)));
    let needle = search.map(str::to_lowercase);
    let mut out: Vec<String> = text
        .lines()
        .filter(|l| match (min, level_of(l)) {
            (Some(m), Some(lv)) => lv >= m,
            _ => true,
        })
        .filter(|l| comp.is_none_or(|ps| ps.iter().any(|p| l.contains(p))))
        .filter(|l| needle.as_ref().is_none_or(|n| l.to_lowercase().contains(n)))
        .map(str::to_string)
        .collect();
    let keep = lines.min(500);
    if out.len() > keep {
        out.drain(..out.len() - keep);
    }
    out
}

async fn logs(State(st): State<DashState>, Query(q): Q) -> Response {
    let file = q.get("file").map(String::as_str).unwrap_or("agent");
    let Some((_, fname)) = LOG_FILES.iter().find(|(k, _)| *k == file) else {
        return detail(400, &format!("Unknown log file: {file}"));
    };
    let home = ok_or_return!(scoped(&st, &q, None));
    let level = q
        .get("level")
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("ALL"))
        .map(String::as_str);
    let comp = match q
        .get("component")
        .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case("all"))
    {
        Some(c) => match COMPONENTS.iter().find(|(k, _)| k == c) {
            Some((_, p)) => Some(*p),
            None => {
                let mut names: Vec<&str> = COMPONENTS.iter().map(|(k, _)| *k).collect();
                names.sort_unstable();
                return detail(
                    400,
                    &format!("Unknown component: {c}. Available: {}", names.join(", ")),
                );
            }
        },
        None => None,
    };
    let lines = q
        .get("lines")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(100);
    let path = home.join("logs").join(fname);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let out = tail_lines(
        &text,
        lines,
        level,
        comp,
        q.get("search")
            .map(String::as_str)
            .filter(|s| !s.is_empty()),
    );
    json_response(200, json!({"file": file, "lines": out}), &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_tail_filters() {
        let text = "2026 INFO gateway: a\n2026 ERROR agent: b\n2026 DEBUG gateway: c\nplain\n";
        assert_eq!(
            tail_lines(text, 100, Some("error"), None, None),
            ["2026 ERROR agent: b", "plain"]
        );
        assert_eq!(tail_lines(text, 1, None, None, None), ["plain"]);
        assert_eq!(
            tail_lines(text, 100, None, Some(&["gateway"]), None).len(),
            2
        );
        assert_eq!(
            tail_lines(text, 100, None, None, Some("AGENT: B")),
            ["2026 ERROR agent: b"]
        );
    }
}
