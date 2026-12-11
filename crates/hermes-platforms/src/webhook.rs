//! Generic webhook platform (`gateway/platforms/webhook.py` + `webhook_filters.py`,
//! `webhook_coalesce.py`, `webhook_mcp_events.py`): signed HTTP POSTs on `/webhooks/<route>`
//! become agent runs (or direct deliveries / cron fires); replies go to a log, a GitHub comment
//! or another connected platform. MCP event-tool routes (`mcp_event` block) are answered here.
//!
//! ponytail: the durable admission ledger is the gateway's (an in-memory route-scoped dedupe
//! guards every route here); the `/p/<profile>/` prefix is honoured for this gateway's own
//! profile only, multiplexed secondaries and their shared-listener ingress are not served;
//! `mirror_to_session` is not mirrored. Upgrade path: route through the gateway's multiplex
//! registry once it exposes one.

use crate::util::{
    Settings, Stop, hex, hmac_sha256, now_secs, py_json_with, scalar_str, secrets_match,
};
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use hermes_gateway::config::GatewayConfig;
use hermes_gateway::platform::{
    BoxFut, Inbound, InboundSink, MediaKind, MessageEvent, MessageType, Metadata, PlatformAdapter,
    SendResult, SessionSource,
};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

pub const DEFAULT_PORT: u16 = 8644;
const INSECURE_NO_AUTH: &str = "INSECURE_NO_AUTH";
const DYNAMIC_ROUTES_FILENAME: &str = "webhook_subscriptions.json";
const RATE_WINDOW_SECONDS: f64 = 60.0;
const REPLAY_WINDOW_SECONDS: f64 = 300.0;
const IDEMPOTENCY_TTL: f64 = 3600.0;
const LOOPBACK_HOSTS: [&str; 5] = [
    "127.0.0.1",
    "localhost",
    "::1",
    "ip6-localhost",
    "ip6-loopback",
];
const SIGNATURE_SCHEMES: [(&str, &[&str]); 4] = [
    ("generic", &["v2", "standard"]),
    ("github", &["github"]),
    ("gitlab", &["gitlab", "standard"]),
    ("linear", &["linear"]),
];
const COALESCE_WINDOW: f64 = 30.0;
const COALESCE_MAX_WAIT: f64 = 300.0;
const MAX_CHALLENGE_CHARS: usize = 512;
const MAX_NOTICE_DETAIL_CHARS: usize = 200;
const MAX_EVENT_DATA_CHARS: usize = 32_000;
const DEFAULT_SCRIPT_TIMEOUT: u64 = 30;

/// Fires an existing cron job for a webhook event: `(job ref, per-run context)`
/// (`tools.cronjob_tools.execute_job_for_event`). Installed by the owner at startup.
pub type CronTrigger =
    Arc<dyn Fn(String, String) -> BoxFut<'static, Result<(), String>> + Send + Sync>;
static CRON_TRIGGER: OnceLock<CronTrigger> = OnceLock::new();

/// Install the cron-fire hook used by `cron_job` routes (first caller wins).
pub fn install_cron_trigger(f: CronTrigger) {
    let _ = CRON_TRIGGER.set(f);
}

fn is_loopback(host: Option<&str>) -> bool {
    host.is_some_and(|h| LOOPBACK_HOSTS.contains(&h.trim().to_lowercase().as_str()))
}

/// A string with at least one non-space character (`_is_usable_secret`).
fn usable_secret(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn signature_pin_error(name: &str, route: &Value) -> Option<String> {
    match route.get("signature") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if SIGNATURE_SCHEMES.iter().any(|(k, _)| k == s) => None,
        Some(other) => Some(format!(
            "[webhook] Route '{name}' has signature {}; expected one of generic, github, gitlab, linear (or omit it to accept every supported scheme).",
            py_repr(other)
        )),
    }
}

fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => format!("'{s}'"),
        other => scalar_str(other),
    }
}

fn timestamp_fresh(raw: &str) -> bool {
    raw.trim()
        .parse::<i64>()
        .is_ok_and(|t| (now_secs() - t as f64).abs() <= REPLAY_WINDOW_SECONDS)
}

/// Svix / Standard Webhooks: base64 HMAC-SHA256 of `"{id}.{timestamp}.{body}"`.
fn validate_svix(body: &[u8], secret: &str, id: &str, ts: &str, header: &str) -> bool {
    if id.is_empty()
        || ts.is_empty()
        || header.is_empty()
        || secret.is_empty()
        || !timestamp_fresh(ts)
    {
        return false;
    }
    let key = if let Some(b64) = secret.strip_prefix("whsec_") {
        match base64::engine::general_purpose::STANDARD.decode(b64) {
            Ok(k)
                if k.iter()
                    .any(|b| !matches!(b, 0 | b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c)) =>
            {
                k
            }
            _ => return false,
        }
    } else {
        secret.as_bytes().to_vec()
    };
    let mut signed = Vec::with_capacity(body.len() + id.len() + ts.len() + 2);
    signed.extend_from_slice(id.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(ts.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(body);
    let expected = base64::engine::general_purpose::STANDARD.encode(hmac_sha256(&key, &signed));
    header
        .split_whitespace()
        .any(|part| match part.split_once(',') {
            Some(("v1", sig)) => secrets_match(sig, &expected),
            _ => false,
        })
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

/// Validate a webhook signature (GitHub, GitLab, Svix, Standard Webhooks, Linear, generic V2);
/// `pin` is the route's `signature` scheme (`None` = every supported family).
pub fn validate_signature(
    headers: &HeaderMap,
    body: &[u8],
    secret: &str,
    pin: Option<&str>,
) -> bool {
    let mut svix = [
        header(headers, "svix-id"),
        header(headers, "svix-timestamp"),
        header(headers, "svix-signature"),
    ];
    if svix.iter().all(|s| s.is_empty()) && !header(headers, "webhook-signature").is_empty() {
        svix = [
            header(headers, "webhook-id"),
            header(headers, "webhook-timestamp"),
            header(headers, "webhook-signature"),
        ];
    }
    let present: [(&str, bool); 6] = [
        ("standard", svix.iter().any(|s| !s.is_empty())),
        ("linear", !header(headers, "linear-signature").is_empty()),
        ("github", !header(headers, "X-Hub-Signature-256").is_empty()),
        ("gitlab", !header(headers, "X-Gitlab-Token").is_empty()),
        ("v2", !header(headers, "X-Webhook-Signature-V2").is_empty()),
        ("v1", !header(headers, "X-Webhook-Signature").is_empty()),
    ];
    let Some(family) = present.iter().find(|(_, p)| *p).map(|(f, _)| *f) else {
        debug!("[webhook] Secret configured but no signature header found");
        return false;
    };
    if family == "v1" {
        warn!(
            "[webhook] legacy body-only HMAC rejected because it is replayable. Add an 'X-Webhook-Timestamp' header and switch to 'X-Webhook-Signature-V2' (HMAC-SHA256 of '<timestamp>.<body>')."
        );
        return false;
    }
    let allowed: Vec<&str> = match pin {
        None => SIGNATURE_SCHEMES
            .iter()
            .flat_map(|(_, f)| f.iter().copied())
            .collect(),
        Some(p) => SIGNATURE_SCHEMES
            .iter()
            .find(|(k, _)| *k == p)
            .map(|(_, f)| f.to_vec())
            .unwrap_or_default(),
    };
    if !allowed.contains(&family) {
        warn!("[webhook] Route is pinned to signature '{pin:?}'; rejecting a {family} signature");
        return false;
    }
    match family {
        "standard" => validate_svix(body, secret, svix[0], svix[1], svix[2]),
        "linear" => secrets_match(
            header(headers, "linear-signature"),
            &hex(&hmac_sha256(secret.as_bytes(), body)),
        ),
        "github" => secrets_match(
            header(headers, "X-Hub-Signature-256"),
            &format!("sha256={}", hex(&hmac_sha256(secret.as_bytes(), body))),
        ),
        "gitlab" => secrets_match(header(headers, "X-Gitlab-Token"), secret),
        _ => {
            let ts = header(headers, "X-Webhook-Timestamp");
            if ts.is_empty() || !ts.trim().parse::<i64>().is_ok() || !timestamp_fresh(ts) {
                warn!(
                    "[webhook] X-Webhook-Signature-V2 with a missing or stale X-Webhook-Timestamp — rejecting"
                );
                return false;
            }
            let mut signed = ts.as_bytes().to_vec();
            signed.push(b'.');
            signed.extend_from_slice(body);
            secrets_match(
                header(headers, "X-Webhook-Signature-V2"),
                &hex(&hmac_sha256(secret.as_bytes(), &signed)),
            )
        }
    }
}

/// Collision-free chat id for one delivery: `webhook:v2:<b64url(json[profile, route, id])>`.
pub fn session_chat_id(profile: Option<&str>, route: &str, delivery_id: &str) -> String {
    let payload = serde_json::to_string(&json!([profile.unwrap_or("default"), route, delivery_id]))
        .unwrap_or_default();
    format!(
        "webhook:v2:{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload)
    )
}

/// The route a delivery chat id names (v2 token, else legacy `webhook:{route}:{delivery}`).
pub fn route_from_chat_id(chat_id: &str) -> Option<String> {
    if let Some(token) = chat_id.strip_prefix("webhook:v2:") {
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token.trim_end_matches('='))
            .ok()?;
        let v: Value = serde_json::from_slice(&raw).ok()?;
        return v.get(1).map(scalar_str);
    }
    chat_id.splitn(3, ':').nth(1).map(String::from)
}

/// Render a template with dot-notation payload access; `{__raw__}` dumps the payload.
pub fn render_prompt(
    template: &str,
    payload: &Value,
    event_type: &str,
    route_name: &str,
) -> String {
    let dump = |v: &Value, n: usize| {
        py_json_with(v, Some(2), true)
            .chars()
            .take(n)
            .collect::<String>()
    };
    if template.is_empty() {
        return format!(
            "Webhook event '{event_type}' on route '{route_name}':\n\n```json\n{}\n```",
            dump(payload, 4000)
        );
    }
    static KEY: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\{([a-zA-Z0-9_.]+)\}").unwrap());
    KEY.replace_all(template, |c: &regex::Captures<'_>| {
        let key = &c[1];
        if key == "__raw__" {
            return dump(payload, 4000);
        }
        if key == "event_type" {
            return event_type.to_string();
        }
        let mut value = payload.clone();
        for part in key.split('.') {
            let Value::Object(o) = &value else {
                return format!("{{{key}}}");
            };
            value = o
                .get(part)
                .cloned()
                .unwrap_or_else(|| Value::String(format!("{{{key}}}")));
        }
        match value {
            Value::Object(_) | Value::Array(_) => dump(&value, 2000),
            other => scalar_str(&other),
        }
    })
    .into_owned()
}

// ---- route filters (`webhook_filters.py`) ------------------------------------------------------

/// Python `str()` of a filter value (`_stringify_filter_value`): JSON for containers.
fn stringify(v: &Value) -> String {
    match v {
        Value::Object(_) | Value::Array(_) => crate::util::py_json(&sort_keys(v)),
        other => scalar_str(other),
    }
}

fn sort_keys(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sort_keys(&o[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sort_keys).collect()),
        other => other.clone(),
    }
}

fn resolve_profile_path(home: &Path, raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw == "~/.hermes" {
        return Some(home.to_path_buf());
    }
    if let Some(rest) = raw.strip_prefix("~/.hermes/") {
        return Some(home.join(rest));
    }
    let p = PathBuf::from(hermes_gateway::media::expanduser(raw));
    Some(if p.is_absolute() { p } else { home.join(p) })
}

fn filter_file_values(home: &Path, v: &Value) -> Vec<Value> {
    let Some(path) = v.as_str().and_then(|p| resolve_profile_path(home, p)) else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        warn!(
            "[webhook] filter in_file read failed for {}",
            path.display()
        );
        return Vec::new();
    };
    match serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) {
        Ok(Value::Array(a)) => a,
        Ok(Value::Object(o)) => o.keys().map(|k| Value::String(k.clone())).collect(),
        Ok(other) => vec![other],
        Err(_) => raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| Value::String(l.to_string()))
            .collect(),
    }
}

/// Python `==` across JSON scalars (int vs float compare numerically).
fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Bool(x), Value::Number(y)) | (Value::Number(y), Value::Bool(x)) => {
            y.as_f64() == Some(f64::from(u8::from(*x)))
        }
        _ => a == b,
    }
}

fn resolve_field(
    field: &Value,
    payload: &Value,
    event_type: &str,
    headers: &HeaderMap,
) -> Option<Value> {
    let parts: Vec<&str> = field
        .as_str()?
        .trim()
        .split('.')
        .filter(|p| !p.is_empty())
        .collect();
    let (first, rest) = parts.split_first()?;
    let mut value = match *first {
        "payload" => payload
            .get("payload")
            .cloned()
            .unwrap_or_else(|| payload.clone()),
        "event" | "event_type" => Value::String(event_type.to_string()),
        "headers" => Value::Object(
            headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_string(),
                        Value::String(v.to_str().unwrap_or("").to_string()),
                    )
                })
                .collect(),
        ),
        _ => return walk(payload.clone(), &parts),
    };
    for part in rest {
        value = step(&value, part)?;
    }
    Some(value)
}

fn step(v: &Value, part: &str) -> Option<Value> {
    match v {
        Value::Object(o) => o.get(part).cloned(),
        Value::Array(a) if part.chars().all(|c| c.is_ascii_digit()) => {
            a.get(part.parse::<usize>().ok()?).cloned()
        }
        _ => None,
    }
}

fn walk(mut v: Value, parts: &[&str]) -> Option<Value> {
    for p in parts {
        v = step(&v, p)?;
    }
    Some(v)
}

fn filter_matches(
    home: &Path,
    spec: &Value,
    payload: &Value,
    event_type: &str,
    headers: &HeaderMap,
) -> bool {
    let Some(obj) = spec.as_object() else {
        warn!("[webhook] Ignoring invalid filter spec: {spec}");
        return false;
    };
    let sub = |item: &Value| filter_matches(home, item, payload, event_type, headers);
    if let Some(items) = obj.get("all") {
        return items.as_array().is_some_and(|a| a.iter().all(sub));
    }
    if let Some(items) = obj.get("any") {
        return items.as_array().is_some_and(|a| a.iter().any(sub));
    }
    if let Some(inner) = obj.get("not") {
        return !sub(inner);
    }
    let value = obj
        .get("field")
        .and_then(|f| resolve_field(f, payload, event_type, headers));
    if !obj.contains_key("exists") && obj.get("missing") == Some(&Value::Bool(true)) {
        return value.is_none();
    }
    if let Some(arg) = obj.get("exists") {
        return value.is_some() == crate::util::truthy_value(arg);
    }
    if let Some(arg) = obj.get("equals") {
        return value.is_some_and(|v| py_eq(&v, arg));
    }
    if let Some(arg) = obj.get("not_equals") {
        return value.is_none_or(|v| !py_eq(&v, arg));
    }
    if let Some(arg) = obj.get("contains") {
        return match value {
            None => false,
            Some(Value::Array(a)) => a.iter().any(|x| py_eq(x, arg)),
            Some(Value::Object(o)) => arg.as_str().is_some_and(|k| o.contains_key(k)),
            Some(v) => stringify(&v).contains(&scalar_str(arg)),
        };
    }
    if let Some(arg) = obj.get("in") {
        return arg
            .as_array()
            .is_some_and(|a| value.is_some_and(|v| a.iter().any(|x| py_eq(x, &v))));
    }
    if let Some(arg) = obj.get("in_file") {
        return value.is_some_and(|v| filter_file_values(home, arg).iter().any(|x| py_eq(x, &v)));
    }
    if let Some(arg) = obj.get("regex") {
        let Some(v) = value else { return false };
        return match regex::Regex::new(&scalar_str(arg)) {
            Ok(re) => re.is_match(&stringify(&v)),
            Err(e) => {
                warn!("[webhook] Invalid webhook filter regex: {e}");
                false
            }
        };
    }
    warn!("[webhook] Filter spec has no supported operator: {spec}");
    false
}

/// `route_filters_match`: every spec of `filters` (list or one object) must match.
pub fn route_filters_match(
    home: &Path,
    route: &Value,
    payload: &Value,
    event_type: &str,
    headers: &HeaderMap,
) -> bool {
    match route.get("filters") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) if a.is_empty() => true,
        Some(Value::Array(a)) => a
            .iter()
            .all(|s| filter_matches(home, s, payload, event_type, headers)),
        Some(o @ Value::Object(m)) if !m.is_empty() => {
            filter_matches(home, o, payload, event_type, headers)
        }
        Some(Value::Object(_)) => true,
        Some(_) => {
            warn!("[webhook] filters must be a list or object");
            false
        }
    }
}

/// Run a route script under `<home>/scripts` (`run_route_script`): `(keep, transformed payload)`.
async fn run_route_script(
    home: &Path,
    script: &Value,
    payload: &Value,
    timeout: u64,
) -> (bool, Option<Value>) {
    let Some(raw) = script.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        warn!("[webhook] script ignored webhook: script path is empty");
        return (false, None);
    };
    let root = home
        .join("scripts")
        .canonicalize()
        .unwrap_or_else(|_| home.join("scripts"));
    let candidate = if raw == "~/.hermes" || raw.starts_with("~/.hermes/") {
        resolve_profile_path(home, raw).unwrap_or_else(|| root.clone())
    } else {
        let p = PathBuf::from(hermes_gateway::media::expanduser(raw));
        if p.is_absolute() { p } else { root.join(p) }
    };
    let candidate = candidate.canonicalize().unwrap_or(candidate);
    if !candidate.starts_with(&root) {
        warn!(
            "[webhook] script ignored webhook: script path resolves outside {}",
            root.display()
        );
        return (false, None);
    }
    if !candidate.is_file() {
        warn!(
            "[webhook] script ignored webhook: script not found: {}",
            candidate.display()
        );
        return (false, None);
    }
    let shell = matches!(
        candidate.extension().and_then(|e| e.to_str()),
        Some("sh" | "bash")
    );
    let interpreter = if shell { "bash" } else { "python3" };
    let mut cmd = tokio::process::Command::new(interpreter);
    cmd.arg(&candidate)
        .current_dir(candidate.parent().unwrap_or(&root))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let Ok(mut child) = cmd.spawn() else {
        warn!("[webhook] script execution failed: cannot start {interpreter}");
        return (false, None);
    };
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(payload.to_string().as_bytes()).await;
    }
    let out = match tokio::time::timeout(
        Duration::from_secs(timeout.max(1)),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            warn!("[webhook] script execution failed: {e}");
            return (false, None);
        }
        Err(_) => {
            warn!("[webhook] script timed out: {}", candidate.display());
            return (false, None);
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || stdout.is_empty() || stdout == "[SILENT]" {
        info!(
            "[webhook] script ignored webhook path={} code={:?}",
            candidate.display(),
            out.status.code()
        );
        return (false, None);
    }
    let transformed = match serde_json::from_str::<Value>(&stdout) {
        Ok(v) => v,
        Err(_) => {
            let mut p = payload.as_object().cloned().unwrap_or_default();
            p.insert("script_output".into(), Value::String(stdout));
            Value::Object(p)
        }
    };
    let Some(obj) = transformed.as_object() else {
        warn!("[webhook] script stdout must be a JSON object or text");
        return (false, None);
    };
    if obj.get("[SILENT]") == Some(&Value::Bool(true))
        || obj.get("__hermes_ignore__") == Some(&Value::Bool(true))
    {
        return (false, None);
    }
    (true, Some(transformed))
}

// ---- adapter ----------------------------------------------------------------------------------

struct Pending {
    payload: Value,
    prompt: String,
    delivery_id: String,
    first_at: f64,
    count: usize,
    route: String,
    profile: Option<String>,
    superseded: Vec<String>,
    timer: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct WState {
    delivery_info: HashMap<String, Value>,
    delivery_order: VecDeque<(f64, String)>,
    seen: HashMap<(String, String, String), f64>,
    rate: HashMap<String, VecDeque<f64>>,
    dynamic: Map<String, Value>,
    dynamic_stat: Option<(std::time::SystemTime, u64)>,
    coalesce: HashMap<String, Pending>,
}

pub struct WebhookAdapter {
    inner: Arc<Inner>,
}

struct Inner {
    home: PathBuf,
    s: Settings,
    host: Option<String>,
    port: u16,
    global_secret: Value,
    static_routes: Map<String, Value>,
    rate_limit: usize,
    max_body: usize,
    script_timeout: u64,
    st: Mutex<WState>,
    siblings: Mutex<Vec<Weak<dyn PlatformAdapter>>>,
    sink: Mutex<Option<InboundSink>>,
    stop: Stop,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    connected: AtomicBool,
}

type Reply = (StatusCode, Value);

fn reply(status: StatusCode, body: Value) -> Reply {
    (status, body)
}

fn err(msg: &str, status: StatusCode) -> Reply {
    (status, json!({"error": msg}))
}

impl WebhookAdapter {
    /// Adapter for `platforms.webhook`.
    pub fn new(home: &Path, gw: Arc<GatewayConfig>) -> Option<Self> {
        let pc = gw.platforms.get("webhook")?.clone();
        let extra = pc.extra.clone();
        let int = |k: &str, d: u64| {
            extra
                .get(k)
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                })
                .unwrap_or(d)
        };
        Some(WebhookAdapter {
            inner: Arc::new(Inner {
                home: home.to_path_buf(),
                host: extra
                    .get("host")
                    .and_then(Value::as_str)
                    .filter(|h| !h.trim().is_empty())
                    .map(String::from),
                port: int("port", DEFAULT_PORT as u64) as u16,
                global_secret: extra
                    .get("secret")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
                static_routes: extra
                    .get("routes")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
                rate_limit: int("rate_limit", 30) as usize,
                max_body: int("max_body_bytes", 1_048_576) as usize,
                script_timeout: int("script_timeout_seconds", DEFAULT_SCRIPT_TIMEOUT),
                s: Settings { gw, pc },
                st: Mutex::new(WState::default()),
                siblings: Mutex::new(Vec::new()),
                sink: Mutex::new(None),
                stop: Stop::new(),
                tasks: Mutex::new(Vec::new()),
                connected: AtomicBool::new(false),
            }),
        })
    }

    /// Adapters a reply may be delivered through (`deliver: telegram|discord|…`).
    pub fn set_siblings(&self, adapters: &[Arc<dyn PlatformAdapter>]) {
        *self.inner.siblings.lock().unwrap() = adapters.iter().map(Arc::downgrade).collect();
    }
}

impl Inner {
    fn secret_of<'a>(&'a self, route: &'a Value) -> Option<&'a Value> {
        route.get("secret").or(Some(&self.global_secret))
    }

    fn validate_route(&self, name: &str, route: &Value) -> Result<(), String> {
        let secret = usable_secret(self.secret_of(route)).ok_or_else(|| {
            format!("[webhook] Route '{name}' HMAC secret is missing, blank, or not a string. Set 'secret' on the route or globally. For testing without auth, set secret to '{INSECURE_NO_AUTH}'.")
        })?;
        if secret == INSECURE_NO_AUTH && !is_loopback(self.host.as_deref()) {
            return Err(format!(
                "[webhook] Route '{name}' uses INSECURE_NO_AUTH secret but is bound to non-loopback host '{}'. INSECURE_NO_AUTH is for local testing only. Refusing to start to prevent accidental exposure.",
                self.host.as_deref().unwrap_or("None")
            ));
        }
        if let Some(e) = signature_pin_error(name, route) {
            return Err(e);
        }
        if route
            .get("deliver_only")
            .is_some_and(crate::util::truthy_value)
        {
            let deliver = route
                .get("deliver")
                .map(scalar_str)
                .unwrap_or_else(|| "log".into());
            if deliver.is_empty() || deliver == "log" {
                return Err(format!(
                    "[webhook] Route '{name}' has deliver_only=true but deliver is '{deliver}'. Direct delivery requires a real target (telegram, discord, slack, github_comment, etc.)."
                ));
            }
            if route.get("cron_job").is_some_and(crate::util::truthy_value) {
                return Err(format!(
                    "[webhook] Route '{name}' sets both deliver_only and cron_job. They are mutually exclusive: deliver_only pushes the rendered template as a message, cron_job fires an existing cron job (which handles its own delivery)."
                ));
            }
        }
        validate_coalesce(name, route)
    }

    fn dynamic_route_allowed(&self, name: &str, route: &Value) -> bool {
        let Some(secret) = usable_secret(self.secret_of(route)) else {
            warn!(
                "[webhook] Dynamic route '{name}' skipped: 'secret' is missing, blank, or not a string."
            );
            return false;
        };
        if secret == INSECURE_NO_AUTH && !is_loopback(self.host.as_deref()) {
            warn!(
                "[webhook] Dynamic route '{name}' skipped: INSECURE_NO_AUTH is only allowed on loopback hosts."
            );
            return false;
        }
        if let Some(e) = signature_pin_error(name, route) {
            warn!("{e} Dynamic route skipped.");
            return false;
        }
        let deliver = route
            .get("deliver")
            .cloned()
            .unwrap_or(Value::String("log".into()));
        if !deliver.as_str().is_some_and(is_dispatchable) {
            warn!("[webhook] Dynamic route '{name}' skipped: unknown delivery target {deliver}.");
            return false;
        }
        if let Err(e) = validate_coalesce(name, route) {
            warn!("[webhook] Dynamic route '{name}' skipped: {e}");
            return false;
        }
        true
    }

    /// Hot-reload `webhook_subscriptions.json` when its stat identity changes.
    fn reload_dynamic(&self) {
        let path = self.home.join(DYNAMIC_ROUTES_FILENAME);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                let mut st = self.st.lock().unwrap();
                st.dynamic.clear();
                st.dynamic_stat = None;
                return;
            }
        };
        let key = (meta.modified().unwrap_or(std::time::UNIX_EPOCH), meta.len());
        if self.st.lock().unwrap().dynamic_stat == Some(key) {
            return;
        }
        let parsed = std::fs::read_to_string(&path)
            .ok()
            .and_then(|r| serde_json::from_str::<Value>(r.trim_start_matches('\u{feff}')).ok());
        let mut st = self.st.lock().unwrap();
        st.dynamic_stat = Some(key);
        let Some(Value::Object(data)) = parsed else {
            error!("[webhook] Failed to parse dynamic routes");
            return;
        };
        st.dynamic = data
            .into_iter()
            .filter(|(k, v)| {
                v.is_object()
                    && !self.static_routes.contains_key(k)
                    && self.dynamic_route_allowed(k, v)
            })
            .collect();
        info!("[webhook] Reloaded {} dynamic route(s)", st.dynamic.len());
    }

    fn route(&self, name: &str) -> Option<Value> {
        self.static_routes
            .get(name)
            .cloned()
            .or_else(|| self.st.lock().unwrap().dynamic.get(name).cloned())
    }

    /// `/p/<profile>/`: only this gateway's own profile is served.
    fn resolve_profile(&self, profile: Option<&str>) -> Result<Option<String>, Reply> {
        let Some(p) = profile.map(str::trim).filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        let own = self
            .home
            .parent()
            .filter(|d| d.file_name().is_some_and(|n| n == "profiles"))
            .and_then(|_| self.home.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "default".into());
        if p == own {
            Ok(None)
        } else {
            Err(err(
                "Unknown or unconfigured profile",
                StatusCode::NOT_FOUND,
            ))
        }
    }

    fn rate_ok(&self, route: &str, now: f64) -> bool {
        let mut st = self.st.lock().unwrap();
        let w = st.rate.entry(route.to_string()).or_default();
        while w.front().is_some_and(|&t| t < now - RATE_WINDOW_SECONDS) {
            w.pop_front();
        }
        if w.len() >= self.rate_limit {
            return false;
        }
        w.push_back(now);
        true
    }

    fn record_delivery(&self, key: (String, String, String), now: f64) -> bool {
        let mut st = self.st.lock().unwrap();
        if st
            .seen
            .get(&key)
            .is_some_and(|&t| now - t < IDEMPOTENCY_TTL)
        {
            return false;
        }
        st.seen.insert(key, now);
        if st.seen.len() > (self.rate_limit * 2).max(128) {
            st.seen.retain(|_, t| *t >= now - IDEMPOTENCY_TTL);
        }
        true
    }

    fn render_delivery_extra(extra: Option<&Value>, payload: &Value) -> Value {
        let Some(Value::Object(m)) = extra else {
            return json!({});
        };
        Value::Object(
            m.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        match v {
                            Value::String(s) => Value::String(render_prompt(s, payload, "", "")),
                            other => other.clone(),
                        },
                    )
                })
                .collect(),
        )
    }

    async fn handle(
        self: &Arc<Self>,
        route_name: String,
        profile: Option<String>,
        headers: HeaderMap,
        body: axum::body::Bytes,
    ) -> Reply {
        self.reload_dynamic();
        let profile = match self.resolve_profile(profile.as_deref()) {
            Ok(p) => p,
            Err(r) => return r,
        };
        let Some(route) = self.route(&route_name) else {
            return err(
                &format!("Unknown route: {route_name}"),
                StatusCode::NOT_FOUND,
            );
        };
        let configured = match route.get("profile") {
            None => Some("default".to_string()),
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            _ => None,
        };
        if configured.as_deref() != Some(profile.as_deref().unwrap_or("default")) {
            warn!("[webhook] Route {route_name} is not authorized for profile {profile:?}");
            return err(
                &format!("Unknown route: {route_name}"),
                StatusCode::NOT_FOUND,
            );
        }
        if route.get("enabled") == Some(&Value::Bool(false)) {
            return err(
                &format!("Route disabled: {route_name}"),
                StatusCode::FORBIDDEN,
            );
        }
        let declared = header(&headers, "content-length")
            .parse::<usize>()
            .unwrap_or(0);
        if declared > self.max_body || body.len() > self.max_body {
            return err("Payload too large", StatusCode::PAYLOAD_TOO_LARGE);
        }
        let Some(secret) = usable_secret(self.secret_of(&route)).map(String::from) else {
            error!(
                "[webhook] Route {route_name} HMAC secret is missing, blank, or not a string; refusing request"
            );
            return err(
                "Webhook route is missing an HMAC secret",
                StatusCode::FORBIDDEN,
            );
        };
        if let Some(e) = signature_pin_error(&route_name, &route) {
            error!("{e} Refusing request.");
            return err(
                "Webhook route has an invalid signature pin",
                StatusCode::FORBIDDEN,
            );
        }
        if secret != INSECURE_NO_AUTH
            && !validate_signature(
                &headers,
                &body,
                &secret,
                route.get("signature").and_then(Value::as_str),
            )
        {
            warn!("[webhook] Invalid signature for route {route_name}");
            return err(
                &format!("Unknown route: {route_name}"),
                StatusCode::NOT_FOUND,
            );
        }
        let mut delivery_id = ["X-GitHub-Delivery", "svix-id", "webhook-id", "X-Request-ID"]
            .iter()
            .map(|h| header(&headers, h))
            .find(|v| !v.is_empty())
            .map(String::from)
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        let now = now_secs();
        if !self.rate_ok(&route_name, now) {
            return err("Rate limit exceeded", StatusCode::TOO_MANY_REQUESTS);
        }
        let mut payload = match serde_json::from_slice::<Value>(&body) {
            Ok(v) => v,
            Err(_) => match std::str::from_utf8(&body) {
                Ok(s) => Value::Object(form_urlencoded(s)),
                Err(_) => return err("Cannot parse body", StatusCode::BAD_REQUEST),
            },
        };
        if let Some(r) = self
            .mcp_control(&route_name, &route, &payload, profile.as_deref())
            .await
        {
            return r;
        }
        if let Some(id) = mcp_event_delivery_id(&route, &payload) {
            delivery_id = id;
        }
        let event_type = [
            header(&headers, "X-GitHub-Event"),
            header(&headers, "X-GitLab-Event"),
        ]
        .into_iter()
        .find(|v| !v.is_empty())
        .map(String::from)
        .or_else(|| {
            payload
                .get("event_type")
                .map(scalar_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            payload
                .get("type")
                .map(scalar_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".into());
        if let Some(Value::Array(events)) = route.get("events") {
            if !events.is_empty() && !events.iter().any(|e| scalar_str(e) == event_type) {
                return reply(
                    StatusCode::OK,
                    json!({"status": "ignored", "event": event_type}),
                );
            }
        }
        if !route_filters_match(&self.home, &route, &payload, &event_type, &headers) {
            info!("[webhook] filtered event={event_type} route={route_name}");
            return reply(
                StatusCode::OK,
                json!({"status": "ignored", "reason": "filter", "route": route_name}),
            );
        }
        if let Some(script) = route.get("script").filter(|s| crate::util::truthy_value(s)) {
            let (keep, transformed) =
                run_route_script(&self.home, script, &payload, self.script_timeout).await;
            if !keep {
                info!("[webhook] script ignored event={event_type} route={route_name}");
                return reply(
                    StatusCode::OK,
                    json!({"status": "ignored", "reason": "script", "route": route_name}),
                );
            }
            if let Some(t) = transformed {
                payload = t;
            }
        }
        let template = route.get("prompt").and_then(Value::as_str).unwrap_or("");
        let prompt = render_mcp_event_prompt(&route, &payload, &event_type, &route_name)
            .unwrap_or_else(|| render_prompt(template, &payload, &event_type, &route_name));
        // ponytail: skill invocation (`build_skill_invocation_message`) is the gateway's; the
        // route's skills ride in metadata for it to apply.
        let coalesce = route.get("coalesce").filter(|c| c.is_object()).cloned();
        let identity = (
            profile.clone().unwrap_or_else(|| "default".into()),
            route_name.clone(),
            delivery_id.clone(),
        );
        if !self.record_delivery(identity, now) {
            info!("[webhook] Skipping duplicate delivery {delivery_id} on route {route_name}");
            return reply(
                StatusCode::OK,
                json!({"status": "duplicate", "delivery_id": delivery_id}),
            );
        }
        if let Some(job) = route
            .get("cron_job")
            .filter(|j| crate::util::truthy_value(j))
            .map(scalar_str)
        {
            let context = format!(
                "This run was triggered by webhook event '{event_type}' on route '{route_name}' (not the schedule).\n\n{prompt}"
            );
            info!(
                "[webhook] cron-trigger event={event_type} route={route_name} job={job} delivery={delivery_id}"
            );
            let (j, r) = (job.clone(), route_name.clone());
            tokio::spawn(async move {
                match CRON_TRIGGER.get() {
                    Some(fire) => {
                        if let Err(e) = fire(j.clone(), context).await {
                            warn!(
                                "[webhook] cron-trigger job={j} route={r} did not complete cleanly: {e}"
                            );
                        }
                    }
                    None => error!(
                        "[webhook] cron-trigger failed job={j} route={r}: no cron runner installed"
                    ),
                }
            });
            return reply(
                StatusCode::ACCEPTED,
                json!({"status": "accepted", "route": route_name, "cron_job": job, "event": event_type, "delivery_id": delivery_id}),
            );
        }
        if route
            .get("deliver_only")
            .is_some_and(crate::util::truthy_value)
        {
            return self
                .deliver_only(
                    &prompt,
                    &payload,
                    &route,
                    &route_name,
                    &event_type,
                    &delivery_id,
                    profile,
                )
                .await;
        }
        if let Some(c) = coalesce {
            if self.coalesce(
                &route_name,
                &c,
                payload.clone(),
                &event_type,
                prompt.clone(),
                &delivery_id,
                now,
                profile.clone(),
            ) {
                return reply(
                    StatusCode::ACCEPTED,
                    json!({"status": "coalesced", "route": route_name, "event": event_type, "delivery_id": delivery_id}),
                );
            }
        }
        info!(
            "[webhook] POST event={event_type} route={route_name} prompt_len={} delivery={delivery_id}",
            prompt.chars().count()
        );
        if !self.admit(
            &payload,
            prompt,
            &delivery_id,
            now,
            &route,
            &route_name,
            profile.as_deref(),
        ) {
            return err(
                "Admission unavailable; retry this delivery",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
        reply(
            StatusCode::ACCEPTED,
            json!({"status": "accepted", "route": route_name, "event": event_type, "delivery_id": delivery_id}),
        )
    }

    /// Record the reply destination and hand the run to the gateway.
    #[allow(clippy::too_many_arguments)]
    fn admit(
        &self,
        payload: &Value,
        prompt: String,
        delivery_id: &str,
        now: f64,
        route: &Value,
        route_name: &str,
        profile: Option<&str>,
    ) -> bool {
        let chat_id = session_chat_id(profile, route_name, delivery_id);
        let deliver = route
            .get("deliver")
            .map(scalar_str)
            .unwrap_or_else(|| "log".into());
        {
            let mut st = self.st.lock().unwrap();
            st.delivery_info.insert(
                chat_id.clone(),
                json!({"deliver": deliver, "profile": profile, "deliver_extra": Self::render_delivery_extra(route.get("deliver_extra"), payload), "route": route_name, "mirror": route.get("mirror_to_session") == Some(&Value::Bool(true))}),
            );
            st.delivery_order.push_back((now, chat_id.clone()));
            while st
                .delivery_order
                .front()
                .is_some_and(|(t, _)| *t < now - IDEMPOTENCY_TTL)
            {
                let (_, k) = st.delivery_order.pop_front().unwrap();
                st.delivery_info.remove(&k);
            }
        }
        let mut metadata = Map::new();
        metadata.insert("allow_gateway_control".into(), false.into());
        metadata.insert("webhook_route".into(), route_name.into());
        metadata.insert("webhook_deliver".into(), deliver.into());
        if let Some(Value::Array(t)) = route.get("toolsets") {
            metadata.insert(
                "toolsets".into(),
                Value::Array(
                    t.iter()
                        .map(scalar_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        if let Some(Value::Array(sk)) = route
            .get("skills")
            .filter(|_| route.get("cron_job").is_none())
        {
            metadata.insert("skills".into(), Value::Array(sk.clone()));
        }
        let event = MessageEvent {
            text: prompt,
            message_type: MessageType::Text,
            message_id: Some(delivery_id.to_string()),
            source: SessionSource {
                platform: "webhook".into(),
                chat_id,
                chat_name: Some(format!("webhook/{route_name}")),
                chat_type: "webhook".into(),
                user_id: Some(format!("webhook:{route_name}")),
                user_name: Some(route_name.to_string()),
                ..Default::default()
            },
            metadata,
            ..Default::default()
        };
        self.sink
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.send(Inbound::Message(event)).is_ok())
    }

    #[allow(clippy::too_many_arguments)]
    async fn deliver_only(
        &self,
        prompt: &str,
        payload: &Value,
        route: &Value,
        route_name: &str,
        event_type: &str,
        delivery_id: &str,
        profile: Option<String>,
    ) -> Reply {
        let delivery = json!({"deliver": route.get("deliver").map(scalar_str).unwrap_or_else(|| "log".into()), "profile": profile, "deliver_extra": Self::render_delivery_extra(route.get("deliver_extra"), payload), "route": route_name});
        info!(
            "[webhook] direct-deliver event={event_type} route={route_name} target={} msg_len={} delivery={delivery_id}",
            delivery["deliver"],
            prompt.chars().count()
        );
        let result = self.deliver_to(&delivery, "", prompt).await;
        if result.success {
            return reply(
                StatusCode::OK,
                json!({"status": "delivered", "route": route_name, "target": delivery["deliver"], "delivery_id": delivery_id}),
            );
        }
        warn!(
            "[webhook] direct-deliver target rejected route={route_name} target={} error={:?}",
            delivery["deliver"], result.error
        );
        reply(
            StatusCode::BAD_GATEWAY,
            json!({"status": "error", "error": "Delivery failed", "delivery_id": delivery_id}),
        )
    }

    async fn deliver_to(&self, delivery: &Value, chat_id: &str, content: &str) -> SendResult {
        let target = delivery
            .get("deliver")
            .and_then(Value::as_str)
            .unwrap_or("log");
        match target {
            "log" => {
                info!(
                    "[webhook] Response for {chat_id} ({} chars)",
                    content.chars().count()
                );
                SendResult::ok(None)
            }
            "github_comment" => self.github_comment(content, delivery).await,
            platform => {
                self.deliver_cross_platform(platform, content, delivery)
                    .await
            }
        }
    }

    async fn github_comment(&self, content: &str, delivery: &Value) -> SendResult {
        let extra = delivery
            .get("deliver_extra")
            .cloned()
            .unwrap_or(Value::Null);
        let repo = extra.get("repo").map(scalar_str).unwrap_or_default();
        let pr = extra.get("pr_number").map(scalar_str).unwrap_or_default();
        if repo.is_empty() || pr.is_empty() {
            error!("[webhook] github_comment delivery missing repo or pr_number");
            return SendResult::err("Missing repo or pr_number");
        }
        let Some(n) = pr.trim().parse::<i64>().ok().filter(|n| *n > 0) else {
            error!("[webhook] invalid pr_number: {pr:?}");
            return SendResult::err("Invalid pr_number");
        };
        static REPO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$").unwrap()
        });
        if !REPO.is_match(&repo) {
            error!("[webhook] invalid repo format: {repo:?}");
            return SendResult::err("Invalid repo format");
        }
        let mut cmd = tokio::process::Command::new("gh");
        cmd.args([
            "pr",
            "comment",
            &n.to_string(),
            "--repo",
            &repo,
            "--body",
            content,
        ])
        .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
            Ok(Ok(o)) if o.status.success() => SendResult::ok(None),
            Ok(Ok(o)) => SendResult::err(String::from_utf8_lossy(&o.stderr).into_owned()),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                SendResult::err("gh CLI not installed")
            }
            Ok(Err(e)) => SendResult::err(e.to_string()),
            Err(_) => SendResult::err("gh pr comment timed out"),
        }
    }

    async fn deliver_cross_platform(
        &self,
        platform: &str,
        content: &str,
        delivery: &Value,
    ) -> SendResult {
        let adapter = self
            .siblings
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|a| a.name() == platform);
        let Some(adapter) = adapter else {
            return SendResult::err(format!("Platform {platform} not connected"));
        };
        let extra = delivery
            .get("deliver_extra")
            .cloned()
            .unwrap_or(Value::Null);
        let mut chat_id = extra.get("chat_id").map(scalar_str).unwrap_or_default();
        if chat_id.is_empty() {
            match self
                .s
                .gw
                .platforms
                .get(platform)
                .and_then(|p| p.home_channel.as_ref())
            {
                Some(h) => chat_id = h.chat_id.clone(),
                None => {
                    return SendResult::err(format!("No chat_id or home channel for {platform}"));
                }
            }
        }
        let mut meta = Metadata::new();
        if let Some(t) = extra
            .get("message_thread_id")
            .or_else(|| extra.get("thread_id"))
            .filter(|v| crate::util::truthy_value(v))
        {
            meta.insert("thread_id".into(), t.clone());
        }
        adapter.send(&chat_id, content, None, &meta).await
    }

    fn coalesce_key(route: &str, key: &str, payload: &Value, event_type: &str) -> Option<String> {
        let template = key.trim();
        let template = if template.contains('{') {
            template.to_string()
        } else {
            format!("{{{template}}}")
        };
        let rendered = render_prompt(&template, payload, event_type, route);
        static PH: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"\{[a-zA-Z0-9_.]+\}").unwrap());
        (!PH.is_match(&rendered)).then(|| format!("{route}|{rendered}"))
    }

    /// Debounce-and-supersede (`WebhookCoalescer.enqueue`); false = dispatch now.
    #[allow(clippy::too_many_arguments)]
    fn coalesce(
        self: &Arc<Self>,
        route: &str,
        cfg: &Value,
        payload: Value,
        event_type: &str,
        prompt: String,
        delivery_id: &str,
        now: f64,
        profile: Option<String>,
    ) -> bool {
        let key_t = cfg.get("key").and_then(Value::as_str).unwrap_or_default();
        let Some(group) = Self::coalesce_key(route, key_t, &payload, event_type) else {
            info!(
                "[webhook] coalesce key {key_t:?} unresolved for delivery {delivery_id} on route {route} — dispatching immediately"
            );
            return false;
        };
        let num = |k: &str, d: f64| cfg.get(k).and_then(Value::as_f64).unwrap_or(d);
        let (window, max_wait) = (
            num("window_seconds", COALESCE_WINDOW),
            num("max_wait_seconds", COALESCE_MAX_WAIT),
        );
        let mut st = self.st.lock().unwrap();
        let old = st.coalesce.remove(&group);
        let (first_at, count, mut superseded) = match &old {
            Some(o) => (o.first_at, o.count + 1, o.superseded.clone()),
            None => (now, 1, Vec::new()),
        };
        if let Some(mut o) = old {
            superseded.push(o.delivery_id.clone());
            if let Some(t) = o.timer.take() {
                t.abort();
            }
        }
        let delay = window.min((first_at + max_wait - now).max(0.0));
        let me = self.clone();
        let g = group.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            let entry = me.st.lock().unwrap().coalesce.remove(&g);
            if let Some(e) = entry {
                me.settle(e);
            }
        });
        st.coalesce.insert(
            group,
            Pending {
                payload,
                prompt,
                delivery_id: delivery_id.into(),
                first_at,
                count,
                route: route.into(),
                profile,
                superseded,
                timer: Some(timer),
            },
        );
        true
    }

    fn settle(&self, e: Pending) {
        let prompt = if e.count <= 1 {
            e.prompt.clone()
        } else {
            format!(
                "{}\n\n(Note: {} webhook events for this item arrived in quick succession and were coalesced — this is the most recent one; earlier events are superseded.)",
                e.prompt, e.count
            )
        };
        let Some(route) = self.route(&e.route) else {
            return;
        };
        info!(
            "[webhook] coalesce settled route={} events={} delivery={}",
            e.route, e.count, e.delivery_id
        );
        if !self.admit(
            &e.payload,
            prompt,
            &e.delivery_id,
            now_secs(),
            &route,
            &e.route,
            e.profile.as_deref(),
        ) {
            error!(
                "[webhook] Coalesced delivery {} on route {} was not admitted",
                e.delivery_id, e.route
            );
            let mut st = self.st.lock().unwrap();
            let p = e.profile.clone().unwrap_or_else(|| "default".into());
            for id in e.superseded.iter().chain(std::iter::once(&e.delivery_id)) {
                st.seen.remove(&(p.clone(), e.route.clone(), id.clone()));
            }
        }
    }

    /// MCP event route control envelopes (`handle_mcp_event_control`).
    async fn mcp_control(
        &self,
        route_name: &str,
        route: &Value,
        payload: &Value,
        profile: Option<&str>,
    ) -> Option<Reply> {
        let event = route.get("mcp_event").filter(|e| e.is_object())?;
        let obj = payload.as_object()?;
        let store = hermes_mcp::EventStore::new(&self.home);
        match obj.get("type") {
            Some(Value::String(t)) if t == "verification" => {
                let challenge = obj
                    .get("challenge")
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty() && c.chars().count() <= MAX_CHALLENGE_CHARS);
                Some(match challenge {
                    Some(c) => {
                        info!(
                            "[webhook] MCP event route {route_name} answered the server's verification challenge"
                        );
                        reply(StatusCode::OK, json!({"challenge": c}))
                    }
                    None => err("Invalid verification challenge", StatusCode::BAD_REQUEST),
                })
            }
            Some(Value::String(t)) if t == "terminated" => {
                let error = obj
                    .get("error")
                    .filter(|e| e.is_object())
                    .cloned()
                    .unwrap_or(json!({}));
                let home = self.home.clone();
                let r = route_name.to_string();
                let _ = tokio::task::spawn_blocking(move || {
                    hermes_mcp::EventStore::new(&home).write_route(&r, None)
                })
                .await;
                warn!(
                    "[webhook] MCP server '{}' ended event subscription {route_name} ({}): {error}",
                    event["server"], event["name"]
                );
                if route
                    .get("deliver")
                    .and_then(Value::as_str)
                    .unwrap_or("log")
                    != "log"
                {
                    let detail: String = error
                        .get("message")
                        .filter(|m| crate::util::truthy_value(m))
                        .map(scalar_str)
                        .unwrap_or_else(|| "no reason given".into())
                        .chars()
                        .take(MAX_NOTICE_DETAIL_CHARS)
                        .collect();
                    let notice = format!(
                        "MCP server '{}' ended the subscription to '{}': {detail} (code {}). Subscribe again to keep receiving these events.",
                        event
                            .get("server")
                            .map(scalar_str)
                            .unwrap_or_else(|| "None".into()),
                        event
                            .get("name")
                            .map(scalar_str)
                            .unwrap_or_else(|| "None".into()),
                        error
                            .get("code")
                            .map(scalar_str)
                            .unwrap_or_else(|| "None".into())
                    );
                    self.deliver_only(
                        &notice,
                        payload,
                        route,
                        route_name,
                        "terminated",
                        &format!("mcp-terminated:{route_name}"),
                        profile.map(String::from),
                    )
                    .await;
                }
                Some(reply(StatusCode::OK, json!({"status": "terminated"})))
            }
            Some(Value::String(t)) if t == "gap" => {
                if let Some(c) = obj
                    .get("cursor")
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty())
                {
                    let _ = store.store_cursor(route_name, c);
                }
                warn!(
                    "[webhook] MCP event route {route_name}: the server skipped events (gap); resuming from a fresh cursor"
                );
                Some(reply(StatusCode::OK, json!({"status": "gap"})))
            }
            Some(kind) => {
                info!(
                    "[webhook] MCP event route {route_name}: ignoring a control envelope of unknown type {kind}"
                );
                Some(reply(
                    StatusCode::OK,
                    json!({"status": "ignored", "type": kind.as_str()}),
                ))
            }
            None => {
                if let Some(c) = obj
                    .get("cursor")
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty())
                {
                    let _ = store.store_cursor(route_name, c);
                }
                None
            }
        }
    }

    async fn connect(self: &Arc<Self>) -> anyhow::Result<u16> {
        self.reload_dynamic();
        for (name, route) in &self.static_routes {
            self.validate_route(name, route)
                .map_err(anyhow::Error::msg)?;
        }
        let dynamic: Vec<(String, Value)> = self
            .st
            .lock()
            .unwrap()
            .dynamic
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (name, route) in &dynamic {
            self.validate_route(name, route)
                .map_err(anyhow::Error::msg)?;
        }
        let bind = match self.host.as_deref() {
            None => format!("[::]:{}", self.port),
            Some(h) if h.contains(':') => format!("[{h}]:{}", self.port),
            Some(h) => format!("{h}:{}", self.port),
        };
        let listener = match tokio::net::TcpListener::bind(&bind).await {
            Ok(l) => l,
            Err(_) if self.host.is_none() => {
                tokio::net::TcpListener::bind(("0.0.0.0", self.port)).await?
            }
            Err(e) => anyhow::bail!(
                "[webhook] Could not bind {bind}: {e}. Set a different host or port in config.yaml under platforms.webhook.extra."
            ),
        };
        let port = listener.local_addr()?.port();
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async {
                    axum::Json(json!({"status": "ok", "platform": "webhook"}))
                }),
            )
            .route("/webhooks/{route_name}", axum::routing::post(handle_plain))
            .route(
                "/p/{profile}/webhooks/{route_name}",
                axum::routing::post(handle_profiled),
            )
            .route(
                "/p/{profile}/{*tail}",
                axum::routing::any(|| async {
                    into_response(err(
                        "Unknown or unconfigured profile",
                        StatusCode::NOT_FOUND,
                    ))
                }),
            )
            .layer(axum::extract::DefaultBodyLimit::max(self.max_body))
            .with_state(self.clone());
        let stop = self.stop.clone();
        let h = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.wait().await })
                .await;
        });
        self.tasks.lock().unwrap().push(h);
        self.connected.store(true, Ordering::SeqCst);
        let names: Vec<String> = self
            .static_routes
            .keys()
            .cloned()
            .chain(dynamic.into_iter().map(|d| d.0))
            .collect();
        info!(
            "[webhook] Listening on {bind} — routes: {}",
            if names.is_empty() {
                "(none configured)".into()
            } else {
                names.join(", ")
            }
        );
        Ok(port)
    }

    async fn disconnect(&self) {
        let pending: Vec<Pending> = self
            .st
            .lock()
            .unwrap()
            .coalesce
            .drain()
            .map(|(_, p)| p)
            .collect();
        for mut p in pending {
            if let Some(t) = p.timer.take() {
                t.abort();
            }
            self.settle(p);
        }
        self.stop.fire();
        let tasks: Vec<_> = std::mem::take(&mut *self.tasks.lock().unwrap());
        for t in tasks {
            let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
        }
        self.connected.store(false, Ordering::SeqCst);
        info!("[webhook] Disconnected");
    }
}

fn into_response(r: Reply) -> Response {
    (r.0, axum::Json(r.1)).into_response()
}

async fn handle_plain(
    State(me): State<Arc<Inner>>,
    AxPath(route): AxPath<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    into_response(me.handle(route, None, headers, body).await)
}

async fn handle_profiled(
    State(me): State<Arc<Inner>>,
    AxPath((profile, route)): AxPath<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    into_response(me.handle(route, Some(profile), headers, body).await)
}

fn form_urlencoded(s: &str) -> Map<String, Value> {
    let dec = |t: &str| {
        let t = t.replace('+', " ");
        let b = t.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                if let Ok(v) =
                    u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16)
                {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    s.split(['&', ';'])
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            Some((dec(k), Value::String(dec(v))))
        })
        .collect()
}

/// `BUILTIN_DELIVER_PLATFORMS` (`gateway/webhook_targets.py`).
const BUILTIN_DELIVER_PLATFORMS: [&str; 11] = [
    "telegram",
    "discord",
    "slack",
    "signal",
    "sms",
    "whatsapp",
    "matrix",
    "mattermost",
    "email",
    "bluebubbles",
    "qqbot",
];

/// `is_dispatchable_target`.
fn is_dispatchable(target: &str) -> bool {
    matches!(target, "log" | "github_comment") || BUILTIN_DELIVER_PLATFORMS.contains(&target)
}

fn validate_coalesce(name: &str, route: &Value) -> Result<(), String> {
    let Some(c) = route.get("coalesce").filter(|c| !c.is_null()) else {
        return Ok(());
    };
    for ex in ["deliver_only", "cron_job"] {
        if route.get(ex).is_some_and(crate::util::truthy_value) {
            return Err(format!(
                "[webhook] Route '{name}' combines {ex} with coalesce. Coalescing only applies to agent-mode routes."
            ));
        }
    }
    if !c
        .get("key")
        .and_then(Value::as_str)
        .is_some_and(|k| !k.trim().is_empty())
    {
        return Err(format!(
            "[webhook] Route '{name}' has a coalesce block without a non-empty string 'key'. Set coalesce.key to a payload field (e.g. 'pull_request.number') or a template (e.g. '{{repository.full_name}}#{{number}}')."
        ));
    }
    for f in ["window_seconds", "max_wait_seconds"] {
        if let Some(v) = c.get(f).filter(|v| !v.is_null()) {
            if !v.as_f64().is_some_and(|x| x > 0.0) || v.is_boolean() {
                return Err(format!(
                    "[webhook] Route '{name}' coalesce.{f} must be a positive number, got {}.",
                    py_repr(v)
                ));
            }
        }
    }
    Ok(())
}

fn mcp_event_delivery_id(route: &Value, payload: &Value) -> Option<String> {
    route.get("mcp_event").filter(|e| e.is_object())?;
    payload
        .get("eventId")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
        .map(|e| format!("mcp-event:{e}"))
}

/// `{data}` in an MCP event route template takes the whole event payload (32 000 chars).
fn render_mcp_event_prompt(
    route: &Value,
    payload: &Value,
    event_type: &str,
    route_name: &str,
) -> Option<String> {
    route.get("mcp_event").filter(|e| e.is_object())?;
    payload.as_object()?;
    let template = route
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|t| t.contains("{data}"))?;
    let mut data = py_json_with(payload.get("data").unwrap_or(&Value::Null), Some(2), false);
    let n = data.chars().count();
    if n > MAX_EVENT_DATA_CHARS {
        let head: String = data.chars().take(MAX_EVENT_DATA_CHARS).collect();
        data = format!(
            "{head}\n[truncated: the first {} of {} characters]",
            group_thousands(MAX_EVENT_DATA_CHARS),
            group_thousands(n)
        );
    }
    Some(
        template
            .split("{data}")
            .map(|part| {
                if part.is_empty() {
                    String::new()
                } else {
                    render_prompt(part, payload, event_type, route_name)
                }
            })
            .collect::<Vec<_>>()
            .join(&data),
    )
}

fn group_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl PlatformAdapter for WebhookAdapter {
    fn name(&self) -> &'static str {
        "webhook"
    }
    fn max_message_length(&self) -> usize {
        usize::MAX
    }
    fn connect(&self, sink: InboundSink, _is_reconnect: bool) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            *self.inner.sink.lock().unwrap() = Some(sink);
            self.inner.connect().await.map(|_| ())
        })
    }
    fn disconnect(&self) -> BoxFut<'_, ()> {
        Box::pin(self.inner.disconnect())
    }
    /// Deliver to the destination recorded for this delivery's opaque chat id (never popped).
    fn send<'a>(
        &'a self,
        chat_id: &'a str,
        content: &'a str,
        _reply_to: Option<&'a str>,
        _meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            if hermes_cron::notices::is_silence_response(content) {
                info!("[webhook] Response for {chat_id} is a silence marker — not delivering");
                return SendResult::ok(None);
            }
            let delivery = self
                .inner
                .st
                .lock()
                .unwrap()
                .delivery_info
                .get(chat_id)
                .cloned();
            match delivery {
                Some(d) => self.inner.deliver_to(&d, chat_id, content).await,
                None => {
                    warn!("[webhook] Destination unavailable for {chat_id}");
                    SendResult::err("Webhook destination unavailable or unauthorized")
                }
            }
        })
    }
    fn send_media<'a>(
        &'a self,
        chat_id: &'a str,
        _kind: MediaKind,
        path_or_url: &'a str,
        caption: Option<&'a str>,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let text = match caption {
                Some(c) if !c.is_empty() => format!("{c}\n{path_or_url}"),
                _ => path_or_url.to_string(),
            };
            self.send(chat_id, &text, None, meta).await
        })
    }
}

impl WebhookAdapter {
    /// Bind and serve; returns the bound port (tests use `port: 0`).
    pub async fn connect_on(&self, sink: InboundSink) -> anyhow::Result<u16> {
        *self.inner.sink.lock().unwrap() = Some(sink);
        self.inner.connect().await
    }
}
