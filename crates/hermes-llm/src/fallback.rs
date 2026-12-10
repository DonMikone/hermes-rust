//! Provider fallback: chain building (`hermes_cli/fallback_config.py`), the turn-scoped switch
//! state (`chat_completion_helpers.try_activate_fallback`, `agent_runtime_helpers.restore_primary_runtime`),
//! primary cooldown (`agent/fallback_cooldown.py`) and the notice strings (`agent/fallback_notice.py`).
//!
//! The agent loop owns the clock and the client; this module decides. Switching is turn-scoped:
//! [`FallbackState::restore_primary`] runs at every turn start.

use crate::error::{ClassifiedError, FailoverReason};
use crate::resolve::FallbackEntry;
use hermes_core::Config;
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::LazyLock;

/// `_FALLBACK_EXHAUSTED_COOLDOWN_S`.
pub const FALLBACK_EXHAUSTED_COOLDOWN_S: f64 = 5.0;
/// `_FALLBACK_DETAIL_MAX_CHARS`.
pub const FALLBACK_DETAIL_MAX_CHARS: usize = 200;
/// Status kind of the switch notice.
pub const FALLBACK_STATUS_KIND: &str = "fallback";
/// `turn_recovery.py:1951-1963`.
pub const AUTH_FALLBACK_STATUS: &str =
    "🔐 Authentication failed and could not be refreshed — switching to fallback provider...";

fn clean(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    }
}

fn normalized_base_url(v: Option<&Value>) -> String {
    clean(v).trim_end_matches('/').to_string()
}

fn is_blank(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Object(o) => o.is_empty(),
        Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::Array(_) => "list",
        _ => "NoneType",
    }
}

/// Usable entries of one config key and the descriptions of dropped ones.
fn iter_entries(
    key: &str,
    raw: Option<&Value>,
    out: &mut Vec<FallbackEntry>,
    dropped: &mut Vec<String>,
) {
    let candidates: Vec<(String, &Value)> = match raw {
        None => vec![],
        Some(Value::Array(list)) => list
            .iter()
            .enumerate()
            .filter(|(_, e)| !is_blank(e))
            .map(|(i, e)| (format!("{key}[{i}]"), e))
            .collect(),
        Some(v) if is_blank(v) => vec![],
        Some(v) => vec![(key.to_string(), v)],
    };
    for (where_, entry) in candidates {
        let Value::Object(e) = entry else {
            let kind = if entry.is_string() {
                "a string".to_string()
            } else {
                format!("a {}", type_name(entry))
            };
            dropped.push(format!(
                "{where_}: {kind}, not a {{provider, model}} mapping"
            ));
            continue;
        };
        let missing: Vec<&str> = ["provider", "model"]
            .into_iter()
            .filter(|k| {
                e.get(*k)
                    .map(|v| {
                        hermes_core::config::py_display(v).trim().is_empty()
                            || !hermes_core::config::truthy(v)
                    })
                    .unwrap_or(true)
            })
            .collect();
        if !missing.is_empty() {
            let m: Vec<String> = missing.iter().map(|k| format!("'{k}'")).collect();
            dropped.push(format!("{where_}: missing {}", m.join(" and ")));
            continue;
        }
        let mut n = e.clone();
        for k in ["provider", "model"] {
            let s = hermes_core::config::py_display(&e[k]).trim().to_string();
            n.insert(k.into(), Value::String(s));
        }
        let base = normalized_base_url(e.get("base_url"));
        if !base.is_empty() {
            n.insert("base_url".into(), Value::String(base));
        }
        out.push(n);
    }
}

fn entry_identity(e: &FallbackEntry) -> (String, String, String) {
    (
        crate::profiles::normalize(&clean(e.get("provider"))),
        clean(e.get("model")).to_lowercase(),
        normalized_base_url(e.get("base_url")).to_lowercase(),
    )
}

/// `get_fallback_chain`: `fallback_providers` (list or single dict) then legacy `fallback_model`,
/// deduplicated by (normalized provider, lowercased model, base_url). Returns the chain and the
/// dropped-entry descriptions (`describe_dropped_fallback_entries`).
pub fn fallback_chain(config: &Config) -> (Vec<FallbackEntry>, Vec<String>) {
    chain_from(
        config.get("fallback_providers"),
        config.get("fallback_model"),
    )
}

fn chain_from(
    providers: Option<&Value>,
    legacy: Option<&Value>,
) -> (Vec<FallbackEntry>, Vec<String>) {
    let (mut chain, mut dropped, mut seen) = (Vec::new(), Vec::new(), HashSet::new());
    for (key, raw) in [
        ("fallback_providers", providers),
        ("fallback_model", legacy),
    ] {
        let mut entries = Vec::new();
        iter_entries(key, raw, &mut entries, &mut dropped);
        for e in entries {
            if seen.insert(entry_identity(&e)) {
                chain.push(e);
            }
        }
    }
    (chain, dropped)
}

/// `_warn_dropped_once` text (`None` when nothing was dropped).
pub fn dropped_warning(dropped: &[String]) -> Option<String> {
    (!dropped.is_empty()).then(|| {
        let noun = if dropped.len() == 1 { "entry" } else { "entries" };
        format!(
            "Ignoring {} unusable fallback {noun} declared in config: {}. Each entry must be a mapping with non-empty 'provider' and 'model' keys; a string entry must be a {{provider, model}} mapping.",
            dropped.len(),
            dropped.join("; ")
        )
    })
}

/// `scoped_fallback_chain`: chain for a route owner that may pin its own primary (subagent, cron).
/// `declared = None` → inherit unless pinned; `[]` disables; otherwise the owner's own chain.
pub fn scoped_fallback_chain(
    inherited: &[FallbackEntry],
    declared: Option<&Value>,
    pinned: bool,
) -> Option<Vec<FallbackEntry>> {
    let default = (!pinned && !inherited.is_empty()).then(|| inherited.to_vec());
    match declared {
        None | Some(Value::Null) => default,
        Some(Value::Array(a)) if a.is_empty() => None,
        Some(d) => {
            let (chain, _) = chain_from(Some(d), None);
            if chain.is_empty() {
                default
            } else {
                Some(chain)
            }
        }
    }
}

/// `pre_agent_fallback_notice`.
pub fn pre_agent_fallback_notice(pp: &str, pm: &str, fp: &str, fm: &str) -> String {
    let join = |a: &str, b: &str, dflt: &str| {
        let parts: Vec<&str> = [a.trim(), b.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            dflt.to_string()
        } else {
            parts.join("/")
        }
    };
    format!(
        "⚠️ Provider fallback: {} unavailable; using {} for this response.",
        join(pp, pm, "primary"),
        join(fp, fm, "fallback")
    )
}

/// `fallback_reason_text`.
pub fn reason_label(reason: Option<FailoverReason>) -> String {
    use FailoverReason::*;
    let Some(r) = reason else {
        return "provider failure".into();
    };
    match r {
        Auth => "authentication failed",
        AuthPermanent => "authentication permanently failed",
        Billing => "billing or quota exhausted",
        RateLimit => "rate limit",
        UpstreamRateLimit => "upstream model rate limit",
        Overloaded => "provider overloaded",
        ServerError => "provider server error",
        Timeout => "request timeout",
        SslCertVerification => "TLS certificate verification failed",
        ContextOverflow => "context window exceeded",
        PayloadTooLarge => "request payload too large",
        ImageTooLarge => "image payload too large",
        ModelNotFound => "model not found",
        ProviderPolicyBlocked => "provider policy blocked the request",
        ContentPolicyBlocked => "content policy blocked the request",
        RegionBlocked => "provider does not serve this region",
        FormatError => "request format rejected",
        RoleAlternation => "adjacent same-role messages rejected",
        InvalidEncryptedContent => "encrypted reasoning state rejected",
        MultimodalToolContentUnsupported => "multimodal tool content unsupported",
        ThinkingSignature => "thinking signature rejected",
        LongContextTier => "long-context tier unavailable",
        OauthLongContextBetaForbidden => "OAuth long-context beta unavailable",
        LlamaCppGrammarPattern => "grammar pattern rejected",
        Unknown => "provider failure",
        other => return other.as_str().replace('_', " "),
    }
    .into()
}

static SECRETISH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(sk-[A-Za-z0-9_\-]{8,}|Bearer\s+[A-Za-z0-9._\-]{8,}|AIza[0-9A-Za-z_\-]{20,})",
    )
    .expect("regex")
});

/// Mask known keys by value and credential-shaped tokens by pattern.
///
/// ponytail: a small pattern set instead of upstream's full `agent/redact.py`; upgrade by porting it.
pub fn redact(text: &str, known: &[&str]) -> String {
    let mut t = text.to_string();
    for k in known.iter().filter(|k| k.len() >= 8) {
        t = t.replace(k, "***");
    }
    SECRETISH.replace_all(&t, "***").into_owned()
}

/// `_eager_fallback_status`.
pub fn eager_status(c: &ClassifiedError) -> String {
    if c.reason == FailoverReason::UpstreamRateLimit {
        let name = c
            .error_context
            .get("upstream_provider")
            .and_then(Value::as_str)
            .unwrap_or("aggregator");
        return format!("⚠️ Upstream {name} rate-limited — switching to fallback model...");
    }
    if c.reason == FailoverReason::Billing {
        if c.billing_unverified() {
            return "⚠️ Provider reported usage/credit exhaustion (unverified — may be a content-filter rejection) — switching to fallback provider...".into();
        }
        return "⚠️ Billing or credits exhausted — switching to fallback provider...".into();
    }
    if matches!(
        c.reason,
        FailoverReason::Timeout | FailoverReason::Overloaded
    ) {
        return "⚠️ Provider unreachable — switching to fallback provider...".into();
    }
    "⚠️ Rate limited — switching to fallback provider...".into()
}

fn is_rate_limit_reason(r: Option<FailoverReason>) -> bool {
    matches!(
        r,
        Some(
            FailoverReason::RateLimit | FailoverReason::Billing | FailoverReason::UpstreamRateLimit
        )
    )
}

/// `turn_recovery`: switch before retrying? Rate-limit/billing immediately (unless the 429 wraps an
/// output-cap error), timeout/overload after two retries; never on a plan limit or a hook opt-out.
pub fn should_eager_fallback(
    c: &ClassifiedError,
    retry_count: u32,
    wraps_output_cap: bool,
) -> bool {
    let transport = matches!(
        c.reason,
        FailoverReason::Timeout | FailoverReason::Overloaded
    );
    let flag = |k: &str| {
        c.error_context
            .get(k)
            .is_some_and(hermes_core::config::truthy)
    };
    ((is_rate_limit_reason(Some(c.reason)) && !wraps_output_cap) || (transport && retry_count >= 2))
        && !flag("usage_window")
        && !flag("hook_declines_fallback")
}

/// `turn_api_error`: a non-retryable verdict that should fall back: `⚠️ {label} — trying fallback...`.
pub fn non_retryable_status(label: &str) -> String {
    format!("⚠️ {label} — trying fallback...")
}

/// `⚠️ Max retries ({n}) exhausted — trying fallback...`.
pub fn retries_exhausted_status(max_retries: u32) -> String {
    format!("⚠️ Max retries ({max_retries}) exhausted — trying fallback...")
}

/// Seconds until a provider-declared reset (`_provider_reset_delay`), `None` when missing/past.
pub fn provider_reset_delay(reset_at: Option<&Value>, now_wall: f64) -> Option<f64> {
    let parsed = crate::retry::parse_absolute_timestamp(reset_at?)?;
    let d = parsed - now_wall;
    (d.is_finite() && d > 0.0).then_some(d)
}

/// `route_identity.normalize_route_base_url` + lowercased provider: a route's identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Route {
    pub provider: String,
    pub model: String,
    pub base_url: String,
}

impl Route {
    pub fn new(provider: &str, model: &str, base_url: &str) -> Self {
        Route {
            provider: provider.into(),
            model: model.into(),
            base_url: base_url.into(),
        }
    }

    fn ident(&self) -> (String, String, String) {
        (
            self.provider.trim().to_lowercase(),
            self.model.trim().to_string(),
            crate::url::normalize_route(self.base_url.trim()),
        )
    }
}

/// `backend_identity.FailureScope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureScope {
    Model,
    Credential,
    Endpoint,
}

/// `BackendIdentity.build` + `should_skip_candidate`: would trying `cand` repeat `failed`'s failure?
pub fn same_backend(cand: &Route, failed: &Route, scope: FailureScope) -> bool {
    let n = |r: &Route| {
        (
            r.provider.trim().to_lowercase(),
            r.model.trim().to_lowercase(),
            crate::url::normalize_route(r.base_url.trim()),
        )
    };
    let (ap, am, au) = n(cand);
    let (bp, bm, bu) = n(failed);
    match scope {
        FailureScope::Credential => {
            if !ap.is_empty() && !bp.is_empty() {
                ap == bp
            } else {
                !au.is_empty() && au == bu
            }
        }
        FailureScope::Endpoint => {
            if !au.is_empty() && !bu.is_empty() {
                au == bu
            } else {
                !ap.is_empty() && ap == bp
            }
        }
        FailureScope::Model => {
            if ap.is_empty() || bp.is_empty() || ap != bp {
                let both_first_class = !ap.is_empty()
                    && !bp.is_empty()
                    && ap != bp
                    && crate::profiles::row(&ap).is_some_and(|p| p.registry)
                    && crate::profiles::row(&bp).is_some_and(|p| p.registry);
                return !au.is_empty()
                    && au == bu
                    && !am.is_empty()
                    && am == bm
                    && !both_first_class;
            }
            if am.is_empty() || bm.is_empty() || am != bm {
                return false;
            }
            !(!au.is_empty() && !bu.is_empty() && au != bu)
        }
    }
}

/// A successful switch: the entry, the bound route and the notice to show (status kind `fallback`).
#[derive(Debug, Clone, PartialEq)]
pub struct Switch {
    pub entry: FallbackEntry,
    pub route: Route,
    pub notice: String,
}

/// Turn-scoped fallback state of one agent. Clocks are passed in: `now` is a monotonic
/// (suspend-inclusive) seconds value, `now_wall` the Unix time (for provider `reset_at`).
#[derive(Debug, Clone)]
pub struct FallbackState {
    pub chain: Vec<FallbackEntry>,
    index: usize,
    primary: Route,
    current: Route,
    /// On a fallback route (provider switch made by the walk).
    active: bool,
    rate_limited_until: f64,
    backoff_count: u32,
    unavailable: HashSet<(String, String, String)>,
    min_switch_reset_seconds: f64,
    trigger: Option<(FailoverReason, String)>,
}

impl FallbackState {
    /// `min_switch_reset_seconds` = `fallback.min_switch_reset_seconds` (0 = off).
    pub fn new(primary: Route, chain: Vec<FallbackEntry>, min_switch_reset_seconds: f64) -> Self {
        FallbackState {
            chain,
            index: 0,
            current: primary.clone(),
            primary,
            active: false,
            rate_limited_until: 0.0,
            backoff_count: 0,
            unavailable: HashSet::new(),
            min_switch_reset_seconds,
            trigger: None,
        }
    }

    /// From config (`fallback_providers`/`fallback_model`, `fallback.min_switch_reset_seconds`).
    pub fn from_config(config: &Config, primary: Route) -> Self {
        let (chain, dropped) = fallback_chain(config);
        if let Some(w) = dropped_warning(&dropped) {
            tracing::warn!("{w}");
        }
        let min = config
            .get("fallback.min_switch_reset_seconds")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        Self::new(primary, chain, min)
    }

    /// The route serving now.
    pub fn current(&self) -> &Route {
        &self.current
    }

    /// Serving a fallback route.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Entries left to try this turn.
    pub fn has_next(&self) -> bool {
        self.index < self.chain.len()
    }

    /// The primary is in cooldown until this monotonic time.
    pub fn rate_limited_until(&self) -> f64 {
        self.rate_limited_until
    }

    /// A new primary route (`/model` switch): the backoff ladder restarts (`route_binding.py:236`).
    pub fn rebind_primary(&mut self, primary: Route) {
        self.primary = primary.clone();
        self.current = primary;
        self.active = false;
        self.index = 0;
        self.backoff_count = 0;
        self.rate_limited_until = 0.0;
    }

    /// `record_fallback_trigger`: remember the provider's words for the switch this failure may cause.
    pub fn record_trigger(
        &mut self,
        reason: FailoverReason,
        error_text: &str,
        known_keys: &[&str],
    ) {
        self.trigger = Some((reason, redact(error_text, known_keys)));
    }

    /// `fallback_trigger_text`: label plus the stashed provider detail (used once, same reason only).
    pub fn trigger_text(&mut self, reason: Option<FailoverReason>) -> String {
        let label = reason_label(reason);
        let stashed = self.trigger.take();
        let Some((r, detail)) = stashed.filter(|(r, _)| Some(*r) == reason) else {
            return label;
        };
        let _ = r;
        let detail = redact(&detail, &[])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if detail.is_empty() {
            return label;
        }
        let detail = if detail.chars().count() > FALLBACK_DETAIL_MAX_CHARS {
            let cut: String = detail.chars().take(FALLBACK_DETAIL_MAX_CHARS - 1).collect();
            format!("{}…", cut.trim_end())
        } else {
            detail
        };
        format!("{label}: {detail}")
    }

    fn on_primary_route(&self) -> bool {
        !self.primary.provider.trim().is_empty() && self.current.ident() == self.primary.ident()
    }

    /// `switch_deferred_by_reset`.
    fn deferred_by_reset(
        &self,
        reason: Option<FailoverReason>,
        reset_at: Option<&Value>,
        now_wall: f64,
    ) -> bool {
        if !is_rate_limit_reason(reason) || self.active || self.min_switch_reset_seconds <= 0.0 {
            return false;
        }
        match provider_reset_delay(reset_at, now_wall) {
            Some(d) if d < self.min_switch_reset_seconds => {
                tracing::info!(
                    "Rate limit resets in {d:.0} s (< fallback.min_switch_reset_seconds={:.0}): staying on the primary",
                    self.min_switch_reset_seconds
                );
                true
            }
            _ => false,
        }
    }

    /// `_arm_rate_limit_cooldown`: until the provider reset, else 60 s · 2ⁿ capped at 4 h.
    fn arm_cooldown(
        &mut self,
        reason: Option<FailoverReason>,
        reset_at: Option<&Value>,
        now: f64,
        now_wall: f64,
    ) -> Option<u64> {
        if !is_rate_limit_reason(reason) || (self.active && !self.on_primary_route()) {
            return None;
        }
        let n = self.backoff_count;
        self.backoff_count += 1;
        let secs = match provider_reset_delay(reset_at, now_wall) {
            Some(d) => d.ceil() as u64,
            None => (60u64.saturating_mul(1u64 << n.min(20))).min(14_400),
        };
        self.rate_limited_until = now + secs as f64;
        tracing::info!(
            "Rate-limit backoff level {n}: cooldown {secs} s ({:.1} min, backoff#{})",
            secs as f64 / 60.0,
            n + 1
        );
        Some(secs)
    }

    /// `try_activate_fallback`. `bind` resolves an entry into the route it would serve (normalized
    /// model) or `None` when the provider is not configured (the entry is then marked unavailable).
    pub fn try_activate(
        &mut self,
        reason: Option<FailoverReason>,
        reset_at: Option<&Value>,
        now: f64,
        now_wall: f64,
        mut bind: impl FnMut(&FallbackEntry) -> Option<Route>,
    ) -> Option<Switch> {
        if self.deferred_by_reset(reason, reset_at, now_wall) {
            return None;
        }
        let cooldown = self.arm_cooldown(reason, reset_at, now, now_wall);
        loop {
            if self.index >= self.chain.len() {
                if !self.chain.is_empty() && !is_rate_limit_reason(reason) {
                    self.rate_limited_until = self
                        .rate_limited_until
                        .max(now + FALLBACK_EXHAUSTED_COOLDOWN_S);
                }
                return None;
            }
            let fb = self.chain[self.index].clone();
            self.index += 1;
            let key = (
                clean(fb.get("provider")).to_lowercase(),
                clean(fb.get("model")),
                normalized_base_url(fb.get("base_url")),
            );
            if self.unavailable.contains(&key) || key.0.is_empty() || key.1.is_empty() {
                continue;
            }
            let cand = Route::new(&key.0, &key.1, &key.2);
            if same_backend(&cand, &self.current, FailureScope::Model) {
                tracing::warn!(
                    "Fallback skip: chain entry {}/{} resolves to the same backend as the current one ({})",
                    key.0,
                    key.1,
                    if self.current.base_url.is_empty() {
                        &self.current.provider
                    } else {
                        &self.current.base_url
                    }
                );
                continue;
            }
            let Some(route) = bind(&fb) else {
                tracing::warn!("Fallback to {} failed: provider not configured", key.0);
                self.unavailable.insert(key);
                continue;
            };
            let old = std::mem::replace(&mut self.current, route.clone());
            let mut notice = format!(
                "⚠️ Model fallback: {} via {} could not respond ({}); using {} via {}.",
                old.model,
                old.provider,
                self.trigger_text(reason),
                route.model,
                route.provider
            );
            if cooldown.is_some() {
                let remaining = (self.rate_limited_until - now).ceil().max(0.0) as u64;
                notice.push_str(&format!(
                    " Primary retry eligible in ~{remaining} s; recovery is not guaranteed."
                ));
            }
            self.active = true;
            return Some(Switch {
                entry: fb,
                route,
                notice,
            });
        }
    }

    /// `restore_primary_runtime` at turn start: back to the primary unless its cooldown runs.
    /// Returns `Some(notice)` when a fallback was undone (`✅ Primary model restored: …`).
    pub fn restore_primary(&mut self, now: f64) -> Option<String> {
        if !self.active {
            self.index = 0;
            return None;
        }
        if self.rate_limited_until > now {
            return None;
        }
        let fb = std::mem::replace(&mut self.current, self.primary.clone());
        self.active = false;
        self.index = 0;
        Some(format!(
            "✅ Primary model restored: {} via {}; fallback {} via {} is no longer active.",
            self.primary.model, self.primary.provider, fb.model, fb.provider
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg(yaml: &str) -> Config {
        Config {
            tree: hermes_core::yaml11::parse(yaml).unwrap(),
        }
    }

    fn entry(p: &str, m: &str, u: &str) -> FallbackEntry {
        let mut e = serde_json::Map::new();
        e.insert("provider".into(), json!(p));
        e.insert("model".into(), json!(m));
        if !u.is_empty() {
            e.insert("base_url".into(), json!(u));
        }
        e
    }

    fn classified(reason: FailoverReason) -> ClassifiedError {
        ClassifiedError {
            reason,
            status_code: None,
            provider: String::new(),
            model: String::new(),
            message: String::new(),
            error_context: Default::default(),
            retryable: true,
            should_compress: false,
            should_rotate_credential: false,
            should_fallback: true,
        }
    }

    fn bind_plain(e: &FallbackEntry) -> Option<Route> {
        Some(Route::new(
            e["provider"].as_str().unwrap(),
            e["model"].as_str().unwrap(),
            e.get("base_url").and_then(Value::as_str).unwrap_or(""),
        ))
    }

    // Go internal/provider/fallback_test.go TestFallbackChain — upstream drift: the chain is
    // normalized config entries (resolution happens at switch time, `try_activate_fallback`), and
    // provider identity dedup collapses `Anthropic/CLAUDE-X` onto `anthropic/claude-x`
    // (`fallback_config.py:_entry_identity`); entries without a model are dropped with a warning.
    #[test]
    fn fallback_chain_normalizes_and_dedups() {
        let c = cfg(r#"
model: {default: main, provider: openrouter}
fallback_providers:
  - {provider: anthropic, model: claude-x}
  - {provider: home, model: llama3, api_mode: anthropic}
  - {provider: Anthropic, model: CLAUDE-X}
  - {provider: deepseek}
  - {provider: custom, model: local, base_url: "http://127.0.0.1:8080/v1/", key_env: LOCAL_KEY}
  - {provider: deepseek, model: deepseek-chat}
  - {provider: nowhere, model: m}
fallback_model: {provider: lmstudio, model: qwen}
"#);
        let (chain, dropped) = fallback_chain(&c);
        let ids: Vec<(String, String)> = chain
            .iter()
            .map(|e| {
                (
                    e["provider"].as_str().unwrap().into(),
                    e["model"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert_eq!(
            ids,
            [
                ("anthropic", "claude-x"),
                ("home", "llama3"),
                ("custom", "local"),
                ("deepseek", "deepseek-chat"),
                ("nowhere", "m"),
                ("lmstudio", "qwen")
            ]
            .map(|(a, b)| (a.to_string(), b.to_string()))
        );
        assert_eq!(chain[2]["base_url"], "http://127.0.0.1:8080/v1");
        assert_eq!(dropped, ["fallback_providers[3]: missing 'model'"]);
        assert_eq!(
            dropped_warning(&dropped).unwrap(),
            "Ignoring 1 unusable fallback entry declared in config: fallback_providers[3]: missing 'model'. Each entry must be a mapping with non-empty 'provider' and 'model' keys; a string entry must be a {provider, model} mapping."
        );
    }

    #[test]
    fn fallback_model_list_and_empty() {
        let (chain, _) = fallback_chain(&cfg(
            "fallback_model:\n  - {provider: anthropic, model: a}\n  - {provider: anthropic, model: b}\n",
        ));
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[1]["model"], "b");
        let (chain, dropped) = fallback_chain(&cfg("model: m"));
        assert!(chain.is_empty() && dropped.is_empty());
        let (_, dropped) = fallback_chain(&cfg("fallback_providers: [openrouter, 3]"));
        assert_eq!(
            dropped,
            [
                "fallback_providers[0]: a string, not a {provider, model} mapping",
                "fallback_providers[1]: a int, not a {provider, model} mapping"
            ]
        );
    }

    #[test]
    fn scoped_chain_rules() {
        let inherited = vec![entry("a", "m", "")];
        assert_eq!(
            scoped_fallback_chain(&inherited, None, false),
            Some(inherited.clone())
        );
        assert_eq!(scoped_fallback_chain(&inherited, None, true), None);
        assert_eq!(
            scoped_fallback_chain(&inherited, Some(&json!([])), false),
            None
        );
        let own = json!([{"provider": "b", "model": "n"}]);
        assert_eq!(
            scoped_fallback_chain(&inherited, Some(&own), true).unwrap()[0]["provider"],
            "b"
        );
        assert_eq!(
            scoped_fallback_chain(&inherited, Some(&json!(["bad"])), false),
            Some(inherited)
        );
    }

    fn state(chain: Vec<FallbackEntry>) -> FallbackState {
        FallbackState::new(
            Route::new("primary", "p-model", "https://p.example"),
            chain,
            0.0,
        )
    }

    // Go internal/agent/fallback_test.go — upstream drift: notice wording
    // `could not respond ({label})` (`chat_completion_helpers.py:2006`).
    #[test]
    fn fallback_on_rate_limit_is_immediate_and_arms_cooldown() {
        let c = classified(FailoverReason::RateLimit);
        assert!(should_eager_fallback(&c, 0, false));
        let mut s = state(vec![entry("backup", "b-model", "https://b.example")]);
        let sw = s
            .try_activate(Some(c.reason), None, 1000.0, 1e9, bind_plain)
            .unwrap();
        assert_eq!(
            sw.notice,
            "⚠️ Model fallback: p-model via primary could not respond (rate limit); using b-model via backup. Primary retry eligible in ~60 s; recovery is not guaranteed."
        );
        assert_eq!(s.current().model, "b-model");
        // Inside the cooldown the next turn stays on the fallback.
        assert_eq!(s.restore_primary(1030.0), None);
        assert_eq!(s.current().provider, "backup");
    }

    #[test]
    fn primary_restored_next_turn_after_cooldown() {
        let mut s = state(vec![entry("backup", "b-model", "")]);
        s.try_activate(
            Some(FailoverReason::RateLimit),
            None,
            1000.0,
            1e9,
            bind_plain,
        )
        .unwrap();
        assert_eq!(
            s.restore_primary(1061.0).unwrap(),
            "✅ Primary model restored: p-model via primary; fallback b-model via backup is no longer active."
        );
        assert_eq!(s.current().model, "p-model");
        // Cooldown doubles on the next rate limit (counter resets only on rebind).
        let sw = s
            .try_activate(
                Some(FailoverReason::RateLimit),
                None,
                2000.0,
                1e9,
                bind_plain,
            )
            .unwrap();
        assert!(
            sw.notice
                .ends_with("Primary retry eligible in ~120 s; recovery is not guaranteed.")
        );
    }

    #[test]
    fn server_errors_fall_back_after_retries_without_cooldown() {
        let c = classified(FailoverReason::ServerError);
        assert!(!should_eager_fallback(&c, 5, false));
        let mut s = state(vec![entry("backup", "b-model", "")]);
        let sw = s
            .try_activate(Some(c.reason), None, 1000.0, 1e9, bind_plain)
            .unwrap();
        assert_eq!(
            sw.notice,
            "⚠️ Model fallback: p-model via primary could not respond (provider server error); using b-model via backup."
        );
        assert!(s.restore_primary(1000.5).is_some());
    }

    #[test]
    fn transport_failures_fall_back_after_two_retries() {
        let c = classified(FailoverReason::Timeout);
        assert!(!should_eager_fallback(&c, 1, false));
        assert!(should_eager_fallback(&c, 2, false));
        assert!(!should_eager_fallback(
            &classified(FailoverReason::RateLimit),
            0,
            true
        ));
        let mut plan = classified(FailoverReason::RateLimit);
        plan.error_context
            .insert("usage_window".into(), json!(true));
        assert!(!should_eager_fallback(&plan, 0, false));
    }

    #[test]
    fn chain_advances_and_skips_the_current_backend() {
        let mut s = state(vec![
            entry("Primary", "P-Model", "https://p.example/"),
            entry("one", "m1", ""),
            entry("two", "m2", ""),
        ]);
        let sw = s
            .try_activate(Some(FailoverReason::Auth), None, 0.0, 1e9, bind_plain)
            .unwrap();
        assert!(
            sw.notice
                .contains("(authentication failed); using m1 via one."),
            "{}",
            sw.notice
        );
        let sw = s
            .try_activate(
                Some(FailoverReason::ModelNotFound),
                None,
                0.0,
                1e9,
                bind_plain,
            )
            .unwrap();
        assert!(
            sw.notice
                .contains("m1 via one could not respond (model not found); using m2 via two.")
        );
        assert!(!s.has_next());
    }

    #[test]
    fn exhausted_chain_arms_short_cooldown() {
        let mut s = state(vec![entry("backup", "b", "")]);
        s.try_activate(
            Some(FailoverReason::ServerError),
            None,
            0.0,
            1e9,
            bind_plain,
        )
        .unwrap();
        assert!(
            s.try_activate(
                Some(FailoverReason::ServerError),
                None,
                10.0,
                1e9,
                bind_plain
            )
            .is_none()
        );
        assert_eq!(s.rate_limited_until(), 15.0);
        assert_eq!(s.restore_primary(12.0), None);
    }

    #[test]
    fn unbindable_entries_are_skipped_and_remembered() {
        let mut s = state(vec![entry("nowhere", "m", ""), entry("two", "m2", "")]);
        let sw = s
            .try_activate(Some(FailoverReason::ServerError), None, 0.0, 1e9, |e| {
                (e["provider"] != "nowhere").then(|| bind_plain(e).unwrap())
            })
            .unwrap();
        assert_eq!(sw.route.provider, "two");
    }

    #[test]
    fn provider_reset_sets_cooldown_and_min_switch_defers() {
        let mut s = state(vec![entry("backup", "b", "")]);
        let reset = json!(1_000_000_090.4);
        let sw = s
            .try_activate(
                Some(FailoverReason::RateLimit),
                Some(&reset),
                0.0,
                1e9,
                bind_plain,
            )
            .unwrap();
        assert!(sw.notice.ends_with("~91 s; recovery is not guaranteed."));
        let mut s = FallbackState::new(Route::new("p", "m", ""), vec![entry("b", "n", "")], 120.0);
        assert!(
            s.try_activate(
                Some(FailoverReason::RateLimit),
                Some(&reset),
                0.0,
                1e9,
                bind_plain
            )
            .is_none()
        );
        assert!(!s.is_active());
        // Not a rate limit: the deferral does not apply.
        assert!(
            s.try_activate(
                Some(FailoverReason::ServerError),
                Some(&reset),
                0.0,
                1e9,
                bind_plain
            )
            .is_some()
        );
    }

    #[test]
    fn trigger_detail_is_quoted_once_and_truncated() {
        let mut s = state(vec![entry("a", "m", ""), entry("b", "n", "")]);
        s.record_trigger(
            FailoverReason::RateLimit,
            "quota   exceeded for key sk-abcdefghijkl",
            &[],
        );
        let sw = s
            .try_activate(Some(FailoverReason::RateLimit), None, 0.0, 1e9, bind_plain)
            .unwrap();
        assert!(
            sw.notice
                .contains("(rate limit: quota exceeded for key ***);"),
            "{}",
            sw.notice
        );
        s.record_trigger(FailoverReason::Auth, &"x".repeat(300), &[]);
        assert_eq!(
            s.trigger_text(Some(FailoverReason::RateLimit)),
            "rate limit"
        );
        s.record_trigger(FailoverReason::Auth, &"y ".repeat(300), &[]);
        let t = s.trigger_text(Some(FailoverReason::Auth));
        assert!(t.starts_with("authentication failed: y y") && t.ends_with('…'));
        assert_eq!(t.chars().count(), "authentication failed: ".len() + 200);
    }

    #[test]
    fn notices_and_labels() {
        assert_eq!(
            pre_agent_fallback_notice("openrouter", "a/b", "anthropic", ""),
            "⚠️ Provider fallback: openrouter/a/b unavailable; using anthropic for this response."
        );
        assert_eq!(
            reason_label(Some(FailoverReason::DataPolicyDenied)),
            "data policy denied"
        );
        assert_eq!(reason_label(None), "provider failure");
        let mut up = classified(FailoverReason::UpstreamRateLimit);
        up.error_context
            .insert("upstream_provider".into(), json!("DeepInfra"));
        assert_eq!(
            eager_status(&up),
            "⚠️ Upstream DeepInfra rate-limited — switching to fallback model..."
        );
        assert_eq!(
            eager_status(&classified(FailoverReason::Overloaded)),
            "⚠️ Provider unreachable — switching to fallback provider..."
        );
    }

    #[test]
    fn backend_identity_scopes() {
        let a = Route::new("custom", "m", "http://h/v1");
        let b = Route::new("ollama-box", "m", "http://h/v1/");
        assert!(same_backend(&a, &b, FailureScope::Model));
        // Two first-class registry providers on one host are distinct credential surfaces.
        assert!(!same_backend(
            &Route::new("deepseek", "m", "http://h"),
            &Route::new("zai", "m", "http://h"),
            FailureScope::Model
        ));
        assert!(!same_backend(
            &Route::new("x", "m", "http://a"),
            &Route::new("x", "m", "http://b"),
            FailureScope::Model
        ));
        assert!(same_backend(
            &Route::new("x", "m2", ""),
            &Route::new("x", "m", ""),
            FailureScope::Credential
        ));
        assert!(same_backend(
            &Route::new("", "m2", "http://a"),
            &Route::new("y", "m", "http://a"),
            FailureScope::Endpoint
        ));
    }
}
