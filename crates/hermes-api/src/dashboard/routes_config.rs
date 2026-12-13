//! Config, keys and model routes (upstream `web_routers/config_env.py`, `analytics.py` raw
//! config, `models.py`, `web_server_config.py`).

use super::auth::detail;
use super::{DashState, Q, load_config, missing, obj, scoped};
use crate::util::ok_or_return;
use crate::util::{self, json_response};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Map, Value, json};

/// `_CATEGORY_ORDER`.
pub const CATEGORY_ORDER: [&str; 15] = [
    "general",
    "agent",
    "terminal",
    "display",
    "delegation",
    "memory",
    "compression",
    "security",
    "browser",
    "voice",
    "tts",
    "stt",
    "logging",
    "discord",
    "auxiliary",
];

/// `_CATEGORY_MERGE`.
fn merge_category(c: &str) -> &str {
    match c {
        "privacy" | "approvals" | "telemetry" | "auth" => "security",
        "context" | "skills" | "cron" | "network" | "models_dev" | "checkpoints"
        | "code_execution" | "prompt_caching" | "bot_mode" | "goals" | "onboarding" | "mcp"
        | "computer_use" | "plugins" | "runtime" | "nous" | "connections" | "fallback" => "agent",
        "human_delay" | "dashboard" => "display",
        "updates" | "doctor" | "session" => "general",
        "telegram" => "discord",
        other => other,
    }
}

/// `_AUX_TASK_SLOTS`.
pub const AUX_TASK_SLOTS: [&str; 11] = [
    "vision",
    "compression",
    "approval",
    "mcp",
    "title_generation",
    "review",
    "voice_chat",
    "triage_specifier",
    "kanban_decomposer",
    "profile_describer",
    "curator",
];

fn infer_type(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::Array(_) => "list",
        Value::Object(_) => "object",
        _ => "string",
    }
}

fn title_case(s: &str) -> String {
    let mut out = String::new();
    let mut up = true;
    for c in s.chars() {
        if c.is_alphabetic() {
            if up {
                out.extend(c.to_uppercase());
            } else {
                out.extend(c.to_lowercase());
            }
            up = false;
        } else {
            out.push(c);
            up = true;
        }
    }
    out
}

/// `_build_schema_from_config` over the defaults (+ the virtual `model_context_length`).
// ponytail: `_SCHEMA_OVERRIDES` (select options/descriptions) are not ported; fields use the inferred shape.
pub fn schema() -> Map<String, Value> {
    fn walk(v: &Map<String, Value>, prefix: &str, out: &mut Map<String, Value>) {
        for (k, val) in v {
            let full = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            if full == "_config_version" {
                continue;
            }
            if let Value::Object(m) = val {
                walk(m, &full, out);
                continue;
            }
            let cat = if prefix.is_empty() {
                "general"
            } else {
                prefix.split('.').next().unwrap_or("general")
            };
            out.insert(
                full.clone(),
                json!({"type": infer_type(val), "description": title_case(&full.replace('.', " → ").replace('_', " ")),
                    "category": merge_category(cat)}),
            );
            if full == "model" {
                out.insert(
                    "model_context_length".into(),
                    json!({"type": "number", "description": "Context length override (0 = auto-detect)", "category": "general"}),
                );
            }
        }
    }
    let mut out = Map::new();
    if let Value::Object(m) = hermes_core::config::defaults() {
        walk(m, "", &mut out);
    }
    out
}

pub fn router() -> Router<DashState> {
    Router::new()
        .route("/api/config", get(get_config).put(put_config))
        .route(
            "/api/config/defaults",
            get(|| async { json_response(200, hermes_core::config::defaults().clone(), &[]) }),
        )
        .route(
            "/api/config/schema",
            get(|| async {
                json_response(
                    200,
                    json!({"fields": schema(), "category_order": CATEGORY_ORDER}),
                    &[],
                )
            }),
        )
        .route("/api/config/raw", get(get_raw).put(put_raw))
        .route("/api/env", get(get_env).put(put_env).delete(delete_env))
        .route("/api/env/reveal", post(reveal_env))
        .route("/api/model/info", get(model_info))
        .route("/api/model/options", get(model_options))
        .route("/api/model/auxiliary", get(auxiliary))
        .route("/api/model/set", post(model_set))
}

/// `_normalize_config_for_web`.
pub fn normalize_for_web(mut c: Map<String, Value>) -> Map<String, Value> {
    match c.get("model").cloned() {
        Some(Value::Object(m)) => {
            let name = m
                .get("default")
                .or_else(|| m.get("name"))
                .cloned()
                .unwrap_or(json!(""));
            c.insert("model".into(), name);
            let ctx = m
                .get("context_length")
                .filter(|v| v.is_i64())
                .cloned()
                .unwrap_or(json!(0));
            c.insert("model_context_length".into(), ctx);
        }
        _ => {
            c.insert("model_context_length".into(), json!(0));
        }
    }
    c.retain(|k, _| !k.starts_with('_'));
    c
}

async fn get_config(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let tree = load_config(&home)
        .tree
        .as_object()
        .cloned()
        .unwrap_or_default();
    json_response(200, Value::Object(normalize_for_web(tree)), &[])
}

/// `_denormalize_config_from_web` against the on-disk `model` block.
fn denormalize(mut c: Map<String, Value>, disk: &Value) -> Map<String, Value> {
    c.remove("_model_meta");
    let ctx_sent = c.contains_key("model_context_length");
    let ctx = c
        .remove("model_context_length")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let model = c.get("model").and_then(Value::as_str).map(str::to_string);
    if model.as_deref().is_none_or(str::is_empty) && !ctx_sent {
        return c;
    }
    let mut block = disk
        .get("model")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        block.insert("default".into(), json!(m));
    }
    if ctx_sent {
        if ctx > 0 {
            block.insert("context_length".into(), json!(ctx));
        } else {
            block.remove("context_length");
        }
    }
    c.insert("model".into(), Value::Object(block));
    c
}

async fn put_config(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let Some(Value::Object(cfg)) = b.get("config").cloned() else {
        return missing();
    };
    let loaded = match hermes_core::config::load(&home) {
        Ok(l) => l,
        Err(e) => return detail(500, &e.to_string()),
    };
    let mut merged = loaded.config.tree.clone();
    hermes_core::config::deep_merge(
        &mut merged,
        Value::Object(denormalize(cfg, &loaded.config.tree)),
    );
    match hermes_core::config::save(&home, &merged, &loaded.state) {
        Ok(_) => json_response(200, json!({"ok": true}), &[]),
        Err(e) => detail(400, &e.to_string()),
    }
}

async fn get_raw(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let path = hermes_core::config::config_path(&home);
    let yaml = std::fs::read_to_string(&path).unwrap_or_default();
    json_response(
        200,
        json!({"yaml": yaml, "path": path.display().to_string()}),
        &[],
    )
}

async fn put_raw(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let Some(text) = b.get("yaml_text").and_then(Value::as_str) else {
        return missing();
    };
    match hermes_core::yaml11::parse(text) {
        Ok(Value::Object(_)) | Ok(Value::Null) => {}
        Ok(_) => return detail(400, "Invalid YAML: top level must be a mapping"),
        Err(e) => return detail(400, &format!("Invalid YAML: {e}")),
    }
    let path = hermes_core::config::config_path(&home);
    if let Some(p) = path.exists().then_some(&path) {
        hermes_core::config::backup_config(&home, p, "web_raw");
    }
    match hermes_core::fsutil::atomic_write(
        &path,
        text.as_bytes(),
        hermes_core::fsutil::Mode::PreserveOr(0o600),
    ) {
        Ok(()) => json_response(200, json!({"ok": true}), &[]),
        Err(e) => detail(500, &e.to_string()),
    }
}

const MESSAGING_PREFIXES: [&str; 3] = ["TELEGRAM_", "DISCORD_", "WEBHOOK_"];

fn env_row(name: &str, value: Option<&str>, custom: bool) -> Value {
    let is_password = custom
        || hermes_core::env_registry::PASSWORD_ENV.contains(&name)
        || hermes_core::config::is_credential_env_name(name);
    let category = if custom {
        "custom"
    } else if MESSAGING_PREFIXES.iter().any(|p| name.starts_with(p)) {
        "messaging"
    } else if name.ends_with("_API_KEY") || name.ends_with("_BASE_URL") {
        "provider"
    } else {
        "setting"
    };
    let set = value.is_some_and(|v| !v.is_empty());
    json!({"is_set": set, "redacted_value": value.filter(|v| !v.is_empty()).map(hermes_core::config::mask_secret),
        "description": "", "url": null, "category": category, "is_password": is_password, "tools": [],
        "advanced": false, "channel_managed": MESSAGING_PREFIXES.iter().any(|p| name.starts_with(p)),
        "provider": "", "provider_label": "", "provider_profiles": [], "provider_primary": false, "custom": custom})
}

fn env_on_disk(home: &std::path::Path) -> Vec<(String, String)> {
    hermes_core::dotenv::read_file_raw(&hermes_core::config::env_path(home))
        .unwrap_or_default()
        .into_iter()
        .map(|(k, v)| (k, v.unwrap_or_default()))
        .collect()
}

async fn get_env(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let disk = env_on_disk(&home);
    let get = |k: &str| disk.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let mut out = Map::new();
    for name in hermes_core::env_registry::REGISTERED_ENV {
        out.insert(name.to_string(), env_row(name, get(name), false));
    }
    for (k, v) in &disk {
        if !out.contains_key(k) && !MESSAGING_PREFIXES.iter().any(|p| k.starts_with(p)) {
            out.insert(k.clone(), env_row(k, Some(v), true));
        }
    }
    json_response(200, Value::Object(out), &[])
}

async fn put_env(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let (Some(key), Some(value)) = (
        b.get("key").and_then(Value::as_str),
        b.get("value").and_then(Value::as_str),
    ) else {
        return missing();
    };
    if hermes_core::config::is_redacted_credential_value(value) {
        return detail(
            400,
            "Refusing to save a redacted preview as the credential value",
        );
    }
    match hermes_core::dotenv::save_env_value(&home, key, value) {
        Ok(_) => json_response(200, json!({"ok": true}), &[]),
        Err(e) => detail(400, &e),
    }
}

async fn delete_env(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let Some(key) = b.get("key").and_then(Value::as_str) else {
        return missing();
    };
    match hermes_core::dotenv::remove_env_value(&home, key) {
        Ok(true) => json_response(200, json!({"ok": true}), &[]),
        Ok(false) => detail(404, &format!("{key} not found in .env")),
        Err(e) => detail(400, &e),
    }
}

async fn reveal_env(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let Some(key) = b.get("key").and_then(Value::as_str) else {
        return missing();
    };
    match env_on_disk(&home).into_iter().find(|(k, _)| k == key) {
        Some((_, v)) => json_response(200, json!({"key": key, "value": v}), &[]),
        None => detail(404, &format!("{key} not set")),
    }
}

fn main_model(cfg: &hermes_core::Config) -> (String, String) {
    match cfg.get("model") {
        Some(Value::Object(m)) => (
            m.get("default")
                .or_else(|| m.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            m.get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        Some(Value::String(s)) => (s.clone(), String::new()),
        _ => (String::new(), String::new()),
    }
}

async fn model_info(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let cfg = load_config(&home);
    let (model, provider) = main_model(&cfg);
    let config_ctx = cfg
        .get_i64("model.context_length")
        .filter(|n| *n > 0)
        .unwrap_or(0);
    // ponytail: no models.dev probe; auto context = 0 and empty capabilities unless configured.
    let auto_ctx = 0;
    json_response(
        200,
        json!({"model": model, "provider": provider, "auto_context_length": auto_ctx,
            "config_context_length": config_ctx, "effective_context_length": if config_ctx > 0 { config_ctx } else { auto_ctx },
            "capabilities": {}}),
        &[],
    )
}

async fn model_options(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let include = util::coerce_query_bool(q.get("include_unconfigured").map(String::as_str), false);
    json_response(
        200,
        crate::api::info::model_options_payload(&load_config(&home), include),
        &[],
    )
}

async fn auxiliary(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let cfg = load_config(&home);
    let tasks: Vec<Value> = AUX_TASK_SLOTS
        .iter()
        .map(|slot| {
            let s = |k: &str| cfg.get(&format!("auxiliary.{slot}.{k}")).filter(|v| !v.is_null()).map(hermes_core::pyjson::py_str).unwrap_or_default();
            let provider = Some(s("provider")).filter(|p| !p.is_empty()).unwrap_or_else(|| "auto".into());
            let base_url = s("base_url");
            let local = base_url.contains("127.0.0.1") || base_url.contains("localhost");
            json!({"task": slot, "provider": provider, "model": s("model"), "base_url": base_url,
                "reasoning_effort": Some(s("reasoning_effort")).filter(|r| !r.is_empty()), "local_endpoint": local})
        })
        .collect();
    let (model, provider) = main_model(&cfg);
    json_response(
        200,
        json!({"tasks": tasks, "main": {"provider": provider, "model": model}}),
        &[],
    )
}

async fn model_set(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let s = |k: &str| {
        b.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let (scope, provider, model, task) = (s("scope"), s("provider"), s("model"), s("task"));
    let mut data = Map::new();
    let tasks: Vec<&str> = match scope.as_str() {
        "main" => {
            if model.is_empty() {
                return detail(400, "model is required");
            }
            let mut m = Map::new();
            m.insert("default".into(), json!(model));
            if !provider.is_empty() {
                m.insert("provider".into(), json!(provider));
            }
            if let Some(u) = b
                .get("base_url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
            {
                m.insert("base_url".into(), json!(u));
            }
            data.insert("model".into(), Value::Object(m));
            Vec::new()
        }
        "auxiliary" => {
            let tasks: Vec<&str> = if task.is_empty() || task == "__all__" {
                AUX_TASK_SLOTS.to_vec()
            } else if let Some(t) = AUX_TASK_SLOTS.iter().find(|t| **t == task) {
                vec![*t]
            } else {
                return detail(400, &format!("Unknown auxiliary task: {task}"));
            };
            let mut aux = Map::new();
            for t in &tasks {
                aux.insert(t.to_string(), json!({"provider": if provider.is_empty() { "auto" } else { &provider }, "model": model}));
            }
            data.insert("auxiliary".into(), Value::Object(aux));
            tasks
        }
        _ => return detail(400, "scope must be 'main' or 'auxiliary'"),
    };
    if let Err(e) = super::set_config_keys(&home, &data) {
        return detail(500, &e.to_string());
    }
    let mut out = json!({"ok": true, "scope": scope, "provider": provider, "model": model});
    if scope == "auxiliary" {
        out["tasks"] = json!(tasks);
    }
    json_response(200, out, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_shape_from_defaults() {
        let s = schema();
        assert!(!s.contains_key("_config_version"));
        let f = s
            .get("memory.memory_char_limit")
            .expect("memory.memory_char_limit field");
        assert_eq!(f["type"], "number");
        assert_eq!(f["category"], "memory");
        assert_eq!(f["description"], "Memory → Memory Char Limit");
        let keys: Vec<&String> = s.keys().collect();
        let mi = keys.iter().position(|k| *k == "model");
        if let Some(i) = mi {
            assert_eq!(keys[i + 1], "model_context_length");
        }
    }

    #[test]
    fn web_normalization_round_trip() {
        let c: Map<String, Value> = serde_json::from_value(json!({"model": {"default": "m", "provider": "p", "context_length": 5}, "_config_version": 57})).unwrap();
        let web = normalize_for_web(c);
        assert_eq!(web["model"], "m");
        assert_eq!(web["model_context_length"], 5);
        assert!(!web.contains_key("_config_version"));
        let back = denormalize(
            web,
            &json!({"model": {"default": "m", "provider": "p", "context_length": 5}}),
        );
        assert_eq!(
            back["model"],
            json!({"default": "m", "provider": "p", "context_length": 5})
        );
    }
}
