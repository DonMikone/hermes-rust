//! Discovery endpoints: `/health*`, `/v1/models`, `/api/model/options`, `/v1/capabilities`,
//! `/v1/skills`, `/v1/toolsets`.

use super::ApiState;
use crate::util::{self, json_response};
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// `_STATIC_FEATURE_FLAGS` (order is part of the JSON shape).
fn static_feature_flags() -> Vec<(&'static str, Value)> {
    vec![
        ("run_status", json!(true)),
        ("run_events_sse", json!(true)),
        ("run_stop", json!(true)),
        ("run_steer", json!(true)),
        ("run_approval_response", json!(true)),
        ("tool_progress_events", json!(true)),
        ("approval_events", json!(true)),
        ("session_resources", json!(true)),
        ("model_options", json!(true)),
        ("session_chat", json!(true)),
        ("session_chat_streaming", json!(true)),
        ("session_fork", json!(true)),
        ("session_model_lock", json!(true)),
        ("reasoning_streaming", json!(true)),
        ("admin_config_rw", json!(false)),
        ("jobs_admin", json!(false)),
        ("memory_write_api", json!(false)),
        ("skills_api", json!(true)),
        ("audio_api", json!(false)),
        ("realtime_voice", json!(false)),
        ("session_continuity_header", json!("X-Hermes-Session-Id")),
        ("session_key_header", json!("X-Hermes-Session-Key")),
    ]
}

/// `_CAPABILITY_ENDPOINTS`.
pub const CAPABILITY_ENDPOINTS: &[(&str, &str, &str, Option<&str>)] = &[
    ("health", "GET", "/health", None),
    ("health_detailed", "GET", "/health/detailed", None),
    ("models", "GET", "/v1/models", None),
    ("model_options", "GET", "/api/model/options", None),
    ("chat_completions", "POST", "/v1/chat/completions", None),
    ("responses", "POST", "/v1/responses", None),
    ("runs", "POST", "/v1/runs", None),
    ("run_status", "GET", "/v1/runs/{run_id}", None),
    ("run_events", "GET", "/v1/runs/{run_id}/events", None),
    ("run_approval", "POST", "/v1/runs/{run_id}/approval", None),
    ("run_steer", "POST", "/v1/runs/{run_id}/steer", None),
    (
        "run_unknown_resolution",
        "POST",
        "/v1/runs/{run_id}/resolve-unknown",
        Some("run_unknown_resolution"),
    ),
    ("run_stop", "POST", "/v1/runs/{run_id}/stop", None),
    ("skills", "GET", "/v1/skills", None),
    ("toolsets", "GET", "/v1/toolsets", None),
    ("sessions", "GET", "/api/sessions", None),
    ("session_create", "POST", "/api/sessions", None),
    ("session", "GET", "/api/sessions/{session_id}", None),
    (
        "session_update",
        "PATCH",
        "/api/sessions/{session_id}",
        None,
    ),
    (
        "session_delete",
        "DELETE",
        "/api/sessions/{session_id}",
        None,
    ),
    (
        "session_messages",
        "GET",
        "/api/sessions/{session_id}/messages",
        None,
    ),
    (
        "session_fork",
        "POST",
        "/api/sessions/{session_id}/fork",
        None,
    ),
    (
        "session_chat",
        "POST",
        "/api/sessions/{session_id}/chat",
        None,
    ),
    (
        "session_chat_stream",
        "POST",
        "/api/sessions/{session_id}/chat/stream",
        None,
    ),
    (
        "session_model_lock",
        "POST",
        "/api/sessions/{session_id}/model",
        None,
    ),
];

/// `_hermes_version`.
pub fn hermes_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// GET /health.
pub async fn health() -> Response {
    json_response(
        200,
        json!({"status": "ok", "platform": "hermes-agent", "version": hermes_version()}),
        &[],
    )
}

/// GET /health/detailed.
pub async fn health_detailed(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let runtime = hermes_gateway::status::read_runtime_status(&st.home).unwrap_or_default();
    let gw_state = runtime.get("gateway_state").cloned().unwrap_or(Value::Null);
    let active = runtime
        .get("active_agents")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut platforms = runtime
        .get("platforms")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let now = hermes_core::now();
    let api_status = json!({"active_runs": st.inflight(), "metrics_today": {}, "last_heartbeat": now,
        "started_at": st.started_at});
    let mut api_platform = platforms
        .get("api_server")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    api_platform
        .entry("state")
        .or_insert_with(|| json!("connected"));
    api_platform.insert("metrics".into(), api_status.clone());
    platforms.insert("api_server".into(), Value::Object(api_platform));
    let state_str = gw_state.as_str().unwrap_or("");
    let ready = matches!(state_str, "running" | "");
    let readiness = json!({"status": if ready { "ready" } else { "not_ready" }, "gateway_state": gw_state,
        "active_api_runs": st.inflight()});
    json_response(
        200,
        json!({
            "status": readiness["status"], "readiness": readiness, "platform": "hermes-agent",
            "version": hermes_version(), "gateway_state": gw_state, "platforms": platforms,
            "api_server": api_status, "metrics_today": {}, "last_heartbeat": now,
            "active_agents": active,
            "gateway_busy": active > 0,
            "gateway_drainable": state_str == "running",
            "exit_reason": runtime.get("exit_reason").cloned().unwrap_or(Value::Null),
            "updated_at": runtime.get("updated_at").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
            "pid": std::process::id(),
        }),
        &[],
    )
}

/// GET /v1/models.
pub async fn models(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let name = &st.cfg.model_name;
    let now = util::now_secs();
    let row = |id: &str, root: &str, parent: Value| {
        json!({"id": id, "object": "model", "created": now, "owned_by": "hermes", "permission": [],
            "root": root, "parent": parent})
    };
    let mut data = vec![row(name, name, Value::Null)];
    data.extend(
        st.cfg
            .model_routes
            .iter()
            .filter(|(alias, _)| alias != name)
            .map(|(alias, r)| row(alias, &r.model, json!(name))),
    );
    json_response(200, json!({"object": "list", "data": data}), &[])
}

/// `build_model_options_payload`: one row per built-in API-key provider plus `providers:` entries.
pub fn model_options_payload(config: &hermes_core::Config, include_unconfigured: bool) -> Value {
    let cur_provider = config.get_str("model.provider").unwrap_or("").to_string();
    let cur_model = config
        .get_str("model.default")
        .or_else(|| config.get_str("model.model"))
        .unwrap_or("")
        .to_string();
    let has_env = |names: &[&str]| {
        names
            .iter()
            .any(|n| std::env::var(n).is_ok_and(|v| !v.trim().is_empty()))
    };
    let mut rows: Vec<Value> = Vec::new();
    // ponytail: provider catalogs/pricing/capabilities are not fetched; rows list the saved model
    // and the profile's fallback models. Upgrade = port hermes_cli/inventory.py catalog fetches.
    for p in hermes_llm::profiles::PROVIDERS {
        if !p.registry || p.auth_type != "api_key" {
            continue;
        }
        let authenticated = has_env(p.key_env);
        let is_current = p.name.eq_ignore_ascii_case(&cur_provider);
        if !authenticated && !is_current && !include_unconfigured {
            continue;
        }
        let mut models: Vec<String> = Vec::new();
        if is_current && !cur_model.is_empty() {
            models.push(cur_model.clone());
        }
        for m in p.fallback_models {
            if !models.iter().any(|x| x == m) {
                models.push(m.to_string());
            }
        }
        let mut row = json!({"slug": p.name, "name": p.display_name, "is_current": is_current,
            "is_user_defined": false, "models": models, "total_models": models.len(),
            "authenticated": authenticated, "auth_type": p.auth_type,
            "key_env": p.key_env.first().copied().unwrap_or("")});
        if !p.aliases.is_empty() {
            let mut a: Vec<&str> = p.aliases.to_vec();
            a.sort_unstable();
            row["aliases"] = json!(a);
        }
        rows.push(row);
    }
    if let Some(Value::Object(user)) = config.get("providers") {
        for (key, entry) in user {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(key)
                .to_string();
            let mut models: Vec<Value> = match entry.get("models") {
                Some(Value::Array(a)) => a.clone(),
                Some(Value::Object(m)) => m.keys().map(|k| json!(k)).collect(),
                _ => Vec::new(),
            };
            if let Some(m) = entry.get("model").or_else(|| entry.get("default_model"))
                && !models.contains(m)
            {
                models.insert(0, m.clone());
            }
            let slug = format!("custom:{key}");
            rows.push(json!({"slug": key, "name": name,
                "is_current": cur_provider == *key || cur_provider == slug,
                "is_user_defined": true, "models": models, "total_models": models.len(),
                "api_url": entry.get("base_url").or_else(|| entry.get("api")).cloned().unwrap_or(Value::Null),
                "aliases": [slug]}));
        }
    }
    json!({"providers": rows, "model": cur_model, "provider": cur_provider})
}

/// GET /api/model/options.
pub async fn model_options(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let include = util::coerce_query_bool(q.get("include_unconfigured").map(String::as_str), true);
    json_response(
        200,
        model_options_payload(&st.authority.config, include),
        &[],
    )
}

/// GET /v1/capabilities.
pub async fn capabilities(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let mut features = Map::new();
    for (k, v) in [
        ("chat_completions", json!(true)),
        ("chat_completions_streaming", json!(true)),
        ("responses_api", json!(true)),
        ("responses_streaming", json!(true)),
        ("run_submission", json!(true)),
        (
            "runs_idempotency",
            json!({"supported": true, "durable": true, "retention_seconds": super::runs::IDEMPOTENCY_RETENTION_SECONDS}),
        ),
    ] {
        features.insert(k.into(), v);
    }
    for (k, v) in static_feature_flags() {
        features.insert(k.into(), v);
    }
    features.insert("run_unknown_resolution".into(), json!(true));
    features.insert("cors".into(), json!(!st.cfg.cors_origins.is_empty()));
    let endpoints: Map<String, Value> = CAPABILITY_ENDPOINTS
        .iter()
        .filter(|(_, _, _, f)| f.is_none_or(|f| features.get(f) == Some(&json!(true))))
        .map(|(n, m, p, _)| (n.to_string(), json!({"method": m, "path": p})))
        .collect();
    json_response(
        200,
        json!({
            "object": "hermes.api_server.capabilities", "platform": "hermes-agent",
            "model": st.cfg.model_name,
            "auth": {"type": "bearer", "required": !st.cfg.key.is_empty()},
            "runtime": {"mode": "server_agent", "tool_execution": "server", "split_runtime": false,
                "description": "The API server creates a server-side Hermes AIAgent; tools execute on the API-server host unless a future explicit split-runtime mode is enabled."},
            "features": features,
            "endpoints": endpoints,
        }),
        &[],
    )
}

/// The skills env for listings.
pub fn skills_env(
    home: &std::path::Path,
    config: std::sync::Arc<hermes_core::Config>,
) -> hermes_tools::skills::util::Env {
    hermes_tools::skills::util::Env {
        config,
        home: home.to_path_buf(),
        platform: None,
        cwd: std::env::current_dir().unwrap_or_default(),
        session_id: String::new(),
        task_id: String::new(),
        background_review: false,
        ctx: None,
    }
}

/// `sort_skills(find_all_skills(skip_disabled=False))`.
pub fn list_skills(
    home: &std::path::Path,
    config: std::sync::Arc<hermes_core::Config>,
) -> Vec<Value> {
    let env = skills_env(home, config);
    let mut skills = hermes_tools::skills::catalog::find_all_skills(&env, false);
    skills.sort_by(|a, b| {
        let k = |v: &Value| {
            (
                v["category"].as_str().unwrap_or("").to_string(),
                v["name"].as_str().unwrap_or("").to_string(),
            )
        };
        k(a).cmp(&k(b))
    });
    skills
}

/// GET /v1/skills.
pub async fn skills(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let skills = list_skills(&st.home, st.authority.config.clone());
    json_response(200, json!({"object": "list", "data": skills}), &[])
}

/// `_toolset_has_keys`.
// ponytail: only the web backends' keys are checked; out-of-scope media toolsets report false.
pub fn toolset_configured(name: &str) -> bool {
    let set = |k: &str| std::env::var(k).is_ok_and(|v| !v.trim().is_empty());
    match name {
        "web" => [
            "FIRECRAWL_API_KEY",
            "FIRECRAWL_API_URL",
            "TAVILY_API_KEY",
            "EXA_API_KEY",
            "PARALLEL_API_KEY",
            "SEARXNG_URL",
            "BRAVE_API_KEY",
        ]
        .iter()
        .any(|k| set(k)),
        "vision" | "image_gen" | "video_gen" | "tts" | "browser" => false,
        _ => true,
    }
}

/// Configurable toolsets with enabled/configured state for `platform`.
pub fn toolset_rows(
    home: &std::path::Path,
    config: &hermes_core::Config,
    platform: &str,
) -> Vec<Value> {
    let reg = hermes_tools::registry::Registry::new();
    let enabled =
        hermes_tools::toolsets::get_platform_tools(&reg, &config.tree, home, platform, false);
    hermes_tools::toolsets::CONFIGURABLE_TOOLSETS
        .iter()
        .map(|(name, label, desc)| {
            let mut tools = hermes_tools::toolsets::resolve_toolset(&reg, name, true);
            tools.sort();
            tools.dedup();
            json!({"name": name, "label": label, "description": desc,
                "enabled": enabled.contains(*name), "configured": toolset_configured(name), "tools": tools})
        })
        .collect()
}

/// GET /v1/toolsets.
pub async fn toolsets(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let data = toolset_rows(&st.home, &st.authority.config, "api_server");
    json_response(
        200,
        json!({"object": "list", "platform": "api_server", "data": data}),
        &[],
    )
}
