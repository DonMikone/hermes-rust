//! Token usage normalization and cost estimation (`agent/usage_pricing.py`).
//!
//! Money is fixed-point ([`Usd`], 1e-15 dollar units) so labels round exactly like upstream's
//! `Decimal`. ponytail: no models.dev lookup and no built-in catalog cache — live prices come
//! from a models-API payload the caller passes in (see [`fetch_models_metadata`]).

use crate::url;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

/// Canonical token buckets (`CanonicalUsage`).
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub request_count: u64,
    /// The provider's raw usage object (single response only).
    pub raw_usage: Option<Value>,
    /// Cache-write tokens per granted tier (`5m`, `1h`, `30m`, `12h`).
    pub cache_write_by_ttl: Vec<(String, u64)>,
}

impl Default for CanonicalUsage {
    fn default() -> Self {
        CanonicalUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            request_count: 1,
            raw_usage: None,
            cache_write_by_ttl: vec![],
        }
    }
}

impl CanonicalUsage {
    /// Input including cache reads and writes.
    pub fn prompt_tokens(&self) -> u64 {
        self.input_tokens + self.cache_read_tokens + self.cache_write_tokens
    }

    /// Prompt plus output.
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens() + self.output_tokens
    }
}

impl std::ops::Add for &CanonicalUsage {
    type Output = CanonicalUsage;
    /// Per-response detail (`raw_usage`, `cache_write_by_ttl`) is dropped; counts add.
    fn add(self, o: &CanonicalUsage) -> CanonicalUsage {
        CanonicalUsage {
            input_tokens: self.input_tokens + o.input_tokens,
            output_tokens: self.output_tokens + o.output_tokens,
            cache_read_tokens: self.cache_read_tokens + o.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens + o.cache_write_tokens,
            reasoning_tokens: self.reasoning_tokens + o.reasoning_tokens,
            request_count: self.request_count + o.request_count,
            raw_usage: None,
            cache_write_by_ttl: vec![],
        }
    }
}

fn field(u: &Value, path: &[&str]) -> u64 {
    let mut cur = u;
    for hop in path {
        if !truthy(cur) {
            return 0;
        }
        match cur.get(hop) {
            Some(v) => cur = v,
            None => return 0,
        }
    }
    match cur {
        Value::Number(n) => n
            .as_i64()
            .map(|i| i.max(0) as u64)
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .unwrap_or(0),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map(|i| i.max(0) as u64)
            .unwrap_or(0),
        Value::Bool(b) => *b as u64,
        _ => 0,
    }
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false))
        && v.as_object().is_none_or(|o| !o.is_empty())
        && v != &Value::from(0)
}

fn first_nonzero(u: &Value, paths: &[&[&str]]) -> u64 {
    paths
        .iter()
        .map(|p| field(u, p))
        .find(|v| *v != 0)
        .unwrap_or(0)
}

/// `cache_write_tiers`: non-zero `(tier, tokens)` pairs the response proved.
pub fn cache_write_tiers(u: &Value) -> Vec<(String, u64)> {
    [
        ("5m", &["cache_creation", "ephemeral_5m_input_tokens"][..]),
        ("1h", &["cache_creation", "ephemeral_1h_input_tokens"]),
        (
            "30m",
            &[
                "input_tokens_details",
                "cache_write_tokens_details",
                "ttl_30m_tokens",
            ],
        ),
        (
            "12h",
            &[
                "input_tokens_details",
                "cache_write_tokens_details",
                "ttl_12h_tokens",
            ],
        ),
    ]
    .into_iter()
    .filter_map(|(t, p)| {
        Some(field(u, p))
            .filter(|n| *n > 0)
            .map(|n| (t.to_string(), n))
    })
    .collect()
}

/// `normalize_usage`: raw usage (Anthropic, Responses or Chat shape) → canonical buckets.
pub fn normalize_usage(u: &Value, provider: &str, api_mode: &str) -> CanonicalUsage {
    if !truthy(u) {
        return CanonicalUsage::default();
    }
    let p = provider.trim().to_lowercase();
    let mode = api_mode.trim().to_lowercase();
    let anthropic = mode == "anthropic_messages" || p == "anthropic";
    let (prompt, out, read, write) = if anthropic {
        (
            field(u, &["input_tokens"]),
            field(u, &["output_tokens"]),
            field(u, &["cache_read_input_tokens"]),
            field(u, &["cache_creation_input_tokens"]),
        )
    } else if mode == "codex_responses" {
        (
            field(u, &["input_tokens"]),
            field(u, &["output_tokens"]),
            field(u, &["input_tokens_details", "cached_tokens"]),
            first_nonzero(
                u,
                &[
                    &["input_tokens_details", "cache_write_tokens"],
                    &["input_tokens_details", "cache_creation_tokens"],
                ],
            ),
        )
    } else {
        (
            first_nonzero(u, &[&["prompt_tokens"], &["input_tokens"]]),
            first_nonzero(u, &[&["completion_tokens"], &["output_tokens"]]),
            first_nonzero(
                u,
                &[
                    &["prompt_tokens_details", "cached_tokens"],
                    &["cache_read_input_tokens"],
                    &["prompt_cache_hit_tokens"],
                    &["cached_tokens"],
                ],
            ),
            first_nonzero(
                u,
                &[
                    &["prompt_tokens_details", "cache_write_tokens"],
                    &["prompt_tokens_details", "cache_creation_input_tokens"],
                    &["cache_creation_input_tokens"],
                    &["cache_write_tokens"],
                ],
            ),
        )
    };
    let input = if anthropic {
        prompt
    } else {
        prompt.saturating_sub(read).saturating_sub(write)
    };
    let reasoning = first_nonzero(
        u,
        &[
            &["output_tokens_details", "reasoning_tokens"],
            &["completion_tokens_details", "reasoning_tokens"],
            &["output_tokens_details", "thinking_tokens"],
        ],
    );
    CanonicalUsage {
        input_tokens: input,
        output_tokens: out,
        cache_read_tokens: read,
        cache_write_tokens: write,
        reasoning_tokens: reasoning,
        request_count: 1,
        raw_usage: u.is_object().then(|| u.clone()),
        cache_write_by_ttl: cache_write_tiers(u),
    }
}

// ── Money ───────────────────────────────────────────────────────────────

/// US dollars as fixed-point 1e-15 units (exact for every published per-million rate).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Usd(pub i128);

const UNIT: i128 = 1_000_000_000_000_000;
/// Rates are stored as dollars-per-million × 1e9.
const RATE_SCALE: i128 = 1_000_000_000;

impl Usd {
    /// Approximate float value.
    pub fn as_f64(self) -> f64 {
        self.0 as f64 / UNIT as f64
    }

    /// Round half-even to `dp` decimals → `(integer, fraction)` digits.
    fn round(self, dp: u32) -> String {
        let q = UNIT / 10i128.pow(dp);
        let (mut n, r) = (self.0 / q, self.0 % q);
        if r * 2 > q || (r * 2 == q && n % 2 == 1) {
            n += 1;
        }
        let p = 10i128.pow(dp);
        format!("{}.{:0width$}", n / p, n % p, width = dp as usize)
    }
}

impl std::fmt::Display for Usd {
    /// Plain decimal without trailing zeros.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = format!("{}.{:015}", self.0 / UNIT, (self.0 % UNIT).abs());
        f.write_str(s.trim_end_matches('0').trim_end_matches('.'))
    }
}

/// `format_cost_label`: `$0.00`, sub-cent `~$0.0046` (or `~$<0.0001`), else `~$1.23`.
pub fn format_cost_label(amount: Usd) -> String {
    if amount.0 == 0 {
        return "$0.00".into();
    }
    if amount.0 < UNIT / 100 {
        let l = format!("~${}", amount.round(4));
        return if l == "~$0.0000" {
            "~$<0.0001".into()
        } else {
            l
        };
    }
    format!("~${}", amount.round(2))
}

/// Parse a decimal string/number scaled by `RATE_SCALE` (`None` for non-finite or garbage).
fn parse_rate(v: &Value) -> Option<i128> {
    let s = match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    if let Some((m, e)) = s.split_once(['e', 'E']) {
        let f: f64 = format!("{m}e{e}").parse().ok()?;
        return f
            .is_finite()
            .then(|| (f * RATE_SCALE as f64).round() as i128);
    }
    let neg = s.starts_with('-');
    let body = s.trim_start_matches(['-', '+']);
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    if int.is_empty() && frac.is_empty()
        || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut frac9: String = frac.chars().take(9).collect();
    while frac9.len() < 9 {
        frac9.push('0');
    }
    let v = int.parse::<i128>().unwrap_or(0) * RATE_SCALE + frac9.parse::<i128>().ok()?;
    Some(if neg { -v } else { v })
}

fn rate(s: &str) -> i128 {
    parse_rate(&Value::String(s.into())).expect("static rate")
}

/// `PricingEntry` (rates per million tokens).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PricingEntry {
    pub input: Option<i128>,
    pub output: Option<i128>,
    pub cache_read: Option<i128>,
    pub cache_write: Option<i128>,
    pub cache_write_1h: Option<i128>,
    /// Per-request fee in `RATE_SCALE` units.
    pub request: Option<i128>,
    pub source: &'static str,
    pub pricing_version: Option<String>,
    pub tier_threshold_tokens: Option<u64>,
    pub input_above: Option<i128>,
    pub output_above: Option<i128>,
    pub cache_read_above: Option<i128>,
    pub cache_write_above: Option<i128>,
}

fn snap(r: &[&str], version: &str) -> PricingEntry {
    PricingEntry {
        input: Some(rate(r[0])),
        output: Some(rate(r[1])),
        cache_read: r.get(2).map(|s| rate(s)),
        cache_write: r.get(3).map(|s| rate(s)),
        source: "official_docs_snapshot",
        pricing_version: Some(version.into()),
        ..Default::default()
    }
}

fn tiered(r: &[&str; 4], above: [&str; 4], version: &str, threshold: u64) -> PricingEntry {
    PricingEntry {
        tier_threshold_tokens: Some(threshold),
        input_above: Some(rate(above[0])),
        output_above: Some(rate(above[1])),
        cache_read_above: Some(rate(above[2])),
        cache_write_above: (!above[3].is_empty()).then(|| rate(above[3])),
        ..snap(r, version)
    }
}

const OPUS: [&str; 4] = ["5.00", "25.00", "0.50", "6.25"];
const SONNET: [&str; 4] = ["3.00", "15.00", "0.30", "3.75"];
const OPUS_5_5: [&str; 4] = ["4.00", "20.00", "0.20", "5.00"];
const FABLE_5_2: [&str; 4] = ["8.00", "40.00", "0.20", "10.00"];

type Table = HashMap<(&'static str, String), PricingEntry>;

static OFFICIAL: LazyLock<Table> = LazyLock::new(|| {
    let mut t: Table = HashMap::new();
    let mut add = |provider: &'static str, version: &str, rows: &[(&[&'static str], &[&str])]| {
        for (models, r) in rows {
            for m in *models {
                t.insert((provider, m.to_string()), snap(r, version));
            }
        }
    };
    add(
        "openai",
        "openai-gpt-5.6-2026-07",
        &[
            (&["gpt-5.6-sol"], &["5.00", "30.00", "0.50", "6.25"]),
            (&["gpt-5.6-terra"], &["2.50", "15.00", "0.25", "3.125"]),
            (&["gpt-5.6-luna"], &["1.00", "6.00", "0.10", "1.25"]),
        ],
    );
    add(
        "anthropic",
        "anthropic-pricing-2026-05",
        &[
            (
                &[
                    "claude-opus-4-8",
                    "claude-opus-4-7",
                    "claude-opus-4-7-20250507",
                    "claude-opus-4-6",
                    "claude-opus-4-6-20250414",
                    "claude-opus-4-5",
                ],
                &OPUS,
            ),
            (
                &[
                    "claude-sonnet-4-6",
                    "claude-sonnet-4-6-20250414",
                    "claude-sonnet-4-5",
                    "claude-sonnet-4-20250514",
                    "claude-3-5-sonnet-20241022",
                ],
                &SONNET,
            ),
            (&["claude-haiku-4-5"], &["1.00", "5.00", "0.10", "1.25"]),
            (
                &["claude-opus-4-20250514", "claude-3-opus-20240229"],
                &["15.00", "75.00", "1.50", "18.75"],
            ),
            (
                &["claude-3-5-haiku-20241022"],
                &["0.80", "4.00", "0.08", "1.00"],
            ),
            (
                &["claude-3-haiku-20240307"],
                &["0.25", "1.25", "0.03", "0.30"],
            ),
            (
                &["claude-opus-4-8-fast"],
                &["10.00", "50.00", "1.00", "12.50"],
            ),
        ],
    );
    add(
        "anthropic",
        "anthropic-pricing-2026-06-intro",
        &[(&["claude-sonnet-5"], &["2.00", "10.00", "0.20", "2.50"])],
    );
    add(
        "anthropic",
        "anthropic-pricing-2026-09",
        &[
            (&["claude-opus-5"], &OPUS),
            (&["claude-opus-5-5"], &OPUS_5_5),
        ],
    );
    add(
        "anthropic",
        "anthropic-pricing-2026-11",
        &[(&["claude-fable-5-2", "claude-mythos-5-2"], &FABLE_5_2)],
    );
    add(
        "openai",
        "openai-pricing-2026-03-16",
        &[
            (&["gpt-4o"], &["2.50", "10.00", "1.25"]),
            (&["gpt-4o-mini"], &["0.15", "0.60", "0.075"]),
            (&["gpt-4.1"], &["2.00", "8.00", "0.50"]),
            (&["gpt-4.1-mini"], &["0.40", "1.60", "0.10"]),
            (&["gpt-4.1-nano"], &["0.10", "0.40", "0.025"]),
            (&["o3"], &["10.00", "40.00", "2.50"]),
            (&["o3-mini"], &["1.10", "4.40", "0.55"]),
        ],
    );
    add(
        "deepseek",
        "deepseek-pricing-2026-09-10",
        &[
            (
                &[
                    "deepseek-flash",
                    "deepseek-v4-flash",
                    "deepseek-chat",
                    "deepseek-reasoner",
                ],
                &["0.15", "0.60", "0.003"],
            ),
            (&["deepseek-v4-pro"], &["0.66", "1.98", "0.022"]),
        ],
    );
    add(
        "google",
        "google-pricing-2026-11-18",
        &[(&["gemini-4-neon"], &["3.00", "15.00", "0.15"])],
    );
    add(
        "google",
        "google-pricing-2026-11-12",
        &[(&["gemini-4-hydrogen"], &["1.50", "7.50", "0.075"])],
    );
    add(
        "google",
        "google-pricing-2026-11-10",
        &[(&["gemini-4-carbon"], &["2.00", "10.00", "0.10"])],
    );
    add(
        "google",
        "google-pricing-2026-10-13",
        &[(&["gemini-4-argon"], &["2.00", "10.00", "0.10"])],
    );
    add(
        "google",
        "google-pricing-2026-09-02",
        &[(
            &["gemini-3.8-flash", "gemini-3.7-flash"],
            &["0.75", "3.75", "0.075"],
        )],
    );
    add(
        "google",
        "google-pricing-2026-07-28",
        &[
            (&["gemini-3.6-flash"], &["1.50", "7.50", "0.15"]),
            (&["gemini-3.5-flash-lite"], &["0.30", "2.50", "0.03"]),
        ],
    );
    add(
        "google",
        "google-pricing-2026-07-07",
        &[
            (&["gemini-3.5-flash"], &["1.50", "9.00", "0.15"]),
            (
                &["gemini-3.1-flash-lite", "gemini-3.1-flash-lite-preview"],
                &["0.25", "1.50", "0.025"],
            ),
            (&["gemini-3-pro-preview"], &["2.00", "12.00", "0.20"]),
            (&["gemini-3-flash-preview"], &["0.50", "3.00", "0.05"]),
            (&["gemini-2.5-flash"], &["0.15", "0.60", "0.015"]),
            (&["gemini-2.0-flash"], &["0.10", "0.40", "0.01"]),
        ],
    );
    add(
        "bedrock",
        "anthropic-list-2026-07",
        &[(
            &[
                "anthropic.claude-opus-4-8",
                "anthropic.claude-opus-4-7",
                "anthropic.claude-opus-4-6",
            ],
            &OPUS,
        )],
    );
    add(
        "bedrock",
        "anthropic-list-2026-09",
        &[
            (&["anthropic.claude-opus-5"], &OPUS),
            (&["anthropic.claude-opus-5-5"], &OPUS_5_5),
        ],
    );
    add(
        "bedrock",
        "anthropic-list-2026-11",
        &[(&["anthropic.claude-fable-5-2"], &FABLE_5_2)],
    );
    add(
        "bedrock",
        "bedrock-pricing-2026-06",
        &[(&["anthropic.claude-sonnet-5"], &SONNET)],
    );
    add(
        "bedrock",
        "bedrock-pricing-2026-04",
        &[
            (
                &["anthropic.claude-sonnet-4-6", "anthropic.claude-sonnet-4-5"],
                &SONNET,
            ),
            (
                &["anthropic.claude-haiku-4-5"],
                &["0.80", "4.00", "0.08", "1.00"],
            ),
            (&["amazon.nova-pro"], &["0.80", "3.20"]),
            (&["amazon.nova-lite"], &["0.06", "0.24"]),
            (&["amazon.nova-micro"], &["0.035", "0.14"]),
        ],
    );
    add(
        "minimax",
        "minimax-pricing-2026-04",
        &[(&["minimax-m2.7"], &["0.30", "1.20"])],
    );
    add(
        "minimax-cn",
        "minimax-pricing-2026-04",
        &[(&["minimax-m2.7"], &["0.30", "1.20"])],
    );
    add(
        "fireworks",
        "fireworks-pricing-2026-07",
        &[
            (&["kimi-k2p6"], &["0.95", "4.00", "0.16"]),
            (&["kimi-k2p7-code"], &["0.95", "4.00", "0.19"]),
            (&["glm-5p2"], &["1.40", "4.40", "0.14"]),
            (&["deepseek-v4-pro"], &["1.74", "3.48", "0.145"]),
            (&["deepseek-v4-flash"], &["0.14", "0.28", "0.028"]),
            (&["qwen3p7-plus"], &["0.40", "1.60", "0.08"]),
            (&["minimax-m3"], &["0.30", "1.20", "0.06"]),
            (&["gpt-oss-120b"], &["0.15", "0.60", "0.015"]),
            (&["gpt-oss-20b"], &["0.07", "0.30", "0.035"]),
            (&["glm-5p1"], &["1.40", "4.40", "0.26"]),
            (&["minimax-m2p7"], &["0.30", "1.20", "0.06"]),
            (
                &["kimi-k2p6-fast", "kimi-k2p6-turbo"],
                &["2.00", "8.00", "0.30"],
            ),
            (&["kimi-k2p7-code-fast"], &["1.90", "8.00", "0.38"]),
            (&["glm-5p2-fast"], &["2.10", "6.60", "0.21"]),
            (&["glm-5p1-fast"], &["2.80", "8.80", "0.52"]),
        ],
    );
    t.insert(
        ("openai", "gpt-6-astra".into()),
        tiered(
            &["10.00", "50.00", "1.00", "12.50"],
            ["20.00", "75.00", "2.00", "25.00"],
            "openai-gpt-6-astra-2026-09",
            272_000,
        ),
    );
    for (slug, r, a) in [
        (
            "gpt-6-sol",
            ["2.00", "10.00", "0.20", "2.50"],
            ["4.00", "15.00", "0.40", "5.00"],
        ),
        (
            "gpt-6.1-sol",
            ["2.00", "10.00", "0.10", "2.50"],
            ["4.00", "15.00", "0.20", "5.00"],
        ),
        (
            "gpt-6-luna",
            ["0.10", "0.50", "0.01", "0.125"],
            ["0.20", "0.75", "0.02", "0.25"],
        ),
    ] {
        t.insert(
            ("openai", slug.into()),
            tiered(&r, a, "openai-gpt-6-tiers-2026-09", 272_000),
        );
    }
    for (slug, r) in [
        ("gpt-6.2-astra", ["8.00", "40.00", "0.40", "10.00"]),
        ("gpt-6.2-sol", ["2.00", "10.00", "0.10", "2.50"]),
    ] {
        let mut e = snap(&r, "openai-gpt-6.2-2026-11");
        e.tier_threshold_tokens = Some(272_000);
        e.input_above = e.input.map(|v| v * 2);
        e.output_above = e.output.map(|v| v * 3 / 2);
        e.cache_read_above = e.cache_read.map(|v| v * 2);
        e.cache_write_above = e.cache_write.map(|v| v * 2);
        t.insert(("openai", slug.into()), e);
    }
    t.insert(
        ("google", "gemini-3.1-pro".into()),
        PricingEntry {
            tier_threshold_tokens: Some(200_000),
            input_above: Some(rate("4.00")),
            output_above: Some(rate("18.00")),
            cache_read_above: Some(rate("0.40")),
            ..snap(&["2.00", "12.00", "0.20"], "google-pricing-2026-07-07")
        },
    );
    t.insert(
        ("google", "gemini-2.5-pro".into()),
        PricingEntry {
            tier_threshold_tokens: Some(200_000),
            input_above: Some(rate("2.50")),
            output_above: Some(rate("15.00")),
            ..snap(&["1.25", "10.00", "0.125"], "google-pricing-2026-07-07")
        },
    );
    for base in [
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
        "gpt-6-sol",
        "gpt-6-luna",
        "gpt-6.1-sol",
    ] {
        let e = t[&("openai", base.to_string())].clone();
        for suffix in ["pro", "900k"] {
            t.insert(("openai", format!("{base}-{suffix}")), e.clone());
        }
    }
    let e = t[&("google", "gemini-3.1-pro".to_string())].clone();
    t.insert(("google", "gemini-3.1-pro-preview".into()), e);
    t
});

static ULTRAFAST: LazyLock<HashMap<&'static str, PricingEntry>> = LazyLock::new(|| {
    HashMap::from([
        (
            "gpt-6-astra",
            tiered(
                &["60.00", "300.00", "6.00", "75.00"],
                ["120.00", "450.00", "12.00", "150.00"],
                "openai-ultrafast-2026-09",
                272_000,
            ),
        ),
        (
            "gpt-6.1-sol",
            tiered(
                &["12.00", "60.00", "0.60", "15.00"],
                ["24.00", "90.00", "1.20", "30.00"],
                "openai-ultrafast-2026-10-08",
                272_000,
            ),
        ),
    ])
});

static FAST_MODE: LazyLock<HashMap<&'static str, PricingEntry>> = LazyLock::new(|| {
    let mut m = HashMap::new();
    for (models, r) in [
        (
            &["claude-opus-4-8", "claude-opus-5"][..],
            ["10.00", "50.00", "1.00", "12.50"],
        ),
        (&["claude-opus-5-5"], ["8.00", "40.00", "0.40", "10.00"]),
        (
            &["claude-fable-5-2", "claude-mythos-5-2"],
            ["16.00", "80.00", "0.40", "20.00"],
        ),
    ] {
        for model in models {
            m.insert(*model, snap(&r, "anthropic-fast-mode-2026-09"));
        }
    }
    m
});

const INCLUDED_NOTE: &str = "subscription-included; no provider invoice for usage";
const GPT62: &[&str] = &["gpt-6.2-astra", "gpt-6.2-sol"];

/// `BillingRoute`.
#[derive(Debug, Clone, PartialEq)]
pub struct BillingRoute {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    /// `subscription_included` | `official_models_api` | `official_docs_snapshot` | `unknown`.
    pub billing_mode: &'static str,
}

/// `resolve_billing_route`.
pub fn resolve_billing_route(model_name: &str, provider: &str, base_url: &str) -> BillingRoute {
    let mut p = provider.trim().to_lowercase();
    let base = base_url.trim().to_lowercase();
    let mut model = model_name.trim().to_string();
    if p.is_empty()
        && let Some((vendor, bare)) = model.split_once('/')
        && ["anthropic", "openai", "google"].contains(&vendor)
    {
        p = vendor.into();
        model = bare.into();
    }
    let host = |d: &str| url::host_matches(base_url, d);
    let mut bare = model.rsplit('/').next().unwrap_or("").to_string();
    let route = |p: &str, m: String, mode| BillingRoute {
        provider: p.into(),
        model: m,
        base_url: base_url.into(),
        billing_mode: mode,
    };
    if p == "openai-codex" {
        return route("openai-codex", model, "subscription_included");
    }
    if p == "openrouter" || host("openrouter.ai") {
        return route("openrouter", model, "official_models_api");
    }
    if p == "nous" || host("inference-api.nousresearch.com") {
        let mut r = route("nous", model, "official_models_api");
        if base_url.is_empty() {
            r.base_url = "https://inference-api.nousresearch.com/v1".into();
        }
        return r;
    }
    let snapshot = match p.as_str() {
        "anthropic" => Some("anthropic"),
        "openai" | "openai-api" => Some("openai"),
        "minimax" => Some("minimax"),
        "minimax-cn" => Some("minimax-cn"),
        "google" | "gemini" | "vertex" | "google-gemini" | "google-ai-studio" | "google-vertex"
        | "vertex-ai" => Some("google"),
        _ if host("aiplatform.googleapis.com") || host("generativelanguage.googleapis.com") => {
            Some("google")
        }
        "fireworks" => Some("fireworks"),
        _ if host("api.fireworks.ai") => Some("fireworks"),
        _ => None,
    };
    if let Some(s) = snapshot {
        if s == "openai"
            && (base_url.is_empty() || host("api.openai.com"))
            && bare.to_lowercase().ends_with("-900k")
        {
            bare.truncate(bare.len() - 5);
        }
        return route(s, bare, "official_docs_snapshot");
    }
    if p == "custom"
        || p == "local"
        || (!base.is_empty() && ["localhost", "127.0.0.1"].contains(&url::hostname(&base).as_str()))
    {
        return route(if p.is_empty() { "custom" } else { &p }, model, "unknown");
    }
    let m = if model.is_empty() {
        String::new()
    } else {
        bare
    };
    route(if p.is_empty() { "unknown" } else { &p }, m, "unknown")
}

fn dotted_to_dashed(s: &str) -> String {
    static RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(\d+)\.(\d+)").unwrap());
    RE.replace_all(s, "$1-$2").into_owned()
}

fn normalize_anthropic(m: &str) -> String {
    let m = m.trim().to_lowercase();
    dotted_to_dashed(m.strip_prefix("anthropic/").unwrap_or(&m))
}

fn normalize_bedrock(m: &str) -> String {
    let m = m.trim().to_lowercase();
    let stripped = [
        "global.", "us.", "eu.", "apac.", "ap.", "au.", "jp.", "ca.", "sa.", "me.", "af.",
    ]
    .iter()
    .find_map(|p| m.strip_prefix(p))
    .unwrap_or(&m);
    let mut n = dotted_to_dashed(stripped);
    for re in [r":\d+$", r"-v\d+$", r"-\d{8}$"] {
        n = regex::Regex::new(re).unwrap().replace(&n, "").into_owned();
    }
    n
}

fn lookup_official(route: &BillingRoute) -> Option<PricingEntry> {
    let model = route.model.to_lowercase();
    let provider = OFFICIAL
        .keys()
        .map(|(p, _)| *p)
        .find(|p| *p == route.provider)?;
    let get = |m: &str| OFFICIAL.get(&(provider, m.to_string())).cloned();
    get(&model).or_else(|| {
        let n = match route.provider.as_str() {
            "anthropic" => normalize_anthropic(&model),
            "bedrock" => normalize_bedrock(&model),
            _ => return None,
        };
        (n != model).then(|| get(&n)).flatten()
    })
}

/// `_pricing_entry_from_metadata`: a models-API payload (`{model_id: {pricing: {...}}}`) → entry.
pub fn pricing_entry_from_metadata(
    metadata: &Map<String, Value>,
    model_id: &str,
    pricing_version: &str,
) -> Option<PricingEntry> {
    let pricing = metadata
        .get(model_id)?
        .get("pricing")
        .cloned()
        .unwrap_or(Value::Null);
    let mut rejected = false;
    let mut rate = |key: &str, aliases: &[&str], per_million: bool| -> Option<i128> {
        let mut raw = pricing.get(key).cloned().unwrap_or(Value::Null);
        for a in aliases {
            if !truthy(&raw) || raw == "" || raw == "0" {
                raw = pricing.get(*a).cloned().unwrap_or(raw);
            }
        }
        let v = parse_rate(&raw)?;
        if v < 0 {
            if key == "request" {
                rejected = true;
            }
            return None;
        }
        Some(if per_million { v * 1_000_000 } else { v })
    };
    let prompt = rate("prompt", &[], true);
    let completion = rate("completion", &[], true);
    let request = rate("request", &[], false);
    let cache_read = rate("cache_read", &["cached_prompt", "input_cache_read"], true);
    let cache_write = rate(
        "cache_write",
        &["cache_creation", "input_cache_write"],
        true,
    );
    let cache_write_1h = rate("cache_write_1h", &["input_cache_write_1h"], true);
    if rejected || (prompt.is_none() && completion.is_none() && request.is_none()) {
        return None;
    }
    Some(PricingEntry {
        input: prompt,
        output: completion,
        cache_read,
        cache_write,
        cache_write_1h,
        request,
        source: "provider_models_api",
        pricing_version: Some(pricing_version.into()),
        ..Default::default()
    })
}

/// `get_pricing_entry`; `catalog` is the route's models-API payload (OpenRouter / endpoint `/models`).
pub fn get_pricing_entry(
    model: &str,
    provider: &str,
    base_url: &str,
    catalog: Option<&Map<String, Value>>,
) -> Option<PricingEntry> {
    let route = resolve_billing_route(model, provider, base_url);
    if route.billing_mode == "subscription_included" {
        return Some(PricingEntry {
            input: Some(0),
            output: Some(0),
            cache_read: Some(0),
            cache_write: Some(0),
            source: "none",
            pricing_version: Some("included-route".into()),
            ..Default::default()
        });
    }
    if route.provider == "openrouter" {
        return catalog
            .and_then(|c| pricing_entry_from_metadata(c, &route.model, "openrouter-models-api"));
    }
    lookup_official(&route).or_else(|| {
        (!route.base_url.is_empty())
            .then(|| {
                catalog.and_then(|c| {
                    pricing_entry_from_metadata(c, &route.model, "openai-compatible-models-api")
                })
            })
            .flatten()
    })
}

/// `CostResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct CostResult {
    pub amount_usd: Option<Usd>,
    /// `actual` | `estimated` | `included` | `unknown`.
    pub status: &'static str,
    pub source: &'static str,
    pub label: String,
    pub pricing_version: Option<String>,
    pub notes: Vec<String>,
}

fn unknown_cost(source: &'static str, note: Option<&str>) -> CostResult {
    CostResult {
        amount_usd: None,
        status: "unknown",
        source,
        label: "n/a".into(),
        pricing_version: None,
        notes: note.map(String::from).into_iter().collect(),
    }
}

fn raw_str<'a>(u: &'a CanonicalUsage, k: &str) -> Option<&'a str> {
    u.raw_usage
        .as_ref()
        .and_then(|r| r.get(k))
        .and_then(Value::as_str)
}

/// `estimate_usage_cost`.
pub fn estimate_usage_cost(
    model: &str,
    usage: &CanonicalUsage,
    provider: &str,
    base_url: &str,
    catalog: Option<&Map<String, Value>>,
) -> CostResult {
    let route = resolve_billing_route(model, provider, base_url);
    if route.billing_mode == "subscription_included" {
        return CostResult {
            amount_usd: Some(Usd(0)),
            status: "included",
            source: "none",
            label: "included".into(),
            pricing_version: Some("included-route".into()),
            notes: vec![INCLUDED_NOTE.into()],
        };
    }
    let mut entry = get_pricing_entry(model, provider, base_url, catalog);
    if route.provider == "anthropic" && raw_str(usage, "speed") == Some("fast") {
        let name = route.model.to_lowercase();
        entry = FAST_MODE
            .get(name.as_str())
            .or_else(|| FAST_MODE.get(normalize_anthropic(&name).as_str()))
            .cloned();
        if entry.is_none() {
            return unknown_cost(
                "official_docs_snapshot",
                Some("fast-mode pricing unavailable for model"),
            );
        }
    }
    let mut tier = raw_str(usage, "service_tier");
    if tier == Some("fast") && GPT62.contains(&route.model.as_str()) {
        tier = Some("priority");
    }
    if route.provider == "openai" && matches!(tier, Some("ultrafast" | "priority")) {
        let served = if GPT62.contains(&route.model.as_str()) {
            let base = OFFICIAL[&("openai", route.model.clone())].clone();
            let launch_end = chrono::DateTime::parse_from_rfc3339("2027-03-01T08:00:00Z").unwrap();
            let mult = if tier == Some("priority") {
                2
            } else if chrono::Utc::now() < launch_end {
                3
            } else {
                6
            };
            let m = |v: Option<i128>| v.map(|x| x * mult);
            Some(PricingEntry {
                input: m(base.input),
                output: m(base.output),
                cache_read: m(base.cache_read),
                cache_write: m(base.cache_write),
                cache_write_1h: m(base.cache_write_1h),
                input_above: m(base.input_above),
                output_above: m(base.output_above),
                cache_read_above: m(base.cache_read_above),
                cache_write_above: m(base.cache_write_above),
                pricing_version: Some(format!(
                    "{}-{}-{mult}x",
                    base.pricing_version.clone().unwrap_or_default(),
                    tier.unwrap()
                )),
                ..base
            })
        } else if tier == Some("ultrafast") {
            ULTRAFAST.get(route.model.as_str()).cloned()
        } else {
            None
        };
        match served {
            Some(e) => entry = Some(e),
            None if tier == Some("ultrafast") => {
                return unknown_cost(
                    "official_docs_snapshot",
                    Some("ultrafast pricing unavailable for model"),
                );
            }
            None => {}
        }
    }
    let Some(entry) = entry else {
        return unknown_cost("none", None);
    };
    let above = entry
        .tier_threshold_tokens
        .is_some_and(|t| usage.prompt_tokens() > t);
    const WRITE_NOTE: &str = "cache-write pricing unavailable for route";
    let one_hour = usage
        .cache_write_by_ttl
        .iter()
        .find(|(t, _)| t == "1h")
        .map_or(0, |(_, n)| *n)
        .min(usage.cache_write_tokens);
    type Row<'a> = (u64, Option<i128>, Option<i128>, Option<&'a str>);
    let mut rows: Vec<Row> = vec![
        (usage.input_tokens, entry.input, entry.input_above, None),
        (usage.output_tokens, entry.output, entry.output_above, None),
        (
            usage.cache_read_tokens,
            entry.cache_read,
            entry.cache_read_above,
            Some("cache-read pricing unavailable for route"),
        ),
    ];
    if one_hour > 0 && entry.source == "provider_models_api" {
        rows.push((
            usage.cache_write_tokens - one_hour,
            entry.cache_write,
            None,
            Some(WRITE_NOTE),
        ));
        rows.push((
            one_hour,
            entry.cache_write_1h.or(entry.cache_write),
            None,
            Some(WRITE_NOTE),
        ));
    } else if one_hour == 0 || entry.input.is_none() {
        rows.push((
            usage.cache_write_tokens,
            entry.cache_write,
            entry.cache_write_above,
            Some(WRITE_NOTE),
        ));
    } else {
        rows.push((
            usage.cache_write_tokens - one_hour,
            entry.cache_write,
            entry.cache_write_above,
            Some(WRITE_NOTE),
        ));
        rows.push((
            one_hour,
            entry.input.map(|v| v * 2),
            entry.input_above.map(|v| v * 2),
            Some(WRITE_NOTE),
        ));
    }
    let mut amount: i128 = 0;
    for (tokens, rate, rate_above, note) in rows {
        let rate = if above && rate_above.is_some() {
            rate_above
        } else {
            rate
        };
        match rate {
            None if tokens > 0 => return unknown_cost(entry.source, note),
            None => {}
            // tokens × (USD/M × 1e9) = USD × 1e15
            Some(r) => amount += tokens as i128 * r,
        }
    }
    if let Some(req) = entry.request
        && usage.request_count > 0
    {
        amount += usage.request_count as i128 * req * 1_000_000;
    }
    let amount = Usd(amount);
    let (mut status, mut label, mut notes) = ("estimated", format_cost_label(amount), vec![]);
    if entry.source == "none" && amount.0 == 0 {
        status = "included";
        label = "included".into();
        notes.push(INCLUDED_NOTE.to_string());
    }
    if route.provider == "openrouter" {
        notes.push("OpenRouter cost is estimated from the models API until reconciled.".into());
    }
    CostResult {
        amount_usd: Some(amount),
        status,
        source: entry.source,
        label,
        pricing_version: entry.pricing_version,
        notes,
    }
}

/// `has_known_pricing`.
pub fn has_known_pricing(
    model: &str,
    provider: &str,
    base_url: &str,
    catalog: Option<&Map<String, Value>>,
) -> bool {
    get_pricing_entry(model, provider, base_url, catalog).is_some()
}

/// GET `<base>/models` → `{id: model_object}` for [`pricing_entry_from_metadata`].
pub async fn fetch_models_metadata(
    base_url: &str,
    api_key: &str,
) -> Result<Map<String, Value>, crate::LlmError> {
    let mut rb = crate::client::http_client()
        .get(format!("{}/models", base_url.trim_end_matches('/')))
        .timeout(std::time::Duration::from_secs(15));
    if !api_key.is_empty() {
        rb = rb.bearer_auth(api_key);
    }
    let resp = rb
        .send()
        .await
        .map_err(|e| crate::LlmError::Transport(e.to_string()))?;
    let v: Value = resp
        .json()
        .await
        .map_err(|e| crate::LlmError::Transport(e.to_string()))?;
    Ok(v.get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| Some((m.get("id")?.as_str()?.to_string(), m.clone())))
        .collect())
}

/// `format_duration_compact`.
pub fn format_duration_compact(seconds: f64) -> String {
    if seconds < 60.0 {
        return format!("{seconds:.0}s");
    }
    let minutes = seconds / 60.0;
    if minutes < 60.0 {
        return format!("{minutes:.0}m");
    }
    let hours = minutes / 60.0;
    if hours < 24.0 {
        let rem = (minutes % 60.0) as i64;
        return if rem > 0 {
            format!("{}h {rem}m", hours as i64)
        } else {
            format!("{}h", hours as i64)
        };
    }
    format!("{:.1}d", hours / 24.0)
}

/// `format_token_count_compact`: `1.5K`, `12M`, `-3.2B`.
pub fn format_token_count_compact(value: i64) -> String {
    let abs = value.unsigned_abs();
    if abs < 1_000 {
        return value.to_string();
    }
    let sign = if value < 0 { "-" } else { "" };
    let (t, sfx) = [(1_000_000_000u64, "B"), (1_000_000, "M"), (1_000, "K")]
        .into_iter()
        .find(|(t, _)| abs >= *t)
        .unwrap();
    let scaled = abs as f64 / t as f64;
    let mut text = if scaled < 10.0 {
        format!("{scaled:.2}")
    } else if scaled < 100.0 {
        format!("{scaled:.1}")
    } else {
        format!("{scaled:.0}")
    };
    if text.contains('.') {
        text = text.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    format!("{sign}{text}{sfx}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shapes_normalize() {
        let chat = normalize_usage(
            &json!({"prompt_tokens": 100, "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 30}}),
            "",
            "chat_completions",
        );
        assert_eq!(
            (
                chat.input_tokens,
                chat.cache_read_tokens,
                chat.output_tokens
            ),
            (70, 30, 20)
        );
        let a = normalize_usage(
            &json!({"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 90, "cache_creation": {"ephemeral_1h_input_tokens": 7}}),
            "anthropic",
            "",
        );
        assert_eq!(
            (a.input_tokens, a.cache_read_tokens, a.prompt_tokens()),
            (10, 90, 100)
        );
        assert_eq!(a.cache_write_by_ttl, vec![("1h".to_string(), 7)]);
        let r = normalize_usage(
            &json!({"input_tokens": 50, "output_tokens": 9, "input_tokens_details": {"cached_tokens": 40}, "output_tokens_details": {"reasoning_tokens": 4}}),
            "",
            "codex_responses",
        );
        assert_eq!((r.input_tokens, r.reasoning_tokens), (10, 4));
        assert_eq!(
            normalize_usage(&json!({"prompt_tokens": -5}), "", "").input_tokens,
            0
        );
    }

    #[test]
    fn labels_round_half_even() {
        assert_eq!(format_cost_label(Usd(0)), "$0.00");
        assert_eq!(format_cost_label(Usd(4_600_000_000_000)), "~$0.0046");
        assert_eq!(format_cost_label(Usd(10_000_000)), "~$<0.0001");
        assert_eq!(format_cost_label(Usd(1_235_000_000_000_000)), "~$1.24");
        assert_eq!(format_cost_label(Usd(1_225_000_000_000_000)), "~$1.22");
    }

    #[test]
    fn snapshot_cost_and_tiers() {
        let u = CanonicalUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        let c = estimate_usage_cost("claude-opus-4.8", &u, "anthropic", "", None);
        assert_eq!(
            (
                c.amount_usd.unwrap().to_string(),
                c.status,
                c.label.as_str()
            ),
            ("30".into(), "estimated", "~$30.00")
        );
        let big = CanonicalUsage {
            input_tokens: 300_000,
            ..Default::default()
        };
        assert_eq!(
            estimate_usage_cost("gemini-3.1-pro", &big, "gemini", "", None)
                .amount_usd
                .unwrap()
                .to_string(),
            "1.2"
        );
        let inc = estimate_usage_cost("gpt-5.5", &u, "openai-codex", "", None);
        assert_eq!((inc.status, inc.label.as_str()), ("included", "included"));
        assert_eq!(
            estimate_usage_cost("mystery", &u, "custom", "", None).label,
            "n/a"
        );
    }

    #[test]
    fn catalog_sentinels_are_not_prices() {
        let cat: Map<String, Value> = serde_json::from_value(json!({
            "a": {"pricing": {"prompt": "0.000003", "completion": "0.000015"}},
            "auto": {"pricing": {"prompt": "-1", "completion": "-1", "request": "-1"}},
        }))
        .unwrap();
        let e = pricing_entry_from_metadata(&cat, "a", "v").unwrap();
        assert_eq!(e.input, Some(rate("3")));
        assert!(pricing_entry_from_metadata(&cat, "auto", "v").is_none());
    }

    #[test]
    fn compact_formats() {
        assert_eq!(format_token_count_compact(1500), "1.5K");
        assert_eq!(format_token_count_compact(12_000_000), "12M");
        assert_eq!(format_token_count_compact(999), "999");
        assert_eq!(format_duration_compact(3660.0), "1h 1m");
        assert_eq!(format_duration_compact(45.0), "45s");
    }
}
