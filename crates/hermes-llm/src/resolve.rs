//! Runtime provider resolution: upstream `hermes_cli/runtime_provider.py::resolve_runtime_provider`
//! (+ `runtime_provider_custom.py`, `runtime_provider_backends.py`, `auth.resolve_provider`).
//!
//! Ladder: disabled guard → requested-name shortcuts → named custom provider → local-endpoint bypass
//! → `resolve_provider` → explicit `--api-key/--base-url` → (credential pool: out) → (OAuth: out)
//! → native Anthropic env → registry api-key providers → OpenRouter / bare-custom fallback.
//!
//! ponytail: no credential pool, no OAuth stores, no Bedrock/Vertex/Azure-Foundry/external-process
//! rungs (plan "Out"); those providers fail with upstream's "not logged in"/credential text so the
//! fallback chain still advances. Upgrade path: add the rung where upstream has it.

use crate::profiles::{self, Profile};
use crate::transport::{ChatRequest, Transport};
use crate::url;
use hermes_core::Config;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const NO_KEY_PLACEHOLDER: &str = "no-key-required";
pub const LMSTUDIO_NOAUTH_PLACEHOLDER: &str = "dummy-lm-api-key";
pub const ACTUAL_LOCAL_NOAUTH_PLACEHOLDER: &str = "dummy-actual-local-api-key";
pub const DEFAULT_ACTUAL_BASE_URL: &str = "https://api.actual.inc/v1";
const KIMI_CODE_BASE_URL: &str = "https://api.kimi.com/coding";
const OPENAI_DIRECT_BASE_URL: &str = "https://api.openai.com/v1";
const LLAMACPP_ALIASES: &[&str] = &["llamacpp", "llama.cpp", "llama-cpp"];
const VERTEX_NAMES: &[&str] = &[
    "vertex",
    "google-vertex",
    "vertex-ai",
    "gcp-vertex",
    "vertexai",
];
const LOCAL_BYPASS_CLOUD_HOSTS: &[&str] = &["openrouter.ai", "anthropic.com", "openai.com"];
const VALID_API_MODES: &[&str] = &[
    "chat_completions",
    "codex_responses",
    "anthropic_messages",
    "bedrock_converse",
    "codex_app_server",
];
const NO_ANTHROPIC_CREDENTIALS_MSG: &str = "No Anthropic credentials found. Run 'hermes auth add anthropic' to sign in, or set ANTHROPIC_TOKEN / ANTHROPIC_API_KEY.";
const NO_AZURE_KEY: &str = "No Azure Anthropic API key found. Set AZURE_ANTHROPIC_KEY or ANTHROPIC_API_KEY, or point key_env/api_key_env in your config.yaml model section at a custom env var.";

/// A resolution failure. `auth` = upstream `AuthError` (the fallback chain advances on it);
/// otherwise a `ValueError` (misconfiguration, propagates).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveError {
    pub message: String,
    pub code: Option<&'static str>,
    pub provider: String,
    pub auth: bool,
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ResolveError {}

fn auth_err(
    message: impl Into<String>,
    provider: &str,
    code: Option<&'static str>,
) -> ResolveError {
    ResolveError {
        message: message.into(),
        code,
        provider: provider.into(),
        auth: true,
    }
}

/// Inputs: merged config, secret lookup (upstream `get_secret_str`/`.env`-preferring read; pass a
/// closure that prefers `<home>/.env`) and `display_hermes_home()` for messages.
pub struct Ctx<'a> {
    pub config: &'a Config,
    pub env: &'a (dyn Fn(&str) -> Option<String> + Send + Sync),
    pub home_display: &'a str,
}

/// `resolve_runtime_provider` keyword arguments (`""` = not given).
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub requested: String,
    pub explicit_api_key: String,
    pub explicit_base_url: String,
    pub target_model: String,
}

/// A resolved runtime route.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Runtime {
    /// Billing/wire class (`custom` for every named custom entry).
    pub provider: String,
    pub requested_provider: String,
    /// Upstream `api_mode`.
    pub api_mode: String,
    pub base_url: String,
    pub api_key: String,
    pub source: String,
    /// Model to send: target model, else a custom entry's model, else `model.default`.
    pub model: String,
    /// Named custom entry `extra_headers` (secrets, never logged).
    pub extra_headers: Vec<(String, String)>,
    /// Named custom entry `extra_body` (`request_overrides.extra_body`).
    pub extra_body: Map<String, Value>,
    /// Boolean capabilities lifted from a custom entry (`prompt_caching`, …).
    pub capabilities: Map<String, Value>,
}

impl Runtime {
    /// The wire for this runtime; out-of-scope modes fail with a clear error.
    pub fn transport(&self) -> Result<Transport, ResolveError> {
        Transport::from_api_mode(&self.api_mode).ok_or_else(|| ResolveError {
            message: format!(
                "api_mode '{}' is not supported by hermes-rs (provider '{}')",
                self.api_mode, self.provider
            ),
            code: Some("unsupported_api_mode"),
            provider: self.provider.clone(),
            auth: false,
        })
    }

    /// `fallback_config.effective_runtime_provider`: the configured identity of a named custom entry.
    pub fn effective_provider(&self) -> &str {
        if self.provider.eq_ignore_ascii_case("custom")
            && !self.requested_provider.is_empty()
            && !self.requested_provider.eq_ignore_ascii_case("custom")
        {
            &self.requested_provider
        } else {
            &self.provider
        }
    }

    /// Fill the route fields of a request.
    pub fn apply(&self, req: &mut ChatRequest) {
        req.provider = self.provider.clone();
        req.base_url = self.base_url.clone();
        req.api_key = self.api_key.clone();
        if req.model.is_empty() {
            req.model = self.model.clone();
        }
        crate::wire::merge_headers_ci(&mut req.headers, self.extra_headers.iter().cloned());
        for (k, v) in &self.extra_body {
            req.extra_body.entry(k.clone()).or_insert_with(|| v.clone());
        }
        if req.prompt_caching.is_none() {
            req.prompt_caching = self
                .capabilities
                .get("prompt_caching")
                .and_then(Value::as_bool);
        }
    }
}

// ── small helpers ──────────────────────────────────────────────────────────────────────────

fn clean(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

impl Ctx<'_> {
    fn secret(&self, name: &str) -> String {
        if name.is_empty() {
            return String::new();
        }
        (self.env)(name).unwrap_or_default().trim().to_string()
    }

    fn get(&self, path: &str) -> Option<&Value> {
        self.config.get(path)
    }

    /// `_get_model_config`.
    fn model_cfg(&self) -> Map<String, Value> {
        // ponytail: no single-model auto-detect of a local server (network probe at resolve time);
        // the caller's `model.default` stays empty and upstream's probe result is the only gap.
        match self.get("model") {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                let mut m = Map::new();
                m.insert("default".into(), Value::String(s.trim().into()));
                m
            }
            Some(Value::Object(o)) => {
                let mut cfg = o.clone();
                if clean(cfg.get("default")).is_empty() && !clean(cfg.get("model")).is_empty() {
                    let v = cfg["model"].clone();
                    cfg.insert("default".into(), v);
                }
                if let Some(Value::Object(d)) = cfg.get("default").cloned() {
                    let model = clean(d.get("model").or_else(|| d.get("name")));
                    let provider = clean(d.get("provider"));
                    cfg.insert("default".into(), Value::String(model));
                    if !provider.is_empty() && clean(cfg.get("provider")).is_empty() {
                        cfg.insert("provider".into(), Value::String(provider));
                    }
                }
                cfg
            }
            _ => Map::new(),
        }
    }
}

fn cfg_provider(m: &Map<String, Value>) -> String {
    clean(m.get("provider")).to_ascii_lowercase()
}

const PLACEHOLDER_SECRETS: &[&str] = &[
    "*",
    "**",
    "***",
    "changeme",
    "your_api_key",
    "your_api_key_here",
    "your-api-key",
    "placeholder",
    "example",
    "dummy",
    "null",
    "none",
];

fn is_placeholder_shape(value: &str) -> bool {
    let lowered = value.to_lowercase();
    if lowered.starts_with("your_") && lowered.ends_with("_here") {
        return true;
    }
    for prefix in ["sk-", "ghp_", "hf_"] {
        if let Some(tail) = lowered.strip_prefix(prefix)
            && !tail.is_empty()
            && tail.chars().all(|c| c == 'x')
        {
            return true;
        }
    }
    let stripped: String = lowered
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .collect();
    !stripped.is_empty() && stripped.chars().all(|c| c == 'x')
}

/// `auth.has_usable_secret`: not empty, ≥ 4 chars, not a shipped placeholder.
pub fn has_usable_secret(value: &str) -> bool {
    let cleaned = value.trim();
    cleaned.chars().count() >= 4
        && !PLACEHOLDER_SECRETS.contains(&cleaned.to_lowercase().as_str())
        && !is_placeholder_shape(cleaned)
}

/// `auth.looks_like_openrouter_key`.
pub fn looks_like_openrouter_key(value: &str) -> bool {
    value.trim().starts_with("sk-or-")
}

/// `config_providers._canonical_api_mode`.
pub fn canonical_api_mode(raw: &str) -> String {
    let cleaned = raw.trim();
    match cleaned.to_ascii_lowercase().as_str() {
        "openai" | "openai_chat" | "openai-chat" | "chat-completions" | "chatcompletions" => {
            "chat_completions".into()
        }
        "responses" | "openai_responses" | "openai-responses" => "codex_responses".into(),
        "anthropic" | "anthropic-messages" | "messages" => "anthropic_messages".into(),
        _ => cleaned.into(),
    }
}

/// `_parse_api_mode`: canonical, valid mode or `None`.
pub fn parse_api_mode(raw: Option<&Value>) -> Option<String> {
    let s = canonical_api_mode(raw?.as_str()?).to_lowercase();
    VALID_API_MODES.contains(&s.as_str()).then_some(s)
}

fn is_official_openai_host(base_url: &str) -> bool {
    url::host_matches(base_url, "api.openai.com")
}

/// `_detect_api_mode_for_url`.
pub fn detect_api_mode_for_url(base_url: &str) -> Option<&'static str> {
    let normalized = base_url.trim().to_lowercase();
    let normalized = normalized.trim_end_matches('/');
    let host = url::hostname(base_url);
    let mandated = match host.as_str() {
        "api.x.ai" | "cli-chat-proxy.grok.com" | "api.meta.ai" | "api.router.com" => {
            Some("codex_responses")
        }
        "api.actual.inc" => Some("chat_completions"),
        "api.anthropic.com" => Some("anthropic_messages"),
        _ if is_official_openai_host(base_url) => Some("codex_responses"),
        _ => None,
    };
    if mandated.is_some() {
        return mandated;
    }
    let path = url::path(normalized);
    if path.ends_with("/anthropic")
        || path.ends_with("/anthropic/v1")
        || (host == "api.kimi.com" && normalized.contains("/coding"))
    {
        return Some("anthropic_messages");
    }
    None
}

/// `providers.host_mandated_api_mode`.
fn host_mandated_api_mode(base_url: &str) -> Option<&'static str> {
    if base_url.is_empty() {
        return None;
    }
    let lower = base_url.trim_end_matches('/').to_lowercase();
    let host = url::hostname(base_url);
    if host == "api.actual.inc" {
        return Some("chat_completions");
    }
    if host == "api.kimi.com" && lower.contains("/coding") {
        return Some("anthropic_messages");
    }
    if host == "api.anthropic.com" || lower.ends_with("/anthropic") {
        return Some("anthropic_messages");
    }
    if is_official_openai_host(base_url) || host == "api.meta.ai" || host == "api.router.com" {
        return Some("codex_responses");
    }
    if host.starts_with("bedrock-runtime.") && url::host_matches(base_url, "amazonaws.com") {
        return Some("bedrock_converse");
    }
    None
}

fn is_actual_route(provider: &str, base_url: &str) -> bool {
    profiles::normalize(provider) == "actual" || url::hostname(base_url) == "api.actual.inc"
}

fn is_actual_local_base_url(base_url: &str) -> bool {
    ["localhost", "127.0.0.1", "::1", "0.0.0.0"].contains(&url::hostname(base_url).as_str())
}

/// `auth.normalize_actual_base_url`.
pub fn normalize_actual_base_url(base_url: &str) -> String {
    let u = base_url.trim().trim_end_matches('/');
    if u.is_empty() {
        return DEFAULT_ACTUAL_BASE_URL.into();
    }
    let path = url::parse(u).map(|p| p.path.trim_end_matches('/').to_string());
    match path {
        Some(p)
            if p.is_empty()
                && (url::hostname(u) == "api.actual.inc" || is_actual_local_base_url(u)) =>
        {
            format!("{u}/v1")
        }
        _ => u.into(),
    }
}

/// `providers.nous_api_mode` (the default `nous.anthropic_wire: chat`).
fn nous_api_mode(_model: &str) -> &'static str {
    "chat_completions"
}

/// `providers.determine_api_mode`.
fn determine_api_mode(provider: &str, base_url: &str, model: &str) -> String {
    if is_actual_route(provider, base_url) {
        return "chat_completions".into();
    }
    if let Some(m) = host_mandated_api_mode(base_url) {
        return m.into();
    }
    let p = provider.trim().to_lowercase();
    if ["nous", "nous-portal", "nousresearch"].contains(&p.as_str()) {
        return nous_api_mode(model).into();
    }
    match profiles::get(&p).or_else(|| profiles::registry(&p)) {
        Some(prof) => prof.api_mode.into(),
        None => "chat_completions".into(),
    }
}

fn on_declared_anthropic_endpoint(provider: &str, base_url: &str) -> bool {
    let default = profiles::get(provider)
        .or_else(|| profiles::registry(provider))
        .map(|p| p.base_url)
        .unwrap_or("");
    let default_path = url::path(default);
    let default_path = default_path.strip_suffix("/v1").unwrap_or(&default_path);
    if default_path.is_empty() || base_url.trim().is_empty() {
        return true;
    }
    if !url::host_matches(base_url, &url::hostname(default)) {
        return false;
    }
    let path = url::path(base_url);
    path.is_empty() || path == default_path || path.starts_with(&format!("{default_path}/"))
}

/// `_fallback_api_mode`.
fn fallback_api_mode(provider: &str, base_url: &str, model: &str) -> String {
    if is_actual_route(provider, base_url) {
        return "chat_completions".into();
    }
    if let Some(d) = detect_api_mode_for_url(base_url) {
        return d.into();
    }
    let declared = determine_api_mode(provider, base_url, model);
    if declared == "anthropic_messages" && !on_declared_anthropic_endpoint(provider, base_url) {
        return "chat_completions".into();
    }
    declared
}

fn resolve_plain_custom_api_mode(model_cfg: &Map<String, Value>, base_url: &str) -> String {
    if is_actual_route("", base_url) {
        return "chat_completions".into();
    }
    let mut configured = parse_api_mode(model_cfg.get("api_mode"));
    let detected = detect_api_mode_for_url(base_url);
    if configured.as_deref() == Some("codex_responses") && detected != Some("codex_responses") {
        configured = None;
    }
    configured
        .or_else(|| detected.map(Into::into))
        .unwrap_or_else(|| "chat_completions".into())
}

fn same_registered_provider(provider: &str, configured: &str) -> bool {
    provider == configured
        || matches!(
            (profiles::registry(provider), profiles::registry(configured)),
            (Some(a), Some(b)) if a.name == b.name
        )
}

fn provider_supports_explicit_api_mode(provider: &str, configured: &str) -> bool {
    let (p, c) = (
        provider.trim().to_lowercase(),
        configured.trim().to_lowercase(),
    );
    if c.is_empty() {
        return true;
    }
    if p == "custom" {
        c == "custom" || c.starts_with("custom:")
    } else {
        same_registered_provider(&p, &c)
    }
}

fn configured_api_mode(provider: &str, model_cfg: &Map<String, Value>) -> Option<String> {
    parse_api_mode(model_cfg.get("api_mode"))
        .filter(|_| provider_supports_explicit_api_mode(provider, &cfg_provider(model_cfg)))
}

/// `models.opencode_model_api_mode`.
pub fn opencode_model_api_mode(provider: &str, model: &str) -> String {
    let Some(family) = profiles::opencode_family(provider) else {
        return "chat_completions".into();
    };
    let mut m = model.trim().to_string();
    for prefix in [format!("{provider}/"), format!("{family}/")] {
        if m.to_lowercase().starts_with(&prefix.to_lowercase()) {
            m = m[prefix.len()..].to_string();
            break;
        }
    }
    let m = m.to_lowercase();
    let table: &[(&[&str], &str)] = if family == "opencode-go" {
        &[
            (&["gpt-", "grok-", "muse-spark"], "codex_responses"),
            (
                &["claude-", "minimax-", "qwen", "union-alpha"],
                "anthropic_messages",
            ),
        ]
    } else {
        &[
            (&["claude-", "union-alpha"], "anthropic_messages"),
            (&["gpt-", "grok-", "muse-spark"], "codex_responses"),
            (&["qwen"], "anthropic_messages"),
        ]
    };
    if !m.is_empty() {
        for (prefixes, mode) in table {
            if prefixes.iter().any(|p| m.starts_with(p)) {
                return (*mode).into();
            }
        }
    }
    "chat_completions".into()
}

/// `models.normalize_opencode_base_url` (`builtin` = the provider is a built-in OpenCode family).
pub fn normalize_opencode_base_url(provider: &str, api_mode: &str, base_url: &str) -> String {
    let u = base_url.trim().trim_end_matches('/');
    let Some(family) = profiles::opencode_family(provider) else {
        return u.into();
    };
    if u.is_empty() {
        return u.into();
    }
    let Some(p) = url::parse(u) else {
        return u.into();
    };
    let host = p.hostname();
    let official = host == "opencode.ai" || host.ends_with(".opencode.ai");
    let mut path = p.path.trim_end_matches('/').to_string();
    let builtin = ["opencode-go", "opencode-zen"].contains(&profiles::normalize(provider).as_str());
    if official && builtin && ["/zen", "/zen/v1", "/zen/go", "/zen/go/v1"].contains(&path.as_str())
    {
        let v1 = path.ends_with("/v1");
        path = if family == "opencode-go" {
            "/zen/go"
        } else {
            "/zen"
        }
        .to_string();
        if v1 {
            path.push_str("/v1");
        }
    }
    if api_mode == "anthropic_messages" {
        if let Some(s) = path.strip_suffix("/v1") {
            path = s.to_string();
        }
    } else if official && !path.ends_with("/v1") {
        path.push_str("/v1");
    }
    let prefix_end = u.find(p.path).unwrap_or(u.len());
    let rest = &u[prefix_end + p.path.len()..];
    format!("{}{path}{rest}", &u[..prefix_end])
}

fn finalize_base_url(provider: &str, api_mode: &str, base_url: &str) -> String {
    let mut b = base_url.to_string();
    if profiles::opencode_family(provider).is_some() {
        b = normalize_opencode_base_url(provider, api_mode, &b);
    }
    if provider == "lmstudio" {
        b = normalize_lmstudio_base_url(&b);
    }
    if provider == "actual" {
        b = normalize_actual_base_url(&b);
    }
    b
}

fn normalize_lmstudio_base_url(base_url: &str) -> String {
    let mut root = base_url.trim().trim_end_matches('/').to_string();
    for suffix in ["/api/v1", "/api", "/v1"] {
        if let Some(r) = root.strip_suffix(suffix) {
            root = r.trim_end_matches('/').to_string();
            break;
        }
    }
    if root.is_empty() {
        root = "http://127.0.0.1:1234".into();
    }
    format!("{root}/v1")
}

/// `custom_provider_slug`.
fn custom_provider_slug(name: &str) -> String {
    let n = name.trim().to_lowercase().replace(' ', "-");
    if n.starts_with("custom:") {
        n
    } else {
        format!("custom:{n}")
    }
}

/// `providers.custom_provider_aliases`.
fn custom_provider_aliases(display_name: &str, provider_key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for v in [display_name, provider_key] {
        let raw = v.trim().to_lowercase();
        if raw.is_empty() {
            continue;
        }
        let normalized = raw.replace(' ', "-");
        out.push(custom_provider_slug(&normalized));
        if let Some(suffix) = normalized.strip_prefix("custom:")
            && !suffix.is_empty()
        {
            out.push(suffix.to_string());
            out.push(format!("custom:{normalized}"));
        }
        out.push(raw);
        out.push(normalized);
    }
    out
}

/// `config_providers.is_provider_enabled`.
pub fn is_provider_enabled(entry: &Value) -> bool {
    match entry.get("enabled") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => {
            !["false", "0", "no", "off"].contains(&s.trim().to_lowercase().as_str())
        }
        Some(v) => hermes_core::config::truthy(v),
    }
}

fn entry_url(entry: &Map<String, Value>) -> String {
    ["api", "url", "base_url", "baseUrl"]
        .iter()
        .map(|k| clean(entry.get(*k)))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

fn entry_declares_credential(entry: &Map<String, Value>) -> bool {
    ["api_key", "key_env", "api_key_env", "key_cmd"]
        .iter()
        .any(|k| !clean(entry.get(*k)).is_empty())
}

/// A matched `providers:` / `custom_providers:` entry (`_get_named_custom_provider`).
#[derive(Debug, Clone, Default)]
struct CustomEntry {
    name: String,
    base_url: String,
    model: String,
    api_mode: Option<String>,
    raw: Map<String, Value>,
}

fn bool_caps(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter(|(_, v)| v.is_boolean())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// `normalize_extra_headers`.
fn extra_headers(v: Option<&Value>) -> Vec<(String, String)> {
    v.and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), hermes_core::config::py_display(v)))
                .collect()
        })
        .unwrap_or_default()
}

// ── key_cmd ────────────────────────────────────────────────────────────────────────────────

/// `(home, key_cmd)` → `(token, valid until)`.
type TokenCache = HashMap<(String, String), (String, Instant)>;

static KEY_CMD_CACHE: LazyLock<Mutex<TokenCache>> = LazyLock::new(Default::default);

/// `_MINT_TIMEOUT_SECONDS`.
const KEY_CMD_TIMEOUT: Duration = Duration::from_secs(15);
/// `_NO_TTL_REFRESH_SECONDS`.
const KEY_CMD_NO_TTL_REFRESH: f64 = 900.0;
/// `_TOKEN_REFRESH_LEEWAY_SECONDS`.
const KEY_CMD_LEEWAY: f64 = 60.0;

/// `CommandTokenSource`: run `key_cmd` (cached per profile home + command until 60 s before
/// expiry; no advertised expiry = re-minted every 900 s).
///
/// ponytail: minted at resolution, not per request; the agent re-resolves the route each turn.
pub fn key_cmd_token(cmd: &str, label: &str, home: &str) -> Result<String, ResolveError> {
    let key = (home.to_string(), cmd.to_string());
    if let Ok(cache) = KEY_CMD_CACHE.lock()
        && let Some((tok, until)) = cache.get(&key)
        && Instant::now() < *until
    {
        return Ok(tok.clone());
    }
    let (token, ttl) = key_cmd_mint(cmd, label, KEY_CMD_TIMEOUT)?;
    let ttl = ttl.unwrap_or(KEY_CMD_NO_TTL_REFRESH);
    let until = Instant::now() + Duration::from_secs_f64((ttl - KEY_CMD_LEEWAY).max(0.0));
    if let Ok(mut cache) = KEY_CMD_CACHE.lock() {
        cache.insert(key, (token.clone(), until));
    }
    Ok(token)
}

/// `_mint`: `(token, ttl seconds)`. Errors never echo the command or its output.
fn key_cmd_mint(
    cmd: &str,
    label: &str,
    timeout: Duration,
) -> Result<(String, Option<f64>), ResolveError> {
    use std::io::Read;
    let err = |m: String| auth_err(m, "custom", Some("missing_api_key"));
    let shell = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let mut child = std::process::Command::new(shell.0)
        .args([shell.1, cmd])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            err(format!(
                "key_cmd for provider '{label}' could not be executed: {e}"
            ))
        })?;
    let mut pipe = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err(format!(
                    "key_cmd for provider '{label}' timed out after {}s",
                    timeout.as_secs()
                )));
            }
        }
    };
    let stdout = String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned();
    if !status.success() {
        return Err(err(format!(
            "key_cmd for provider '{label}' exited {}. Run that provider's key_cmd manually to see why (e.g. `databricks auth login` if its OAuth session expired).",
            status.code().unwrap_or(-1)
        )));
    }
    if stdout.trim().is_empty() {
        return Err(err(format!(
            "key_cmd for provider '{label}' produced no output"
        )));
    }
    if stdout.trim_start().starts_with('{')
        && let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&stdout)
    {
        let token = o
            .get("access_token")
            .filter(|v| !v.is_null() && v.as_bool() != Some(false))
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .unwrap_or_default()
            .trim()
            .to_string();
        if token.is_empty() {
            return Err(err(format!(
                "key_cmd for provider '{label}' returned JSON without an 'access_token' field"
            )));
        }
        if let Some(t) = o
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|t| *t > 0.0)
        {
            return Ok((token, Some(t)));
        }
        for field in ["expiry", "expiresOn"] {
            if let Some(remaining) = o
                .get(field)
                .and_then(Value::as_str)
                .and_then(iso_remaining_secs)
                .filter(|r| *r > 0.0)
            {
                return Ok((token, Some(remaining)));
            }
        }
        return Ok((token, None));
    }
    let token = stdout.trim().to_string();
    if token.contains('\n') {
        return Err(err(format!(
            "key_cmd for provider '{label}' printed multiple lines; it must print only the token (or JSON with an 'access_token' field)"
        )));
    }
    Ok((token, None))
}

/// `_parse_iso_timestamp(v) - time.time()`; naive timestamps are UTC.
fn iso_remaining_secs(v: &str) -> Option<f64> {
    let t = v.trim();
    let at = chrono::DateTime::parse_from_rfc3339(t)
        .map(|d| d.with_timezone(&chrono::Utc))
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f").map(|n| n.and_utc())
        })
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S%.f").map(|n| n.and_utc())
        })
        .ok()?;
    Some((at - chrono::Utc::now()).num_milliseconds() as f64 / 1000.0)
}

// ── the resolver ───────────────────────────────────────────────────────────────────────────

struct R<'a, 'b> {
    ctx: &'b Ctx<'a>,
    model_cfg: Map<String, Value>,
}

fn rt(provider: &str, api_mode: &str, base_url: &str, api_key: &str, source: &str) -> Runtime {
    let (api_mode, base_url) = if is_actual_route(provider, base_url) {
        (
            "chat_completions".to_string(),
            normalize_actual_base_url(base_url),
        )
    } else {
        (api_mode.to_string(), base_url.to_string())
    };
    Runtime {
        provider: provider.into(),
        api_mode,
        base_url,
        api_key: api_key.into(),
        source: source.into(),
        ..Default::default()
    }
}

impl R<'_, '_> {
    fn secret(&self, name: &str) -> String {
        self.ctx.secret(name)
    }

    /// `auth.resolve_provider`.
    fn resolve_provider(
        &self,
        requested: &str,
        explicit_key: &str,
        explicit_url: &str,
    ) -> Result<String, ResolveError> {
        let req = requested.trim();
        let normalized = profiles::normalize(if req.is_empty() { "auto" } else { req });
        if normalized == "openrouter"
            || normalized == "custom"
            || profiles::registry(&normalized).is_some()
        {
            return Ok(normalized);
        }
        if normalized != "auto" {
            let tail = if ["opencode-free", "free", "opencode_free"].contains(&normalized.as_str())
            {
                "\n\nOpenCode discontinued anonymous free-tier access outside its own client (relay 403s FreeTierError), so the keyless 'opencode-free' provider was removed. Switch to 'opencode-zen' (pay-as-you-go, OPENCODE_ZEN_API_KEY) or 'opencode-go' ($10/mo subscription, OPENCODE_GO_API_KEY) via 'hermes model'.".to_string()
            } else {
                " Check 'hermes model' for available providers, or run 'hermes doctor' to diagnose config issues.".to_string()
            };
            return Err(auth_err(
                format!("Unknown provider '{normalized}'.{tail}"),
                "",
                Some("invalid_provider"),
            ));
        }
        if !explicit_key.is_empty() || !explicit_url.is_empty() {
            return Ok("openrouter".into());
        }
        if let Some(p) = self.config_model_provider() {
            return Ok(p);
        }
        let or_key = self.secret("OPENROUTER_API_KEY");
        let legacy = self.secret("OPENAI_API_KEY");
        if has_usable_secret(&or_key)
            || (has_usable_secret(&legacy) && looks_like_openrouter_key(&legacy))
        {
            return Ok("openrouter".into());
        }
        for p in profiles::PROVIDERS {
            if !p.registry || p.auth_type != "api_key" || p.name == "lmstudio" {
                continue;
            }
            if p.key_env.iter().any(|e| has_usable_secret(&self.secret(e))) {
                return Ok(p.name.into());
            }
        }
        // ponytail: no auth.json `active_provider` (OAuth out), no Nous free tier, no Bedrock chain.
        Err(auth_err(
            format!(
                "Hermes is not connected to any AI provider yet. Run `hermes model` to pick one, type `/login` in chat, or add a key with `hermes auth add <provider>`. (Advanced: put an API key such as OPENROUTER_API_KEY in {}/.env.)",
                self.ctx.home_display
            ),
            "",
            Some("no_provider_configured"),
        ))
    }

    /// `_config_model_provider`.
    fn config_model_provider(&self) -> Option<String> {
        let raw = cfg_provider(&self.model_cfg);
        let provider = profiles::normalize(&raw);
        if provider == "custom" || provider.starts_with("custom:") {
            return Some("custom".into());
        }
        if provider == "openrouter" || profiles::registry(&provider).is_some() {
            return Some(provider);
        }
        if !provider.is_empty() && self.named_custom(&provider).is_some() {
            return Some("custom".into());
        }
        let base = clean(self.model_cfg.get("base_url"));
        (!base.is_empty() && self.base_url_trustworthy_for_bare_custom(&base, &provider))
            .then(|| "custom".into())
    }

    fn resolves_to_custom(&self, name: &str) -> bool {
        self.resolve_provider(name, "", "")
            .is_ok_and(|p| p == "custom")
    }

    fn base_url_trustworthy_for_bare_custom(&self, base: &str, provider: &str) -> bool {
        let p = provider.trim().to_lowercase();
        let bu = base.trim();
        let loopback = ["localhost", "127.0.0.1", "::1", "0.0.0.0"]
            .contains(&url::hostname(bu).trim_end_matches('.'));
        !bu.is_empty()
            && (p == "custom"
                || (!p.is_empty() && p != "auto" && self.resolves_to_custom(&p))
                || (!url::host_matches(bu, "openrouter.ai") && loopback))
    }

    fn shadowed_by_builtin(&self, requested_norm: &str) -> bool {
        if requested_norm == "custom" || requested_norm.starts_with("custom:") {
            return false;
        }
        self.resolve_provider(requested_norm, "", "")
            .is_ok_and(|c| c == requested_norm)
    }

    /// `_get_named_custom_provider` (`providers:` first, then legacy `custom_providers:`).
    fn named_custom(&self, requested: &str) -> Option<CustomEntry> {
        let norm = requested.trim().to_lowercase().replace(' ', "-");
        if norm.is_empty() || norm == "auto" {
            return None;
        }
        let shadowed = self.shadowed_by_builtin(&norm);
        if let Some(Value::Object(providers)) = self.ctx.get("providers") {
            for (key, entry) in providers {
                let Value::Object(e) = entry else { continue };
                if !is_provider_enabled(entry) {
                    continue;
                }
                if shadowed && key.trim().to_lowercase().replace(' ', "-") != norm {
                    continue;
                }
                let name = clean(e.get("name"));
                let display = if name.is_empty() { key.clone() } else { name };
                if !custom_provider_aliases(&display, key).contains(&norm) {
                    continue;
                }
                let base = entry_url(e);
                if base.is_empty() {
                    continue;
                }
                return Some(CustomEntry {
                    name: display,
                    base_url: base,
                    model: [clean(e.get("default_model")), clean(e.get("model"))]
                        .into_iter()
                        .find(|s| !s.is_empty())
                        .unwrap_or_default(),
                    api_mode: parse_api_mode(e.get("api_mode").or_else(|| e.get("transport"))),
                    raw: e.clone(),
                });
            }
        }
        if shadowed {
            return None;
        }
        let Some(Value::Array(list)) = self.ctx.get("custom_providers") else {
            if matches!(self.ctx.get("custom_providers"), Some(Value::Object(_))) {
                tracing::warn!(
                    "custom_providers in config.yaml is a dict, not a list. Each entry must be prefixed with '-' in YAML. Run 'hermes doctor' for details."
                );
            }
            return None;
        };
        for entry in list {
            let Value::Object(e) = entry else { continue };
            let (Some(Value::String(name)), Some(Value::String(base))) =
                (e.get("name"), e.get("base_url"))
            else {
                continue;
            };
            let pkey = clean(e.get("provider_key"));
            if !custom_provider_aliases(name, &pkey).contains(&norm) {
                continue;
            }
            return Some(CustomEntry {
                name: name.trim().into(),
                base_url: base.trim().into(),
                model: clean(e.get("model")),
                api_mode: parse_api_mode(e.get("api_mode")),
                raw: e.clone(),
            });
        }
        None
    }

    /// `_key_env_secret`.
    fn key_env_secret(&self, entry: &Map<String, Value>, label: &str) -> String {
        let key_env = [clean(entry.get("key_env")), clean(entry.get("api_key_env"))]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        if key_env.is_empty() {
            return String::new();
        }
        let v = self.secret(&key_env);
        if v.is_empty() {
            tracing::warn!(
                "{label}: key_env {key_env} is set but the variable is empty/unset — unless another credential is configured for it, the request carries the placeholder no-key-required and the endpoint will reject it"
            );
        }
        v
    }

    /// `_entry_credential`.
    fn entry_credential(&self, e: &Map<String, Value>, name: &str) -> Result<String, ResolveError> {
        let cmd = clean(e.get("key_cmd"));
        if !cmd.is_empty() {
            return key_cmd_token(&cmd, name, self.ctx.home_display);
        }
        let candidates = [
            clean(e.get("api_key")),
            self.key_env_secret(e, &format!("custom provider '{name}'")),
        ];
        Ok(candidates
            .into_iter()
            .find(|c| has_usable_secret(c))
            .unwrap_or_default())
    }

    fn host_derived_api_key(&self, base_url: &str) -> String {
        let host = url::hostname(base_url);
        let last = host.rsplit('.').next().unwrap_or("");
        if host.is_empty()
            || last.chars().any(|c| c.is_ascii_digit())
            || host == "localhost"
            || host.contains(':')
        {
            return String::new();
        }
        let mut labels: Vec<&str> = host.split('.').filter(|l| !l.is_empty()).collect();
        while labels.first().is_some_and(|l| *l == "api" || *l == "www") {
            labels.remove(0);
        }
        if labels.len() < 2 {
            return String::new();
        }
        let s: String = labels[labels.len() - 2]
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect::<String>()
            .to_uppercase();
        if s.is_empty()
            || !s.chars().next().is_some_and(char::is_alphabetic)
            || ["OPENAI", "OPENROUTER", "OLLAMA"].contains(&s.as_str())
        {
            return String::new();
        }
        self.secret(&format!("{s}_API_KEY"))
    }

    fn openai_key_authoritative_for(&self, base_url: &str) -> bool {
        if url::host_matches(base_url, "openai.com")
            || url::host_matches(base_url, "openai.azure.com")
        {
            return true;
        }
        let env_base = self.secret("OPENAI_BASE_URL");
        let env_base = env_base.trim_end_matches('/');
        !env_base.is_empty() && base_url.trim().trim_end_matches('/') == env_base
    }

    /// `_host_gated_env_key_candidates`.
    fn host_gated_keys(&self, base_url: &str, ollama: bool) -> Vec<String> {
        let mut c = Vec::new();
        if ollama {
            c.push(if url::host_matches(base_url, "ollama.com") {
                self.secret("OLLAMA_API_KEY")
            } else {
                String::new()
            });
        }
        c.push(if self.openai_key_authoritative_for(base_url) {
            self.secret("OPENAI_API_KEY")
        } else {
            String::new()
        });
        c.push(if url::host_matches(base_url, "openrouter.ai") {
            self.secret("OPENROUTER_API_KEY")
        } else {
            String::new()
        });
        c.push(self.host_derived_api_key(base_url));
        c
    }

    /// `bare_custom_owner` (first `providers:` entry on the URL).
    ///
    /// ponytail: the model-block-key ownership refinement (#100413) is not ported; the first
    /// same-URL entry owns the endpoint.
    fn owning_entry(&self, base_url: &str) -> Option<Map<String, Value>> {
        let want = url::normalize_route(base_url.trim().trim_end_matches('/'));
        if want.is_empty() {
            return None;
        }
        let iter_entries = || -> Vec<Map<String, Value>> {
            let mut v = Vec::new();
            if let Some(Value::Object(p)) = self.ctx.get("providers") {
                v.extend(p.values().filter_map(|e| e.as_object().cloned()));
            }
            if let Some(Value::Array(l)) = self.ctx.get("custom_providers") {
                v.extend(l.iter().filter_map(|e| e.as_object().cloned()));
            }
            v
        };
        iter_entries()
            .into_iter()
            .find(|e| url::normalize_route(entry_url(e).trim_end_matches('/')) == want)
    }

    fn owning_entry_credential(&self, base_url: &str) -> Result<(bool, String), ResolveError> {
        match self.owning_entry(base_url) {
            Some(e) if entry_declares_credential(&e) => {
                let name = clean(e.get("name"));
                let name = if name.is_empty() {
                    "custom".into()
                } else {
                    name
                };
                Ok((true, self.entry_credential(&e, &name)?))
            }
            _ => Ok((false, String::new())),
        }
    }

    fn is_model_base_url(&self, base_url: &str) -> bool {
        let c = clean(self.model_cfg.get("base_url"));
        let c = c.trim_end_matches('/');
        !c.is_empty() && c == base_url.trim().trim_end_matches('/')
    }

    fn model_cfg_key_env_for(&self, base_url: &str) -> String {
        if self.is_model_base_url(base_url) {
            self.key_env_secret(&self.model_cfg, "model")
        } else {
            String::new()
        }
    }

    fn custom_runtime(
        &self,
        base_url: &str,
        api_key: &str,
        api_mode: Option<&str>,
        source: &str,
    ) -> Runtime {
        let mode = api_mode
            .map(Into::into)
            .or_else(|| detect_api_mode_for_url(base_url).map(Into::into))
            .unwrap_or_else(|| "chat_completions".to_string());
        rt(
            "custom",
            &mode,
            base_url,
            if api_key.is_empty() {
                NO_KEY_PLACEHOLDER
            } else {
                api_key
            },
            source,
        )
    }

    /// `_apply_custom_provider_extras`.
    fn apply_custom_extras(&self, entry: &CustomEntry, target_model: &str, r: &mut Runtime) {
        let model = if target_model.is_empty() {
            entry.model.clone()
        } else {
            target_model.to_string()
        };
        if !model.is_empty() {
            r.model = model.clone();
        }
        let mut caps = bool_caps(entry.raw.get("capabilities"));
        if let Some(m) = entry
            .raw
            .get("models")
            .and_then(|m| m.get(&model))
            .filter(|_| !model.is_empty())
        {
            caps.extend(bool_caps(Some(m)));
        }
        r.capabilities = caps;
        r.extra_headers = extra_headers(entry.raw.get("extra_headers"));
        if let Some(Value::Object(b)) = entry.raw.get("extra_body") {
            r.extra_body = b.clone();
        }
    }

    /// `_resolve_direct_alias_runtime`.
    fn direct_alias_runtime(
        &self,
        requested: &str,
        explicit_key: &str,
        explicit_url: &str,
    ) -> Result<Runtime, ResolveError> {
        let base_url = explicit_url.trim().trim_end_matches('/');
        let (declared, entry_key) = self.owning_entry_credential(base_url)?;
        let own_block =
            self.is_model_base_url(base_url) && cfg_provider(&self.model_cfg) == "custom";
        let literal = if own_block {
            [
                clean(self.model_cfg.get("api_key")),
                clean(self.model_cfg.get("api")),
            ]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default()
        } else {
            String::new()
        };
        let mut candidates = vec![
            explicit_key.trim().to_string(),
            if literal.contains("${") {
                String::new()
            } else {
                literal
            },
            self.model_cfg_key_env_for(base_url),
        ];
        if !declared {
            candidates.extend(self.host_gated_keys(base_url, true));
        }
        let key = candidates
            .into_iter()
            .find(|c| has_usable_secret(c))
            .unwrap_or(entry_key);
        let mut r = self.custom_runtime(base_url, &key, None, "direct-alias");
        r.requested_provider = requested.into();
        Ok(r)
    }

    /// `_resolve_named_custom_runtime`.
    fn named_custom_runtime(
        &self,
        requested: &str,
        explicit_key: &str,
        explicit_url: &str,
        target_model: &str,
    ) -> Result<Option<Runtime>, ResolveError> {
        let mut norm = requested.trim().to_lowercase();
        let mut entry = None;
        if LLAMACPP_ALIASES.contains(&norm.as_str()) && explicit_url.is_empty() {
            entry = self.named_custom(requested);
            if entry.is_none() {
                // ponytail: no managed llama.cpp runtime; upstream's "turned off" text.
                return Err(ResolveError {
                    message: "The local model server is turned off. Start it from the Hermes desktop app or `hermes model` → Local models, or switch to another model with /model.".into(),
                    code: Some("local_runtime_unavailable"),
                    provider: requested.into(),
                    auth: false,
                });
            }
        }
        if !norm.is_empty() && norm != "custom" && self.resolves_to_custom(&norm) {
            norm = "custom".into();
        }
        if norm == "custom" && !explicit_url.is_empty() {
            return self
                .direct_alias_runtime(requested, explicit_key, explicit_url)
                .map(Some);
        }
        let Some(entry) = entry.or_else(|| self.named_custom(requested)) else {
            return Ok(None);
        };
        let base = if explicit_url.trim().is_empty() {
            entry.base_url.clone()
        } else {
            explicit_url.trim().to_string()
        };
        let base = base.trim_end_matches('/').to_string();
        if base.is_empty() {
            return Ok(None);
        }
        let explicit_key = explicit_key.trim();
        let label = if entry.name.is_empty() {
            requested.to_string()
        } else {
            entry.name.clone()
        };
        let key = if has_usable_secret(explicit_key) {
            explicit_key.to_string()
        } else {
            let own = self.entry_credential(&entry.raw, &label)?;
            if !own.is_empty() || entry_declares_credential(&entry.raw) {
                own
            } else {
                self.host_gated_keys(&base, false)
                    .into_iter()
                    .find(|c| has_usable_secret(c))
                    .unwrap_or_default()
            }
        };
        let mut r = self.custom_runtime(
            &base,
            &key,
            entry.api_mode.as_deref(),
            &format!("custom_provider:{label}"),
        );
        r.requested_provider = requested.into();
        self.apply_custom_extras(&entry, target_model, &mut r);
        let family = profiles::opencode_family(requested).or_else(|| {
            (url::hostname(&base) == "opencode.ai").then(|| {
                if base.to_lowercase().contains("/zen/go") {
                    "opencode-go"
                } else {
                    "opencode-zen"
                }
            })
        });
        if let Some(family) = family
            && entry.api_mode.is_none()
        {
            let model = [
                target_model.to_string(),
                entry.model.clone(),
                clean(self.model_cfg.get("default")),
            ]
            .into_iter()
            .find(|s| !s.trim().is_empty())
            .unwrap_or_default();
            if !model.is_empty() {
                r.api_mode = opencode_model_api_mode(family, model.trim());
            }
            r.base_url = normalize_opencode_base_url(family, &r.api_mode, &r.base_url);
        }
        Ok(Some(r))
    }

    /// `_resolve_openrouter_runtime`: OpenRouter or a bare/aliased custom endpoint.
    fn openrouter_runtime(
        &self,
        requested: &str,
        explicit_key: &str,
        explicit_url: &str,
    ) -> Result<Runtime, ResolveError> {
        let cfg_base = clean(self.model_cfg.get("base_url"));
        let cfg_prov = cfg_provider(&self.model_cfg);
        let cfg_key = [
            clean(self.model_cfg.get("api_key")),
            clean(self.model_cfg.get("api")),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        let mut rn = requested.trim().to_lowercase();
        if !rn.is_empty() && rn != "custom" && self.resolves_to_custom(&rn) {
            rn = "custom".into();
        }
        let env_or_base = self.secret("OPENROUTER_BASE_URL");
        let env_custom_base = self.secret("CUSTOM_BASE_URL");
        let use_cfg = !cfg_base.is_empty()
            && explicit_url.is_empty()
            && ((rn == "auto" && (cfg_prov.is_empty() || cfg_prov == "auto"))
                || (rn == "custom"
                    && self.base_url_trustworthy_for_bare_custom(&cfg_base, &cfg_prov))
                || (rn == "openrouter" && cfg_prov == "openrouter"));
        let base_url = [
            explicit_url.trim().to_string(),
            env_custom_base,
            if use_cfg {
                cfg_base.clone()
            } else {
                String::new()
            },
            env_or_base.clone(),
            profiles::OPENROUTER_BASE_URL.to_string(),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string();
        let is_or_url = url::host_matches(&base_url, "openrouter.ai");
        let is_or_ctx = is_or_url
            || (rn == "openrouter"
                && ((use_cfg
                    && cfg_prov == "openrouter"
                    && base_url == cfg_base.trim_end_matches('/'))
                    || (!env_or_base.is_empty() && base_url == env_or_base.trim_end_matches('/'))));
        let owned_route = rn == "custom" || (is_or_ctx && !is_or_url);
        let (declared, entry_key) = if owned_route {
            self.owning_entry_credential(&base_url)?
        } else {
            (false, String::new())
        };
        let candidates: Vec<String> = if is_or_ctx {
            let openai_key = self.secret("OPENAI_API_KEY");
            let openai_base = self.secret("OPENAI_BASE_URL");
            let openai_key_ok = if !url::hostname(&openai_base).is_empty() {
                let o = url::origin(&openai_base);
                !o.1.is_empty() && o == url::origin(&base_url)
            } else {
                !is_or_url || looks_like_openrouter_key(&openai_key)
            };
            let mut c = vec![explicit_key.to_string()];
            if !declared {
                c.push(self.secret("OPENROUTER_API_KEY"));
                c.push(if openai_key_ok {
                    openai_key
                } else {
                    String::new()
                });
            }
            c
        } else {
            let cfg_key_url = cfg_base.trim_end_matches('/');
            let mut c = vec![
                explicit_key.to_string(),
                if use_cfg && base_url == cfg_key_url {
                    cfg_key
                } else {
                    String::new()
                },
                if use_cfg {
                    self.model_cfg_key_env_for(&base_url)
                } else {
                    String::new()
                },
            ];
            if !declared {
                c.extend(self.host_gated_keys(&base_url, true));
            }
            c
        };
        let mut api_key = candidates
            .into_iter()
            .find(|c| has_usable_secret(c))
            .map(|c| c.trim().to_string())
            .unwrap_or(entry_key);
        let source = if !explicit_key.is_empty() || !explicit_url.is_empty() {
            "explicit"
        } else {
            "env/config"
        };
        let cfg_mode = parse_api_mode(self.model_cfg.get("api_mode"));
        if rn != "custom" {
            let mode = cfg_mode
                .or_else(|| detect_api_mode_for_url(&base_url).map(Into::into))
                .unwrap_or_else(|| "chat_completions".into());
            return Ok(rt("openrouter", &mode, &base_url, &api_key, source));
        }
        if api_key.is_empty() && !is_or_url {
            api_key = NO_KEY_PLACEHOLDER.into();
        }
        let mode = resolve_plain_custom_api_mode(&self.model_cfg, &base_url);
        Ok(rt("custom", &mode, &base_url, &api_key, source))
    }

    fn config_base_url_for(&self, provider: &str) -> String {
        let mut configured = cfg_provider(&self.model_cfg);
        if provider == "actual" {
            configured = profiles::normalize(&configured);
        }
        if same_registered_provider(provider, &configured) {
            clean(self.model_cfg.get("base_url"))
                .trim_end_matches('/')
                .into()
        } else {
            String::new()
        }
    }

    /// `owned_config_url_credential`.
    fn owned_url_credential(
        &self,
        base_url: &str,
        provider: &str,
    ) -> Result<(bool, String), ResolveError> {
        let cfg_url = self.config_base_url_for(provider);
        if cfg_url.is_empty() || cfg_url != base_url.trim().trim_end_matches('/') {
            return Ok((false, String::new()));
        }
        if profiles::registry(provider).is_some_and(|p| p.base_url.trim_end_matches('/') == cfg_url)
        {
            return Ok((false, String::new()));
        }
        self.owning_entry_credential(base_url)
    }

    /// `_resolve_api_key_provider_secret` (no pool).
    fn api_key_provider_secret(&self, p: &Profile) -> (String, String) {
        // Registry env vars first: upstream's credential pool is seeded from them and its rung runs
        // before `model.key_env` is consulted (`_resolve_api_key_provider_secret`).
        let mut vars: Vec<String> = p.key_env.iter().map(|s| s.to_string()).collect();
        if cfg_provider(&self.model_cfg) == p.name {
            let k = [
                clean(self.model_cfg.get("key_env")),
                clean(self.model_cfg.get("api_key_env")),
            ]
            .into_iter()
            .find(|s| !s.is_empty());
            vars.extend(k);
        }
        for var in vars {
            let v = self.secret(&var);
            if !has_usable_secret(&v) {
                continue;
            }
            if p.name == "openrouter" && !looks_like_openrouter_key(&v) {
                tracing::warn!(
                    "Ignoring {var} for provider 'openrouter': value does not match the expected key prefix (sk-or-). Falling back to the next credential source. Fix or remove the malformed key to silence this warning."
                );
                continue;
            }
            if p.name == "anthropic" && crate::wire::anthropic::is_oauth_token(&v) {
                // ponytail: Anthropic OAT (Claude Code subscription tokens) is out of scope.
                continue;
            }
            return (v, var);
        }
        (String::new(), String::new())
    }

    /// `resolve_api_key_provider_credentials`.
    fn api_key_provider_credentials(&self, p: &Profile) -> (String, String, String) {
        let (mut key, mut source) = self.api_key_provider_secret(p);
        if key.is_empty() && p.name == "lmstudio" {
            key = LMSTUDIO_NOAUTH_PLACEHOLDER.into();
            source = "default".into();
        }
        let env_url = self.provider_env_base_url(p);
        let mut base = match p.name {
            "lmstudio" => normalize_lmstudio_base_url(if env_url.is_empty() {
                p.base_url
            } else {
                &env_url
            }),
            "actual" => normalize_actual_base_url(if env_url.is_empty() {
                p.base_url
            } else {
                &env_url
            }),
            "kimi-coding" | "kimi-coding-cn"
                if env_url.is_empty() && key.starts_with("sk-kimi-") =>
            {
                KIMI_CODE_BASE_URL.into()
            }
            // ponytail: zai's cached endpoint probe (coding vs general plan) is not ported.
            _ if !env_url.is_empty() => env_url.trim_end_matches('/').into(),
            _ => p.base_url.into(),
        };
        if base.trim().is_empty() {
            base = p.base_url.into();
        }
        if key.is_empty() && p.name == "actual" && is_actual_local_base_url(&base) {
            key = ACTUAL_LOCAL_NOAUTH_PLACEHOLDER.into();
            source = "local-offline".into();
        }
        if source.is_empty() {
            source = "default".into();
        }
        (key, base.trim_end_matches('/').into(), source)
    }

    fn provider_env_base_url(&self, p: &Profile) -> String {
        if p.name == "actual" && profiles::normalize(&cfg_provider(&self.model_cfg)) == "actual" {
            let u = clean(self.model_cfg.get("base_url"));
            if !u.is_empty() {
                return u;
            }
        }
        self.secret(p.base_url_env)
    }

    fn api_key_provider_api_mode(&self, provider: &str, base_url: &str, model: &str) -> String {
        if provider == "xai" {
            return "codex_responses".into();
        }
        if provider == "actual" {
            return "chat_completions".into();
        }
        if profiles::opencode_family(provider).is_some() {
            return opencode_model_api_mode(provider, model);
        }
        configured_api_mode(provider, &self.model_cfg)
            .unwrap_or_else(|| fallback_api_mode(provider, base_url, model))
    }

    fn effective_model(&self, target: &str) -> String {
        if target.is_empty() {
            clean(self.model_cfg.get("default"))
        } else {
            target.into()
        }
    }

    /// `_explicit_api_key_provider`.
    fn explicit_api_key_provider(
        &self,
        p: &Profile,
        requested: &str,
        key: &str,
        base: &str,
        target: &str,
    ) -> Runtime {
        let mut base = base.to_string();
        if base.is_empty() {
            base = match p.name {
                "actual" => {
                    let c = self.config_base_url_for("actual");
                    if c.is_empty() {
                        self.api_key_provider_credentials(p).1
                    } else {
                        c
                    }
                }
                "kimi-coding" | "kimi-coding-cn" => self.api_key_provider_credentials(p).1,
                _ => {
                    let e = self.provider_env_base_url(p);
                    let e = e.trim_end_matches('/');
                    if e.is_empty() {
                        p.base_url.into()
                    } else {
                        e.into()
                    }
                }
            };
        }
        if p.name == "actual" {
            base = normalize_actual_base_url(&base);
        }
        let mut key = key.to_string();
        if key.is_empty() {
            let (k, b, _) = self.api_key_provider_credentials(p);
            key = k;
            if base.is_empty() {
                base = b;
            }
        }
        let mode = self.api_key_provider_api_mode(p.name, &base, &self.effective_model(target));
        let base = finalize_base_url(p.name, &mode, &base);
        if p.name == "actual" && key.is_empty() && is_actual_local_base_url(&base) {
            key = ACTUAL_LOCAL_NOAUTH_PLACEHOLDER.into();
        }
        let mut r = rt(p.name, &mode, base.trim_end_matches('/'), &key, "explicit");
        r.requested_provider = requested.into();
        r
    }

    fn anthropic_base_url_override_ok(base: &str) -> bool {
        let host = url::hostname(base.trim());
        !host.is_empty()
            && (host == "api.anthropic.com"
                || host.ends_with(".anthropic.com")
                || host.ends_with(".claude.com")
                || host.ends_with(".azure.com")
                || detect_api_mode_for_url(base) == Some("anthropic_messages"))
    }

    fn anthropic_cfg_base_url(&self) -> String {
        let c = self.config_base_url_for("anthropic");
        if Self::anthropic_base_url_override_ok(&c) {
            c
        } else {
            String::new()
        }
    }

    fn azure_anthropic_env_key(&self, use_model_cfg: bool) -> String {
        if use_model_cfg {
            for hint in ["key_env", "api_key_env"] {
                let t = self.secret(&clean(self.model_cfg.get(hint)));
                if !t.is_empty() {
                    return t;
                }
            }
            let inline = clean(self.model_cfg.get("api_key"));
            if !inline.is_empty() {
                return inline;
            }
        }
        [
            self.secret("AZURE_ANTHROPIC_KEY"),
            self.secret("ANTHROPIC_API_KEY"),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
    }

    /// `resolve_anthropic_token` without OAuth/pool: `ANTHROPIC_TOKEN` / `ANTHROPIC_API_KEY`.
    fn anthropic_token(&self) -> Result<String, ResolveError> {
        let p = profiles::registry("anthropic").expect("anthropic row");
        let (k, _) = self.api_key_provider_secret(p);
        if k.is_empty() {
            Err(auth_err(NO_ANTHROPIC_CREDENTIALS_MSG, "anthropic", None))
        } else {
            Ok(k)
        }
    }

    fn explicit_anthropic(
        &self,
        requested: &str,
        key: &str,
        base: &str,
    ) -> Result<Runtime, ResolveError> {
        let base = [
            base.to_string(),
            self.anthropic_cfg_base_url(),
            profiles::ANTHROPIC_BASE_URL.into(),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        let mut key = key.to_string();
        if url::host_matches(&base, "azure.com") && key.is_empty() {
            let use_cfg = cfg_provider(&self.model_cfg) == "anthropic"
                && self.anthropic_cfg_base_url() == base.trim_end_matches('/');
            key = self.azure_anthropic_env_key(use_cfg);
            if key.is_empty() {
                return Err(auth_err(NO_AZURE_KEY, "", None));
            }
        }
        if key.is_empty() {
            key = self.anthropic_token()?;
        }
        let mut r = rt("anthropic", "anthropic_messages", &base, &key, "explicit");
        r.requested_provider = requested.into();
        Ok(r)
    }

    fn anthropic_env_runtime(&self, requested: &str) -> Result<Runtime, ResolveError> {
        let base = {
            let c = self.anthropic_cfg_base_url();
            if c.is_empty() {
                profiles::ANTHROPIC_BASE_URL.to_string()
            } else {
                c
            }
        };
        let (declared, entry_key) = self.owned_url_credential(&base, "anthropic")?;
        let mut r = if declared {
            rt(
                "anthropic",
                "anthropic_messages",
                &base,
                &entry_key,
                "config:providers",
            )
        } else if url::host_matches(&base, "azure.com") {
            let t = self.azure_anthropic_env_key(true);
            if t.is_empty() {
                return Err(auth_err(NO_AZURE_KEY, "", None));
            }
            rt("anthropic", "anthropic_messages", &base, &t, "env")
        } else {
            rt(
                "anthropic",
                "anthropic_messages",
                &base,
                &self.anthropic_token()?,
                "env",
            )
        };
        r.requested_provider = requested.into();
        Ok(r)
    }

    /// `_api_key_provider_runtime`.
    fn api_key_provider_runtime(
        &self,
        p: &Profile,
        requested: &str,
        target: &str,
    ) -> Result<Runtime, ResolveError> {
        let (mut key, cred_base, mut source) = self.api_key_provider_credentials(p);
        if p.name == "actual" && !has_usable_secret(&key) {
            let c = self.config_base_url_for("actual");
            let u = normalize_actual_base_url(if c.is_empty() { &cred_base } else { &c });
            if is_actual_local_base_url(&u) {
                key = ACTUAL_LOCAL_NOAUTH_PLACEHOLDER.into();
            }
        }
        let cfg_url = self.config_base_url_for(p.name);
        let mut base = if cfg_url.is_empty() {
            cred_base
        } else {
            cfg_url
        };
        if p.name == "actual" {
            base = normalize_actual_base_url(&base);
        }
        let (declared, entry_key) = self.owned_url_credential(&base, p.name)?;
        if declared {
            key = entry_key.clone();
            source = "config:providers".into();
        }
        if !has_usable_secret(&key) && !(declared && !entry_key.is_empty()) {
            let hint = if p.key_env.is_empty() {
                String::new()
            } else {
                format!(" Set {}.", p.key_env.join(", "))
            };
            return Err(auth_err(
                format!(
                    "No usable credentials found for provider '{}'.{hint}",
                    p.name
                ),
                p.name,
                Some("missing_api_key"),
            ));
        }
        let mode = self.api_key_provider_api_mode(p.name, &base, &self.effective_model(target));
        let base = finalize_base_url(p.name, &mode, &base);
        if p.name == "actual" && key.is_empty() && is_actual_local_base_url(&base) {
            key = ACTUAL_LOCAL_NOAUTH_PLACEHOLDER.into();
        }
        let mut r = rt(p.name, &mode, &base, &key, &source);
        r.requested_provider = requested.into();
        Ok(r)
    }

    /// Out-of-scope credential rungs: upstream's "not logged in" text so the chain advances.
    fn out_of_scope_rung(&self, provider: &str) -> Option<ResolveError> {
        let (msg, code) = match provider {
            "nous" => (
                "Hermes is not logged into Nous Portal.",
                "nous_auth_missing",
            ),
            "openai-codex" => (
                "No Codex credentials stored. Run `hermes auth add openai-codex --type oauth` to authenticate.",
                "codex_auth_missing",
            ),
            "xai-oauth" => (
                "No xAI OAuth credentials stored. Select xAI Grok OAuth (SuperGrok / Premium+) in `hermes model`.",
                "xai_auth_missing",
            ),
            "qwen-oauth" => (
                "Qwen CLI credentials not found. Qwen OAuth was discontinued on 2026-04-15 and current Qwen CLI no longer creates ~/.qwen/oauth_creds.json. Pick an API-key provider in `hermes model` instead: Alibaba Cloud (Token Plan), Alibaba Cloud (Coding Plan) or Qwen Cloud.",
                "qwen_auth_missing",
            ),
            "minimax-oauth" => (
                "Not logged into MiniMax OAuth. Run `hermes model` and select MiniMax (OAuth).",
                "not_logged_in",
            ),
            "bedrock" => (
                "No AWS credentials found for Bedrock. Configure one of:\n  - AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY\n  - AWS_PROFILE (for SSO / named profiles)\n  - IAM instance role (EC2, ECS, Lambda)\nOr run 'aws configure' to set up credentials.",
                "no_aws_credentials",
            ),
            _ => return None,
        };
        Some(auth_err(msg, provider, Some(code)))
    }

    fn disabled_guard(&self, requested: &str) -> Result<(), ResolveError> {
        if let Some(block) = self.ctx.get(&format!("providers.{requested}"))
            && block.is_object()
            && !is_provider_enabled(block)
        {
            return Err(ResolveError {
                message: format!(
                    "provider '{requested}' is disabled in config (providers.{requested}.enabled: false)"
                ),
                code: None,
                provider: requested.into(),
                auth: false,
            });
        }
        Ok(())
    }

    fn local_alias_guard(&self, requested: &str, explicit_url: &str) -> Result<(), ResolveError> {
        let n = requested.trim().to_lowercase();
        if n.is_empty()
            || n == "custom"
            || LLAMACPP_ALIASES.contains(&n.as_str())
            || !self.resolves_to_custom(&n)
        {
            return Ok(());
        }
        if !explicit_url.trim().is_empty() || !self.secret("CUSTOM_BASE_URL").is_empty() {
            return Ok(());
        }
        if self.base_url_trustworthy_for_bare_custom(
            &clean(self.model_cfg.get("base_url")),
            &cfg_provider(&self.model_cfg),
        ) {
            return Ok(());
        }
        if self
            .named_custom(requested)
            .is_some_and(|e| !e.base_url.trim().is_empty())
        {
            return Ok(());
        }
        Err(auth_err(
            format!(
                "provider '{requested}' has no endpoint configured, so the request is not sent anywhere (it would otherwise fall back to OpenRouter). Set providers.{n}.base_url or model.base_url in config.yaml."
            ),
            requested,
            Some("missing_base_url"),
        ))
    }

    fn ladder(
        &self,
        requested: &str,
        key: &str,
        url_: &str,
        target: &str,
    ) -> Result<Runtime, ResolveError> {
        // 2. requested-name shortcuts
        if requested == "anthropic" && url::host_matches(url_, "azure.com") {
            let k = if key.trim().is_empty() {
                self.azure_anthropic_env_key(false)
            } else {
                key.trim().into()
            };
            if k.is_empty() {
                return Err(auth_err(NO_AZURE_KEY, "", None));
            }
            let mut r = rt(
                "anthropic",
                "anthropic_messages",
                url_.trim().trim_end_matches('/'),
                &k,
                "azure-explicit",
            );
            r.requested_provider = requested.into();
            return Ok(r);
        }
        if requested == "azure-foundry" || VERTEX_NAMES.contains(&requested) || requested == "moa" {
            return Err(auth_err(
                format!("provider '{requested}' is not supported by hermes-rs."),
                requested,
                Some("invalid_provider"),
            ));
        }
        // 3. named custom provider
        if let Some(r) = self.named_custom_runtime(requested, key, url_, target)? {
            return Ok(r);
        }
        // 4. local-endpoint bypass
        if url_.is_empty() && key.is_empty() {
            let cfg_base = clean(self.model_cfg.get("base_url"));
            let cp = cfg_provider(&self.model_cfg);
            if !cfg_base.is_empty()
                && (cp.is_empty() || cp == "auto")
                && !LOCAL_BYPASS_CLOUD_HOSTS
                    .iter()
                    .any(|h| url::host_matches(&cfg_base, h))
            {
                let mut r = self.openrouter_runtime(requested, key, url_)?;
                r.requested_provider = requested.into();
                return Ok(r);
            }
        }
        // 5. resolve_provider → explicit creds
        let provider = self.resolve_provider(requested, key, url_)?;
        let ek = key.trim();
        let eu = url_.trim().trim_end_matches('/');
        if !ek.is_empty() || !eu.is_empty() {
            if provider == "anthropic" {
                return self.explicit_anthropic(requested, ek, eu);
            }
            if let Some(p) = profiles::registry(&provider) {
                if p.auth_type == "api_key" {
                    return Ok(self.explicit_api_key_provider(p, requested, ek, eu, target));
                }
                // An explicit key is the credential (`_explicit_codex/_nous/_qwen`): no login read.
                let mode = match provider.as_str() {
                    "openai-codex" => Some("codex_responses"),
                    "nous" => Some(nous_api_mode(target)),
                    "qwen-oauth" => Some("chat_completions"),
                    _ => None,
                };
                match (mode, self.out_of_scope_rung(&provider)) {
                    (Some(mode), _) if !ek.is_empty() => {
                        let base = if eu.is_empty() { p.base_url } else { eu };
                        let mut r = rt(p.name, mode, base, ek, "explicit");
                        r.requested_provider = requested.into();
                        return Ok(r);
                    }
                    (_, Some(e)) => return Err(e),
                    _ => {}
                }
            }
        }
        // 7. OAuth / external rungs (out of scope) — "auto" falls through like upstream.
        let mut swallowed = None;
        if let Some(e) = self.out_of_scope_rung(&provider) {
            if requested != "auto" {
                return Err(e);
            }
            swallowed = Some(e);
        }
        if provider == "anthropic" {
            return self.anthropic_env_runtime(requested);
        }
        if let Some(p) = profiles::registry(&provider).filter(|p| p.auth_type == "api_key") {
            return self.api_key_provider_runtime(p, requested, target);
        }
        let mut r = self.openrouter_runtime(requested, key, url_)?;
        r.requested_provider = requested.into();
        if let Some(e) = swallowed
            && r.api_key.is_empty()
        {
            return Err(e);
        }
        Ok(r)
    }
}

/// `resolve_requested_provider`: explicit, then `model.provider`, then `HERMES_INFERENCE_PROVIDER`.
pub fn resolve_requested_provider(ctx: &Ctx, requested: &str) -> String {
    if !requested.trim().is_empty() {
        return requested.trim().to_lowercase();
    }
    let p = cfg_provider(&ctx.model_cfg());
    if !p.is_empty() {
        return p;
    }
    let e = ctx.secret("HERMES_INFERENCE_PROVIDER").to_lowercase();
    if e.is_empty() { "auto".into() } else { e }
}

/// `resolve_runtime_provider`.
pub fn resolve_runtime_provider(ctx: &Ctx, req: &Request) -> Result<Runtime, ResolveError> {
    let r = R {
        ctx,
        model_cfg: ctx.model_cfg(),
    };
    let requested = resolve_requested_provider(ctx, &req.requested);
    r.disabled_guard(&requested)?;
    // expand_direct_api_alias: `provider: openai` → custom at the user's OpenAI endpoint.
    let (requested, explicit_url) = if requested == "openai" && r.named_custom("openai").is_none() {
        let base = [
            req.explicit_base_url.trim().to_string(),
            ctx.secret("OPENAI_BASE_URL")
                .trim_end_matches('/')
                .to_string(),
            OPENAI_DIRECT_BASE_URL.to_string(),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        ("custom".to_string(), base)
    } else {
        (requested, req.explicit_base_url.clone())
    };
    r.local_alias_guard(&requested, &explicit_url)?;
    let mut runtime = r.ladder(
        &requested,
        &req.explicit_api_key,
        &explicit_url,
        &req.target_model,
    )?;
    if requested == "custom" && runtime.provider == "custom" && runtime.api_key.is_empty() {
        return Err(auth_err(
            format!(
                "provider '{requested}' resolved without credentials (no endpoint or API key configured). If this is a named custom provider, use its real name (see providers: in config.yaml)."
            ),
            &requested,
            Some("missing_api_key"),
        ));
    }
    if runtime.model.is_empty() {
        runtime.model = r.effective_model(&req.target_model);
    }
    Ok(runtime)
}

/// One normalized fallback entry (`fallback_config._iter_fallback_entries`).
pub type FallbackEntry = Map<String, Value>;

/// `fallback_entry_runtime_kwargs`.
pub fn fallback_entry_request(ctx: &Ctx, entry: &FallbackEntry) -> Request {
    let api_key = {
        let inline = clean(entry.get("api_key"));
        if inline.is_empty() {
            let var = [clean(entry.get("key_env")), clean(entry.get("api_key_env"))]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            ctx.secret(&var)
        } else {
            inline
        }
    };
    Request {
        requested: clean(entry.get("provider")),
        target_model: clean(entry.get("model")),
        explicit_base_url: clean(entry.get("base_url")),
        explicit_api_key: api_key,
    }
}

/// `resolve_runtime_with_fallback`: only an auth failure of the primary walks the chain; when
/// every entry fails the primary error is returned. The runtime's `provider` is the entry's
/// configured identity (named custom entries).
pub fn resolve_runtime_with_fallback(
    ctx: &Ctx,
    req: &Request,
) -> Result<(Runtime, Option<FallbackEntry>), ResolveError> {
    let primary = match resolve_runtime_provider(ctx, req) {
        Ok(r) => return Ok((r, None)),
        Err(e) if e.auth => e,
        Err(e) => return Err(e),
    };
    for entry in crate::fallback::fallback_chain(ctx.config).0 {
        let fr = fallback_entry_request(ctx, &entry);
        if fr.requested.is_empty() || fr.target_model.is_empty() {
            continue;
        }
        match resolve_runtime_provider(ctx, &fr) {
            Ok(mut r) => {
                r.provider = r.effective_provider().to_string();
                let phrase = if primary.code == Some("model_rate_limited") {
                    "rate-limited (429)"
                } else {
                    "auth failed"
                };
                tracing::warn!(
                    "Primary provider {phrase} ({primary}). Falling back to {}/{}",
                    fr.requested,
                    fr.target_model
                );
                return Ok((r, Some(entry)));
            }
            Err(e) if e.auth => {
                tracing::debug!(
                    "Fallback entry {}/{} failed: {e}",
                    fr.requested,
                    fr.target_model
                )
            }
            Err(e) => tracing::warn!(
                "Fallback entry {}/{} is misconfigured and was skipped: {e}",
                fr.requested,
                fr.target_model
            ),
        }
    }
    Err(primary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn key_cmd_mint_matches_upstream_contract() {
        let t = Duration::from_secs(5);
        assert_eq!(
            key_cmd_mint("echo tok", "p", t).unwrap(),
            ("tok".into(), None)
        );
        let (tok, ttl) =
            key_cmd_mint(r#"echo '{"access_token":"a","expires_in":120}'"#, "p", t).unwrap();
        assert_eq!((tok.as_str(), ttl), ("a", Some(120.0)));
        let (_, ttl) = key_cmd_mint(
            r#"echo '{"access_token":"a","expiry":"2999-01-01T00:00:00Z"}'"#,
            "p",
            t,
        )
        .unwrap();
        assert!(ttl.unwrap() > 1e9);
        for bad in [
            "true",
            "printf 'a\\nb'",
            r#"echo '{"expires_in":5}'"#,
            "exit 3",
        ] {
            assert!(key_cmd_mint(bad, "p", t).is_err(), "{bad}");
        }
        let e = key_cmd_mint("sleep 5", "p", Duration::from_millis(200)).unwrap_err();
        assert!(e.message.contains("timed out"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn key_cmd_token_without_ttl_is_cached_per_home() {
        let f = std::env::temp_dir().join(format!("hermes-keycmd-{}", std::process::id()));
        let _ = std::fs::remove_file(&f);
        let cmd = format!("echo x >> {0}; wc -l < {0} | tr -d ' '", f.display());
        assert_eq!(key_cmd_token(&cmd, "p", "/h1").unwrap(), "1");
        assert_eq!(key_cmd_token(&cmd, "p", "/h1").unwrap(), "1");
        assert_eq!(key_cmd_token(&cmd, "p", "/h2").unwrap(), "2");
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn placeholder_secrets_are_unusable() {
        for v in [
            "",
            "abc",
            "*",
            "changeme",
            "your_openai_key_here",
            "sk-xxxx",
            "xxxxxx",
            "x-x-x-x",
            "hf_xxx",
        ] {
            assert!(!has_usable_secret(v), "{v}");
        }
        for v in ["sk-abcd", "abcd", "ghp_real"] {
            assert!(has_usable_secret(v), "{v}");
        }
    }

    #[test]
    fn api_mode_detection_by_host() {
        assert_eq!(
            detect_api_mode_for_url("https://api.anthropic.com"),
            Some("anthropic_messages")
        );
        assert_eq!(
            detect_api_mode_for_url("https://api.anthropic.com.attacker.test/v1"),
            None
        );
        assert_eq!(
            detect_api_mode_for_url("https://proxy.test/api.anthropic.com/v1"),
            None
        );
        assert_eq!(
            detect_api_mode_for_url("https://gw.example/anthropic/v1"),
            Some("anthropic_messages")
        );
        assert_eq!(
            detect_api_mode_for_url("https://api.kimi.com/coding"),
            Some("anthropic_messages")
        );
        assert_eq!(
            detect_api_mode_for_url("https://us.api.openai.com/v1"),
            Some("codex_responses")
        );
        assert_eq!(
            detect_api_mode_for_url("https://api.actual.inc/v1"),
            Some("chat_completions")
        );
        assert_eq!(detect_api_mode_for_url("http://localhost:11434/v1"), None);
    }

    #[test]
    fn opencode_urls_follow_the_mode() {
        assert_eq!(
            normalize_opencode_base_url(
                "opencode-go",
                "anthropic_messages",
                "https://opencode.ai/zen/go/v1"
            ),
            "https://opencode.ai/zen/go"
        );
        assert_eq!(
            normalize_opencode_base_url(
                "opencode-zen",
                "chat_completions",
                "https://opencode.ai/zen/go"
            ),
            "https://opencode.ai/zen/v1"
        );
        assert_eq!(
            opencode_model_api_mode("opencode-go", "opencode-go/claude-x"),
            "anthropic_messages"
        );
        assert_eq!(
            opencode_model_api_mode("opencode-zen", "gpt-5"),
            "codex_responses"
        );
        assert_eq!(
            opencode_model_api_mode("opencode-zen", "glm-5"),
            "chat_completions"
        );
    }
}
