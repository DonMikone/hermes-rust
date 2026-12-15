//! Pairing, webhooks, channels, MCP and system routes (upstream `web_routers/ops.py`,
//! `messaging.py`, `mcp.py`, `actions.py`, `status.py` system stats).

use super::auth::detail;
use super::{DashState, Q, destructive, load_config, missing, obj, scoped, set_config};
use crate::util::ok_or_return;
use crate::util::{self, json_response};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub fn router() -> Router<DashState> {
    Router::new()
        .route("/api/pairing", get(pairing))
        .route("/api/pairing/approve", post(pairing_approve))
        .route("/api/pairing/revoke", post(pairing_revoke))
        .route("/api/pairing/clear-pending", post(pairing_clear))
        .route("/api/webhooks", get(webhooks).post(webhook_create))
        .route("/api/webhooks/enable", post(webhooks_enable))
        .route("/api/webhooks/{name}", delete(webhook_delete))
        .route("/api/webhooks/{name}/enabled", put(webhook_enabled))
        .route("/api/messaging/platforms", get(platforms))
        .route("/api/messaging/platforms/{id}", put(platform_update))
        .route("/api/messaging/platforms/{id}/test", post(platform_test))
        .route("/api/mcp/servers", get(mcp_list).post(mcp_add))
        .route("/api/mcp/servers/{name}", delete(mcp_remove))
        .route("/api/mcp/servers/{name}/test", post(mcp_test))
        .route("/api/mcp/servers/{name}/enabled", put(mcp_enabled))
        .route("/api/mcp/servers/{name}/auth", post(mcp_auth))
        .route("/api/mcp/oauth/flows/{flow_id}", get(mcp_flow))
        .route("/api/gateway/{action}", post(gateway_action))
        .route("/api/system/stats", get(system_stats))
        .route("/api/memory", get(memory))
        .route("/api/memory/reset", post(memory_reset))
        .route("/api/ops/doctor", post(doctor))
        .route("/api/actions/{name}/status", get(action_status))
        .route(
            "/api/ops/hooks",
            get(hooks).post(hook_add).delete(hook_delete),
        )
}

// ── pairing ──────────────────────────────────────────────────────────────────────────────

fn pairing_store(
    home: &std::path::Path,
) -> Result<hermes_gateway::pairing::PairingStore, Response> {
    hermes_gateway::pairing::PairingStore::open(home).map_err(|e| detail(500, &e.to_string()))
}

async fn pairing(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let store = ok_or_return!(pairing_store(&home));
    let pending: Vec<Value> = store
        .list_pending(None)
        .unwrap_or_default()
        .into_iter()
        .map(|p| json!({"platform": p.platform, "user_id": p.user_id, "user_name": p.user_name, "request_id": p.request_id, "age_minutes": p.age_minutes}))
        .collect();
    json_response(
        200,
        json!({"pending": pending, "approved": store.list_approved(None)}),
        &[],
    )
}

async fn pairing_approve(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let platform = b
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let target = b
        .get("request_id")
        .or_else(|| b.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if platform.is_empty() || target.is_empty() {
        return detail(400, "platform and request_id or code are required");
    }
    let store = ok_or_return!(pairing_store(&home));
    let by_request = b.get("request_id").is_some_and(hermes_core::config::truthy)
        || hermes_gateway::pairing::PairingStore::looks_like_request_id(&target);
    let r = if by_request {
        store.approve_request(&platform, &target)
    } else {
        store.approve_code(&platform, &target.to_uppercase())
    };
    match r {
        Ok(Some(user)) => json_response(200, json!({"ok": true, "user": user}), &[]),
        Ok(None) if !by_request && store.is_locked_out(&platform) => detail(
            429,
            &format!("Platform '{platform}' is locked out after too many failed approvals."),
        ),
        Ok(None) => detail(
            404,
            &format!("Pairing request or code not found or expired for platform '{platform}'."),
        ),
        Err(e) => detail(500, &e.to_string()),
    }
}

async fn pairing_revoke(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let platform = b
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let user = b.get("user_id").and_then(Value::as_str).unwrap_or("");
    if platform.is_empty() || user.is_empty() {
        return detail(400, "platform and user_id are required");
    }
    match pairing_store(&home).map(|s| s.revoke(&platform, user)) {
        Ok(Ok(true)) => json_response(200, json!({"ok": true}), &[]),
        Ok(Ok(false)) => detail(
            404,
            &format!("User {user} not found in approved list for {platform}."),
        ),
        Ok(Err(e)) => detail(500, &e.to_string()),
        Err(r) => r,
    }
}

async fn pairing_clear(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    match pairing_store(&home).map(|s| s.clear_pending(None)) {
        Ok(Ok(n)) => json_response(200, json!({"ok": true, "cleared": n}), &[]),
        Ok(Err(e)) => detail(500, &e.to_string()),
        Err(r) => r,
    }
}

// ── webhooks (`webhook_subscriptions.json`, same store as `hermes webhook`) ─────────────

fn subs_path(home: &std::path::Path) -> PathBuf {
    home.join("webhook_subscriptions.json")
}

fn load_subs(home: &std::path::Path) -> Map<String, Value> {
    std::fs::read(subs_path(home))
        .ok()
        .and_then(|b| {
            serde_json::from_slice::<Value>(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).ok()
        })
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn mutate_subs<R>(
    home: &std::path::Path,
    f: impl FnOnce(&mut Map<String, Value>) -> Result<R, Response>,
) -> Result<R, Response> {
    let lock = home.join(".webhook_subscriptions.lock");
    let _g = hermes_core::fsutil::lock_exclusive(
        &lock,
        std::time::Duration::from_secs(10),
        "webhook subscriptions are locked by another writer",
    )
    .map_err(|e| detail(500, &e.to_string()))?;
    let mut subs = load_subs(home);
    let r = f(&mut subs)?;
    let text = serde_json::to_string_pretty(&Value::Object(subs)).unwrap_or_default();
    hermes_core::fsutil::atomic_write(
        &subs_path(home),
        text.as_bytes(),
        hermes_core::fsutil::Mode::Force(0o600),
    )
    .map_err(|e| detail(500, &e.to_string()))?;
    Ok(r)
}

fn webhook_cfg(home: &std::path::Path) -> (bool, String) {
    let cfg = load_config(home);
    let enabled = cfg
        .get("platforms.webhook.enabled")
        .is_some_and(hermes_core::config::truthy);
    let host = cfg
        .get_str("platforms.webhook.extra.host")
        .unwrap_or("")
        .to_string();
    let port = cfg
        .get("platforms.webhook.extra.port")
        .map(hermes_core::pyjson::py_str)
        .unwrap_or_else(|| "8644".into());
    let mut h = if host.is_empty() || host == "0.0.0.0" || host == "::" {
        "localhost".to_string()
    } else {
        host
    };
    if h.contains(':') && !h.starts_with('[') {
        h = format!("[{h}]");
    }
    (enabled, format!("http://{h}:{port}"))
}

fn route_summary(name: &str, r: &Value, base: &str) -> Value {
    json!({"name": name, "description": r.get("description").cloned().unwrap_or(json!("")),
        "events": r.get("events").cloned().unwrap_or(json!([])),
        "deliver": r.get("deliver").cloned().unwrap_or(json!("log")),
        "deliver_only": r.get("deliver_only").is_some_and(hermes_core::config::truthy),
        "prompt": r.get("prompt").cloned().unwrap_or(json!("")),
        "script": r.get("script").cloned().unwrap_or(json!("")),
        "skills": r.get("skills").cloned().unwrap_or(json!([])),
        "created_at": r.get("created_at").cloned().unwrap_or(Value::Null),
        "url": format!("{base}/webhooks/{name}"),
        "signature": r.get("signature").cloned().unwrap_or(Value::Null),
        "secret_set": r.get("secret").is_some_and(hermes_core::config::truthy),
        "enabled": r.get("enabled") != Some(&json!(false))})
}

async fn webhooks(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let (enabled, base) = webhook_cfg(&home);
    let subs: Vec<Value> = load_subs(&home)
        .iter()
        .map(|(n, r)| route_summary(n, r, &base))
        .collect();
    json_response(
        200,
        json!({"enabled": enabled, "base_url": base, "subscriptions": subs}),
        &[],
    )
}

async fn webhooks_enable(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    ok_or_return!(set_config(&home, "platforms.webhook.enabled", &json!(true)));
    let running = hermes_gateway::status::get_running_pid(&home).is_some();
    let mut out =
        json!({"ok": true, "platform": "webhook", "enabled": true, "needs_restart": running});
    if running {
        out["restart_started"] = json!(false);
    }
    json_response(200, out, &[])
}

async fn webhook_create(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    if !webhook_cfg(&home).0 {
        return detail(
            400,
            "Webhook platform is not enabled. Enable it from the Webhooks page first.",
        );
    }
    let name = b
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase()
        .replace(' ', "-");
    let valid = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !valid {
        return detail(
            400,
            "Invalid name. Use lowercase alphanumeric with hyphens/underscores.",
        );
    }
    let deliver = b
        .get("deliver")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("log")
        .to_string();
    let deliver_only = b
        .get("deliver_only")
        .is_some_and(hermes_core::config::truthy);
    if deliver_only && deliver == "log" {
        return detail(
            400,
            "Direct delivery requires a real target (telegram, discord, …), not 'log'.",
        );
    }
    let list = |k: &str| -> Vec<String> {
        b.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let secret = b
        .get("secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| hermes_core::token_urlsafe(32));
    let (_, base) = webhook_cfg(&home);
    let r = mutate_subs(&home, |subs| {
        let prev = subs.get(&name).cloned();
        let mut route = json!({
            "description": b.get("description").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("Dashboard-created subscription: {name}")),
            "events": list("events"), "secret": secret, "prompt": b.get("prompt").and_then(Value::as_str).unwrap_or(""),
            "skills": list("skills"), "deliver": deliver,
            "created_at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        });
        match (
            b.get("signature").and_then(Value::as_str),
            prev.as_ref().and_then(|p| p.get("signature")),
        ) {
            (Some(s), _) => route["signature"] = json!(s),
            (None, Some(s)) => route["signature"] = s.clone(),
            (None, None) if prev.is_none() => route["signature"] = json!("generic"),
            _ => {}
        }
        if let Some(s) = b
            .get("script")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            route["script"] = json!(s);
        }
        if deliver_only {
            route["deliver_only"] = json!(true);
        }
        if let Some(c) = b
            .get("deliver_chat_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            route["deliver_extra"] = json!({"chat_id": c});
        }
        subs.insert(name.clone(), route.clone());
        Ok(route)
    });
    match r {
        Ok(route) => {
            let mut s = route_summary(&name, &route, &base);
            s["secret"] = json!(secret);
            json_response(200, s, &[])
        }
        Err(r) => r,
    }
}

async fn webhook_delete(
    State(st): State<DashState>,
    Path(name): Path<String>,
    Query(q): Q,
) -> Response {
    let home = ok_or_return!(destructive(&st, &q, None, "webhook delete"));
    let key = name.trim().to_lowercase();
    match mutate_subs(&home, |subs| {
        subs.remove(&key)
            .map(|_| ())
            .ok_or_else(|| detail(404, &format!("No subscription named '{key}'")))
    }) {
        Ok(()) => json_response(200, json!({"ok": true}), &[]),
        Err(r) => r,
    }
}

async fn webhook_enabled(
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
    let key = name.trim().to_lowercase();
    match mutate_subs(&home, |subs| match subs.get_mut(&key) {
        Some(r) => {
            r["enabled"] = json!(enabled);
            Ok(())
        }
        None => Err(detail(404, &format!("No subscription named '{key}'"))),
    }) {
        Ok(()) => json_response(
            200,
            json!({"ok": true, "name": key, "enabled": enabled}),
            &[],
        ),
        Err(r) => r,
    }
}

// ── messaging channels ───────────────────────────────────────────────────────────────────

struct EnvSpec {
    key: &'static str,
    required: bool,
    prompt: &'static str,
    password: bool,
    list: bool,
}

const fn ev(
    key: &'static str,
    required: bool,
    prompt: &'static str,
    password: bool,
    list: bool,
) -> EnvSpec {
    EnvSpec {
        key,
        required,
        prompt,
        password,
        list,
    }
}

const CHANNELS: [(&str, &str, &str, &str, &[EnvSpec]); 5] = [
    (
        "telegram",
        "Telegram",
        "Chat with Hermes from Telegram.",
        "https://core.telegram.org/bots#how-do-i-create-a-bot",
        &[
            ev(
                "TELEGRAM_BOT_TOKEN",
                true,
                "Bot token from @BotFather",
                true,
                false,
            ),
            ev(
                "TELEGRAM_ALLOWED_USERS",
                false,
                "Allowed user IDs (comma-separated)",
                false,
                true,
            ),
            ev(
                "TELEGRAM_HOME_CHANNEL",
                false,
                "Home channel chat ID",
                false,
                false,
            ),
        ],
    ),
    (
        "discord",
        "Discord",
        "Chat with Hermes from Discord.",
        "https://discord.com/developers/applications",
        &[
            ev("DISCORD_BOT_TOKEN", true, "Bot token", true, false),
            ev(
                "DISCORD_ALLOWED_USERS",
                false,
                "Allowed user IDs (comma-separated)",
                false,
                true,
            ),
            ev(
                "DISCORD_HOME_CHANNEL",
                false,
                "Home channel ID",
                false,
                false,
            ),
        ],
    ),
    (
        "mattermost",
        "Mattermost",
        "Connect Hermes to Mattermost channels and direct messages.",
        "https://mattermost.com/deploy/",
        &[
            ev(
                "MATTERMOST_URL",
                true,
                "Mattermost server URL",
                false,
                false,
            ),
            ev(
                "MATTERMOST_TOKEN",
                true,
                "Mattermost bot token",
                true,
                false,
            ),
            ev(
                "MATTERMOST_ALLOWED_USERS",
                false,
                "Allowed users (comma-separated)",
                false,
                true,
            ),
        ],
    ),
    (
        "slack",
        "Slack",
        "Use Hermes from Slack via Socket Mode. Add allowed Slack member IDs so connected bots can respond.",
        "https://api.slack.com/apps",
        &[
            ev(
                "SLACK_BOT_TOKEN",
                true,
                "Slack Bot Token (xoxb-...)",
                true,
                false,
            ),
            ev(
                "SLACK_APP_TOKEN",
                true,
                "Slack App Token (xapp-...)",
                true,
                false,
            ),
            ev(
                "SLACK_ALLOWED_USERS",
                false,
                "Allowed Slack member IDs",
                false,
                true,
            ),
        ],
    ),
    (
        "webhook",
        "Webhook",
        "Receive events over HTTP webhooks.",
        "https://hermes-agent.nousresearch.com/docs/user-guide/messaging/webhooks",
        &[ev(
            "WEBHOOK_SECRET",
            false,
            "Default HMAC secret",
            true,
            false,
        )],
    ),
];

/// Slack `dashboard_card.py` `_ENV_VALUE_RULES`: reject credentials pasted into the wrong field.
fn check_env_value(key: &str, v: &str) -> Result<(), &'static str> {
    let ok = match key {
        "SLACK_BOT_TOKEN" => v.starts_with("xoxb-"),
        "SLACK_APP_TOKEN" => v.starts_with("xapp-"),
        "SLACK_ALLOWED_USERS" => v.split(',').map(str::trim).all(|u| {
            u.is_empty()
                || u == "*"
                || (u.len() >= 3
                    && u.starts_with(['U', 'W'])
                    && u[1..]
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
        }),
        _ => true,
    };
    if ok {
        return Ok(());
    }
    Err(match key {
        "SLACK_BOT_TOKEN" => {
            "Slack Bot Token must start with xoxb-. Paste the bot token from OAuth & Permissions."
        }
        "SLACK_APP_TOKEN" => {
            "Slack App Token must start with xapp-. Paste the app-level token from Basic Information > App-Level Tokens."
        }
        _ => "Slack allowed user IDs must be comma-separated member IDs like U01ABC2DEF3.",
    })
}

fn env_value(home: &std::path::Path, k: &str) -> Option<String> {
    std::env::var(k)
        .ok()
        .or_else(|| hermes_core::config::get_env_value(home, k))
        .filter(|v| !v.is_empty())
}

async fn platforms(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let cfg = load_config(&home);
    let runtime = hermes_gateway::status::read_runtime_status(&home).unwrap_or_default();
    let running = hermes_gateway::status::get_running_pid(&home).is_some();
    let rows: Vec<Value> = CHANNELS
        .iter()
        .map(|(id, name, desc, docs, envs)| {
            let enabled = cfg.get(&format!("platforms.{id}.enabled")).is_some_and(hermes_core::config::truthy);
            let env_vars: Vec<Value> = envs
                .iter()
                .map(|e| {
                    let v = env_value(&home, e.key);
                    let mut row = json!({"key": e.key, "required": e.required, "is_set": v.is_some(),
                        "redacted_value": v.as_deref().map(hermes_core::config::mask_secret), "description": e.prompt,
                        "prompt": e.prompt, "help": "", "url": null, "is_password": e.password, "is_list": e.list, "advanced": false});
                    if !e.password {
                        row["value"] = json!(v);
                    }
                    row
                })
                .collect();
            let configured = envs.iter().filter(|e| e.required).all(|e| env_value(&home, e.key).is_some()) || (*id == "webhook" && enabled);
            let ps = runtime.get("platforms").and_then(|p| p.get(*id)).cloned().unwrap_or(json!({}));
            let home_channel = envs.iter().find(|e| e.key.ends_with("_HOME_CHANNEL")).and_then(|e| env_value(&home, e.key)).map(|c| json!({"platform": id, "chat_id": c, "name": "Home"}));
            json!({"id": id, "name": name, "description": desc, "docs_url": docs, "enabled": enabled, "configured": configured,
                "gateway_running": running, "state": ps.get("state").cloned().unwrap_or(json!(if enabled { "disconnected" } else { "disabled" })),
                "error_code": ps.get("error_code").cloned().unwrap_or(Value::Null),
                "error_message": ps.get("error_message").cloned().unwrap_or(Value::Null),
                "updated_at": ps.get("updated_at").cloned().unwrap_or(Value::Null),
                "home_channel": home_channel, "env_vars": env_vars})
        })
        .collect();
    let profile =
        hermes_gateway::status::profile_label_for_home(&home).unwrap_or_else(|| "default".into());
    let start = if profile == "default" {
        "hermes-rs gateway run".to_string()
    } else {
        format!("hermes-rs -p {profile} gateway run")
    };
    json_response(
        200,
        json!({"env_path": hermes_core::config::env_path(&home).display().to_string(), "gateway_start_command": start, "platforms": rows}),
        &[],
    )
}

async fn platform_update(
    State(st): State<DashState>,
    Path(id): Path<String>,
    Query(q): Q,
    body: Bytes,
) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let Some((_, _, _, _, envs)) = CHANNELS.iter().find(|c| c.0 == id) else {
        return detail(404, &format!("Unknown platform: {id}"));
    };
    if let Some(env) = b.get("env").and_then(Value::as_object) {
        // Validate the whole request before writing anything (upstream `_apply`).
        for (k, v) in env {
            if !envs.iter().any(|e| e.key == k) {
                return detail(400, &format!("{k} is not a {id} setting"));
            }
            if let Err(msg) = check_env_value(k, hermes_core::pyjson::py_str(v).trim()) {
                return detail(400, msg);
            }
        }
        for (k, v) in env {
            if let Err(e) =
                hermes_core::dotenv::save_env_value(&home, k, &hermes_core::pyjson::py_str(v))
            {
                return detail(400, &e);
            }
        }
    }
    for k in b
        .get("clear_env")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if envs.iter().any(|e| e.key == k) {
            let _ = hermes_core::dotenv::remove_env_value(&home, k);
        }
    }
    if let Some(en) = b.get("enabled").and_then(Value::as_bool)
        && let Err(r) = set_config(&home, &format!("platforms.{id}.enabled"), &json!(en))
    {
        return r;
    }
    json_response(200, json!({"ok": true, "platform": id}), &[])
}

async fn platform_test(
    State(st): State<DashState>,
    Path(id): Path<String>,
    Query(q): Q,
) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build();
    let Ok(client) = client else {
        return detail(500, "http client unavailable");
    };
    let (ok, state, message) = match id.as_str() {
        "telegram" => match env_value(&home, "TELEGRAM_BOT_TOKEN") {
            None => (
                false,
                "not_configured",
                "TELEGRAM_BOT_TOKEN is not set".to_string(),
            ),
            Some(t) => match client
                .get(format!("https://api.telegram.org/bot{t}/getMe"))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => {
                    let v: Value = r.json().await.unwrap_or_default();
                    (
                        true,
                        "ok",
                        format!(
                            "Connected as @{}",
                            v["result"]["username"].as_str().unwrap_or("?")
                        ),
                    )
                }
                Ok(r) => (
                    false,
                    "auth_failed",
                    format!("Telegram rejected the token (HTTP {})", r.status().as_u16()),
                ),
                Err(e) => (false, "unreachable", util::redact(&e.to_string())),
            },
        },
        "discord" => match env_value(&home, "DISCORD_BOT_TOKEN") {
            None => (
                false,
                "not_configured",
                "DISCORD_BOT_TOKEN is not set".to_string(),
            ),
            Some(t) => match client
                .get("https://discord.com/api/v10/users/@me")
                .header("authorization", format!("Bot {t}"))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => {
                    let v: Value = r.json().await.unwrap_or_default();
                    (
                        true,
                        "ok",
                        format!("Connected as {}", v["username"].as_str().unwrap_or("?")),
                    )
                }
                Ok(r) => (
                    false,
                    "auth_failed",
                    format!("Discord rejected the token (HTTP {})", r.status().as_u16()),
                ),
                Err(e) => (false, "unreachable", util::redact(&e.to_string())),
            },
        },
        "mattermost" => match (
            env_value(&home, "MATTERMOST_URL"),
            env_value(&home, "MATTERMOST_TOKEN"),
        ) {
            (None, _) => (
                false,
                "not_configured",
                "MATTERMOST_URL is not set".to_string(),
            ),
            (_, None) => (
                false,
                "not_configured",
                "MATTERMOST_TOKEN is not set".to_string(),
            ),
            (Some(u), Some(t)) => match client
                .get(format!("{}/api/v4/users/me", u.trim_end_matches('/')))
                .bearer_auth(t)
                .send()
                .await
            {
                Ok(r) if r.status().as_u16() == 200 => {
                    let v: Value = r.json().await.unwrap_or_default();
                    if v["id"].as_str().is_some_and(|s| !s.is_empty()) {
                        (
                            true,
                            "ok",
                            format!("Connected as @{}", v["username"].as_str().unwrap_or("?")),
                        )
                    } else {
                        (
                            false,
                            "auth_failed",
                            "Mattermost returned no user id".to_string(),
                        )
                    }
                }
                Ok(r) => (
                    false,
                    "auth_failed",
                    format!(
                        "Mattermost rejected the token (HTTP {})",
                        r.status().as_u16()
                    ),
                ),
                Err(e) => (false, "unreachable", util::redact(&e.to_string())),
            },
        },
        "slack" => match env_value(&home, "SLACK_BOT_TOKEN") {
            None => (
                false,
                "not_configured",
                "SLACK_BOT_TOKEN is not set".to_string(),
            ),
            Some(t) => match client
                .post("https://slack.com/api/auth.test")
                .bearer_auth(t)
                .send()
                .await
            {
                Ok(r) => {
                    let status = r.status().as_u16();
                    let v: Value = r.json().await.unwrap_or_default();
                    if v["ok"] == json!(true) {
                        (
                            true,
                            "ok",
                            format!(
                                "Connected as @{} ({})",
                                v["user"].as_str().unwrap_or("?"),
                                v["team"].as_str().unwrap_or("?")
                            ),
                        )
                    } else {
                        (
                            false,
                            "auth_failed",
                            format!(
                                "Slack rejected the token ({})",
                                v["error"]
                                    .as_str()
                                    .map_or_else(|| format!("HTTP {status}"), str::to_owned)
                            ),
                        )
                    }
                }
                Err(e) => (false, "unreachable", util::redact(&e.to_string())),
            },
        },
        "webhook" => {
            let (en, base) = webhook_cfg(&home);
            if en {
                (true, "ok", format!("Listening at {base}"))
            } else {
                (
                    false,
                    "disabled",
                    "Webhook platform is not enabled".to_string(),
                )
            }
        }
        _ => return detail(404, &format!("Unknown platform: {id}")),
    };
    json_response(
        200,
        json!({"ok": ok, "state": state, "message": message}),
        &[],
    )
}

// ── MCP ──────────────────────────────────────────────────────────────────────────────────

fn mcp_row(name: &str, e: &Value) -> Value {
    let transport = if e.get("url").is_some() {
        "http"
    } else if e.get("command").is_some() {
        "stdio"
    } else {
        "unknown"
    };
    let auth = match e.get("auth").and_then(Value::as_str) {
        Some("oauth") => json!("oauth"),
        _ if e
            .get("headers")
            .is_some_and(|h| h.get("Authorization").is_some()) =>
        {
            json!("header")
        }
        _ => Value::Null,
    };
    let env: Map<String, Value> = e
        .get("env")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        json!(hermes_core::config::mask_secret(
                            &hermes_core::pyjson::py_str(v)
                        )),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    json!({"name": name, "transport": transport, "url": e.get("url").cloned().unwrap_or(Value::Null),
        "command": e.get("command").cloned().unwrap_or(Value::Null), "args": e.get("args").cloned().unwrap_or(json!([])),
        "env": env, "auth": auth, "enabled": e.get("enabled") != Some(&json!(false)),
        "tools": e.get("tools").and_then(|t| t.get("include")).cloned().unwrap_or(Value::Null)})
}

fn mcp_servers(home: &std::path::Path) -> Map<String, Value> {
    load_config(home)
        .get("mcp_servers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

async fn mcp_list(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let rows: Vec<Value> = mcp_servers(&home)
        .iter()
        .map(|(n, e)| mcp_row(n, e))
        .collect();
    json_response(200, json!({"servers": rows}), &[])
}

async fn mcp_add(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let name = b
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return detail(400, "name is required");
    }
    if mcp_servers(&home).contains_key(&name) {
        return detail(409, &format!("MCP server '{name}' already exists"));
    }
    let mut entry = Map::new();
    if let Some(url) = b
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    {
        entry.insert("url".into(), json!(url));
        match b.get("auth").and_then(Value::as_str).unwrap_or("none") {
            "oauth" => {
                entry.insert("auth".into(), json!("oauth"));
            }
            "header" => {
                let Some(tok) = b
                    .get("bearer_token")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                else {
                    return detail(400, "bearer_token is required for header auth");
                };
                entry.insert(
                    "headers".into(),
                    json!({"Authorization": format!("Bearer {tok}")}),
                );
            }
            _ => {}
        }
    } else if let Some(cmd) = b
        .get("command")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
    {
        entry.insert("command".into(), json!(cmd));
        entry.insert("args".into(), b.get("args").cloned().unwrap_or(json!([])));
        if let Some(env) = b
            .get("env")
            .filter(|e| e.as_object().is_some_and(|m| !m.is_empty()))
        {
            entry.insert("env".into(), env.clone());
        }
    } else {
        return detail(400, "Either url or command is required");
    }
    let problems = hermes_mcp::validate_mcp_server_entry(&name, &entry);
    if !problems.is_empty() {
        return detail(400, &problems.join("; "));
    }
    let entry = Value::Object(entry);
    ok_or_return!(set_config(&home, &format!("mcp_servers.{name}"), &entry));
    json_response(200, mcp_row(&name, &entry), &[])
}

async fn mcp_remove(
    State(st): State<DashState>,
    Path(name): Path<String>,
    Query(q): Q,
) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    if !mcp_servers(&home).contains_key(&name) {
        return detail(404, &format!("MCP server '{name}' not found"));
    }
    let out = hermes_core::config::unset_value(&home, &format!("mcp_servers.{name}"));
    if out.code != 0 {
        return detail(500, &out.stderr.join("\n"));
    }
    json_response(200, json!({"ok": true}), &[])
}

async fn mcp_enabled(
    State(st): State<DashState>,
    Path(name): Path<String>,
    Query(q): Q,
    body: Bytes,
) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let Some(en) = b.get("enabled").and_then(Value::as_bool) else {
        return missing();
    };
    if !mcp_servers(&home).contains_key(&name) {
        return detail(404, &format!("MCP server '{name}' not found"));
    }
    match set_config(&home, &format!("mcp_servers.{name}.enabled"), &json!(en)) {
        Ok(()) => json_response(200, json!({"ok": true, "name": name, "enabled": en}), &[]),
        Err(r) => r,
    }
}

fn single_server_tree(home: &std::path::Path, name: &str) -> Option<Value> {
    let mut e = mcp_servers(home).get(name)?.clone();
    e["enabled"] = json!(true);
    Some(json!({"mcp_servers": {name: e}}))
}

async fn mcp_test(State(st): State<DashState>, Path(name): Path<String>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let Some(tree) = single_server_tree(&home, &name) else {
        return detail(404, &format!("MCP server '{name}' not found"));
    };
    let mut opts = hermes_mcp::McpOptions::new(home.clone());
    opts.oauth_ui.interactive = Some(false);
    let mgr = hermes_mcp::McpManager::new(opts);
    let probed = tokio::time::timeout(std::time::Duration::from_secs(60), mgr.probe(&tree)).await;
    match probed.ok().and_then(|m| m.get(&name).cloned()) {
        Some(tools) => json_response(
            200,
            json!({"ok": true, "tools": tools.into_iter().map(|(n, d)| json!({"name": n, "description": d})).collect::<Vec<_>>()}),
            &[],
        ),
        None => json_response(
            200,
            json!({"ok": false, "error": "Could not connect to the server", "tools": []}),
            &[],
        ),
    }
}

/// MCP OAuth flows started from the dashboard.
static FLOWS: std::sync::LazyLock<Mutex<HashMap<String, Value>>> =
    std::sync::LazyLock::new(Default::default);

async fn mcp_auth(State(st): State<DashState>, Path(name): Path<String>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let Some(tree) = single_server_tree(&home, &name) else {
        return detail(404, &format!("MCP server '{name}' not found"));
    };
    let flow_id = util::hex_uuid();
    let flow = json!({"flow_id": flow_id, "server_name": name, "status": "starting", "authorization_url": null, "error": null});
    FLOWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(flow_id.clone(), flow.clone());
    let fid = flow_id.clone();
    let server = name.clone();
    tokio::spawn(async move {
        let set = |patch: Value| {
            if let Some(f) = FLOWS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&fid)
                && let (Some(o), Value::Object(p)) = (f.as_object_mut(), patch)
            {
                o.extend(p);
            }
        };
        let mut opts = hermes_mcp::McpOptions::new(home);
        let fid2 = fid.clone();
        opts.oauth_ui.interactive = Some(true);
        opts.oauth_ui.on_authorization_url = Some(Arc::new(move |url: String| {
            if let Some(f) = FLOWS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&fid2)
            {
                f["status"] = json!("authorization_required");
                f["authorization_url"] = json!(url);
            }
            Box::pin(async { Ok(()) })
        }));
        // ponytail: the redirect lands on hermes-mcp's loopback listener (same host as the browser);
        // upgrade = a dashboard callback route feeding `oauth_ui.callback`.
        let mgr = hermes_mcp::McpManager::new(opts);
        let r = tokio::time::timeout(std::time::Duration::from_secs(600), mgr.probe(&tree)).await;
        match r.ok().and_then(|m| m.get(&server).cloned()) {
            Some(_) => set(json!({"status": "approved"})),
            None => set(json!({"status": "error", "error": "Authorization did not complete"})),
        }
    });
    json_response(200, flow, &[])
}

async fn mcp_flow(Path(flow_id): Path<String>) -> Response {
    match FLOWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&flow_id)
    {
        Some(f) => json_response(200, f.clone(), &[]),
        None => detail(404, "Unknown OAuth flow"),
    }
}

// ── actions (gateway lifecycle, doctor) ──────────────────────────────────────────────────

struct Action {
    child: std::process::Child,
    log: PathBuf,
    exit: Option<i32>,
}

/// Spawned background actions (`_spawn_hermes_action`).
#[derive(Default)]
pub struct Actions(Mutex<HashMap<String, Action>>);

impl Actions {
    fn spawn(&self, home: &std::path::Path, name: &str, args: &[&str]) -> Result<u32, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let dir = home.join("logs").join("actions");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let log = dir.join(format!("{name}.log"));
        let out = std::fs::File::create(&log).map_err(|e| e.to_string())?;
        let err = out.try_clone().map_err(|e| e.to_string())?;
        let child = std::process::Command::new(exe)
            .args(args)
            .env("HERMES_HOME", home)
            .stdin(std::process::Stdio::null())
            .stdout(out)
            .stderr(err)
            .spawn()
            .map_err(|e| e.to_string())?;
        let pid = child.id();
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(
            name.into(),
            Action {
                child,
                log,
                exit: None,
            },
        );
        Ok(pid)
    }

    fn status(&self, name: &str, lines: usize) -> Option<Value> {
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let a = m.get_mut(name)?;
        if a.exit.is_none()
            && let Ok(Some(st)) = a.child.try_wait()
        {
            a.exit = Some(st.code().unwrap_or(-1));
        }
        let text = std::fs::read_to_string(&a.log).unwrap_or_default();
        let all: Vec<&str> = text.lines().collect();
        let tail: Vec<&str> = all[all.len().saturating_sub(lines)..].to_vec();
        Some(
            json!({"name": name, "running": a.exit.is_none(), "exit_code": a.exit, "pid": a.child.id(), "lines": tail}),
        )
    }
}

fn action_response(st: &DashState, home: &std::path::Path, name: &str, args: &[&str]) -> Response {
    match st.actions.spawn(home, name, args) {
        Ok(pid) => json_response(200, json!({"name": name, "ok": true, "pid": pid}), &[]),
        Err(e) => json_response(
            500,
            json!({"name": name, "ok": false, "pid": null, "error": e, "detail": e}),
            &[],
        ),
    }
}

async fn gateway_action(
    State(st): State<DashState>,
    Path(action): Path<String>,
    Query(q): Q,
) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    if !matches!(action.as_str(), "start" | "stop" | "restart") {
        return detail(404, "Not Found");
    }
    let name = format!("gateway-{action}");
    action_response(&st, &home, &name, &["gateway", &action])
}

async fn doctor(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    action_response(&st, &home, "doctor", &["doctor"])
}

async fn action_status(
    State(st): State<DashState>,
    Path(name): Path<String>,
    Query(q): Q,
) -> Response {
    let lines = q
        .get("lines")
        .and_then(|l| l.parse().ok())
        .unwrap_or(200usize)
        .min(2000);
    match st.actions.status(&name, lines) {
        Some(v) => json_response(200, v, &[]),
        None => detail(404, &format!("No action named '{name}'")),
    }
}

// ── system ───────────────────────────────────────────────────────────────────────────────

fn sh(cmd: &str, args: &[&str]) -> Option<String> {
    std::process::Command::new(cmd)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

async fn system_stats(State(st): State<DashState>) -> Response {
    let os = match std::env::consts::OS {
        "macos" => "Darwin",
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    };
    let release = sh("uname", &["-r"]).unwrap_or_default();
    let hostname = sh("hostname", &[]).unwrap_or_default();
    let cpus = std::thread::available_parallelism().map(|n| n.get()).ok();
    let mut out = json!({"os": os, "os_release": release, "platform": format!("{os}-{release}"),
        "arch": std::env::consts::ARCH, "hostname": hostname, "hermes_version": env!("CARGO_PKG_VERSION"),
        "cpu_count": cpus, "uptime_seconds": st.started.elapsed().as_secs()});
    if let Some(load) = sh("uptime", &[]).and_then(|u| {
        let tail = u.rsplit(':').next()?.to_string();
        let v: Vec<f64> = tail
            .split([',', ' '])
            .filter_map(|x| x.trim().parse().ok())
            .collect();
        (v.len() == 3).then_some(v)
    }) {
        out["load_avg"] = json!(load);
    }
    if let Some(rss) = sh("ps", &["-o", "rss=", "-p", &std::process::id().to_string()])
        .and_then(|s| s.parse::<u64>().ok())
    {
        out["process"] = json!({"pid": std::process::id(), "rss": rss * 1024,
            "create_time": hermes_core::now() - st.started.elapsed().as_secs_f64(), "num_threads": 0});
    }
    // ponytail: memory/disk totals and cpu_percent are omitted (optional in the contract; no psutil port).
    json_response(200, out, &[])
}

async fn memory(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let cfg = load_config(&home);
    let active = match cfg.memory_backend() {
        Ok(hermes_core::config::MemoryBackend::Okf) => "okf",
        Ok(hermes_core::config::MemoryBackend::Sqlite) => "sqlite",
        _ => "builtin",
    };
    let size = |f: &str| {
        std::fs::metadata(home.join("memories").join(f))
            .map(|m| m.len())
            .unwrap_or(0)
    };
    json_response(
        200,
        json!({"active": active, "providers": [], "builtin_files": {"memory": size("MEMORY.md"), "user": size("USER.md")}}),
        &[],
    )
}

async fn memory_reset(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(destructive(&st, &q, Some(&b), "memory reset"));
    let target = b
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim()
        .to_lowercase();
    if !matches!(target.as_str(), "all" | "memory" | "user") {
        return detail(400, "target must be all, memory, or user");
    }
    let mut deleted = Vec::new();
    for (f, key) in [("MEMORY.md", "memory"), ("USER.md", "user")] {
        let p = home.join("memories").join(f);
        if (target == "all" || target == key) && p.exists() {
            if let Err(e) = std::fs::remove_file(&p) {
                return detail(500, &format!("Could not delete {f}: {e}"));
            }
            deleted.push(f);
        }
    }
    json_response(200, json!({"ok": true, "deleted": deleted}), &[])
}

// ── shell hooks ──────────────────────────────────────────────────────────────────────────

fn valid_events() -> Vec<&'static str> {
    hermes_agent::hooks::VALID_HOOKS
        .iter()
        .copied()
        .filter(|e| !hermes_agent::hooks::SHELL_UNSUPPORTED_HOOKS.contains(e))
        .collect()
}

async fn hooks(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let cfg = load_config(&home);
    let rows: Vec<Value> = hermes_agent::hooks::iter_configured_hooks(&cfg)
        .into_iter()
        .map(|h| {
            let entry = hermes_agent::hooks::allowlist_entry_for(&home, &h.event, &h.command);
            json!({"event": h.event, "matcher": h.matcher.matcher, "command": h.command, "timeout": h.timeout,
                "allowed": entry.is_some(), "approved_at": entry.as_ref().and_then(|e| e.get("approved_at")).cloned().unwrap_or(Value::Null),
                "executable": hermes_agent::hooks::script_is_executable(&h.command)})
        })
        .collect();
    json_response(
        200,
        json!({"hooks": rows, "valid_events": valid_events()}),
        &[],
    )
}

fn hooks_block(home: &std::path::Path) -> Map<String, Value> {
    hermes_core::config::read_config_doc(&hermes_core::config::config_path(home))
        .ok()
        .flatten()
        .and_then(|m| m.get("hooks").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

fn save_hooks(home: &std::path::Path, hooks: Map<String, Value>) -> Result<(), Response> {
    let mut user = hermes_core::config::read_config_doc(&hermes_core::config::config_path(home))
        .ok()
        .flatten()
        .unwrap_or_default();
    if hooks.is_empty() {
        user.remove("hooks");
    } else {
        user.insert("hooks".into(), Value::Object(hooks));
    }
    hermes_core::config::write_user_config(home, &user).map_err(|e| detail(500, &e.to_string()))
}

async fn hook_add(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(destructive(&st, &q, Some(&b), "hook create"));
    let (Some(event), Some(command)) = (
        b.get("event").and_then(Value::as_str),
        b.get("command").and_then(Value::as_str),
    ) else {
        return missing();
    };
    let command = command.trim();
    if !valid_events().contains(&event) {
        return detail(400, &format!("Unknown hook event: {event}"));
    }
    if command.is_empty() {
        return detail(400, "command is required");
    }
    let mut entry = json!({"command": command});
    if let Some(m) = b
        .get("matcher")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
    {
        entry["matcher"] = json!(m);
    }
    if let Some(t) = b.get("timeout").and_then(Value::as_u64) {
        entry["timeout"] = json!(t.clamp(1, hermes_agent::hooks::MAX_TIMEOUT_SECONDS));
    }
    let mut hooks = hooks_block(&home);
    let list = hooks.entry(event.to_string()).or_insert_with(|| json!([]));
    if !list.is_array() {
        *list = json!([]);
    }
    let arr = list.as_array_mut().expect("array");
    arr.retain(|e| e.get("command").and_then(Value::as_str) != Some(command));
    arr.push(entry);
    ok_or_return!(save_hooks(&home, hooks));
    let approve = b.get("approve").is_some_and(hermes_core::config::truthy);
    if approve {
        hermes_agent::hooks::record_approval(&home, event, command);
    }
    json_response(
        200,
        json!({"ok": true, "event": event, "command": command, "approved": approve}),
        &[],
    )
}

async fn hook_delete(State(st): State<DashState>, Query(q): Q, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(destructive(&st, &q, Some(&b), "hook delete"));
    let (Some(event), Some(command)) = (
        b.get("event").and_then(Value::as_str),
        b.get("command").and_then(Value::as_str),
    ) else {
        return missing();
    };
    let mut hooks = hooks_block(&home);
    let mut found = false;
    if let Some(Value::Array(arr)) = hooks.get_mut(event) {
        let before = arr.len();
        arr.retain(|e| e.get("command").and_then(Value::as_str) != Some(command));
        found = before != arr.len();
        if arr.is_empty() {
            hooks.remove(event);
        }
    }
    if !found {
        return detail(404, &format!("No {event} hook runs {command}"));
    }
    ok_or_return!(save_hooks(&home, hooks));
    let _ = hermes_agent::hooks::revoke(&home, command);
    json_response(200, json!({"ok": true}), &[])
}
