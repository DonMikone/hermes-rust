//! Context compression (`agent/context_compressor*.py`, `agent/conversation_compression*.py`): thresholds and
//! anti-thrash gates, the tool-result prune, the head/summary/tail window, the single summary call with its
//! failure ladder and deterministic fallback, assembly, and the durable commit (in place or rotated lineage).
//!
//! The loop owns one [`Compressor`] per session: it asks [`Compressor::should_compress`] with its prompt
//! estimate, runs [`Compressor::compress`], persists the result with [`store::commit`], then rebuilds the
//! system prompt (append [`COMPRESSION_NOTE`]), fires `post_compaction` and feeds real usage back through
//! [`Compressor::update_from_usage`].
//!
//! ponytail: skipped upstream machinery, each with its upgrade path —
//! micro-compaction and `prepare_ahead` (opt-in, cache-breaking; port `micro_compaction.py`),
//! proactive prune (`proactive_prune_tokens`, default 0), byte-exact archive offload of pruned results
//! (`tools/results.py` archive), Codex/Responses native compaction (provider out of scope), memory-provider
//! context (`on_pre_compress`; memory plugins out), stall-pinned fallback routes (the aux client already walks
//! `auxiliary.compression.fallback_chain`), native-Anthropic tail pricing and the attempt fences/workers.

pub mod manual;
pub mod prompt;
pub mod prune;
pub mod store;
pub mod text;
pub mod turns;

use futures::future::BoxFuture;
use hermes_llm::Message;
use hermes_llm::auxiliary::{AuxRequest, AuxResponse};
use hermes_llm::error::{ApiError, ClassifiedError, ClassifyCtx, FailoverReason, classify};
use hermes_llm::transport::LlmError;
use serde_json::Value;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use text::*;
pub use text::{
    COMPRESSION_NOTE, SUMMARY_END_MARKER, SUMMARY_PREFIX, estimate_messages_tokens,
    estimate_request_tokens, estimate_tokens,
};
use turns::*;

// ── user-visible status strings (`conversation_compression.py`) ──────────────────────────────

pub const COMPACTION_STATUS: &str =
    "🗜️ Compacting context — summarizing earlier conversation so I can continue...";
pub const COMPACTION_HEARTBEAT_STATUS: &str =
    "🗜️ Compacting context — still summarizing earlier conversation so I can continue...";
pub const COMPACTION_DONE_STATUS: &str = "✓ Context compaction complete — continuing turn...";
pub const COMPRESSION_REFUSED_WOULD_GROW_WARNING: &str = "⚠️ Compression refused: the generated summary would have GROWN the conversation instead of shrinking it. No messages were dropped — conversation continues unchanged.";

/// `🗜️ Context too large (~{tokens:,} tokens) — compressing ({attempt}/{cap})...`
pub fn retry_too_large_status(tokens: usize, attempt: usize, cap: usize) -> String {
    format!(
        "🗜️ Context too large (~{} tokens) — compressing ({attempt}/{cap})...",
        commas(tokens as i64)
    )
}
/// `📦 Preflight compression: ~{tokens:,} tokens >= {threshold:,} threshold. This may take a moment.`
pub fn preflight_status(tokens: usize, threshold: usize) -> String {
    format!(
        "📦 Preflight compression: ~{} tokens >= {} threshold. This may take a moment.",
        commas(tokens as i64),
        commas(threshold as i64)
    )
}
/// `💤 Resumed after {idle_seconds}s idle — compacting ~{tokens:,} tokens before continuing.`
pub fn idle_compaction_status(idle_seconds: u64, tokens: usize) -> String {
    format!(
        "💤 Resumed after {idle_seconds}s idle — compacting ~{} tokens before continuing.",
        commas(tokens as i64)
    )
}
/// `⚠ Context is over the compression threshold ... ({reason}) ...`
pub fn overflow_blocked_warning(tokens: usize, threshold: usize, reason: &str) -> String {
    format!(
        "⚠ Context is over the compression threshold (~{} tokens >= {}) but compression is currently blocked ({reason}). The model may stop responding. Run /new to start a fresh session or /compress to retry immediately.",
        commas(tokens as i64),
        commas(threshold as i64)
    )
}
/// `⚠️  Session compressed {n} times — accuracy may degrade. Consider /new to start fresh.`
pub fn repeated_compression_warning(count: u32) -> Option<String> {
    (count >= 2).then(|| format!("⚠️  Session compressed {count} times — accuracy may degrade. Consider /new to start fresh."))
}
/// `compression_aborted_warning`.
pub fn compression_aborted_warning(summary_error: Option<&str>) -> String {
    format!(
        "⚠ Compression aborted: {}. No messages were dropped — conversation continues unchanged. Run /compress to retry, or /new to start a fresh session.",
        summary_error.unwrap_or("unknown error")
    )
}

// ── constants ─────────────────────────────────────────────────────────────────────────────

const MIN_SUMMARY_TOKENS: usize = 2000;
const SUMMARY_RATIO: f64 = 0.20;
const SUMMARY_TOKENS_CEILING: usize = 10_000;
const LEAN_TAIL_FLOOR_TOKENS: usize = 10_000;
const LEAN_TAIL_CAP_TOKENS: usize = 25_000;
const TAIL_MAX_CONTEXT_FRACTION: f64 = 0.20;
const TAIL_MAX_THRESHOLD_FRACTION: f64 = 0.50;
const MAX_TAIL_MESSAGE_FLOOR: usize = 8;
const SMALL_CTX_WINDOW_LIMIT: u64 = 512_000;
const SMALL_CTX_THRESHOLD_PERCENT: f64 = 0.75;
const MIN_CTX_TRIGGER_RATIO: f64 = 0.85;
const ANTI_THRASH_RECOVERY_SECONDS: f64 = 300.0;
const STRUCTURAL_NO_OP_BACKOFF_SECONDS: f64 = 300.0;
const SUMMARY_FAILURE_COOLDOWN_SECONDS: f64 = 600.0;
const TIMEOUT_COOLDOWN_LADDER: [f64; 3] = [60.0, 300.0, 900.0];
const CONSECUTIVE_OVERLOAD_ABORT_ESCALATION: u32 = 3;
const FEASIBILITY_SKIP_MIDDLE_FRACTION: f64 = 0.10;
const RESTART_HANDOFF_PROBE_EXTRA_MESSAGES: usize = 4;
pub const SPLIT_FAILURE_COOLDOWN_SECONDS: f64 = 60.0;
const SUMMARY_MISSING_CREDENTIAL_MARKERS: [&str; 3] = [
    "no api key was found",
    "no api key found",
    "no credentials were found",
];
const SUMMARY_PERMANENT_QUOTA_MARKERS: [&str; 7] = [
    "insufficient_quota",
    "quota exceeded",
    "quota_exceeded",
    "out of funds",
    "out of credits",
    "out of credit",
    "out of extra usage",
];

/// Terminal summary failures that abort compression (`_TERMINAL_SUMMARY_FAILURES`, precedence order).
const TERMINAL_FAILURES: [(Terminal, &str, &str); 6] = [
    (
        Terminal::Auth,
        "summary_auth_failure",
        "Summary generation failed with a terminal access or quota error — aborting compression. %d message(s) preserved unchanged; the session was NOT rotated. Check the provider credential, permission, quota, or inference endpoint, then retry with /compress or start fresh with /new.",
    ),
    (
        Terminal::Network,
        "summary_network_failure",
        "Summary generation failed with a network/connection error — aborting compression. %d message(s) preserved unchanged; the session was NOT rotated. This is transient: retry with /compress once connectivity recovers, or continue the conversation as-is.",
    ),
    (
        Terminal::Truncated,
        "summary_truncated_failure",
        "Summary generation failed (output hit the token cap; summary is incomplete) — aborting compression. %d message(s) preserved unchanged; the session was NOT rotated. A truncated summary would silently lose context: retry with /compress, or raise the summarizer's output budget.",
    ),
    (
        Terminal::Empty,
        "summary_empty_content_failure",
        "Summary generation failed (LLM returned empty content) — aborting compression. %d message(s) preserved unchanged; the session was NOT rotated. This indicates upstream provider degradation: retry with /compress once the provider recovers, or continue the conversation as-is.",
    ),
    (
        Terminal::Overload,
        "summary_overload_failure",
        "Summary generation failed because the provider is overloaded — aborting compression. %d message(s) preserved unchanged; the session was NOT rotated. Retry with /compress once capacity recovers, or continue the conversation as-is.",
    ),
    (
        Terminal::Server,
        "summary_server_failure",
        "Summary generation failed with a provider server error — aborting compression. %d message(s) preserved unchanged; the session was NOT rotated. Retry with /compress once the provider recovers, or continue the conversation as-is.",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Terminal {
    Auth,
    Network,
    Truncated,
    Empty,
    Overload,
    Server,
}

// ── settings ──────────────────────────────────────────────────────────────────────────────

/// `compression.tail_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailMode {
    /// Small clamped recency tail; continuity rides the summary.
    Lean,
    /// `target_ratio × threshold` tail.
    Legacy,
}

/// The parsed `compression` config section (`agent_init._parse_compression_config`).
#[derive(Debug, Clone)]
pub struct Settings {
    pub enabled: bool,
    pub threshold: f64,
    pub threshold_tokens: Option<u64>,
    pub target_ratio: f64,
    pub tail_mode: TailMode,
    pub protect_first_n: usize,
    pub protect_last_n: usize,
    pub min_tail_user_messages: usize,
    pub max_attempts: u32,
    pub abort_on_summary_failure: bool,
    pub in_place: bool,
    pub checkpoint_required: bool,
    pub progress_notices: bool,
    /// `(key, threshold)`; key = model substring, optionally `provider:` scoped.
    pub model_thresholds: Vec<(String, f64)>,
    pub idle_compact_after_seconds: u64,
    /// `auxiliary.compression.model`: a distinct summary model earns one main-model retry.
    pub summary_model: String,
    /// Total wait for one summary call (`resolve_context_compression_timeouts` ceiling).
    pub summary_timeout: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: true,
            threshold: 0.50,
            threshold_tokens: None,
            target_ratio: 0.20,
            tail_mode: TailMode::Lean,
            protect_first_n: 3,
            protect_last_n: 20,
            min_tail_user_messages: 1,
            max_attempts: 3,
            abort_on_summary_failure: false,
            in_place: true,
            checkpoint_required: false,
            progress_notices: false,
            model_thresholds: vec![],
            idle_compact_after_seconds: 0,
            summary_model: String::new(),
            summary_timeout: Duration::from_secs(600),
        }
    }
}

fn cfg_flag(v: Option<&Value>, default: bool) -> bool {
    let s = match v {
        None => return default,
        Some(Value::Bool(b)) => {
            if *b {
                "true".into()
            } else {
                "false".into()
            }
        }
        Some(v) => hermes_tools::pyjson::py_str(v),
    };
    matches!(s.to_lowercase().as_str(), "true" | "1" | "yes")
}

fn truthy_default(v: Option<&Value>, default: bool) -> bool {
    match v {
        None | Some(Value::Null) => default,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(
            s.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on" | "y"
        ),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(_) => default,
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

impl Settings {
    /// Parse `compression.*` (+ `auxiliary.compression.{model,timeout}`) from the merged config.
    pub fn from_config(config: &hermes_core::Config) -> Self {
        let empty = serde_json::Map::new();
        let c = config
            .get("compression")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let d = Settings::default();
        let int = |k: &str, default: i64| num(c.get(k)).map_or(default, |f| f as i64);
        let max_attempts = match int("max_attempts", 3) {
            n if n < 1 => 3,
            n => n.min(10),
        } as u32;
        let threshold_tokens = match c.get("threshold_tokens") {
            None | Some(Value::Null) => None,
            v => num(v).filter(|f| *f > 0.0).map(|f| f as u64),
        };
        let model_thresholds = c
            .get("model_thresholds")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                    .collect()
            })
            .unwrap_or_default();
        let aux = config.get("auxiliary.compression");
        let aux_timeout = aux
            .and_then(|a| num(a.get("timeout")))
            .unwrap_or(hermes_llm::auxiliary::DEFAULT_AUX_TIMEOUT);
        let aux_budget = aux_timeout.max(hermes_llm::auxiliary::COMPRESSION_TIMEOUT_FLOOR);
        let mut idle = num(c.get("context_timeout_seconds")).unwrap_or(120.0);
        let mut ceiling = num(c.get("context_total_ceiling_seconds"))
            .filter(|f| *f > 0.0)
            .unwrap_or(600.0);
        if idle > 0.0 {
            ceiling = ceiling.max(idle).max(aux_budget);
            idle = idle.max(aux_budget.min(ceiling));
        }
        let _ = idle;
        Settings {
            enabled: cfg_flag(c.get("enabled"), true),
            threshold: num(c.get("threshold")).unwrap_or(d.threshold),
            threshold_tokens,
            target_ratio: num(c.get("target_ratio")).unwrap_or(0.20).clamp(0.10, 0.80),
            tail_mode: match c
                .get("tail_mode")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_lowercase())
            {
                Some(s) if s == "legacy" => TailMode::Legacy,
                _ => TailMode::Lean,
            },
            protect_first_n: int("protect_first_n", 3).max(0) as usize,
            protect_last_n: int("protect_last_n", 20).max(0) as usize,
            min_tail_user_messages: int("min_tail_user_messages", 1).max(1) as usize,
            max_attempts,
            abort_on_summary_failure: cfg_flag(c.get("abort_on_summary_failure"), false),
            in_place: truthy_default(c.get("in_place"), true),
            checkpoint_required: truthy_default(c.get("checkpoint_required"), false),
            progress_notices: truthy_default(c.get("progress_notices"), false),
            model_thresholds,
            idle_compact_after_seconds: int("idle_compact_after_seconds", 0).max(0) as u64,
            summary_model: aux
                .and_then(|a| a.get("model"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string(),
            summary_timeout: Duration::from_secs_f64(ceiling.max(0.001)),
        }
    }
}

/// `resolve_model_threshold`: longest matching `model_thresholds` key wins; a `provider:`-scoped key outranks
/// a bare one of the same substring.
pub fn resolve_model_threshold(
    model: &str,
    thresholds: &[(String, f64)],
    default: f64,
    provider: &str,
) -> f64 {
    if thresholds.is_empty() || model.is_empty() {
        return default;
    }
    let provider = provider.trim().to_lowercase();
    let rank = |key: &str| -> Option<(usize, u8)> {
        match key.split_once(':') {
            None => model.contains(key).then_some((key.chars().count(), 0)),
            Some((scope, sub)) => (scope.trim().to_lowercase() == provider && model.contains(sub))
                .then_some((sub.chars().count(), 1)),
        }
    };
    thresholds
        .iter()
        .filter_map(|(k, v)| rank(k).map(|r| (r, *v)))
        .fold(
            None,
            |best: Option<((usize, u8), f64)>, (r, v)| match best {
                Some((br, _)) if br >= r => best,
                _ => Some((r, v)),
            },
        )
        .map_or(default, |(_, v)| v)
}

/// The main runtime the compressor sizes itself against.
#[derive(Debug, Clone, Default)]
pub struct ModelInfo {
    pub model: String,
    pub provider: String,
    pub context_length: u64,
    /// Output reservation (`max_tokens`); `None`/0 = no reservation.
    pub max_tokens: Option<u64>,
}

// ── the summary call seam ─────────────────────────────────────────────────────────────────

/// One summary request. `use_main` asks for the main runtime instead of `auxiliary.compression` routing
/// (the one-shot retry after a distinct summary model failed).
#[derive(Debug, Clone)]
pub struct SummaryCall {
    pub request: AuxRequest,
    pub use_main: bool,
}

/// The loop's bridge to `hermes_llm::auxiliary::call(ctx, "compression", ...)`.
pub type Summarizer =
    Arc<dyn Fn(SummaryCall) -> BoxFuture<'static, Result<AuxResponse, LlmError>> + Send + Sync>;

/// Per-call compression options.
#[derive(Clone)]
pub struct Request<'a> {
    pub summarizer: &'a Summarizer,
    pub focus_topic: Option<&'a str>,
    /// Manual `/compress`: clears the failure cooldown and bypasses the pre-LLM skips.
    pub force: bool,
    /// Provider-proven overflow: one real summary attempt even while cooled down.
    pub bypass_cooldown: bool,
    /// The prompt-token figure that triggered this attempt (logs only).
    pub current_tokens: Option<usize>,
    /// `YYYY-MM-DD` for the temporal-anchoring rule (empty: omitted).
    pub today: String,
}

/// What [`Compressor::compress`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum OutcomeKind {
    /// A new transcript to commit.
    Compressed,
    /// Nothing eligible (`failure_class`); messages unchanged except blank echoes dropped.
    NoOp(&'static str),
    /// Summary failed terminally (or `abort_on_summary_failure`); messages unchanged. Carries the warning.
    Aborted {
        failure_class: &'static str,
        warning: String,
    },
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub kind: OutcomeKind,
    pub messages: Vec<Message>,
    pub used_fallback: bool,
    pub feasibility_skip: bool,
    /// Messages the deterministic fallback dropped.
    pub dropped_count: usize,
    pub summary_error: Option<String>,
    pub savings_pct: f64,
}

impl Outcome {
    pub fn made_progress(&self) -> bool {
        self.kind == OutcomeKind::Compressed
    }
}

// ── failure classification ────────────────────────────────────────────────────────────────

enum Fail {
    Llm(LlmError),
    /// A RuntimeError raised by the summary path itself (empty/refusal/truncated/provenance).
    Runtime(String),
    Timeout(String),
}

impl Fail {
    fn text(&self) -> String {
        match self {
            Fail::Llm(e) => e.to_string(),
            Fail::Runtime(s) | Fail::Timeout(s) => s.clone(),
        }
    }
}

#[derive(Default)]
struct FailureKind {
    model_not_found: bool,
    timeout: bool,
    json_decode: bool,
    streaming_closed: bool,
    empty_content: bool,
    truncated: bool,
    overloaded: bool,
    server_error: bool,
}

impl FailureKind {
    fn fallback_reason(&self) -> &'static str {
        [
            (self.json_decode, "returned invalid JSON"),
            (
                self.truncated,
                "returned a truncated summary (output token cap)",
            ),
            (self.empty_content, "returned empty content"),
            (self.overloaded, "was overloaded"),
            (self.model_not_found, "unavailable"),
            (self.streaming_closed, "closed stream prematurely"),
            (self.timeout, "timed out"),
            (self.server_error, "returned a server error"),
        ]
        .into_iter()
        .find_map(|(f, r)| f.then_some(r))
        .unwrap_or("failed")
    }
}

fn verdict_of(e: &Fail, model: &str, provider: &str) -> (ClassifiedError, Option<u16>) {
    let api = match e {
        Fail::Llm(e) => ApiError::from_llm(e),
        Fail::Runtime(s) => ApiError {
            text: s.clone(),
            error_type: "RuntimeError".into(),
            ..Default::default()
        },
        Fail::Timeout(s) => ApiError {
            text: s.clone(),
            error_type: "TimeoutError".into(),
            os_error: true,
            ..Default::default()
        },
    };
    let status = api.status;
    (
        classify(
            &api,
            &ClassifyCtx {
                provider,
                model,
                ..Default::default()
            },
        ),
        status,
    )
}

fn classify_failure(e: &Fail, v: &ClassifiedError, status: Option<u16>) -> FailureKind {
    let err = e.text().to_lowercase();
    let runtime = matches!(e, Fail::Runtime(_));
    FailureKind {
        model_not_found: matches!(status, Some(404 | 503))
            || ["model_not_found", "does not exist", "no available channel"]
                .iter()
                .any(|m| err.contains(m)),
        timeout: matches!(status, Some(408 | 429 | 502 | 504))
            || matches!(e, Fail::Timeout(_))
            || err.contains("timeout")
            || err.contains("timed out"),
        json_decode: err.contains("expecting value"),
        streaming_closed: v.reason == FailoverReason::SslCertVerification
            || hermes_tools::pyjson::truthy(v.error_context.get("transport"))
            || matches!(e, Fail::Llm(LlmError::Transport(_))),
        empty_content: runtime
            && [
                "empty content",
                "refusal content",
                "llm returned none response",
                "llm returned invalid response",
            ]
            .iter()
            .any(|m| err.contains(m)),
        truncated: runtime && err.contains("finish_reason=length"),
        overloaded: v.reason == FailoverReason::Overloaded
            || ["overloaded", "at capacity", "over capacity"]
                .iter()
                .any(|m| err.contains(m)),
        server_error: v.reason == FailoverReason::ServerError,
    }
}

fn is_access_or_quota_error(e: &Fail, v: &ClassifiedError, status: Option<u16>) -> bool {
    if v.reason == FailoverReason::RateLimit {
        return false;
    }
    if matches!(
        v.reason,
        FailoverReason::Auth | FailoverReason::AuthPermanent
    ) {
        return true;
    }
    let err = e.text().to_lowercase();
    SUMMARY_MISSING_CREDENTIAL_MARKERS
        .iter()
        .any(|m| err.contains(m))
        || matches!(status, Some(401..=403))
        || SUMMARY_PERMANENT_QUOTA_MARKERS
            .iter()
            .any(|m| err.contains(m))
}

fn short_error_text(text: &str) -> String {
    let t = text.trim();
    if t.chars().count() <= 220 {
        t.to_string()
    } else {
        format!("{}...", head(t, 217).trim_end())
    }
}

// ── handoff scan ──────────────────────────────────────────────────────────────────────────

struct HandoffScan {
    turns: Vec<Message>,
    summary_indices: HashSet<usize>,
    tail_start: usize,
    previous_summary_before: Option<String>,
}

// ── the compressor ────────────────────────────────────────────────────────────────────────

/// Per-session compression state (`ContextCompressor`).
pub struct Compressor {
    pub settings: Settings,
    model: ModelInfo,
    threshold_percent: f64,
    threshold_tokens: usize,
    tail_token_budget: usize,
    max_summary_tokens: usize,
    pub compression_count: u32,
    previous_summary: Option<String>,
    summary_has_user_turn: Option<bool>,
    summary_model_fallen_back: bool,
    last_summary_error: Option<String>,
    consecutive_timeout_failures: usize,
    consecutive_truncation_failures: usize,
    consecutive_overload_aborts: u32,
    overload_degraded: bool,
    terminal: HashSet<Terminal>,
    summary_failure_cooldown_until: f64,
    structural_no_op_backoff_until: f64,
    structural_no_op_len: usize,
    ineffective_compression_count: u32,
    anti_thrash_recovery_deadline: f64,
    fallback_compression_streak: u32,
    fallback_probe_at: f64,
    verify_compaction_cleared_threshold: bool,
    /// The provider's last real prompt count (`last_prompt_tokens`); -1 right after a compaction.
    pub last_prompt_tokens: i64,
    awaiting_real_usage: bool,
    /// Durable binding (`bind_session_state`).
    durable: Option<(Arc<hermes_state::Store>, String)>,
    /// Session id for lean recovery pointers.
    pub session_id: String,
    /// Delegated children never decay their first user turn (`pin_task_turn`).
    pub pin_task_turn: bool,
}

fn now() -> f64 {
    hermes_state::now()
}

impl Compressor {
    pub fn new(settings: Settings, model: ModelInfo) -> Self {
        let mut c = Compressor {
            settings,
            model: ModelInfo::default(),
            threshold_percent: 0.0,
            threshold_tokens: 0,
            tail_token_budget: 0,
            max_summary_tokens: 0,
            compression_count: 0,
            previous_summary: None,
            summary_has_user_turn: None,
            summary_model_fallen_back: false,
            last_summary_error: None,
            consecutive_timeout_failures: 0,
            consecutive_truncation_failures: 0,
            consecutive_overload_aborts: 0,
            overload_degraded: false,
            terminal: HashSet::new(),
            summary_failure_cooldown_until: 0.0,
            structural_no_op_backoff_until: 0.0,
            structural_no_op_len: 0,
            ineffective_compression_count: 0,
            anti_thrash_recovery_deadline: 0.0,
            fallback_compression_streak: 0,
            fallback_probe_at: 0.0,
            verify_compaction_cleared_threshold: false,
            last_prompt_tokens: 0,
            awaiting_real_usage: false,
            durable: None,
            session_id: String::new(),
            pin_task_turn: false,
        };
        c.update_model(model);
        c
    }

    /// `update_model`: re-derive the trigger, tail and summary budgets for a (new) main runtime.
    pub fn update_model(&mut self, model: ModelInfo) {
        let runtime_changed =
            model.model != self.model.model || model.provider != self.model.provider;
        let first = self.model.model.is_empty() && self.model.context_length == 0;
        self.model = model;
        let ctx = self.model.context_length;
        let base = resolve_model_threshold(
            &self.model.model,
            &self.settings.model_thresholds,
            self.settings.threshold,
            &self.model.provider,
        );
        self.threshold_percent = effective_threshold_percent(ctx, base);
        let mut threshold =
            compute_threshold_tokens(ctx, self.threshold_percent, self.max_tokens());
        if let Some(cap) = self.settings.threshold_tokens.filter(|c| *c > 0) {
            threshold = threshold.min(cap.min(ctx) as usize);
        }
        self.threshold_tokens = threshold;
        let mut budget = match self.settings.tail_mode {
            TailMode::Lean => lean_tail_budget(ctx as usize, threshold),
            TailMode::Legacy => (threshold as f64 * self.settings.target_ratio) as usize,
        };
        if ctx > 0 {
            budget = budget.min((ctx as f64 * TAIL_MAX_CONTEXT_FRACTION) as usize);
        }
        self.tail_token_budget = budget.max(1);
        self.max_summary_tokens = ((ctx as f64 * 0.05) as usize).min(SUMMARY_TOKENS_CEILING);
        if first {
            return;
        }
        self.last_prompt_tokens = 0;
        self.record_ineffective_verdict(0);
        if runtime_changed {
            self.fallback_compression_streak = 0;
            self.durable_set("compression_fallback_streak", Value::from(0));
            self.clear_failure_cooldown();
            self.reset_overload_aborts();
        }
        self.verify_compaction_cleared_threshold = false;
    }

    fn max_tokens(&self) -> Option<u64> {
        self.model.max_tokens.filter(|m| *m > 0)
    }

    pub fn model(&self) -> &ModelInfo {
        &self.model
    }
    pub fn threshold_tokens(&self) -> usize {
        self.threshold_tokens
    }
    pub fn threshold_percent(&self) -> f64 {
        self.threshold_percent
    }
    pub fn tail_token_budget(&self) -> usize {
        self.tail_token_budget
    }
    pub fn max_summary_tokens(&self) -> usize {
        self.max_summary_tokens
    }
    pub fn previous_summary(&self) -> Option<&str> {
        self.previous_summary.as_deref()
    }
    pub fn last_summary_error(&self) -> Option<&str> {
        self.last_summary_error.as_deref()
    }
    pub fn ineffective_compression_count(&self) -> u32 {
        self.ineffective_compression_count
    }
    pub fn fallback_compression_streak(&self) -> u32 {
        self.fallback_compression_streak
    }
    pub fn cooldown_remaining(&self) -> f64 {
        (self.summary_failure_cooldown_until - now()).max(0.0)
    }

    /// `on_session_reset`: per-session state cleared for /new, /reset and session end.
    pub fn reset_session(&mut self) {
        let fresh = Compressor::new(self.settings.clone(), self.model.clone());
        let durable = self.durable.take();
        *self = Compressor { durable, ..fresh };
    }

    // ── durable state (`DurableStateMixin`) ──

    /// `bind_session_state`: load the bound row's durable counters (streaks, strikes, deadline, cooldown).
    // ponytail: synchronous single-row SQLite reads/writes (sub-millisecond); move behind spawn_blocking
    // if the store ever sits on a slow filesystem.
    pub fn bind_session(&mut self, store: Arc<hermes_state::Store>, session_id: &str) {
        self.session_id = session_id.to_string();
        self.durable = Some((store, session_id.to_string()));
        let row = self.durable_row();
        let n = |k: &str| {
            row.as_ref()
                .and_then(|r| r.get(k))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .max(0.0)
        };
        self.fallback_compression_streak = n("compression_fallback_streak") as u32;
        self.ineffective_compression_count = n("compression_ineffective_count") as u32;
        self.anti_thrash_recovery_deadline = n("compression_recovery_deadline");
        self.consecutive_overload_aborts = n("compression_overload_streak") as u32;
        self.refresh_cooldown_from_row(row.as_ref());
    }

    fn durable_row(&self) -> Option<serde_json::Map<String, Value>> {
        let (store, sid) = self.durable.as_ref()?;
        let sid = sid.clone();
        store
            .read(|c| {
                let row = c.query_row(
                    "SELECT compression_failure_cooldown_until, compression_failure_error, compression_fallback_streak, \
                     compression_ineffective_count, compression_recovery_deadline, compression_overload_streak \
                     FROM sessions WHERE id = ?",
                    [sid],
                    |r| {
                        let mut m = serde_json::Map::new();
                        let f = |i: usize| r.get::<_, Option<f64>>(i).ok().flatten().map(Value::from).unwrap_or(Value::Null);
                        m.insert("compression_failure_cooldown_until".into(), f(0));
                        m.insert(
                            "compression_failure_error".into(),
                            r.get::<_, Option<String>>(1).ok().flatten().map(Value::from).unwrap_or(Value::Null),
                        );
                        m.insert("compression_fallback_streak".into(), f(2));
                        m.insert("compression_ineffective_count".into(), f(3));
                        m.insert("compression_recovery_deadline".into(), f(4));
                        m.insert("compression_overload_streak".into(), f(5));
                        Ok(m)
                    },
                );
                Ok(row.ok())
            })
            .ok()
            .flatten()
    }

    fn refresh_cooldown_from_row(&mut self, row: Option<&serde_json::Map<String, Value>>) {
        let Some(row) = row else { return };
        let until = row
            .get("compression_failure_cooldown_until")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let error = row
            .get("compression_failure_error")
            .and_then(Value::as_str)
            .map(str::to_string);
        let hygiene_only = error.as_deref().is_some_and(|e| {
            let e = e.trim().to_lowercase();
            [
                "session hygiene compression timed out",
                "hygiene compression deferred: turn-hold budget expired",
            ]
            .iter()
            .any(|m| e.contains(m))
        });
        if until > now() && !hygiene_only {
            self.summary_failure_cooldown_until = self.summary_failure_cooldown_until.max(until);
            self.last_summary_error = error;
        }
    }

    fn durable_set(&self, column: &'static str, value: Value) {
        let Some((store, sid)) = &self.durable else {
            return;
        };
        let v = match value {
            Value::Number(n)
                if n.as_f64() == Some(0.0) && column == "compression_recovery_deadline" =>
            {
                rusqlite::types::Value::Null
            }
            Value::Number(n) => match n.as_i64() {
                Some(i) => rusqlite::types::Value::Integer(i),
                None => rusqlite::types::Value::Real(n.as_f64().unwrap_or(0.0)),
            },
            _ => rusqlite::types::Value::Null,
        };
        let sql = format!("UPDATE sessions SET {column} = ? WHERE id = ?");
        if let Err(e) = store.write(|c| Ok(c.execute(&sql, rusqlite::params![v, sid])?)) {
            tracing::info!("{column} persist failed: {e}");
        }
    }

    // ── thresholds and gates ──

    /// `should_compress_info`: `(compress_now, blocked_reason)`.
    pub fn should_compress_info(&mut self, prompt_tokens: Option<usize>) -> (bool, Option<String>) {
        let tokens = prompt_tokens.map_or(self.last_prompt_tokens, |t| t as i64);
        if tokens < self.threshold_tokens as i64 {
            return (false, None);
        }
        if self.automatic_compression_blocked() {
            return (
                false,
                Some(self.block_reason().unwrap_or_else(|| "blocked".into())),
            );
        }
        (true, None)
    }

    /// `should_compress`: at or over the trigger and not blocked by cooldown/backoff/anti-thrash.
    pub fn should_compress(&mut self, prompt_tokens: Option<usize>) -> bool {
        self.settings.enabled && self.should_compress_info(prompt_tokens).0
    }

    fn block_reason(&self) -> Option<String> {
        let t = now();
        for (label, until) in [
            ("cooldown", self.summary_failure_cooldown_until),
            ("structural_backoff", self.structural_no_op_backoff_until),
        ] {
            if until - t > 0.0 {
                return Some(format!("{label}:{:.0}", until - t));
            }
        }
        self.tripped().then(|| "ineffective".into())
    }

    fn tripped(&self) -> bool {
        self.ineffective_compression_count >= 2
    }

    fn automatic_compression_blocked(&mut self) -> bool {
        if !self.blocked_locally() {
            return false;
        }
        let row = self.durable_row();
        if let Some(r) = &row {
            self.ineffective_compression_count = r
                .get("compression_ineffective_count")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .max(0.0) as u32;
        }
        self.refresh_cooldown_from_row(row.as_ref());
        self.blocked_locally()
    }

    fn blocked_locally(&mut self) -> bool {
        let t = now();
        if self.summary_failure_cooldown_until > t || self.structural_no_op_backoff_until > t {
            return true;
        }
        if self.tripped() {
            let d = self.anti_thrash_recovery_deadline;
            if d <= 0.0 || d - t > ANTI_THRASH_RECOVERY_SECONDS {
                self.set_recovery_deadline(t + ANTI_THRASH_RECOVERY_SECONDS);
            } else if t >= d {
                self.set_recovery_deadline(0.0);
                self.record_ineffective_verdict(1);
                tracing::info!(
                    "Anti-thrashing recovery: {ANTI_THRASH_RECOVERY_SECONDS:.0}s elapsed since the guard tripped — allowing one compaction probe (ineffective={} fallback={}).",
                    self.ineffective_compression_count,
                    self.fallback_compression_streak
                );
                return false;
            }
            tracing::warn!(
                "Compression skipped — repeated compaction attempts did not restore healthy context. ineffective={} fallback={}.",
                self.ineffective_compression_count,
                self.fallback_compression_streak
            );
            return true;
        }
        self.set_recovery_deadline(0.0);
        false
    }

    fn set_recovery_deadline(&mut self, d: f64) {
        if d != self.anti_thrash_recovery_deadline {
            self.anti_thrash_recovery_deadline = d;
            self.durable_set("compression_recovery_deadline", Value::from(d));
        }
    }

    fn record_ineffective_verdict(&mut self, count: u32) {
        if count != self.ineffective_compression_count {
            self.ineffective_compression_count = count;
            self.durable_set("compression_ineffective_count", Value::from(count));
        }
    }

    /// `update_from_response`: pair the provider's real prompt count with the armed compaction verdict.
    pub fn update_from_usage(&mut self, prompt_tokens: u64) {
        self.last_prompt_tokens = prompt_tokens as i64;
        if prompt_tokens > 0 {
            let over = prompt_tokens as usize >= self.threshold_tokens;
            if !over {
                self.record_ineffective_verdict(0);
            }
            if self.verify_compaction_cleared_threshold {
                if over {
                    let n = self.ineffective_compression_count + 1;
                    self.record_ineffective_verdict(n);
                    tracing::warn!(
                        "Compaction did not clear the threshold: {prompt_tokens} real tokens still >= {}. ineffective_compression_count={n}",
                        self.threshold_tokens
                    );
                } else {
                    self.record_ineffective_verdict(0);
                }
            }
        }
        self.verify_compaction_cleared_threshold = false;
        self.awaiting_real_usage = false;
    }

    /// `should_defer_preflight_to_real_usage`.
    pub fn should_defer_preflight_to_real_usage(&self, rough_tokens: usize) -> bool {
        rough_tokens >= self.threshold_tokens && self.awaiting_real_usage
    }

    /// `lift_structural_backoff_if_grown`.
    pub fn lift_structural_backoff_if_grown(&mut self, n_messages: usize) {
        if self.structural_no_op_backoff_until > 0.0 && n_messages > self.structural_no_op_len {
            self.structural_no_op_backoff_until = 0.0;
        }
    }

    /// `record_completed_compaction` (+ the post-commit re-arm of `_finish_compaction_boundary`).
    pub fn record_completed_compaction(&mut self, used_fallback: bool, feasibility_skip: bool) {
        self.last_prompt_tokens = -1;
        self.awaiting_real_usage = true;
        self.structural_no_op_backoff_until = 0.0;
        self.verify_compaction_cleared_threshold = true;
        if feasibility_skip {
            return;
        }
        if used_fallback {
            self.fallback_compression_streak += 1;
        } else {
            self.fallback_compression_streak = 0;
        }
        self.durable_set(
            "compression_fallback_streak",
            Value::from(self.fallback_compression_streak),
        );
        self.reset_overload_aborts();
    }

    /// `record_rejected_compaction`: one ineffective strike for a would-grow refusal.
    pub fn record_rejected_compaction(&mut self) {
        let n = self.ineffective_compression_count + 1;
        self.record_ineffective_verdict(n);
    }

    /// `_record_compression_failure_cooldown`: never shortens a longer live deadline (merge-max, durable).
    pub fn record_failure_cooldown(&mut self, seconds: f64, error: &str) {
        self.summary_failure_cooldown_until =
            self.summary_failure_cooldown_until.max(now() + seconds);
        self.last_summary_error = Some(error.to_string());
        if let Some((store, sid)) = &self.durable {
            let until = self.summary_failure_cooldown_until;
            let r = store.write(|c| {
                Ok(c.execute(
                    "UPDATE sessions SET compression_failure_cooldown_until = CASE WHEN compression_failure_cooldown_until IS NOT NULL  AND compression_failure_cooldown_until > ? THEN compression_failure_cooldown_until ELSE ? END, compression_failure_error = ? WHERE id = ?",
                    rusqlite::params![until, until, error, sid],
                )?)
            });
            if let Err(e) = r {
                tracing::warn!("record_compression_failure_cooldown({sid}) failed: {e}");
            }
        }
    }

    fn clear_failure_cooldown(&mut self) {
        self.summary_failure_cooldown_until = 0.0;
        self.last_summary_error = None;
        self.consecutive_timeout_failures = 0;
        self.consecutive_truncation_failures = 0;
        if let Some((store, sid)) = &self.durable {
            let _ = store.write(|c| {
                Ok(c.execute(
                    "UPDATE sessions SET compression_failure_cooldown_until = NULL, compression_failure_error = NULL WHERE id = ?",
                    [sid],
                )?)
            });
        }
    }

    fn reset_overload_aborts(&mut self) {
        self.consecutive_overload_aborts = 0;
        self.durable_set("compression_overload_streak", Value::from(0));
    }

    fn increment_overload_aborts(&mut self) {
        let durable = self.durable.as_ref().and_then(|(store, sid)| {
            store
                .write(|c| {
                    Ok(c.query_row(
                        "UPDATE sessions SET compression_overload_streak = compression_overload_streak + 1 WHERE id = ? RETURNING compression_overload_streak",
                        [sid],
                        |r| r.get::<_, i64>(0),
                    )
                    .ok())
                })
                .ok()
                .flatten()
        });
        self.consecutive_overload_aborts = match durable {
            Some(n) if n > 0 => n as u32,
            _ => self.consecutive_overload_aborts + 1,
        };
    }

    fn next_ladder(counter: &mut usize) -> f64 {
        *counter += 1;
        TIMEOUT_COOLDOWN_LADDER[(*counter).min(TIMEOUT_COOLDOWN_LADDER.len()) - 1]
    }

    // ── window planning ──

    fn effective_protect_first_n(&self, msgs: &[Message]) -> usize {
        if self.pin_task_turn {
            return 1;
        }
        if self.compression_count >= 1 || self.previous_summary.is_some() {
            return 0;
        }
        if !msgs.is_empty() && self.settings.protect_first_n > 0 {
            let start = (msgs[0].role == "system") as usize;
            let end = msgs
                .len()
                .min(start + self.settings.protect_first_n + RESTART_HANDOFF_PROBE_EXTRA_MESSAGES);
            if msgs[start..end].iter().any(is_summary_message) {
                return 0;
            }
        }
        self.settings.protect_first_n
    }

    fn protect_head_size(&self, msgs: &[Message]) -> usize {
        (msgs.first().is_some_and(|m| m.role == "system")) as usize
            + self.effective_protect_first_n(msgs)
    }

    fn tail_soft_ceiling(&self, budget: usize) -> usize {
        let mut c = (budget as f64 * 1.5) as usize;
        if self.model.context_length > 0 {
            c = c.min((self.model.context_length as f64 * TAIL_MAX_CONTEXT_FRACTION) as usize);
        }
        c.max(budget)
    }

    fn input_window(&self) -> usize {
        let ctx = self.model.context_length as usize;
        let eff = ctx as i64 - self.max_tokens().unwrap_or(0) as i64;
        if eff > 0 { eff as usize } else { ctx }
    }

    /// `_spared_pending_tool_round`.
    fn spared_pending_tool_round(&self, msgs: &[Message]) -> Range<usize> {
        let mut pending = prune::pending_tool_round(msgs);
        if !pending.is_empty() && pending.start > 0 && has_tool_calls(&msgs[pending.start - 1]) {
            pending = pending.start - 1..pending.end;
        }
        let hard_share = (self.input_window() as f64 * TAIL_MAX_CONTEXT_FRACTION) as usize;
        let cost: usize = pending
            .clone()
            .map(|i| msg_budget_tokens(&msgs[i], true))
            .sum();
        if cost <= hard_share { pending } else { 0..0 }
    }

    /// `_walk_tail_budget`.
    fn walk_tail_budget(
        msgs: &[Message],
        head_end: usize,
        ceiling: usize,
        min_tail: usize,
        cut_at_break: bool,
        price: &dyn Fn(usize) -> usize,
    ) -> (usize, usize) {
        let n = msgs.len();
        let (mut acc, mut cut) = (0, n);
        for i in (head_end..n).rev() {
            let t = price(i);
            if acc + t > ceiling && n - i >= min_tail {
                return (if cut_at_break { i } else { cut }, acc);
            }
            acc += t;
            cut = i;
        }
        (cut, acc)
    }

    fn row_pricer(msgs: &[Message]) -> impl Fn(usize) -> usize + '_ {
        let newest = msgs.iter().rposition(|m| m.role == "assistant");
        move |i| msg_budget_tokens(&msgs[i], Some(i) == newest)
    }

    fn align_forward(msgs: &[Message], mut i: usize) -> usize {
        while i < msgs.len() && msgs[i].role == "tool" {
            i += 1;
        }
        i
    }

    fn align_backward(msgs: &[Message], idx: usize) -> usize {
        if idx == 0 || idx >= msgs.len() {
            return idx;
        }
        match (0..idx).rev().find(|i| msgs[*i].role != "tool") {
            Some(c) if msgs[c].role == "assistant" && has_tool_calls(&msgs[c]) => c,
            _ => idx,
        }
    }

    fn last_real_user_idx(msgs: &[Message], head_end: usize) -> Option<usize> {
        (head_end..msgs.len())
            .rev()
            .find(|i| is_real_user_turn(&msgs[*i]))
    }

    fn last_assistant_idx(msgs: &[Message], head_end: usize) -> Option<usize> {
        let mut last_any = None;
        for i in (head_end..msgs.len()).rev() {
            let m = &msgs[i];
            if m.role != "assistant" || is_summary_message(m) {
                continue;
            }
            last_any.get_or_insert(i);
            let has_text = match &m.content {
                Some(Value::String(s)) => !s.trim().is_empty(),
                Some(Value::Array(p)) => p.iter().any(|p| {
                    p.get("text")
                        .or_else(|| p.get("content"))
                        .and_then(Value::as_str)
                        .is_some_and(|t| !t.trim().is_empty())
                }),
                _ => false,
            };
            if has_text {
                return Some(i);
            }
        }
        last_any
    }

    fn turn_pair_end(msgs: &[Message], user_idx: usize) -> usize {
        let idx = user_idx + 1;
        if idx >= msgs.len() || msgs[idx].role != "assistant" {
            return idx;
        }
        Self::align_forward(msgs, idx + 1)
    }

    fn ensure_last_user_in_tail(msgs: &[Message], cut: usize, head_end: usize) -> usize {
        let Some(u) = Self::last_real_user_idx(msgs, head_end).filter(|u| *u < cut) else {
            return cut;
        };
        let adjusted = u.max(head_end + 1);
        if adjusted > u {
            return Self::turn_pair_end(msgs, u).max(head_end + 1);
        }
        adjusted
    }

    fn reply_turn_start_candidates(msgs: &[Message], end_pos: usize, lower: usize) -> Vec<usize> {
        if msgs[end_pos + 1..]
            .iter()
            .filter(|m| is_real_user_turn(m))
            .count()
            > 1
        {
            return vec![end_pos];
        }
        let mut starts = vec![end_pos];
        for i in (lower..end_pos).rev() {
            let m = &msgs[i];
            if !matches!(m.role.as_str(), "assistant" | "tool") || is_summary_message(m) {
                break;
            }
            if m.role == "assistant" {
                if msgs[i + 1].role == "assistant" {
                    break;
                }
                if !text_of(m).trim().is_empty() {
                    starts.insert(0, i);
                }
            }
        }
        starts
    }

    fn ensure_last_assistant_in_tail(
        &self,
        msgs: &[Message],
        cut: usize,
        head_end: usize,
        allow_split: bool,
        soft: usize,
    ) -> usize {
        let Some(last) = Self::last_assistant_idx(msgs, head_end) else {
            return cut;
        };
        let price = Self::row_pricer(msgs);
        for anchor in Self::reply_turn_start_candidates(msgs, last, head_end) {
            if anchor >= cut {
                return cut;
            }
            let new_cut = Self::align_backward(msgs, anchor).max(head_end + 1);
            let oversized = new_cut < cut
                && allow_split
                && (new_cut..cut).any(|i| has_tool_calls(&msgs[i]))
                && (new_cut..cut).map(&price).sum::<usize>() > soft;
            if !oversized {
                return new_cut;
            }
        }
        cut
    }

    /// `tail_cut_progress_floor`.
    fn progress_floor(msgs: &[Message], head_end: usize, cut: usize) -> usize {
        let floor = head_end + 1;
        let Some(newest) = (head_end..msgs.len())
            .rev()
            .find(|i| is_summary_message(&msgs[*i]))
        else {
            return floor;
        };
        let upto = cut.max(newest + 1).min(msgs.len());
        if !msgs[head_end..upto].iter().all(is_summary_message) {
            return floor;
        }
        let raised = Self::align_forward(msgs, newest + 2);
        let last_user = Self::last_real_user_idx(msgs, newest + 1);
        if raised >= msgs.len() || last_user.is_some_and(|u| u < raised) {
            floor
        } else {
            raised
        }
    }

    /// `_find_tail_cut_by_tokens`.
    fn find_tail_cut(&self, msgs: &[Message], head_end: usize) -> usize {
        let budget = self.tail_token_budget;
        let n = msgs.len();
        let available = n.saturating_sub(head_end + 1);
        let floor = 3.max(self.settings.protect_last_n.min(MAX_TAIL_MESSAGE_FLOOR));
        let min_tail = if available > 1 {
            floor.min(3.max(available - 2)).min(available)
        } else {
            0
        };
        let soft = self.tail_soft_ceiling(budget);
        let walk_floor = if soft >= min_tail * msg_budget_tokens(&Message::default(), true) {
            0
        } else {
            min_tail
        };
        let base = Self::row_pricer(msgs);
        let newest_handoff = (head_end..n).rev().find(|i| is_summary_message(&msgs[*i]));
        let price = |i: usize| {
            if newest_handoff.is_some_and(|h| i <= h) {
                0
            } else {
                base(i)
            }
        };
        let (mut cut, acc) =
            Self::walk_tail_budget(msgs, head_end, soft, walk_floor, false, &price);
        if cut <= head_end && acc > 0 && acc <= soft {
            cut = Self::walk_tail_budget(msgs, head_end, budget, min_tail, true, &price).0;
        }
        let fallback_cut = n - min_tail;
        cut = cut.min(n - walk_floor.max(1));
        if cut <= head_end {
            cut = fallback_cut.max(head_end + 1);
        }
        cut = Self::align_backward(msgs, cut);
        let last_user = Self::last_real_user_idx(msgs, head_end);
        let user_cut = Self::ensure_last_user_in_tail(msgs, cut, head_end);
        let split = user_cut < cut
            && last_user.is_some_and(|u| {
                is_text_only(msgs[u].content.as_ref())
                    && msg_budget_tokens(&msgs[u], true) <= soft
                    && (u..cut).any(|i| has_tool_calls(&msgs[i]))
                    && Self::walk_tail_budget(
                        msgs,
                        user_cut,
                        soft,
                        0,
                        false,
                        &Self::row_pricer(msgs),
                    )
                    .0 > user_cut
            });
        if !split {
            cut = user_cut;
            cut = self.ensure_last_assistant_in_tail(msgs, cut, head_end, true, soft);
        }
        let users = self.settings.min_tail_user_messages;
        if users > 1 {
            let idx: Vec<usize> = (head_end..n)
                .rev()
                .filter(|i| is_real_user_turn(&msgs[*i]))
                .collect();
            if let Some(&nth) = idx.get(users.min(idx.len()).saturating_sub(1))
                && nth < cut
            {
                cut = nth.max(head_end + 1);
            }
        }
        n.min(Self::align_forward(
            msgs,
            cut.max(Self::progress_floor(msgs, head_end, cut)),
        ))
    }

    /// `_compress_window`.
    fn compress_window(&self, msgs: &[Message]) -> (usize, usize) {
        let start = Self::align_forward(msgs, self.protect_head_size(msgs));
        let mut end = self.find_tail_cut(msgs, start);
        if let Some(latest) = Self::last_real_user_idx(msgs, 0)
            && end == latest
        {
            let mut bridge: Option<usize> = latest.checked_sub(1);
            match bridge.map(|b| msgs[b].role.as_str()) {
                Some("tool") => bridge = Some(Self::align_backward(msgs, latest)),
                Some("assistant") => {}
                _ => bridge = None,
            }
            if let Some(b) = bridge
                && b >= Self::progress_floor(msgs, start, b)
            {
                end = b;
            }
        }
        (start, end)
    }

    /// `_drop_blank_echoes`: blank user echoes right after the latest actionable user turn.
    fn drop_blank_echoes(msgs: Vec<Message>) -> Vec<Message> {
        let Some(u) = Self::last_real_user_idx(&msgs, 0) else {
            return msgs;
        };
        let mut idx = u + 1;
        while idx < msgs.len() && is_blank_user_turn(&msgs[idx]) {
            idx += 1;
        }
        if idx == u + 1 || idx >= msgs.len() || msgs[idx].role != "assistant" {
            return msgs;
        }
        msgs.into_iter()
            .enumerate()
            .filter(|(i, _)| !(u + 1..idx).contains(i))
            .map(|(_, m)| m)
            .collect()
    }

    /// `_scan_window_handoffs`: rehydrate the previous summary from in-transcript handoffs.
    fn scan_handoffs(&mut self, msgs: &[Message], start: usize, end: usize) -> HandoffScan {
        let mut scan = HandoffScan {
            turns: msgs[start..end].to_vec(),
            summary_indices: HashSet::new(),
            tail_start: end,
            previous_summary_before: self.previous_summary.clone(),
        };
        let search = (msgs.first().is_some_and(|m| m.role == "system")) as usize;
        let hits: Vec<(usize, String)> = (search..msgs.len())
            .filter(|i| is_summary_message(&msgs[*i]))
            .map(|i| (i, strip_summary_prefix(&text_of(&msgs[i]))))
            .collect();
        let real_user = has_real_user_turn(msgs);
        let Some((idx, body)) = hits.last().cloned() else {
            self.previous_summary = None;
            self.summary_has_user_turn = Some(real_user);
            return scan;
        };
        if self.previous_summary.as_deref().is_none_or(str::is_empty) {
            let joined = hits
                .iter()
                .map(|(_, b)| b.as_str())
                .filter(|b| !b.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if !joined.is_empty() {
                self.previous_summary = Some(joined);
            }
        }
        let provenance = msgs[idx]
            .extra
            .get(COMPRESSED_SUMMARY_HAS_USER_TURN_KEY)
            .and_then(Value::as_bool);
        if real_user {
            self.summary_has_user_turn = Some(true);
        } else if let Some(p) = provenance {
            self.summary_has_user_turn = Some(p);
        } else if self.summary_has_user_turn.is_none() {
            self.summary_has_user_turn =
                Some(!(!body.is_empty() && body.contains(NO_USER_TASK_SENTINEL)));
        }
        scan.summary_indices = hits.iter().map(|(i, _)| *i).collect();
        let row = |i: usize| {
            if scan.summary_indices.contains(&i) {
                strip_handoff(&msgs[i])
            } else {
                Some(msgs[i].clone())
            }
        };
        let mut turns: Vec<Message> = (start..idx.max(start)).filter_map(row).collect();
        if let Some(r) = row(idx) {
            turns.push(r);
        }
        if idx + 1 < end {
            turns.extend(msgs[idx + 1..end].iter().cloned());
        }
        scan.turns = turns;
        if idx >= end {
            scan.tail_start = idx + 1;
        }
        scan
    }

    fn structural_no_op(
        &mut self,
        reason: &'static str,
        n: usize,
        messages: Vec<Message>,
    ) -> Outcome {
        self.structural_no_op_backoff_until = now() + STRUCTURAL_NO_OP_BACKOFF_SECONDS;
        self.structural_no_op_len = n;
        tracing::warn!(
            "Compression skipped ({reason}): retrying in {STRUCTURAL_NO_OP_BACKOFF_SECONDS:.0}s (structural no-op backoff)"
        );
        Outcome {
            kind: OutcomeKind::NoOp(reason),
            messages,
            used_fallback: false,
            feasibility_skip: false,
            dropped_count: 0,
            summary_error: None,
            savings_pct: 0.0,
        }
    }

    /// `compress`: summarize the middle turns into one handoff; head and token-budget tail stay verbatim.
    pub async fn compress(&mut self, input: &[Message], req: &Request<'_>) -> Outcome {
        if req.force {
            self.clear_failure_cooldown();
            self.structural_no_op_backoff_until = 0.0;
        }
        let n = input.len();
        let min_needed = self.protect_head_size(input) + 4;
        if n <= min_needed {
            return self.structural_no_op("insufficient_messages", n, input.to_vec());
        }
        let spare_pending = !self.spared_pending_tool_round(input).is_empty();
        let canonical = Self::drop_blank_echoes(input.to_vec());
        // Phases 1-2: prune a working copy and plan the window on it.
        let mut working = input.to_vec();
        let pruned = {
            let spared = self.spared_pending_tool_round(&working);
            let budget = self.tail_token_budget;
            let count = self.settings.protect_last_n;
            let boundary = |msgs: &[Message]| prune_boundary(msgs, count, budget);
            let price = |msgs: &[Message], i: usize| msg_budget_tokens(&msgs[i], true);
            prune::prune_old_tool_results(
                &mut working,
                &prune::PruneCtx {
                    protect_tail_count: count,
                    protect_tail_tokens: budget,
                    soft_ceiling: self.tail_soft_ceiling(budget),
                    spared,
                    price: &price,
                    boundary: &boundary,
                },
            )
        };
        if pruned > 0 {
            tracing::info!("Pre-compression: pruned {pruned} old tool result(s)");
        }
        let mut plan = Self::drop_blank_echoes(working);
        let n = plan.len();
        let (start, end) = self.compress_window(&plan);
        if start >= end {
            return self.structural_no_op("no_compressible_window", n, canonical);
        }
        let view = summary_view(&plan, &canonical, start, end);
        let scan = self.scan_handoffs(&view, start, end);
        if scan.turns.is_empty() {
            return self.structural_no_op("empty_post_handoff_window", n, canonical);
        }
        tracing::info!(
            "Context compression triggered ({} tokens >= {} threshold); summarizing turns {}-{} ({} turns), protecting {} head + {} tail messages",
            req.current_tokens.unwrap_or(0),
            self.threshold_tokens,
            start + 1,
            end,
            scan.turns.len(),
            start,
            n - scan.tail_start
        );
        let mut feasibility_skip = false;
        if !req.force {
            feasibility_skip = self.fallback_streak_skip() || self.feasibility_skip(&scan.turns);
        }
        let mut summary = None;
        let mut summary_error = None;
        if !feasibility_skip {
            let focus = req
                .focus_topic
                .map(str::to_string)
                .or_else(|| prompt::derive_auto_focus_topic(&view));
            summary = self
                .generate_summary(&scan.turns, focus.as_deref(), req, false)
                .await;
            if summary.is_none()
                && let Some((class, warning)) = self.abort_on_failure(end - start, &scan)
            {
                return Outcome {
                    kind: OutcomeKind::Aborted {
                        failure_class: class,
                        warning,
                    },
                    messages: canonical,
                    used_fallback: false,
                    feasibility_skip: false,
                    dropped_count: 0,
                    summary_error: self.last_summary_error.clone(),
                    savings_pct: 0.0,
                };
            }
            summary_error = self.last_summary_error.clone();
        }
        let used_fallback = summary.is_none();
        let summary = match summary {
            Some(s) => s,
            None => {
                let reason = if feasibility_skip {
                    None
                } else {
                    self.last_summary_error.clone()
                };
                let s = prompt::static_fallback_summary(
                    &scan.turns,
                    reason.as_deref(),
                    self.previous_summary.as_deref(),
                    self.settings.tail_mode == TailMode::Lean,
                    &self.session_id,
                );
                self.previous_summary = Some(strip_summary_prefix(&s));
                s
            }
        };
        // Phase 4: lean tail demotion, then assembly from the pruned plan.
        if self.settings.tail_mode == TailMode::Lean {
            let demoted = prune::demote_stale_tail_tools(&mut plan, end, &self.session_id);
            if demoted > 0 {
                tracing::info!("Lean tail: demoted {demoted} stale tool result(s)");
            }
        }
        let compressed = self.assemble(&plan, start, end, &scan, summary);
        let messages = self.finalize(compressed, &canonical, spare_pending);
        let pre = estimate_messages_tokens(&canonical);
        let saved = pre as f64 - estimate_messages_tokens(&messages) as f64;
        let savings_pct = if pre > 0 {
            saved / pre as f64 * 100.0
        } else {
            0.0
        };
        tracing::info!(
            "Compressed: {} -> {} messages (~{saved:.0} tokens saved, {savings_pct:.0}%); compression #{} complete",
            canonical.len(),
            messages.len(),
            self.compression_count
        );
        Outcome {
            kind: OutcomeKind::Compressed,
            messages,
            used_fallback,
            feasibility_skip,
            dropped_count: if used_fallback { end - start } else { 0 },
            summary_error,
            savings_pct,
        }
    }

    /// `has_content_to_compress`.
    pub fn has_content_to_compress(&self, msgs: &[Message]) -> bool {
        let start = Self::align_forward(msgs, self.protect_head_size(msgs));
        start < self.find_tail_cut(msgs, start)
    }

    fn fallback_streak_skip(&mut self) -> bool {
        if self.fallback_compression_streak < 2 {
            self.fallback_probe_at = 0.0;
            return false;
        }
        let t = now();
        if self.fallback_probe_at > 0.0 && t >= self.fallback_probe_at {
            self.fallback_probe_at = 0.0;
            return false;
        }
        if self.fallback_probe_at <= 0.0
            || self.fallback_probe_at - t > ANTI_THRASH_RECOVERY_SECONDS
        {
            self.fallback_probe_at = t + ANTI_THRASH_RECOVERY_SECONDS;
        }
        tracing::warn!(
            "Compression: {} fallback summaries in a row — skipping LLM summarization, proceeding with deterministic message dropping.",
            self.fallback_compression_streak
        );
        true
    }

    fn feasibility_skip(&self, turns: &[Message]) -> bool {
        if self.ineffective_compression_count < 1 {
            return false;
        }
        estimate_messages_tokens(turns)
            < (self.threshold_tokens as f64 * FEASIBILITY_SKIP_MIDDLE_FRACTION) as usize
    }

    fn abort_on_failure(
        &mut self,
        n_skipped: usize,
        scan: &HandoffScan,
    ) -> Option<(&'static str, String)> {
        let terminal = TERMINAL_FAILURES
            .iter()
            .find(|(t, _, _)| self.terminal.contains(t));
        if terminal.is_none() && !self.settings.abort_on_summary_failure {
            return None;
        }
        let (class, msg) = match terminal {
            Some((_, c, m)) => (*c, *m),
            None => (
                "summary_generation_aborted",
                "Summary generation failed — aborting compression (compression.abort_on_summary_failure=true). %d message(s) preserved unchanged. Conversation is frozen until the next /compress or /new.",
            ),
        };
        self.previous_summary = scan.previous_summary_before.clone();
        let warning = msg.replace("%d", &n_skipped.to_string());
        tracing::warn!("{warning}");
        Some((class, warning))
    }

    fn compute_summary_budget(&self, turns: &[Message]) -> usize {
        let budget = (estimate_messages_tokens(turns) as f64 * SUMMARY_RATIO) as usize;
        MIN_SUMMARY_TOKENS.max(budget.min(self.max_summary_tokens))
    }

    /// `_generate_summary`: one summary call; `None` after a failure (cooldown armed).
    fn generate_summary<'a>(
        &'a mut self,
        turns: &'a [Message],
        focus: Option<&'a str>,
        req: &'a Request<'_>,
        use_main: bool,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            if now() < self.summary_failure_cooldown_until && !req.bypass_cooldown {
                tracing::debug!("Skipping context summary during cooldown");
                return None;
            }
            let focus = focus.map(redact);
            if let Some(p) = &self.previous_summary {
                self.previous_summary = Some(redact(p));
            }
            let budget = self.compute_summary_budget(turns);
            let mut skill_names = prune::collect_ghosted_skill_names(turns);
            skill_names.extend(prune::extract_pruned_skill_names(
                self.previous_summary.as_deref().unwrap_or_default(),
            ));
            let mut seen = HashSet::new();
            skill_names.retain(|s| seen.insert(s.clone()));
            skill_names.truncate(20);
            let lean = self.settings.tail_mode == TailMode::Lean;
            let (content, typed) = if lean {
                let records = prompt::serialize_records(turns);
                let (_, slices) = prompt::sample_summary_records(&records);
                (
                    prompt::TYPED_TURNS_POINTER.to_string(),
                    prompt::typed_summary_messages(turns, &records, &slices),
                )
            } else {
                (
                    prompt::bound_summary_input(&prompt::serialize_records(turns).join("\n\n")),
                    vec![],
                )
            };
            let has_user = self
                .summary_has_user_turn
                .unwrap_or_else(|| has_real_user_turn(turns));
            let (system, mut user) = prompt::build_summary_prompt(&prompt::PromptInput {
                content: &content,
                summary_budget: budget,
                focus_topic: focus.as_deref(),
                has_user_turn: has_user,
                previous_summary: self.previous_summary.as_deref(),
                lean,
                today: &req.today,
            });
            if has_user {
                user.push_str(&prompt::summary_language_anchor(turns));
            }
            let mut messages = Vec::with_capacity(typed.len() + 2);
            messages.push(Message {
                role: "system".into(),
                content: Some(Value::String(system)),
                ..Default::default()
            });
            messages.extend(typed);
            messages.push(Message {
                role: "user".into(),
                content: Some(Value::String(user)),
                ..Default::default()
            });
            let call = SummaryCall {
                request: AuxRequest {
                    messages,
                    ..Default::default()
                },
                use_main,
            };
            let result =
                match tokio::time::timeout(self.settings.summary_timeout, (req.summarizer)(call))
                    .await
                {
                    Err(_) => Err(Fail::Timeout(format!(
                        "Context compression summary timed out after {:.0}s",
                        self.settings.summary_timeout.as_secs_f64()
                    ))),
                    Ok(Err(e)) => Err(Fail::Llm(e)),
                    Ok(Ok(resp)) => self.validate_response(resp),
                };
            let processed = result.and_then(|content| {
                let stripped = strip_think_blocks(&content);
                let content = if stripped.trim().is_empty() {
                    content
                } else {
                    stripped.trim().to_string()
                };
                let s = redact(content.trim());
                let s = prune::reinject_pruned_skill_markers(&s, &skill_names);
                let s = prompt::ground_historical_task_snapshot(&s, turns);
                let s = prompt::augment_summary_lean(&s, turns, lean, &self.session_id);
                prompt::validate_user_provenance(&s, has_user).map_err(Fail::Runtime)?;
                Ok(s)
            });
            match processed {
                Ok(s) => {
                    self.previous_summary = Some(s.clone());
                    self.clear_failure_cooldown();
                    self.summary_model_fallen_back = false;
                    self.terminal.clear();
                    self.reset_overload_aborts();
                    Some(with_summary_prefix(&s))
                }
                Err(e) => {
                    if self.on_summary_failure(&e) {
                        return self
                            .generate_summary(turns, focus.as_deref(), req, true)
                            .await;
                    }
                    None
                }
            }
        })
    }

    fn validate_response(&self, resp: AuxResponse) -> Result<String, Fail> {
        let content =
            hermes_llm::auxiliary::extract_content_or_reasoning(&resp.message, Some(8000));
        let model = if resp.model.is_empty() {
            self.model.model.clone()
        } else {
            resp.model.clone()
        };
        let provider = if resp.provider.is_empty() {
            "auto".to_string()
        } else {
            resp.provider.clone()
        };
        let where_ = format!("(provider={provider} model={model})");
        if content.trim().is_empty() {
            return Err(Fail::Runtime(format!(
                "Context compression LLM returned empty content {where_}"
            )));
        }
        let refusal = match resp.message.extra.get("refusal") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Object(o)) => ["message", "reason", "text"]
                .iter()
                .find_map(|k| o.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
                .unwrap_or_default()
                .trim()
                .to_string(),
            _ => String::new(),
        };
        if !refusal.is_empty() || prompt::is_summary_refusal(&content) {
            return Err(Fail::Runtime(format!(
                "Context compression LLM returned refusal content {where_}"
            )));
        }
        if resp
            .finish_reason
            .as_deref()
            .map(|f| f.trim().to_lowercase())
            .as_deref()
            == Some("length")
        {
            return Err(Fail::Runtime(format!(
                "Context compression summary was truncated (finish_reason=length): generation hit the output token cap and the summary is incomplete {where_}"
            )));
        }
        Ok(content)
    }

    /// `_on_summary_failure`: arm the cooldown ladder and terminal flags. True = retry once on the main model.
    fn on_summary_failure(&mut self, e: &Fail) -> bool {
        self.terminal.remove(&Terminal::Server);
        let text = e.text();
        let lower = text.to_lowercase();
        if lower.contains("no llm provider configured")
            || lower.contains("no auxiliary llm provider is configured")
        {
            self.record_failure_cooldown(
                SUMMARY_FAILURE_COOLDOWN_SECONDS,
                "no auxiliary LLM provider configured",
            );
            tracing::warn!(
                "Context compression: no provider available for summary. Middle turns will be dropped without summary for {SUMMARY_FAILURE_COOLDOWN_SECONDS:.0} seconds."
            );
            return false;
        }
        let (verdict, status) = verdict_of(e, &self.model.model, &self.model.provider);
        let kind = classify_failure(e, &verdict, status);
        let access = is_access_or_quota_error(e, &verdict, status);
        if access {
            self.terminal.insert(Terminal::Auth);
            self.summary_model_fallen_back = false;
        }
        // ponytail: the route model is the configured `auxiliary.compression.model`; an `auto` route that
        // resolves a different model per call is not tracked (needs route info on the error path).
        let route = self.settings.summary_model.clone();
        if !route.is_empty() && route != self.model.model && !self.summary_model_fallen_back {
            self.summary_model_fallen_back = true;
            tracing::warn!(
                "Summary model '{route}' {} ({text}). Falling back to main model '{}' for compression.",
                kind.fallback_reason(),
                self.model.model
            );
            self.clear_failure_cooldown();
            return true;
        }
        let cooldown = if kind.timeout {
            Self::next_ladder(&mut self.consecutive_timeout_failures)
        } else if kind.truncated {
            Self::next_ladder(&mut self.consecutive_truncation_failures)
        } else if kind.json_decode || kind.streaming_closed || kind.empty_content {
            30.0
        } else {
            60.0
        };
        let prefix = if verdict.reason == FailoverReason::DataPolicyDenied {
            "data_policy_denied: "
        } else {
            ""
        };
        let err_text = format!("{prefix}{}", short_error_text(&text));
        self.record_failure_cooldown(cooldown, &err_text);
        // `_record_terminal_summary_failure`.
        if kind.streaming_closed {
            self.terminal.insert(Terminal::Network);
        } else if kind.truncated {
            self.terminal.insert(Terminal::Truncated);
        } else if kind.empty_content {
            self.terminal.insert(Terminal::Empty);
        } else if kind.overloaded && !access {
            self.increment_overload_aborts();
            let abort = self.consecutive_overload_aborts < CONSECUTIVE_OVERLOAD_ABORT_ESCALATION;
            self.overload_degraded = !abort;
            if abort {
                self.terminal.insert(Terminal::Overload);
            } else {
                self.terminal.clear();
            }
        } else if kind.server_error && !kind.timeout && !access {
            self.terminal.clear();
            self.terminal.insert(Terminal::Server);
        }
        tracing::warn!(
            "Failed to generate context summary: {text}. Further summary attempts paused for {cooldown:.0} seconds."
        );
        false
    }

    // ── assembly ──

    fn assemble_head(msgs: &[Message], start: usize) -> Vec<Message> {
        let mut out = Vec::with_capacity(start + 1);
        for (i, m) in msgs[..start].iter().enumerate() {
            let mut m = m.clone();
            m.extra.remove("_db_persisted");
            if i == 0 && m.role == "system" && !text_of(&m).contains(COMPRESSION_NOTE) {
                let sep = if str_content(&m).is_some_and(|s| !s.is_empty()) {
                    "\n\n"
                } else {
                    ""
                };
                m.content = Some(append_text(
                    m.content.take(),
                    &format!("{sep}{COMPRESSION_NOTE}"),
                    false,
                ));
            }
            if let Some(s) = strip_handoff(&m) {
                out.push(s);
            }
        }
        out
    }

    fn assemble(
        &self,
        msgs: &[Message],
        start: usize,
        end: usize,
        scan: &HandoffScan,
        summary: String,
    ) -> Vec<Message> {
        let mut compressed = Self::assemble_head(msgs, start);
        let mut tail: Vec<Message> = (end.max(scan.tail_start)..msgs.len())
            .filter(|i| !(scan.summary_indices.contains(i) && *i >= scan.tail_start))
            .filter_map(|i| {
                let mut m = msgs[i].clone();
                m.extra.remove("_db_persisted");
                strip_handoff(&m)
            })
            .collect();
        let summary = with_skill_safety_rule(summary, &mut compressed, &mut tail);
        let has_user = self.summary_has_user_turn.unwrap_or(false);
        let last_head = if compressed.is_empty() {
            Some("user")
        } else {
            last_template_visible_role(&compressed)
        };
        let first_tail = tail
            .iter()
            .enumerate()
            .find_map(|(i, m)| template_visible_role(m).map(|r| (i, r.to_string())));
        let force_user_leading = start == 0
            || last_head == Some("system")
            || !compressed
                .iter()
                .chain(&tail)
                .any(|m| m.role == "user" && !text_of(m).trim().is_empty());
        let mut role =
            if matches!(last_head, None | Some("assistant" | "tool")) || force_user_leading {
                "user"
            } else {
                "assistant"
            };
        let mut merge = false;
        if let Some((_, r)) = &first_tail
            && r == role
        {
            let flipped = if role == "user" { "assistant" } else { "user" };
            if Some(flipped) != last_head && last_head.is_some() && !force_user_leading {
                role = flipped;
            } else {
                merge = !tail.is_empty();
            }
        }
        let role = role.to_string();
        if !merge {
            let ts = msgs[start..end]
                .iter()
                .filter_map(|m| {
                    m.extra
                        .get("timestamp")
                        .and_then(|t| if t.is_boolean() { None } else { t.as_f64() })
                })
                .filter(|t| *t > 0.0)
                .fold(None, |a: Option<f64>, t| Some(a.map_or(t, |a| a.max(t))));
            let mut row = Message {
                role: role.clone(),
                content: Some(Value::String(format!("{summary}\n\n{SUMMARY_END_MARKER}"))),
                ..Default::default()
            };
            row.extra
                .insert(COMPRESSED_SUMMARY_KEY.into(), Value::Bool(true));
            row.extra.insert(
                COMPRESSED_SUMMARY_HAS_USER_TURN_KEY.into(),
                Value::Bool(has_user),
            );
            if let Some(ts) = ts {
                row.extra.insert("timestamp".into(), Value::from(ts));
            }
            compressed.push(row);
        }
        let target = match (force_user_leading, &first_tail) {
            (true, Some((i, _))) => *i,
            _ => 0,
        };
        for (i, mut m) in tail.into_iter().enumerate() {
            m.extra
                .insert(COMPACTION_TAIL_MARKER.into(), Value::Bool(true));
            if merge && i == target {
                let old = m.content.take();
                if force_user_leading && role == "user" {
                    m.content = Some(append_text(
                        old,
                        &format!("{summary}\n\n{SUMMARY_END_MARKER}\n\n"),
                        true,
                    ));
                } else {
                    let suffix = format!(
                        "\n\n{MERGED_SUMMARY_DELIMITER}\n\n{summary}\n\n{SUMMARY_END_MARKER}"
                    );
                    let with_suffix = append_text(old, &suffix, false);
                    m.content = Some(append_text(
                        Some(with_suffix),
                        &format!("{MERGED_PRIOR_CONTEXT_HEADER}\n"),
                        true,
                    ));
                }
                m.extra
                    .insert(COMPRESSED_SUMMARY_KEY.into(), Value::Bool(true));
                m.extra.insert(
                    COMPRESSED_SUMMARY_HAS_USER_TURN_KEY.into(),
                    Value::Bool(has_user),
                );
                m.extra.remove("api_content");
            }
            compressed.push(m);
        }
        compressed
    }

    /// `_finalize_compressed`.
    fn finalize(
        &mut self,
        compressed: Vec<Message>,
        original: &[Message],
        spare_pending: bool,
    ) -> Vec<Message> {
        let mut compressed = sanitize_tool_pairs(compressed);
        let spared = if spare_pending {
            prune::pending_tool_round(&compressed)
        } else {
            0..0
        };
        reappend_inflight_user_task(&mut compressed, find_inflight_user_task(original));
        self.compression_count += 1;
        prune::strip_historical_media(&mut compressed, &spared);
        for m in &mut compressed {
            m.extra.remove("_db_persisted");
            m.extra.remove("_row_id");
        }
        compressed
    }
}

// ── free helpers ──────────────────────────────────────────────────────────────────────────

fn effective_threshold_percent(ctx: u64, pct: f64) -> f64 {
    if ctx > 0 && ctx < SMALL_CTX_WINDOW_LIMIT {
        pct.max(SMALL_CTX_THRESHOLD_PERCENT)
    } else {
        pct
    }
}

/// `_compute_threshold_tokens`.
pub fn compute_threshold_tokens(ctx: u64, pct: f64, max_tokens: Option<u64>) -> usize {
    let eff = match ctx as i64 - max_tokens.unwrap_or(0) as i64 {
        e if e > 0 => e as u64,
        _ => ctx,
    };
    let pct_value = (eff as f64 * pct) as u64;
    let mut floored = pct_value.max(MINIMUM_CONTEXT_LENGTH);
    let cap = (eff as f64 * MIN_CTX_TRIGGER_RATIO) as u64;
    if eff > 0 && floored > pct_value && floored > cap {
        floored = pct_value.max(cap);
    }
    if eff > 0 && floored >= eff {
        return 1.max(cap.min(eff - 1)) as usize;
    }
    floored as usize
}

/// `lean_tail_budget`.
fn lean_tail_budget(ctx: usize, threshold: usize) -> usize {
    let mut floor = LEAN_TAIL_FLOOR_TOKENS;
    let mut window = LEAN_TAIL_CAP_TOKENS.min((ctx as f64 * 0.025) as usize);
    if threshold > 0 {
        let share = (threshold as f64 * TAIL_MAX_THRESHOLD_FRACTION) as usize;
        floor = floor.min(share);
        if threshold > MIN_SUMMARY_TOKENS {
            window = window.min(share);
        }
    }
    floor.max(window)
}

/// `_prune_boundary`.
fn prune_boundary(msgs: &[Message], count: usize, tokens: usize) -> usize {
    if tokens == 0 {
        return msgs.len().saturating_sub(count);
    }
    let min_protect = count.min(msgs.len()).min(MAX_TAIL_MESSAGE_FLOOR);
    let price = Compressor::row_pricer(msgs);
    let (b, _) = Compressor::walk_tail_budget(msgs, 0, tokens, min_protect, true, &price);
    b.min(msgs.len() - min_protect)
}

fn is_text_only(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(_)) => true,
        Some(Value::Array(p)) => p.iter().all(|p| {
            p.is_string()
                || (matches!(
                    p.get("type").and_then(Value::as_str),
                    Some("text" | "input_text")
                ) && p.get("text").is_some_and(Value::is_string))
        }),
        _ => false,
    }
}

/// `_estimate_msg_budget_tokens`: content + 10 + tool-call envelopes (+ thinking text when charged).
pub fn msg_budget_tokens(m: &Message, charge_thinking: bool) -> usize {
    let sidecar = m
        .extra
        .get("api_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && matches!(m.role.as_str(), "user" | "assistant"));
    let text_tokens = match (sidecar, &m.content) {
        (Some(s), _) => estimate_tokens(s),
        (None, Some(Value::String(s))) => estimate_tokens(s),
        (None, Some(Value::Array(parts))) => {
            parts
                .iter()
                .map(|p| match p {
                    Value::Object(o) if is_image_part(p) => {
                        let _ = o;
                        IMAGE_TOKEN_COST * CHARS_PER_TOKEN
                    }
                    Value::Object(o) => o.get("text").and_then(Value::as_str).map_or(0, clen),
                    other => clen(&hermes_tools::pyjson::py_str(other)),
                })
                .sum::<usize>()
                / CHARS_PER_TOKEN
        }
        (None, None | Some(Value::Null)) => 0,
        (None, Some(other)) => clen(&hermes_tools::pyjson::py_str(other)) / CHARS_PER_TOKEN,
    };
    let mut tokens = text_tokens + 10;
    for tc in tool_calls(m).iter().filter(|t| t.is_object()) {
        let mut s = String::new();
        py_repr_value(tc, &mut s);
        tokens += estimate_tokens(&s);
    }
    if !charge_thinking {
        return tokens;
    }
    let rc = m
        .reasoning_content
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    if rc.is_none() {
        tokens += m.reasoning.as_deref().map_or(0, clen) / CHARS_PER_TOKEN;
    }
    tokens += m.reasoning_content.as_deref().map_or(0, clen) / CHARS_PER_TOKEN;
    if m.reasoning.is_none() && m.reasoning_content.is_none() {
        tokens += reasoning_details_chars(m.reasoning_details.as_ref()) / CHARS_PER_TOKEN;
    }
    tokens
}

fn reasoning_details_chars(v: Option<&Value>) -> usize {
    let part = |p: &Value| match p {
        Value::String(s) => clen(s),
        Value::Object(o) => ["thinking", "text", "summary"]
            .iter()
            .filter_map(|k| o.get(*k)?.as_str())
            .map(clen)
            .sum(),
        _ => 0,
    };
    match v {
        Some(Value::String(s)) => clen(s),
        Some(o @ Value::Object(_)) => part(o),
        Some(Value::Array(a)) => a.iter().map(part).sum(),
        _ => 0,
    }
}

/// `summary_view`: the plan with the window's tool results put back to their originals (clarify keeps its
/// pruned form).
fn summary_view(plan: &[Message], originals: &[Message], start: usize, end: usize) -> Vec<Message> {
    if plan.len() != originals.len() {
        return plan.to_vec();
    }
    let calls = prune::calls_by_id(originals);
    plan.iter()
        .zip(originals)
        .enumerate()
        .map(|(i, (p, o))| {
            let window = (start..end).contains(&i);
            let keep_pruned = calls
                .get(o.tool_call_id.as_deref().unwrap_or_default())
                .is_some_and(|(n, _)| n == "clarify");
            if window && o.role == "tool" && !keep_pruned {
                o.clone()
            } else {
                p.clone()
            }
        })
        .collect()
}

/// `with_skill_safety_rule`: carry the Skill Safety Rule once when any prune marker survives.
fn with_skill_safety_rule(summary: String, head: &mut [Message], tail: &mut [Message]) -> String {
    let suffix = format!("\n\n{SKILL_SAFETY_RULE}");
    for m in head.iter_mut().chain(tail.iter_mut()) {
        if m.role != "system"
            && let Some(Value::String(s)) = &mut m.content
            && s.contains(SKILL_SAFETY_RULE)
        {
            *s = s.replace(&suffix, "");
        }
    }
    let texts = std::iter::once(summary.clone())
        .chain(head.iter().chain(tail.iter()).map(text_of))
        .collect::<Vec<_>>();
    if texts.iter().any(|t| t.contains(SKILL_SAFETY_RULE))
        || !texts.iter().any(|t| t.contains(SKILL_PRUNED_MARKER_PREFIX))
    {
        return summary;
    }
    format!("{summary}{suffix}")
}

/// `_sanitize_tool_pairs`: drop orphan tool results, strip calls without results (except the in-flight
/// trailing assistant).
pub fn sanitize_tool_pairs(msgs: Vec<Message>) -> Vec<Message> {
    let calls: HashSet<String> = msgs
        .iter()
        .flat_map(|m| tool_calls(m).iter().map(call_id))
        .collect();
    let results: HashSet<String> = msgs
        .iter()
        .filter(|m| m.role == "tool")
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    let mut out: Vec<Message> = msgs
        .into_iter()
        .filter(|m| m.role != "tool" || m.tool_call_id.as_ref().is_some_and(|c| calls.contains(c)))
        .collect();
    let inflight = (0..out.len())
        .rev()
        .find(|i| out[*i].role != "tool")
        .filter(|i| out[*i].role == "assistant");
    for (i, m) in out.iter_mut().enumerate() {
        if m.role != "assistant" || Some(i) == inflight || !has_tool_calls(m) {
            continue;
        }
        let tcs = m.tool_calls.take().unwrap_or_default();
        let total = tcs.len();
        let kept: Vec<Value> = tcs
            .into_iter()
            .filter(|tc| results.contains(&call_id(tc)))
            .collect();
        if kept.len() == total {
            m.tool_calls = Some(kept);
            continue;
        }
        if kept.is_empty() {
            let blank = match &m.content {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.trim().is_empty(),
                Some(Value::Array(a)) => a.is_empty(),
                _ => false,
            };
            if blank {
                m.content = Some(Value::String("(tool call removed)".into()));
            }
        } else {
            m.tool_calls = Some(kept);
        }
    }
    out
}

fn carrier_restates_inflight(m: &Message) -> bool {
    is_summary_message(m)
        && text_of(m)
            .split_once(SUMMARY_END_MARKER)
            .is_some_and(|(_, after)| after.contains(INFLIGHT_TASK_REPLAY_HEADER))
}

/// `_find_inflight_user_task`: the newest real user turn still owed an answer.
fn find_inflight_user_task(msgs: &[Message]) -> Option<Message> {
    let idx = (0..msgs.len()).rev().find(|i| {
        let m = &msgs[*i];
        (is_actionable_user_turn(m) && is_real_user_message(m)) || carrier_restates_inflight(m)
    })?;
    for m in msgs[idx + 1..].iter().rev() {
        if m.role != "assistant" || has_tool_calls(m) {
            break;
        }
        if !text_of(m).trim().is_empty() {
            return None;
        }
    }
    Some(msgs[idx].clone())
}

/// `_reappend_inflight_user_task`: restate an unfinished request after the handoff.
fn reappend_inflight_user_task(compressed: &mut Vec<Message>, inflight: Option<Message>) {
    let Some(inflight) = inflight else { return };
    let Some(carrier) = (0..compressed.len())
        .rev()
        .find(|i| is_summary_message(&compressed[*i]))
    else {
        return;
    };
    if compressed[carrier + 1..].iter().any(is_real_user_turn) {
        return;
    }
    let ctext = text_of(&compressed[carrier]);
    match ctext.split_once(SUMMARY_END_MARKER) {
        None => return,
        Some((_, after)) if !after.trim().is_empty() => return,
        _ => {}
    }
    if prompt::restated_request_text(inflight.content.as_ref()).is_empty() {
        return;
    }
    let task = prompt::request_text_as_typed(inflight.content.as_ref());
    tracing::info!(
        "Re-appending the in-flight user task after the compaction handoff so it stays actionable (#100818)"
    );
    let last_visible = last_template_visible_role(compressed).map(str::to_string);
    let mut replay = if carrier_restates_inflight(&inflight) {
        let mut r = Message {
            role: "user".into(),
            content: Some(Value::String(task.clone())),
            ..Default::default()
        };
        if let Some(ask) = inflight
            .extra
            .get("display_metadata")
            .and_then(|d| d.get("typed_ask"))
        {
            r.extra.insert(
                "display_metadata".into(),
                serde_json::json!({"typed_ask": ask}),
            );
        }
        r
    } else {
        let mut r = inflight.clone();
        r.extra.remove("_db_persisted");
        r
    };
    replay.extra.remove(COMPACTION_TAIL_MARKER);
    replay.extra.remove("timestamp");
    replay.content = Some(match replay.content.take() {
        Some(Value::String(_)) => Value::String(format!("{INFLIGHT_TASK_REPLAY_HEADER}\n{task}")),
        other => append_text(other, &format!("{INFLIGHT_TASK_REPLAY_HEADER}\n"), true),
    });
    replay.extra.remove("api_content");
    let mut last_visible = last_visible;
    if let Some(uid) = replay
        .extra
        .get("message_uid")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let before = compressed.len();
        let kept = compressed.clone();
        let carrier_uid_free = |m: &Message, i: usize| {
            !(i != carrier
                && m.role == "user"
                && m.extra.get("message_uid").and_then(Value::as_str) == Some(uid.as_str()))
        };
        let mut idx = 0;
        compressed.retain(|m| {
            let keep = carrier_uid_free(m, idx);
            idx += 1;
            keep
        });
        if compressed.len() != before {
            let carrier_now = compressed.iter().position(is_summary_message).unwrap_or(0);
            if let Some(first) = compressed.iter().position(|m| m.role != "system")
                && compressed[first].role != "user"
            {
                if template_visible_role(&compressed[carrier_now]).is_none() {
                    *compressed = kept;
                    return;
                }
                let c = compressed.remove(carrier_now);
                compressed.insert(first, c);
            }
            let carrier_now = compressed.iter().position(is_summary_message).unwrap_or(0);
            if template_visible_role(&compressed[carrier_now]) == Some("assistant")
                && last_template_visible_role(&compressed[..carrier_now]) != Some("user")
            {
                compressed[carrier_now].role = "user".into();
                last_visible = last_template_visible_role(compressed).map(str::to_string);
            }
        }
    }
    if last_visible.as_deref() == Some("user") {
        let carrier = compressed.iter().rposition(is_summary_message).unwrap_or(0);
        let restated = format!("\n\n{INFLIGHT_TASK_REPLAY_HEADER}\n{task}");
        let c = &mut compressed[carrier];
        c.content = Some(append_text(c.content.take(), &restated, false));
        return;
    }
    let mut meta = replay
        .extra
        .get("display_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    meta.insert(
        "compaction_inflight_task_restatement".into(),
        Value::Bool(true),
    );
    replay
        .extra
        .insert("display_metadata".into(), Value::Object(meta));
    compressed.push(replay);
}
