//! Prompt-cache keep-alive warmer (`agent/prompt_cache_lifecycle/{replay,economics,warmer}.py`).
//!
//! Before a cache entry expires the last request is replayed with the smallest output cap the model
//! accepts (at 5/6 of the TTL, ≥ 10 s margin): one cache read keeps the prefix warm for another TTL.
//! Only Anthropic Messages (with `cache_control` markers) and Chat Completions requests are warmed;
//! a keep-alive is sent only when its read costs less than the rewrite it prevents and the prefix
//! clears the smallest cacheable size. While a tool runs keep-alives are bounded by money only;
//! idle, up to [`WARM_BUDGET`] per user message. Two real misses (or three of any kind) in a row
//! end warming for the session.
//!
//! The agent owns the prompt-cache clock (the guaranteed-warm window), the cache-edge decisions
//! (compact/offload) and the timer task; this module holds the replay shape, the economics and the
//! per-chat budget state, plus [`send_replay`].
//!
//! ponytail: no learned route store (`prompt_cache_routes.json` warming rules) and no
//! context-witness bookkeeping here; the agent passes the guaranteed window it tracks.

use crate::usage::PricingEntry;
use crate::wire::HttpRequest;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;
use std::time::Duration;

/// Idle keep-alives per user message.
pub const WARM_BUDGET: u32 = 3;
pub const WARMING_DISABLED: &str = "prompt cache warming disabled for session: keep-alive missed";
pub const REAL_MISSES_TO_STOP: u32 = 2;
pub const ANY_MISSES_TO_STOP: u32 = 3;
const PARTIAL_READ_SHARE: f64 = 0.5;
pub const WARM_REQUEST_TIMEOUT_S: f64 = 60.0;
/// `MIN_CACHEABLE_PREFIX_TOKENS`.
pub const MIN_CACHEABLE_PREFIX_TOKENS: u64 = 1024;
/// Wires a keep-alive can replay on.
pub const WARMABLE_API_MODES: &[&str] = &["anthropic_messages", "chat_completions"];

/// `prompt_caching.TTL_SECONDS`.
pub fn ttl_seconds(tier: &str) -> Option<f64> {
    Some(match tier {
        "5m" => 300.0,
        "30m" => 1800.0,
        "1h" => 3600.0,
        "12h" => 43200.0,
        _ => return None,
    })
}

/// `cache_warming_delay_s`: refresh at 5/6 of the TTL with ≥ 10 s margin; `None` when too short.
pub fn cache_warming_delay_s(ttl_s: f64) -> Option<f64> {
    (ttl_s > 10.0).then(|| (ttl_s * 5.0 / 6.0).min(ttl_s - 10.0).max(1.0))
}

/// `has_cache_markers`: any `cache_control` under `system`, `tools` or `messages`.
pub fn has_cache_markers(body: &Value) -> bool {
    fn walk(v: &Value) -> bool {
        match v {
            Value::Object(o) => o.contains_key("cache_control") || o.values().any(walk),
            Value::Array(a) => a.iter().any(walk),
            _ => false,
        }
    }
    ["system", "tools", "messages"]
        .iter()
        .any(|k| body.get(*k).is_some_and(walk))
}

fn requests_effort(body: &Value) -> bool {
    let off = |s: &str| ["none", "disabled", "off"].contains(&s.trim().to_lowercase().as_str());
    let extra = body.get("extra_body");
    if let Some(r) = extra
        .and_then(|e| e.get("reasoning"))
        .and_then(Value::as_object)
        && r.get("enabled").is_none_or(hermes_core::config::truthy)
        && !r.get("effort").and_then(Value::as_str).is_some_and(off)
    {
        return true;
    }
    [
        body.get("reasoning_effort"),
        extra.and_then(|e| e.get("reasoning_effort")),
    ]
    .into_iter()
    .flatten()
    .any(|e| e.as_str().is_some_and(|s| !off(s)))
}

/// `is_replayable`: budget thinking (or a budget a gateway derives from effort) is not replayable.
pub fn is_replayable(body: &Value) -> bool {
    if let Some(t) = body.get("thinking").and_then(Value::as_object)
        && t.get("type").and_then(Value::as_str) == Some("enabled")
        && t.contains_key("budget_tokens")
    {
        return false;
    }
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    if model.to_lowercase().contains("claude") && requests_effort(body) {
        return crate::wire::anthropic::supports_adaptive(model);
    }
    true
}

static OPENAI_REASONING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|/)(gpt-[5-9]|o[1-9])").expect("regex"));

/// `replay_output_cap`: 16 for GPT-5/o-series (their minimum), else 1.
pub fn replay_output_cap(model: &str) -> u64 {
    if OPENAI_REASONING.is_match(&model.to_lowercase()) {
        16
    } else {
        1
    }
}

/// The replay body: same prompt, smallest cap, not streamed, no output-cap lifters in `extra_body`.
/// Works on the final wire body (`extra_body` already merged) as well as on kwargs.
pub fn bounded_replay(body: &Value, model: &str, api_mode: &str) -> Value {
    let mut b: Map<String, Value> = body.as_object().cloned().unwrap_or_default();
    b.remove("stream");
    b.remove("stream_options");
    if api_mode == "chat_completions" {
        let key = if b.contains_key("max_completion_tokens") {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        b.insert(key.into(), Value::from(replay_output_cap(model)));
        if let Some(Value::Object(e)) = b.get_mut("extra_body") {
            for k in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
                e.remove(k);
            }
        }
    } else {
        b.insert("max_tokens".into(), Value::from(1));
    }
    Value::Object(b)
}

/// `CacheWarmingDecision`.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub warm_cost: f64,
    pub miss_cost: f64,
    pub expected_savings: f64,
    pub economics_available: bool,
    pub warm: bool,
    pub within_miss: bool,
}

impl Decision {
    pub fn stop_reason(&self) -> &'static str {
        if !self.economics_available {
            "cache economics unavailable"
        } else if !self.within_miss {
            "refreshes would cost more than the cache write they prevent"
        } else {
            "a refresh would cost more than the cache write it prevents"
        }
    }
}

fn per_token(rate: Option<i128>) -> f64 {
    // PricingEntry rates are USD per million tokens scaled by 1e9.
    rate.map_or(0.0, |r| r as f64 / 1e9 / 1e6)
}

/// `evaluate_economics`: price one refresh against the miss it prevents.
pub fn evaluate_economics(
    p: &PricingEntry,
    cached_tokens: u64,
    uncached_tokens: u64,
    spent_usd: f64,
    observed_warm_usd: f64,
    output_tokens: u64,
) -> Decision {
    let (read, write, inp, out) = (
        per_token(p.cache_read),
        per_token(p.cache_write),
        per_token(p.input),
        per_token(p.output),
    );
    let fee = p.request.map_or(0.0, |r| r as f64 / 1e9);
    let hit = cached_tokens as f64 * read;
    let miss_full = cached_tokens as f64 * if write > 0.0 { write } else { inp };
    let warm_cost = (hit + uncached_tokens as f64 * inp + output_tokens as f64 * out + fee)
        .max(observed_warm_usd);
    let miss_cost = (miss_full - hit).max(0.0);
    let expected = miss_cost - warm_cost;
    let within_miss = spent_usd + warm_cost <= miss_cost;
    let economics_available = cached_tokens > 0
        && (hit > 0.0 || miss_full > 0.0)
        && cached_tokens >= MIN_CACHEABLE_PREFIX_TOKENS;
    Decision {
        warm_cost,
        miss_cost,
        expected_savings: expected,
        economics_available,
        warm: economics_available && within_miss && expected > 0.0,
        within_miss,
    }
}

/// Why this request can never be warmed, or `None` (`_refusal`). `caching` = prompt caching on.
pub fn refusal(
    api_mode: &str,
    caching: bool,
    provider: &str,
    body: &Value,
) -> Option<&'static str> {
    if !WARMABLE_API_MODES.contains(&api_mode) {
        return Some("only Anthropic Messages and Chat Completions requests are warmed");
    }
    if !caching {
        return Some("prompt caching disabled");
    }
    if provider == "moa" {
        return Some("MoA requests are not replayable");
    }
    if api_mode == "anthropic_messages" && !has_cache_markers(body) {
        return Some("request carries no cache markers");
    }
    if !is_replayable(body) {
        return Some("request cannot be replayed safely (budget thinking)");
    }
    None
}

/// An armed keep-alive: what to replay and when.
#[derive(Debug, Clone)]
pub struct Run {
    pub http: HttpRequest,
    pub api_mode: String,
    pub provider: String,
    pub cached_tokens: u64,
    pub uncached_tokens: u64,
    pub ttl_s: f64,
    /// Wall-clock end of the guaranteed-warm window this run keeps alive.
    pub deadline_at: f64,
    pub next_warm_at: f64,
    pub refresh_deadline_at: f64,
    pub stable_prefix_tokens: u64,
    /// Keep-alives booked on tool waits (no count cap) and their spend.
    pub tool_warms: u32,
    pub tool_spent_usd: f64,
}

/// Per-chat warmer state (`PromptCacheWarmer` minus the clock/edge machinery).
#[derive(Debug, Clone, Default)]
pub struct Warmer {
    turn: Option<u64>,
    used: u32,
    spent_usd: f64,
    last_warm_usd: f64,
    ended: bool,
    disabled: bool,
    misses: (u32, u32),
    pub run: Option<Run>,
}

/// Inputs to [`Warmer::start`].
pub struct StartArgs<'a> {
    /// The user-turn counter (a new value opens a new budget).
    pub turn: u64,
    /// The wire request just answered (`wire::http` output).
    pub http: &'a HttpRequest,
    pub api_mode: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub caching: bool,
    /// Guaranteed-warm window `(deadline wall-clock, tier seconds)` from the agent's clock.
    pub window: Option<(f64, f64)>,
    /// The reply's prompt split: cached (marked prefix) and uncached tokens.
    pub cached_tokens: u64,
    pub uncached_tokens: u64,
    pub pricing: Option<&'a PricingEntry>,
    pub now: f64,
}

impl Warmer {
    /// `warming_disabled`.
    pub fn disabled(&self) -> bool {
        self.disabled
    }

    /// A model/provider switch: a different cache, warmed afresh.
    pub fn route_changed(&mut self) {
        self.disabled = false;
        self.misses = (0, 0);
    }

    /// `start`: arm a keep-alive for the request that just produced a reply. `Ok(seconds until the
    /// refresh)`, or the reason nothing was armed.
    pub fn start(&mut self, a: StartArgs) -> Result<f64, &'static str> {
        self.run = None;
        if self.turn != Some(a.turn) {
            *self = Warmer {
                turn: Some(a.turn),
                disabled: self.disabled,
                misses: self.misses,
                ..Default::default()
            };
        }
        if self.disabled {
            self.ended = true;
            return Err(WARMING_DISABLED);
        }
        if self.ended || self.used >= WARM_BUDGET {
            return Err("warm budget spent this turn");
        }
        if let Some(r) = refusal(a.api_mode, a.caching, a.provider, &a.http.body) {
            return Err(r);
        }
        let Some((deadline_at, ttl_s)) = a.window.filter(|w| cache_warming_delay_s(w.1).is_some())
        else {
            return Err("cache window not guaranteed warm");
        };
        if a.cached_tokens + a.uncached_tokens == 0 {
            return Err("prompt size unavailable");
        }
        let Some(p) = a.pricing else {
            return Err("cache economics unavailable");
        };
        let d = evaluate_economics(
            p,
            a.cached_tokens,
            a.uncached_tokens,
            0.0,
            self.last_warm_usd,
            replay_output_cap(a.model),
        );
        if !d.warm {
            return Err(d.stop_reason());
        }
        let margin = ttl_s - cache_warming_delay_s(ttl_s).unwrap_or(ttl_s);
        let next = deadline_at - margin;
        if deadline_at <= a.now {
            return Err("cache entry already expired");
        }
        let mut http = a.http.clone();
        http.body = bounded_replay(&a.http.body, a.model, a.api_mode);
        http.timeout = Some(WARM_REQUEST_TIMEOUT_S);
        self.run = Some(Run {
            http,
            api_mode: a.api_mode.into(),
            provider: a.provider.into(),
            cached_tokens: a.cached_tokens,
            uncached_tokens: a.uncached_tokens,
            ttl_s,
            deadline_at,
            next_warm_at: next,
            refresh_deadline_at: next + margin / 2.0,
            stable_prefix_tokens: stable_prefix_tokens(&a.http.body),
            tool_warms: 0,
            tool_spent_usd: 0.0,
        });
        Ok((next - a.now).max(0.0))
    }

    /// `_admit`: reserve one keep-alive now (`tool_running` books it on the tool wait). Returns the
    /// reserved cost, or the stop reason.
    pub fn admit(
        &mut self,
        pricing: &PricingEntry,
        tool_running: bool,
        model: &str,
        now: f64,
    ) -> Result<f64, &'static str> {
        let Some(run) = self.run.as_mut() else {
            return Err("inactive");
        };
        if now > run.refresh_deadline_at {
            self.run = None;
            return Err("cache refresh deadline missed");
        }
        if self.disabled {
            self.run = None;
            return Err(WARMING_DISABLED);
        }
        let d = evaluate_economics(
            pricing,
            run.cached_tokens,
            run.uncached_tokens,
            0.0,
            self.last_warm_usd,
            replay_output_cap(model),
        );
        if tool_running {
            if run.tool_spent_usd + d.warm_cost > d.miss_cost {
                self.run = None;
                return Err(
                    "tool-wait refreshes would cost more than the cache write they prevent",
                );
            }
            run.tool_warms += 1;
            run.tool_spent_usd += d.warm_cost;
        } else {
            if self.ended || self.used >= WARM_BUDGET {
                self.ended = true;
                self.run = None;
                return Err("warm budget spent");
            }
            if self.spent_usd + d.warm_cost > d.miss_cost {
                self.ended = true;
                self.run = None;
                return Err("refreshes would cost more than the cache write they prevent");
            }
            self.used += 1;
            self.spent_usd += d.warm_cost;
        }
        Ok(d.warm_cost)
    }

    /// Fold a keep-alive reply (`_record` + `_miss_ends_warming`). A miss = nothing read or more
    /// written than read; a miss from another upstream, or one that still read half the stable
    /// prefix, is routing noise rather than a dead cache.
    pub fn on_reply(
        &mut self,
        cache_read: u64,
        cache_write: u64,
        upstream_switched: bool,
        billed_usd: Option<f64>,
        now: f64,
    ) -> Result<f64, &'static str> {
        let Some(run) = self.run.as_mut() else {
            return Err("inactive");
        };
        if let Some(b) = billed_usd {
            self.last_warm_usd = b;
        }
        if cache_read == 0 || cache_write > cache_read {
            let partial = cache_read > 0
                && run.stable_prefix_tokens as f64 * PARTIAL_READ_SHARE <= cache_read as f64;
            let real = !(upstream_switched || partial);
            self.misses = (self.misses.0 + u32::from(real), self.misses.1 + 1);
            if self.misses.0 >= REAL_MISSES_TO_STOP || self.misses.1 >= ANY_MISSES_TO_STOP {
                self.disabled = true;
                self.ended = true;
                self.run = None;
                return Err(WARMING_DISABLED);
            }
            // The rewrite is what keep-alives were bounded by, not one of them (`_uncharge_miss`).
            if let Some(b) = billed_usd {
                if run.tool_warms > 0 {
                    run.tool_spent_usd -= b;
                } else {
                    self.spent_usd -= b;
                }
            }
            self.last_warm_usd = 0.0;
        } else {
            self.misses = (0, 0);
        }
        // The read renewed the entry: the next refresh is one delay after now.
        let delay = cache_warming_delay_s(run.ttl_s).unwrap_or(run.ttl_s);
        run.deadline_at = now + run.ttl_s;
        run.next_warm_at = now + delay;
        run.refresh_deadline_at = run.next_warm_at + (run.ttl_s - delay) / 2.0;
        if !matches!(self.used, n if n < WARM_BUDGET) && run.tool_warms == 0 {
            self.ended = true;
            self.run = None;
            return Err("warm budget spent");
        }
        Ok(delay)
    }

    /// `end_turn`/`cancel`: drop the armed run.
    pub fn cancel(&mut self) {
        self.run = None;
    }
}

/// Rough size (chars / 4) of the stable system + tools prefix.
fn stable_prefix_tokens(body: &Value) -> u64 {
    let mut chars = 0usize;
    if let Some(s) = body.get("system") {
        chars += s.to_string().len();
    }
    if let Some(t) = body.get("tools") {
        chars += t.to_string().len();
    }
    if let Some(Value::Array(m)) = body.get("messages") {
        chars += m
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("system"))
            .map(|m| m.to_string().len())
            .sum::<usize>();
    }
    (chars / 4) as u64
}

/// Send one keep-alive (non-streaming POST of the bounded replay); returns the raw usage object.
pub async fn send_replay(run: &Run) -> Result<Option<Value>, crate::LlmError> {
    let mut rb = crate::client::http_client()
        .post(&run.http.url)
        .json(&run.http.body)
        .timeout(Duration::from_secs_f64(WARM_REQUEST_TIMEOUT_S));
    for (k, v) in &run.http.headers {
        rb = rb.header(k, v);
    }
    let resp = rb
        .send()
        .await
        .map_err(|e| crate::LlmError::Transport(e.to_string()))?;
    let status = resp.status().as_u16();
    let body = resp
        .text()
        .await
        .map_err(|e| crate::LlmError::Transport(e.to_string()))?;
    if !(200..300).contains(&status) {
        return Err(crate::LlmError::Http {
            status,
            body,
            retry_after: None,
            headers: vec![],
        });
    }
    Ok(serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("usage").cloned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pricing() -> PricingEntry {
        // Claude Sonnet-like: $3 in, $15 out, $0.30 read, $3.75 write per million.
        let s = |usd: f64| Some((usd * 1e9) as i128);
        PricingEntry {
            input: s(3.0),
            output: s(15.0),
            cache_read: s(0.3),
            cache_write: s(3.75),
            ..Default::default()
        }
    }

    #[test]
    fn delay_is_five_sixths_with_margin() {
        assert_eq!(cache_warming_delay_s(300.0), Some(250.0));
        assert_eq!(cache_warming_delay_s(3600.0), Some(3000.0));
        assert_eq!(cache_warming_delay_s(30.0), Some(20.0));
        assert_eq!(cache_warming_delay_s(10.0), None);
    }

    #[test]
    fn replay_shape() {
        let body = json!({"model": "gpt-5.2", "stream": true, "stream_options": {}, "max_completion_tokens": 9000,
            "messages": [], "extra_body": {"max_output_tokens": 9, "x": 1}});
        let r = bounded_replay(&body, "openai/gpt-5.2", "chat_completions");
        assert_eq!(
            r,
            json!({"model": "gpt-5.2", "max_completion_tokens": 16, "messages": [], "extra_body": {"x": 1}})
        );
        let r = bounded_replay(
            &json!({"max_tokens": 64000, "stream": true}),
            "claude-x",
            "anthropic_messages",
        );
        assert_eq!(r, json!({"max_tokens": 1}));
        assert_eq!(replay_output_cap("o3-mini"), 16);
        assert_eq!(replay_output_cap("claude-sonnet-5"), 1);
    }

    #[test]
    fn replayability_and_refusals() {
        let budget = json!({"thinking": {"type": "enabled", "budget_tokens": 1000}, "system": [{"cache_control": {}}]});
        assert!(!is_replayable(&budget));
        assert!(is_replayable(&json!({"thinking": {"type": "adaptive"}})));
        assert_eq!(
            refusal("codex_responses", true, "openai", &json!({})),
            Some("only Anthropic Messages and Chat Completions requests are warmed")
        );
        assert_eq!(
            refusal(
                "anthropic_messages",
                true,
                "anthropic",
                &json!({"messages": []})
            ),
            Some("request carries no cache markers")
        );
        assert_eq!(
            refusal("anthropic_messages", false, "anthropic", &json!({})),
            Some("prompt caching disabled")
        );
        let marked = json!({"messages": [{"content": [{"type": "text", "cache_control": {"type": "ephemeral"}}]}]});
        assert!(has_cache_markers(&marked));
        assert_eq!(
            refusal("anthropic_messages", true, "anthropic", &marked),
            None
        );
        assert_eq!(
            refusal("chat_completions", true, "openrouter", &json!({})),
            None
        );
    }

    #[test]
    fn economics() {
        let d = evaluate_economics(&pricing(), 50_000, 500, 0.0, 0.0, 1);
        assert!(d.warm, "{d:?}");
        assert!((d.warm_cost - (50_000.0 * 0.3e-6 + 500.0 * 3e-6 + 15e-6)).abs() < 1e-12);
        assert!((d.miss_cost - 50_000.0 * (3.75e-6 - 0.3e-6)).abs() < 1e-12);
        let small = evaluate_economics(&pricing(), 900, 0, 0.0, 0.0, 1);
        assert_eq!(
            (small.warm, small.stop_reason()),
            (false, "cache economics unavailable")
        );
        let spent = evaluate_economics(&pricing(), 50_000, 0, 0.17, 0.0, 1);
        assert_eq!(
            (spent.warm, spent.stop_reason()),
            (
                false,
                "refreshes would cost more than the cache write they prevent"
            )
        );
        assert!(
            !evaluate_economics(&PricingEntry::default(), 50_000, 0, 0.0, 0.0, 1)
                .economics_available
        );
    }

    fn start(w: &mut Warmer, turn: u64, now: f64) -> Result<f64, &'static str> {
        let http = HttpRequest {
            url: "https://api.anthropic.com/v1/messages".into(),
            headers: vec![],
            body: json!({"model": "claude-x", "max_tokens": 8000, "stream": true,
                "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral"}}], "messages": []}),
            timeout: None,
        };
        let p = pricing();
        w.start(StartArgs {
            turn,
            http: &http,
            api_mode: "anthropic_messages",
            provider: "anthropic",
            model: "claude-x",
            caching: true,
            window: Some((now + 300.0, 300.0)),
            cached_tokens: 50_000,
            uncached_tokens: 100,
            pricing: Some(&p),
            now,
        })
    }

    #[test]
    fn idle_budget_and_miss_stop() {
        let p = pricing();
        let mut w = Warmer::default();
        assert_eq!(start(&mut w, 1, 0.0), Ok(250.0));
        assert_eq!(w.run.as_ref().unwrap().http.body["max_tokens"], 1);
        for i in 0..WARM_BUDGET {
            assert!(
                w.admit(&p, false, "claude-x", 250.0 + i as f64 * 250.0)
                    .is_ok()
            );
            let r = w.on_reply(50_000, 10, false, Some(0.02), 250.0 + i as f64 * 250.0);
            if i + 1 < WARM_BUDGET {
                assert_eq!(r, Ok(250.0));
            } else {
                assert_eq!(r, Err("warm budget spent"));
            }
        }
        // Same turn: budget spent; a new user turn opens a new one.
        assert_eq!(start(&mut w, 1, 1000.0), Err("warm budget spent this turn"));
        assert!(start(&mut w, 2, 1000.0).is_ok());
        // Tool waits are not counted against the idle budget.
        for _ in 0..5 {
            assert!(w.admit(&p, true, "claude-x", 1250.0).is_ok());
        }
        // Two real misses in a row disable warming for the session.
        assert!(w.on_reply(0, 50_000, false, None, 1250.0).is_ok());
        assert_eq!(
            w.on_reply(0, 50_000, false, None, 1260.0),
            Err(WARMING_DISABLED)
        );
        assert_eq!(start(&mut w, 3, 2000.0), Err(WARMING_DISABLED));
        w.route_changed();
        assert!(start(&mut w, 4, 2000.0).is_ok());
        // A late timer past the refresh deadline sends nothing.
        assert_eq!(
            w.admit(&p, false, "claude-x", 2000.0 + 290.0),
            Err("cache refresh deadline missed")
        );
    }
}
