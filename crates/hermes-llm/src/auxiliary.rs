//! Auxiliary client (`agent/auxiliary_client.py`): side-task LLM calls (compression, titles,
//! approval guard, background/memory/skills review, session-search and web-extract summaries, MCP
//! sampling, …) routed by `auxiliary.<task>.*`.
//!
//! Routing: explicit args > `auxiliary.<task>` > `auto`. `auto` = main provider + main model, then
//! `auxiliary.<task>.fallback_chain`, then top-level `fallback_providers`, then (only when no main
//! provider is selected) the discovery chain openrouter → local/custom → api-key providers.
//! Failures: transient → same-provider retries (`auxiliary.transient_retries`, backoff
//! `min(2^(k-1), 8)` s); a fallback-worthy verdict → the chains above; a 402 hides the provider for
//! 600 s in-process.
//!
//! ponytail: no parameter-strip rungs (temperature/max_tokens/structured-output retries), no
//! credential-pool rotation, no Nous/Codex discovery lanes (OAuth out), no `pre/post_auxiliary_call`
//! hooks here (the agent fires them around [`call`]). Tasks whose consumers are out (kanban, tts,
//! vision, curator, moa, monitor, voice_chat) keep only their config keys.

use crate::Message;
use crate::error::{ApiError, ClassifiedError, ClassifyCtx, FailoverReason, classify};
use crate::fallback::{FailureScope, Route, same_backend};
use crate::resolve::{self, Ctx, Request, Runtime};
use crate::transport::{ChatRequest, LlmError, StreamEvent};
use futures::StreamExt;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// `_DEFAULT_AUX_TIMEOUT`.
pub const DEFAULT_AUX_TIMEOUT: f64 = 30.0;
/// `_COMPRESSION_TIMEOUT_FLOOR_SECONDS`.
pub const COMPRESSION_TIMEOUT_FLOOR: f64 = 300.0;
/// `_DEFAULT_TRANSIENT_RETRIES`.
pub const DEFAULT_TRANSIENT_RETRIES: u32 = 2;
/// `_AUX_UNHEALTHY_TTL_SECONDS`.
pub const UNHEALTHY_TTL: Duration = Duration::from_secs(600);
/// `_OPENROUTER_MODEL` (a `:free` SKU: the silent discovery lane never spends).
pub const OPENROUTER_AUX_MODEL: &str = "nvidia/nemotron-3-ultra-550b-a55b:free";

fn clean(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn opt(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

/// `auxiliary.<task>` block (`{}` when absent).
pub fn task_config<'a>(ctx: &'a Ctx, task: &str) -> Option<&'a Map<String, Value>> {
    ctx.config.get("auxiliary")?.get(task)?.as_object()
}

/// `_resolve_task_provider_model` output.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskRoute {
    pub provider: String,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_mode: Option<String>,
}

/// Explicit per-call routing overrides.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_mode: Option<String>,
}

/// `expand_direct_api_alias`: `openai` (without a `providers.openai` entry) → custom endpoint.
fn expand_direct_api_alias(
    ctx: &Ctx,
    provider: String,
    base: Option<String>,
) -> (String, Option<String>) {
    if provider.trim().eq_ignore_ascii_case("openai") && !has_named_entry(ctx, "openai") {
        let base = base
            .filter(|b| !b.trim().is_empty())
            .or_else(|| {
                opt((ctx.env)("OPENAI_BASE_URL")
                    .unwrap_or_default()
                    .trim()
                    .trim_end_matches('/')
                    .into())
            })
            .unwrap_or_else(|| "https://api.openai.com/v1".into());
        return ("custom".into(), Some(base));
    }
    (provider, base)
}

fn has_named_entry(ctx: &Ctx, name: &str) -> bool {
    ctx.config
        .get(&format!("providers.{name}"))
        .and_then(Value::as_object)
        .is_some_and(|e| {
            ["api", "url", "base_url"]
                .iter()
                .any(|k| !clean(e.get(*k)).is_empty())
        })
}

const LOCAL_SERVER_ALIASES: &[&str] = &[
    "ollama",
    "vllm",
    "llamacpp",
    "llama.cpp",
    "llama-cpp",
    "local",
    "lmstudio",
];

/// `_preserve_provider_with_base_url`: a first-class or user-defined provider keeps its identity.
fn preserve_provider_with_base_url(ctx: &Ctx, provider: &str) -> bool {
    let n = provider.trim().to_lowercase();
    if n.is_empty() || n == "auto" || n == "custom" {
        return false;
    }
    LOCAL_SERVER_ALIASES.contains(&n.as_str())
        || crate::profiles::registry(&n).is_some()
        || n == "openrouter"
        || has_named_entry(ctx, &n)
}

/// `_resolve_task_provider_model`.
pub fn resolve_task_route(ctx: &Ctx, task: &str, o: &Overrides) -> TaskRoute {
    let (mut cfg_provider, mut cfg_model, mut cfg_base, mut cfg_key, mut api_mode) =
        (None, None, None, None, None);
    if let Some(tc) = task_config(ctx, task) {
        cfg_provider = opt(clean(tc.get("provider")));
        cfg_model = opt(clean(tc.get("model")));
        cfg_base = opt(clean(tc.get("base_url")));
        cfg_key = opt(clean(tc.get("api_key")));
        if cfg_key.is_none() {
            let var = [clean(tc.get("key_env")), clean(tc.get("api_key_env"))]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            if !var.is_empty() {
                cfg_key = opt((ctx.env)(&var).unwrap_or_default().trim().into());
            }
        }
        api_mode = opt(resolve::canonical_api_mode(&clean(tc.get("api_mode"))).to_lowercase());
    }
    if let Some(m) = o.api_mode.as_ref().filter(|m| !m.is_empty()) {
        api_mode = Some(resolve::canonical_api_mode(m).to_lowercase());
    }
    let unset_auto = |m: Option<String>| m.filter(|m| !m.eq_ignore_ascii_case("auto"));
    let model =
        unset_auto(o.model.clone().filter(|m| !m.is_empty())).or_else(|| unset_auto(cfg_model));
    let (mut provider, mut base_url, mut api_key) = (
        o.provider.clone().filter(|p| !p.is_empty()),
        o.base_url.clone().filter(|b| !b.is_empty()),
        o.api_key.clone().filter(|k| !k.is_empty()),
    );
    if let Some(p) = provider.take() {
        let (p, b) = expand_direct_api_alias(ctx, p, base_url.take());
        provider = Some(p);
        base_url = b;
    }
    if let Some(p) = cfg_provider.take() {
        let (p, b) = expand_direct_api_alias(ctx, p, cfg_base.take());
        cfg_provider = Some(p);
        cfg_base = b;
    }
    if let Some(p) = &provider
        && p != "auto"
        && base_url.is_none()
        && cfg_base.is_some()
        && (cfg_provider.is_none() || cfg_provider.as_ref() == Some(p))
    {
        base_url = cfg_base.clone();
        if api_key.is_none() {
            api_key = cfg_key.clone();
        }
    }
    let route = |provider: String, base_url, api_key| TaskRoute {
        provider,
        model: model.clone(),
        base_url,
        api_key,
        api_mode: api_mode.clone(),
    };
    if base_url.is_some() {
        let kept = match &provider {
            Some(p) if preserve_provider_with_base_url(ctx, p) => p.clone(),
            _ => "custom".into(),
        };
        return route(kept, base_url, api_key);
    }
    if let Some(p) = provider {
        return route(p, base_url, api_key);
    }
    if cfg_base.is_some() && cfg_key.is_some() {
        let kept = match &cfg_provider {
            Some(p) if LOCAL_SERVER_ALIASES.contains(&p.trim().to_lowercase().as_str()) => {
                p.clone()
            }
            _ => "custom".into(),
        };
        return route(kept, cfg_base, cfg_key);
    }
    match cfg_provider {
        Some(p) if p != "auto" => route(p, cfg_base, cfg_key),
        _ => route("auto".into(), None, None),
    }
}

/// `_effective_aux_timeout`: explicit, else `auxiliary.<task>.timeout` (30 s), compression ≥ 300 s.
pub fn effective_timeout(ctx: &Ctx, task: &str, explicit: Option<f64>) -> f64 {
    if let Some(t) = explicit {
        return t;
    }
    let t = task_config(ctx, task)
        .and_then(|c| c.get("timeout"))
        .and_then(|v| match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        })
        .unwrap_or(DEFAULT_AUX_TIMEOUT);
    if task == "compression" {
        t.max(COMPRESSION_TIMEOUT_FLOOR)
    } else {
        t
    }
}

/// `_get_task_extra_body`: `extra_body` with `reasoning_effort` folded into `reasoning`.
pub fn task_extra_body(ctx: &Ctx, task: &str) -> Map<String, Value> {
    let Some(tc) = task_config(ctx, task) else {
        return Map::new();
    };
    let mut out = tc
        .get("extra_body")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if out.contains_key("reasoning") {
        return out;
    }
    let Some(effort) = tc
        .get("reasoning_effort")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    else {
        return out;
    };
    if task == "moa_reference" || task == "moa_aggregator" {
        tracing::warn!(
            "auxiliary.{task}.reasoning_effort is not supported — MoA reasoning depth is per-slot: set reasoning_effort on the preset's reference_models entries / aggregator instead (moa.presets.<name>...). Ignoring."
        );
        return out;
    }
    match crate::effort::parse_reasoning_effort(effort) {
        Some(r) => {
            out.insert("reasoning".into(), r);
        }
        None => tracing::warn!(
            "auxiliary.{task}.reasoning_effort {} is not a valid level (none, minimal, low, medium, high, xhigh, max, ultra) — ignoring",
            hermes_core::yaml11::py_repr(effort)
        ),
    }
    out
}

/// `_transient_retry_count`: `auxiliary.transient_retries` clamped to 0..=6 (default 2).
pub fn transient_retries(ctx: &Ctx) -> u32 {
    match ctx.config.get("auxiliary.transient_retries") {
        Some(Value::Number(n)) => n
            .as_f64()
            .map_or(DEFAULT_TRANSIENT_RETRIES, |v| v.clamp(0.0, 6.0) as u32),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map_or(DEFAULT_TRANSIENT_RETRIES, |v| v.clamp(0, 6) as u32),
        _ => DEFAULT_TRANSIENT_RETRIES,
    }
}

/// `_get_task_max_concurrency` (vision excluded).
pub fn task_max_concurrency(ctx: &Ctx, task: &str) -> Option<usize> {
    if task == "vision" {
        return None;
    }
    task_config(ctx, task)?
        .get("max_concurrency")?
        .as_i64()
        .filter(|v| *v > 0)
        .map(|v| v as usize)
}

/// Transient retry backoff (`min(1·2^(k-1), 8)` s).
pub fn transient_backoff(attempt: u32) -> Duration {
    Duration::from_secs_f64((2f64.powi(attempt.saturating_sub(1) as i32)).min(8.0))
}

// ── failure policy (`agent/auxiliary_error_policy.py`) ─────────────────────────────────────

pub const AUTH_ERROR: &str = "auth error";
pub const PAYMENT_ERROR: &str = "payment error";
pub const MODEL_INCOMPATIBLE: &str = "model incompatible with route";

/// `same_provider_retry`.
pub fn same_provider_retry(v: &ClassifiedError) -> bool {
    v.reason.is_transient() && v.retryable
}

fn ctx_flag(v: &ClassifiedError, k: &str) -> bool {
    v.error_context
        .get(k)
        .is_some_and(hermes_core::config::truthy)
}

/// `fallback_label`: why another provider should take the request, `None` = re-raise.
pub fn fallback_label(
    v: &ClassifiedError,
    rejects_parameter: bool,
    rung_spent: bool,
) -> Option<String> {
    use FailoverReason::*;
    let structured =
        ctx_flag(v, "statusless_structured").then(|| "structured provider error".to_string());
    if ctx_flag(v, "hook_declines_fallback") {
        return None;
    }
    if v.reason == Billing || ctx_flag(v, "quota_exhausted") {
        return Some(PAYMENT_ERROR.into());
    }
    if v.reason == Timeout {
        let transport = v.error_context.get("transport").and_then(Value::as_str);
        return Some(
            if transport == Some("connection") {
                "connection error"
            } else {
                "request timed out"
            }
            .into(),
        );
    }
    let label = match v.reason {
        Auth | AuthPermanent => Some(AUTH_ERROR),
        RateLimit | UpstreamRateLimit => Some("rate limit"),
        ModelNotFound => Some("model not found"),
        ModelEntitlement => Some(MODEL_INCOMPATIBLE),
        IncompleteResponse => Some("invalid provider response"),
        Overloaded => Some("provider overloaded"),
        ServerError => Some("server error"),
        LongContextTier => Some("long context tier"),
        _ => None,
    };
    if let Some(l) = label {
        return Some(l.into());
    }
    if v.reason == ContentPolicyBlocked || !(v.retryable || v.should_fallback) {
        return None;
    }
    let request_shape = matches!(
        v.reason,
        FormatError
            | RoleAlternation
            | MultimodalToolContentUnsupported
            | ReasoningMandatory
            | LlamaCppGrammarPattern
            | ImageTooLarge
            | ImageCorrupt
            | InvalidEncryptedContent
            | ThinkingSignature
            | ContextOverflow
            | PayloadTooLarge
            | OauthLongContextBetaForbidden
    );
    let route_rejects = ctx_flag(v, "route_rejects_model");
    if rejects_parameter || (request_shape && !route_rejects) {
        if rung_spent {
            return Some(MODEL_INCOMPATIBLE.into());
        }
        return if rejects_parameter { None } else { structured };
    }
    if route_rejects {
        return Some(MODEL_INCOMPATIBLE.into());
    }
    if v.should_fallback {
        Some(v.reason.as_str().replace('_', " "))
    } else {
        structured
    }
}

// ── unhealthy cache and per-task concurrency ───────────────────────────────────────────────

static UNHEALTHY: LazyLock<Mutex<HashMap<(String, String), Instant>>> =
    LazyLock::new(Default::default);

fn chain_label(provider: &str) -> String {
    let p = provider.trim().to_lowercase();
    match p.as_str() {
        "custom" | "local/custom" => "local/custom".into(),
        "codex" => "openai-codex".into(),
        _ => p,
    }
}

/// `_mark_provider_unhealthy` (payment errors; 600 s).
pub fn mark_unhealthy(provider: &str, base_url: &str) {
    let key = (
        chain_label(provider),
        base_url.trim_end_matches('/').to_lowercase(),
    );
    tracing::warn!(
        "Auxiliary: marking {} unhealthy for {}s (payment / credit error). Subsequent auxiliary calls will skip it until it expires.",
        key.0,
        UNHEALTHY_TTL.as_secs()
    );
    if let Ok(mut m) = UNHEALTHY.lock() {
        m.insert(key, Instant::now() + UNHEALTHY_TTL);
    }
}

/// `_is_provider_unhealthy`.
pub fn is_unhealthy(provider: &str, base_url: &str) -> bool {
    let label = chain_label(provider);
    let url = base_url.trim_end_matches('/').to_lowercase();
    UNHEALTHY.lock().is_ok_and(|mut m| {
        m.retain(|_, until| *until > Instant::now());
        m.contains_key(&(label.clone(), url)) || m.contains_key(&(label, String::new()))
    })
}

/// Per-task `(limit, semaphore)`.
type TaskSemaphores = HashMap<String, (usize, Arc<tokio::sync::Semaphore>)>;

static SEMAPHORES: LazyLock<Mutex<TaskSemaphores>> = LazyLock::new(Default::default);

fn task_semaphore(task: &str, limit: usize) -> Arc<tokio::sync::Semaphore> {
    let mut m = SEMAPHORES.lock().unwrap_or_else(|e| e.into_inner());
    let e = m
        .entry(task.to_string())
        .or_insert_with(|| (limit, Arc::new(tokio::sync::Semaphore::new(limit))));
    if e.0 != limit {
        *e = (limit, Arc::new(tokio::sync::Semaphore::new(limit)));
    }
    e.1.clone()
}

// ── candidates ─────────────────────────────────────────────────────────────────────────────

/// One routable auxiliary destination.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// Log label (`main`, `fallback_chain[0](x)`, `openrouter`, …).
    pub label: String,
    pub runtime: Runtime,
}

impl Candidate {
    fn route(&self) -> Route {
        Route::new(
            self.runtime.effective_provider(),
            &self.runtime.model,
            &self.runtime.base_url,
        )
    }
}

fn main_model(ctx: &Ctx, main: Option<&Runtime>) -> String {
    main.map(|m| m.model.clone())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| {
            let v = ctx.config.get("model");
            match v {
                Some(Value::String(s)) => s.trim().into(),
                Some(Value::Object(o)) => [clean(o.get("default")), clean(o.get("model"))]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .unwrap_or_default(),
                _ => String::new(),
            }
        })
}

/// Resolve a provider/model pin into a runtime (`resolve_provider_client`).
fn resolve_pin(
    ctx: &Ctx,
    main: Option<&Runtime>,
    provider: &str,
    model: Option<&str>,
    base_url: Option<&str>,
    api_key: Option<&str>,
    api_mode: Option<&str>,
) -> Result<Runtime, resolve::ResolveError> {
    let main_provider = main
        .map(|m| m.effective_provider().to_lowercase())
        .unwrap_or_default();
    let model = model
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let p = provider.to_lowercase();
            if p == main_provider {
                main_model(ctx, main)
            } else {
                crate::profiles::get(&p)
                    .or_else(|| crate::profiles::registry(&p))
                    .map(|p| p.default_aux_model.to_string())
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| main_model(ctx, main))
            }
        });
    let mut rt = resolve::resolve_runtime_provider(
        ctx,
        &Request {
            requested: provider.into(),
            explicit_api_key: api_key.unwrap_or("").into(),
            explicit_base_url: base_url.unwrap_or("").into(),
            target_model: model.clone(),
        },
    )?;
    rt.model = model;
    if let Some(m) = api_mode.filter(|m| !m.is_empty()) {
        rt.api_mode = m.into();
    }
    // Destination custom entry's `extra_body` is layered under the task body by the caller.
    Ok(rt)
}

fn entry_candidates(
    ctx: &Ctx,
    main: Option<&Runtime>,
    entries: &[Map<String, Value>],
    label: &str,
    require_model: bool,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        let provider = clean(e.get("provider"));
        let model = clean(e.get("model"));
        if provider.is_empty()
            || provider.eq_ignore_ascii_case("auto")
            || (require_model && model.is_empty())
        {
            continue;
        }
        let key = {
            let inline = clean(e.get("api_key"));
            if inline.is_empty() {
                let var = [clean(e.get("key_env")), clean(e.get("api_key_env"))]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .unwrap_or_default();
                (ctx.env)(&var).unwrap_or_default().trim().to_string()
            } else {
                inline
            }
        };
        let base = clean(e.get("base_url"));
        let mode = resolve::parse_api_mode(e.get("api_mode").or_else(|| e.get("transport")));
        match resolve_pin(
            ctx,
            main,
            &provider,
            opt(model).as_deref(),
            opt(base).as_deref(),
            opt(key).as_deref(),
            mode.as_deref(),
        ) {
            Ok(runtime) => out.push(Candidate {
                label: format!("{label}[{i}]({provider})"),
                runtime,
            }),
            Err(err) => tracing::debug!("Auxiliary {label}[{i}]({provider}) unavailable: {err}"),
        }
    }
    out
}

fn task_chain(ctx: &Ctx, task: &str) -> Vec<Map<String, Value>> {
    task_config(ctx, task)
        .and_then(|c| c.get("fallback_chain"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|e| e.as_object().cloned()).collect())
        .unwrap_or_default()
}

/// Discovery chain (`_get_provider_chain`): openrouter → local/custom → api-key providers.
fn discovery_candidates(ctx: &Ctx, main: Option<&Runtime>) -> Vec<Candidate> {
    let mut out = Vec::new();
    let secret = |k: &str| (ctx.env)(k).unwrap_or_default().trim().to_string();
    let free_only = ctx
        .config
        .get("auxiliary.free_only")
        .is_some_and(hermes_core::config::truthy);
    let or_model = opt(clean(ctx.config.get("auxiliary.openrouter_model")))
        .unwrap_or_else(|| OPENROUTER_AUX_MODEL.into());
    let is_free = or_model.ends_with(":free") || or_model.starts_with("stealth/");
    if resolve::has_usable_secret(&secret("OPENROUTER_API_KEY"))
        && (is_free || !free_only)
        && let Ok(rt) = resolve_pin(ctx, main, "openrouter", Some(&or_model), None, None, None)
    {
        out.push(Candidate {
            label: "openrouter".into(),
            runtime: rt,
        });
    }
    if let Ok(mut rt) = resolve::resolve_runtime_provider(
        ctx,
        &Request {
            requested: "custom".into(),
            ..Default::default()
        },
    ) && !crate::url::host_matches(&rt.base_url, "openrouter.ai")
        && !rt.api_key.is_empty()
    {
        let m = main_model(ctx, main);
        rt.model = if m.is_empty() {
            "gpt-4o-mini".into()
        } else {
            m
        };
        out.push(Candidate {
            label: "local/custom".into(),
            runtime: rt,
        });
    }
    let explicit_anthropic = ctx
        .config
        .get("model.provider")
        .and_then(Value::as_str)
        .is_some_and(|p| crate::profiles::normalize(p) == "anthropic");
    for p in crate::profiles::PROVIDERS {
        if !p.registry || p.auth_type != "api_key" || (p.name == "anthropic" && !explicit_anthropic)
        {
            continue;
        }
        if !p
            .key_env
            .iter()
            .any(|k| resolve::has_usable_secret(&secret(k)))
        {
            continue;
        }
        let model = opt(p.default_aux_model.into());
        if let Ok(rt) = resolve_pin(ctx, main, p.name, model.as_deref(), None, None, None) {
            out.push(Candidate {
                label: "api-key".into(),
                runtime: rt,
            });
            break;
        }
    }
    out
}

/// The ordered candidates for a task: the primary route first, then the recovery lanes
/// (`_resolve_auto_route` / `_ladder_provider_fallback`). `main` = the main agent's runtime.
pub fn candidates(ctx: &Ctx, task: &str, o: &Overrides, main: Option<&Runtime>) -> Vec<Candidate> {
    let route = resolve_task_route(ctx, task, o);
    let mut out = Vec::new();
    let auto = route.provider == "auto";
    if auto {
        if let Some(m) = main.filter(|m| !m.provider.is_empty()) {
            let mut rt = m.clone();
            if let Some(model) = &route.model {
                rt.model = model.clone();
            }
            if let Some(mode) = &route.api_mode {
                rt.api_mode = mode.clone();
            }
            out.push(Candidate {
                label: "main".into(),
                runtime: rt,
            });
        }
    } else {
        match resolve_pin(
            ctx,
            main,
            &route.provider,
            route.model.as_deref(),
            route.base_url.as_deref(),
            route.api_key.as_deref(),
            route.api_mode.as_deref(),
        ) {
            Ok(rt) => out.push(Candidate {
                label: route.provider.clone(),
                runtime: rt,
            }),
            Err(e) => tracing::warn!(
                "Auxiliary {task}: provider {} unavailable: {e}",
                route.provider
            ),
        }
    }
    out.extend(entry_candidates(
        ctx,
        main,
        &task_chain(ctx, task),
        "fallback_chain",
        false,
    ));
    if auto {
        let (chain, _) = crate::fallback::fallback_chain(ctx.config);
        out.extend(entry_candidates(
            ctx,
            main,
            &chain,
            "fallback_providers",
            true,
        ));
        // The selected main provider, even when its runtime failed to resolve.
        let main_provider = main
            .map(|m| m.provider.to_lowercase())
            .unwrap_or_else(|| resolve::resolve_requested_provider(ctx, ""));
        if main_provider.is_empty() || main_provider == "auto" {
            out.extend(discovery_candidates(ctx, main));
        } else if out.len() <= 1 {
            tracing::warn!(
                "Auxiliary {task}: main provider {main_provider} is unavailable and no fallback_chain / fallback_providers is configured — refusing to guess another logged-in provider. Re-authenticate (`hermes model`) or declare a fallback."
            );
        }
    } else if let Some(m) = main.filter(|m| !m.provider.is_empty()) {
        // Explicit pin: the main agent's model is the last net (`_try_main_agent_model_fallback`).
        out.push(Candidate {
            label: "main".into(),
            runtime: m.clone(),
        });
    }
    out
}

// ── the call ───────────────────────────────────────────────────────────────────────────────

/// One auxiliary request.
#[derive(Debug, Clone, Default)]
pub struct AuxRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<Value>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    /// Explicit timeout (wins over config).
    pub timeout: Option<f64>,
    /// Caller `extra_body` (wins over the task's).
    pub extra_body: Map<String, Value>,
    pub reasoning: Option<Value>,
    pub headers: Vec<(String, String)>,
}

/// A completed auxiliary call.
#[derive(Debug, Clone)]
pub struct AuxResponse {
    pub message: Message,
    pub finish_reason: Option<String>,
    pub usage: Option<Value>,
    /// Effective provider/model that answered.
    pub provider: String,
    pub model: String,
}

fn build_request(ctx: &Ctx, task: &str, c: &Candidate, r: &AuxRequest) -> ChatRequest {
    let mut extra = c.runtime.extra_body.clone();
    extra.extend(task_extra_body(ctx, task));
    extra.extend(r.extra_body.clone());
    let mut req = ChatRequest {
        model: c.runtime.model.clone(),
        messages: r.messages.clone(),
        tools: r.tools.clone(),
        max_tokens: r.max_tokens,
        temperature: r.temperature,
        reasoning: r.reasoning.clone(),
        headers: r.headers.clone(),
        timeout: Some(effective_timeout(ctx, task, r.timeout)),
        ..Default::default()
    };
    c.runtime.apply(&mut req);
    req.extra_body = extra;
    req
}

async fn send_once(
    transport: crate::Transport,
    req: &ChatRequest,
) -> Result<(Message, Option<String>, Option<Value>), LlmError> {
    let total = Duration::from_secs_f64(req.timeout.unwrap_or(DEFAULT_AUX_TIMEOUT).max(0.001));
    let run = async {
        let mut s = transport.stream(req).await?;
        let mut usage = None;
        while let Some(ev) = s.next().await {
            match ev? {
                StreamEvent::Usage(u) => usage = Some(u),
                StreamEvent::Done {
                    message,
                    finish_reason,
                } => return Ok((*message, finish_reason, usage)),
                _ => {}
            }
        }
        Err(LlmError::EmptyStream(
            "auxiliary stream ended without a final message".into(),
        ))
    };
    tokio::time::timeout(total, run).await.unwrap_or_else(|_| {
        Err(LlmError::Transport(format!(
            "request timed out after {}s",
            total.as_secs_f64()
        )))
    })
}

fn classify_for(c: &Candidate, e: &LlmError) -> ClassifiedError {
    classify(
        &ApiError::from_llm(e),
        &ClassifyCtx {
            provider: &c.runtime.provider,
            model: &c.runtime.model,
            base_url: &c.runtime.base_url,
            ..Default::default()
        },
    )
}

/// `call_llm`: run `r` for `task` with routing, transient retries and the fallback lanes.
/// Errors carry the last failure (`raise first_err.error`).
pub async fn call(
    ctx: &Ctx<'_>,
    task: &str,
    o: &Overrides,
    main: Option<&Runtime>,
    r: &AuxRequest,
) -> Result<AuxResponse, LlmError> {
    let _permit = match task_max_concurrency(ctx, task) {
        Some(limit) => Some(
            task_semaphore(task, limit)
                .acquire_owned()
                .await
                .map_err(|e| LlmError::Request(e.to_string()))?,
        ),
        None => None,
    };
    let cands = candidates(ctx, task, o, main);
    let Some(first) = cands.first() else {
        return Err(LlmError::Request(format!(
            "No auxiliary LLM provider is configured for {task}. Set OPENROUTER_API_KEY or configure a local model in config.yaml."
        )));
    };
    let retries = transient_retries(ctx);
    let mut failed: Option<(Candidate, ClassifiedError, LlmError)> = None;
    for (i, c) in cands.iter().enumerate() {
        if i > 0 {
            let Some((fc, verdict, _)) = &failed else {
                break;
            };
            let Some(label) = fallback_label(verdict, false, false) else {
                break;
            };
            // An auth error from an explicit pin only walks its own task chain.
            let explicit = first.label != "main";
            if label == AUTH_ERROR && explicit && !c.label.starts_with("fallback_chain") {
                break;
            }
            let scope = match label.as_str() {
                AUTH_ERROR | PAYMENT_ERROR => FailureScope::Credential,
                _ => FailureScope::Model,
            };
            if same_backend(&c.route(), &fc.route(), scope) {
                continue;
            }
            tracing::info!(
                "Auxiliary {task}: {label} on {} , trying fallback {}",
                fc.label,
                c.label
            );
        }
        if is_unhealthy(&c.runtime.provider, &c.runtime.base_url) {
            tracing::info!("Auxiliary {task}: skipping {} (unhealthy)", c.label);
            continue;
        }
        let transport = match c.runtime.transport() {
            Ok(t) => t,
            Err(e) => {
                tracing::debug!("Auxiliary {task}: {e}");
                continue;
            }
        };
        let req = build_request(ctx, task, c, r);
        let mut attempt = 0;
        loop {
            match send_once(transport, &req).await {
                Ok((message, finish_reason, usage)) => {
                    return Ok(AuxResponse {
                        message,
                        finish_reason,
                        usage,
                        provider: c.runtime.effective_provider().into(),
                        model: c.runtime.model.clone(),
                    });
                }
                Err(e) => {
                    let verdict = classify_for(c, &e);
                    if attempt < retries && same_provider_retry(&verdict) {
                        attempt += 1;
                        let wait = transient_backoff(attempt);
                        tracing::info!(
                            "Auxiliary {task}: transient transport error (attempt {attempt}/{retries}); retrying same provider after {:.1}s before fallback: {e}",
                            wait.as_secs_f64()
                        );
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    if fallback_label(&verdict, false, false).as_deref() == Some(PAYMENT_ERROR) {
                        mark_unhealthy(&c.runtime.provider, &c.runtime.base_url);
                    }
                    failed = Some((c.clone(), verdict, e));
                    break;
                }
            }
        }
    }
    Err(failed
        .map(|f| f.2)
        .unwrap_or_else(|| LlmError::Request(format!("Auxiliary {task}: no provider available"))))
}

/// `_REASONING_BLOCK_PATTERNS`: closed `<think>…</think>`-style pairs.
static REASONING_BLOCKS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
    crate::think::THINK_TAG_NAMES
        .iter()
        .map(|n| regex::Regex::new(&format!("(?is)<{n}>.*?</{n}>")).expect("regex"))
        .collect()
});

/// `extract_content_or_reasoning`: content (think blocks stripped), else reasoning fields.
pub fn extract_content_or_reasoning(msg: &Message, max_reasoning_chars: Option<usize>) -> String {
    let mut content = msg.text().trim().to_string();
    for re in REASONING_BLOCKS.iter() {
        content = re.replace_all(&content, "").into_owned();
    }
    let content = content.trim();
    if !content.is_empty() {
        return content.to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    for v in [&msg.reasoning, &msg.reasoning_content]
        .into_iter()
        .flatten()
    {
        let t = v.trim();
        if !t.is_empty() && !parts.iter().any(|p| p == t) {
            parts.push(t.to_string());
        }
    }
    if let Some(Value::Array(details)) = &msg.reasoning_details {
        for d in details {
            let s = ["summary", "content", "text"]
                .iter()
                .find_map(|k| d.get(*k).filter(|v| hermes_core::config::truthy(v)));
            if let Some(s) = s {
                let s = hermes_core::config::py_display(s).trim().to_string();
                if !parts.contains(&s) {
                    parts.push(s);
                }
            }
        }
    }
    let text = parts.join("\n\n");
    match max_reasoning_chars {
        Some(n) if text.chars().count() > n => text.chars().take(n).collect(),
        _ => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_core::Config;
    use serde_json::json;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn cfg(yaml: &str) -> Config {
        let mut tree = hermes_core::config::defaults().clone();
        hermes_core::config::deep_merge(&mut tree, hermes_core::yaml11::parse(yaml).unwrap());
        Config { tree }
    }

    fn with_ctx<T>(yaml: &str, env: &[(&str, &str)], f: impl FnOnce(&Ctx) -> T) -> T {
        let c = cfg(yaml);
        let env: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let lookup = move |k: &str| env.get(k).cloned();
        let ctx = Ctx {
            config: &c,
            env: &lookup,
            home_display: "~/.hermes",
        };
        f(&ctx)
    }

    // Go internal/provider/auxiliary_test.go TestAuxiliary — upstream drift: the task route keeps
    // `auto` until call time (`_resolve_task_provider_model`), pins resolve via the runtime ladder.
    #[test]
    fn auxiliary_routes() {
        with_ctx(
            "model: {default: main, provider: anthropic}\n",
            &[("ANTHROPIC_API_KEY", "ak-1234")],
            |ctx| {
                let main = resolve::resolve_runtime_provider(ctx, &Request::default()).unwrap();
                let c = candidates(ctx, "compression", &Overrides::default(), Some(&main));
                assert_eq!(c[0].label, "main");
                assert_eq!(c[0].runtime.model, "main");
            },
        );
        with_ctx(
            "model: {default: main, provider: anthropic}\nauxiliary: {compression: {provider: auto, model: cheap}}\n",
            &[("ANTHROPIC_API_KEY", "ak-1234")],
            |ctx| {
                let main = resolve::resolve_runtime_provider(ctx, &Request::default()).unwrap();
                let c = candidates(ctx, "compression", &Overrides::default(), Some(&main));
                assert_eq!(
                    (c[0].runtime.provider.as_str(), c[0].runtime.model.as_str()),
                    ("anthropic", "cheap")
                );
            },
        );
        with_ctx(
            "model: {default: main, provider: custom, base_url: 'http://x/v1'}\nauxiliary: {compression: {provider: anthropic, model: haiku}}\n",
            &[("ANTHROPIC_API_KEY", "ak-1234")],
            |ctx| {
                let main = resolve::resolve_runtime_provider(ctx, &Request::default()).unwrap();
                let c = candidates(ctx, "compression", &Overrides::default(), Some(&main));
                let rt = &c[0].runtime;
                assert_eq!(
                    (
                        rt.provider.as_str(),
                        rt.model.as_str(),
                        rt.base_url.as_str(),
                        rt.api_key.as_str(),
                        rt.api_mode.as_str()
                    ),
                    (
                        "anthropic",
                        "haiku",
                        "https://api.anthropic.com",
                        "ak-1234",
                        "anthropic_messages"
                    )
                );
                // The main route is the explicit pin's last net.
                assert_eq!(c.last().unwrap().label, "main");
            },
        );
        with_ctx(
            "model: {default: main, provider: anthropic}\nauxiliary: {compression: {base_url: 'http://127.0.0.1:9/v1', model: tiny, key_env: AUX_KEY}}\n",
            &[("ANTHROPIC_API_KEY", "ak-1234"), ("AUX_KEY", "xk-1234")],
            |ctx| {
                let c = candidates(ctx, "compression", &Overrides::default(), None);
                let rt = &c[0].runtime;
                assert_eq!(
                    (
                        rt.provider.as_str(),
                        rt.model.as_str(),
                        rt.base_url.as_str(),
                        rt.api_key.as_str(),
                        rt.api_mode.as_str()
                    ),
                    (
                        "custom",
                        "tiny",
                        "http://127.0.0.1:9/v1",
                        "xk-1234",
                        "chat_completions"
                    )
                );
            },
        );
        // An unknown pinned provider yields no primary candidate.
        with_ctx(
            "auxiliary: {compression: {provider: nowhere, model: m}}\n",
            &[],
            |ctx| {
                assert!(candidates(ctx, "compression", &Overrides::default(), None).is_empty());
            },
        );
    }

    #[test]
    fn auto_never_guesses_provider_once_main_is_selected() {
        with_ctx(
            "model: {default: m, provider: deepseek}\n",
            &[
                ("DEEPSEEK_API_KEY", "dk-1234"),
                ("OPENROUTER_API_KEY", "sk-or-v1-x"),
            ],
            |ctx| {
                let main = resolve::resolve_runtime_provider(ctx, &Request::default()).unwrap();
                let c = candidates(ctx, "title_generation", &Overrides::default(), Some(&main));
                assert_eq!(c.len(), 1);
            },
        );
        // No main provider: the discovery chain runs (openrouter → api-key).
        with_ctx(
            "model: m\n",
            &[
                ("OPENROUTER_API_KEY", "sk-or-v1-x"),
                ("GLM_API_KEY", "glm-1234"),
            ],
            |ctx| {
                let c = candidates(ctx, "title_generation", &Overrides::default(), None);
                let labels: Vec<_> = c
                    .iter()
                    .map(|c| (c.label.as_str(), c.runtime.model.as_str()))
                    .collect();
                assert_eq!(
                    labels,
                    [
                        ("openrouter", OPENROUTER_AUX_MODEL),
                        ("api-key", "glm-4.5-flash")
                    ]
                );
            },
        );
        // fallback chains are walked before guessing.
        with_ctx(
            "model: {default: m, provider: deepseek}\nfallback_providers: [{provider: zai, model: glm-5}]\nauxiliary: {approval: {fallback_chain: [{provider: openrouter, model: x/y}]}}\n",
            &[
                ("GLM_API_KEY", "glm-1234"),
                ("OPENROUTER_API_KEY", "sk-or-v1-x"),
            ],
            |ctx| {
                let c = candidates(ctx, "approval", &Overrides::default(), None);
                let labels: Vec<_> = c.iter().map(|c| c.label.as_str()).collect();
                assert_eq!(
                    labels,
                    [
                        "fallback_chain[0](openrouter)",
                        "fallback_providers[0](zai)"
                    ]
                );
            },
        );
    }

    fn verdict(reason: FailoverReason, retryable: bool, should_fallback: bool) -> ClassifiedError {
        ClassifiedError {
            reason,
            status_code: None,
            provider: String::new(),
            model: String::new(),
            message: String::new(),
            error_context: Default::default(),
            retryable,
            should_compress: false,
            should_rotate_credential: false,
            should_fallback,
        }
    }

    #[test]
    fn error_policy_labels() {
        use FailoverReason::*;
        assert_eq!(
            fallback_label(&verdict(Billing, false, true), false, false).unwrap(),
            PAYMENT_ERROR
        );
        assert_eq!(
            fallback_label(&verdict(Timeout, true, true), false, false).unwrap(),
            "request timed out"
        );
        let mut conn = verdict(Timeout, true, true);
        conn.error_context
            .insert("transport".into(), json!("connection"));
        assert_eq!(
            fallback_label(&conn, false, false).unwrap(),
            "connection error"
        );
        assert_eq!(
            fallback_label(&verdict(Auth, false, true), false, false).unwrap(),
            AUTH_ERROR
        );
        assert_eq!(
            fallback_label(&verdict(ContentPolicyBlocked, false, true), false, false),
            None
        );
        assert_eq!(
            fallback_label(&verdict(FormatError, false, true), false, false),
            None
        );
        assert_eq!(
            fallback_label(&verdict(FormatError, false, true), false, true).unwrap(),
            MODEL_INCOMPATIBLE
        );
        assert_eq!(
            fallback_label(&verdict(RegionBlocked, false, true), false, false).unwrap(),
            "region blocked"
        );
        let mut hook = verdict(RateLimit, true, true);
        hook.error_context
            .insert("hook_declines_fallback".into(), json!(true));
        assert_eq!(fallback_label(&hook, false, false), None);
        assert!(same_provider_retry(&verdict(ServerError, true, true)));
        assert!(!same_provider_retry(&verdict(RateLimit, true, true)));
        assert_eq!(transient_backoff(1), Duration::from_secs(1));
        assert_eq!(transient_backoff(5), Duration::from_secs(8));
    }

    #[test]
    fn extract_content_falls_back_to_reasoning() {
        let m: Message = serde_json::from_value(
            json!({"role": "assistant", "content": "<think>x</think>  ", "reasoning": "r1",
            "reasoning_details": [{"summary": "s1"}, {"text": "r1"}]}),
        )
        .unwrap();
        assert_eq!(extract_content_or_reasoning(&m, None), "r1\n\ns1");
        assert_eq!(extract_content_or_reasoning(&m, Some(3)), "r1\n");
        let m: Message =
            serde_json::from_value(json!({"role": "assistant", "content": "hi <think>x</think>"}))
                .unwrap();
        assert_eq!(extract_content_or_reasoning(&m, None), "hi");
    }

    /// Minimal HTTP server answering scripted (status, body) pairs; returns its base URL.
    async fn serve(script: Vec<(u16, &'static str)>) -> (String, Arc<Mutex<usize>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(Mutex::new(0usize));
        let h = hits.clone();
        tokio::spawn(async move {
            let mut script = script.into_iter();
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 65536];
                let mut got = Vec::new();
                loop {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got);
                    if let Some(i) = text.find("\r\n\r\n") {
                        let len = text[..i]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if got.len() >= i + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                *h.lock().unwrap() += 1;
                let (status, body) = script.next().unwrap_or((500, "{}"));
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}/v1"), hits)
    }

    const OK: &str = r#"{"id":"x","object":"chat.completion","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}]}"#;

    #[tokio::test]
    async fn transient_retry_then_fallback_chain() {
        let (primary, p_hits) =
            serve(vec![(503, r#"{"error":{"message":"overloaded"}}"#); 3]).await;
        let (backup, b_hits) = serve(vec![(200, OK)]).await;
        let yaml = format!(
            "auxiliary:\n  transient_retries: 1\n  approval:\n    base_url: '{primary}'\n    api_key: k-1234\n    model: a\n    fallback_chain: [{{provider: custom, base_url: '{backup}', api_key: k-5678, model: b}}]\n"
        );
        let c = cfg(&yaml);
        let lookup = |_: &str| None;
        let ctx = Ctx {
            config: &c,
            env: &lookup,
            home_display: "~/.hermes",
        };
        let req = AuxRequest {
            messages: vec![Message {
                role: "user".into(),
                content: Some(json!("hi")),
                ..Default::default()
            }],
            ..Default::default()
        };
        let resp = call(&ctx, "approval", &Overrides::default(), None, &req)
            .await
            .unwrap();
        assert_eq!(resp.message.text(), "done");
        assert_eq!(resp.model, "b");
        assert_eq!(
            *p_hits.lock().unwrap(),
            2,
            "one transient retry on the primary"
        );
        assert_eq!(*b_hits.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn terminal_error_is_not_rerouted() {
        let (primary, _) = serve(vec![(
            400,
            r#"{"error":{"message":"bad request: messages must alternate"}}"#,
        )])
        .await;
        let (backup, b_hits) = serve(vec![(200, OK)]).await;
        let yaml = format!(
            "auxiliary:\n  approval:\n    base_url: '{primary}'\n    api_key: k-1234\n    model: a\n    fallback_chain: [{{provider: custom, base_url: '{backup}', api_key: k-5678, model: b}}]\n"
        );
        let c = cfg(&yaml);
        let lookup = |_: &str| None;
        let ctx = Ctx {
            config: &c,
            env: &lookup,
            home_display: "~/.hermes",
        };
        let req = AuxRequest {
            messages: vec![Message {
                role: "user".into(),
                content: Some(json!("hi")),
                ..Default::default()
            }],
            ..Default::default()
        };
        let err = call(&ctx, "approval", &Overrides::default(), None, &req)
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Http { status: 400, .. }));
        assert_eq!(*b_hits.lock().unwrap(), 0);
    }
}
