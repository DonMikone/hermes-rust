//! Reasoning-effort vocabulary and policy (`agent/reasoning_effort.py`, `hermes_constants.py:1408-1545`).
//!
//! A reasoning config is upstream's dict: `{"enabled": bool, "effort": "<level>"}` as a JSON object.

use serde_json::{Map, Value, json};

pub const EFFORT_LADDER: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
/// Levels accepted by `agent.reasoning_effort` (besides `none`).
pub const VALID_REASONING_EFFORTS: &[&str] =
    &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
pub const OPENAI_COMPAT_WIRE_EFFORTS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
pub const CODEX_GPT56_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
pub const CODEX_LEGACY_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh"];
pub const CODEX_ASTRA_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub const XAI_GROK46_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];
pub const XAI_LEGACY_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const ACTUAL_RELAY_EFFORTS: &[&str] = &["none", "low", "medium", "high", "max"];
pub const KIMI_K3_EFFORTS: &[&str] = &["low", "high", "max"];
pub const KIMI_K2_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const KIMI_K3_OVERRIDES: &[(&str, &str)] = &[("medium", "high"), ("xhigh", "max")];
pub const OX_ALPHA_EFFORTS: &[&str] = &["low", "high", "max"];
pub const MAX_OVERRIDES: &[(&str, &str)] = &[("xhigh", "max")];
pub const TOKENHUB_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const NEBIUS_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const SOLAR_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const GLM52_EFFORTS: &[&str] = &["high", "max"];
pub const GLM53_EFFORTS: &[&str] = &["low", "medium", "high", "max"];
pub const DEEPSEEK_V4_EFFORTS: &[&str] = &["low", "medium", "high", "max"];
pub const OLLAMA_CLOUD_EFFORTS: &[&str] = &["none", "low", "medium", "high", "max"];
pub const META_AI_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];

fn ladder_idx(level: &str) -> Option<usize> {
    EFFORT_LADDER.iter().position(|l| *l == level)
}

/// `clamp_effort`: requested level onto `supported` (override map first, else nearest weaker
/// supported level, else the weakest supported; never `none`). Unknown inputs pass through.
pub fn clamp_effort(effort: &str, supported: &[&str], overrides: &[(&str, &str)]) -> String {
    let requested = effort.trim().to_ascii_lowercase();
    if requested.is_empty() || supported.is_empty() {
        return effort.to_string();
    }
    let norm: Vec<String> = supported
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| ladder_idx(s).is_some())
        .collect();
    if norm.is_empty() || norm.contains(&requested) {
        return effort.to_string();
    }
    if let Some((_, to)) = overrides.iter().find(|(from, _)| *from == requested)
        && norm.iter().any(|n| n == to)
    {
        return (*to).to_string();
    }
    let Some(req_idx) = ladder_idx(&requested) else {
        return effort.to_string();
    };
    let cands: Vec<usize> = norm
        .iter()
        .filter(|l| *l != "none")
        .filter_map(|l| ladder_idx(l))
        .collect();
    if cands.is_empty() {
        return effort.to_string();
    }
    let idx = cands
        .iter()
        .copied()
        .filter(|&i| i < req_idx)
        .max()
        .unwrap_or_else(|| *cands.iter().min().unwrap());
    EFFORT_LADDER[idx].to_string()
}

/// `clamp_effort` for an optional input (`None` stays `None`).
pub fn clamp_opt(
    effort: Option<&str>,
    supported: &[&str],
    overrides: &[(&str, &str)],
) -> Option<String> {
    effort.map(|e| clamp_effort(e, supported, overrides))
}

/// `enabled is False` on a reasoning config.
pub fn is_disabled(cfg: Option<&Value>) -> bool {
    cfg.and_then(|c| c.get("enabled")) == Some(&Value::Bool(false))
}

/// Lowercased `effort` field (empty when absent).
pub fn effort_field(cfg: Option<&Value>) -> String {
    cfg.and_then(|c| c.get("effort"))
        .map(py_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Python `str(x or "")` for a JSON scalar.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null | Value::Bool(false) => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        other => other.to_string(),
    }
}

/// `requested_effort`: lowercased effort unless disabled/empty.
pub fn requested_effort(cfg: Option<&Value>) -> Option<String> {
    if !cfg.is_some_and(Value::is_object) || is_disabled(cfg) {
        return None;
    }
    Some(effort_field(cfg)).filter(|e| !e.is_empty())
}

/// `tokenhub_effort`.
pub fn tokenhub_effort(requested: Option<&str>) -> String {
    match requested {
        None => "high".into(),
        Some(r) => Some(clamp_effort(r, TOKENHUB_EFFORTS, &[]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "high".into()),
    }
}

/// `kimi_supported_efforts`: K3 slugs get low/high/max.
pub fn kimi_supported_efforts(model: &str) -> &'static [&'static str] {
    let m = model.trim().to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or("");
    let bytes = m.as_bytes();
    let is_k3 = m.match_indices("k3").any(|(i, _)| {
        let before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let after = i + 2 >= bytes.len() || !bytes[i + 2].is_ascii_alphanumeric();
        before && after
    });
    if is_k3 {
        KIMI_K3_EFFORTS
    } else {
        KIMI_K2_EFFORTS
    }
}

fn bare(model: &str) -> String {
    model
        .trim()
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

pub fn is_astra_model(model: &str) -> bool {
    matches!(bare(model).as_str(), "gpt-6-astra" | "gpt-6-astra-900k")
}

pub fn is_gpt62_model(model: &str) -> bool {
    let b = bare(model);
    matches!(
        b.strip_suffix("-900k").unwrap_or(&b),
        "gpt-6.2-astra" | "gpt-6.2-sol"
    )
}

/// `codex_supported_efforts`.
pub fn codex_supported_efforts(model: &str) -> &'static [&'static str] {
    let b = bare(model);
    if is_astra_model(model) || is_gpt62_model(model) || b.starts_with("gpt-6.1-sol") {
        return CODEX_ASTRA_EFFORTS;
    }
    if b.contains("gpt-5.6")
        || b.starts_with("gpt-6-sol")
        || b.starts_with("gpt-6-luna")
        || b == "gpt-daybreak-blue-latest"
        || b == "gpt-daybreak-blue-latest-900k"
    {
        CODEX_GPT56_EFFORTS
    } else {
        CODEX_LEGACY_EFFORTS
    }
}

/// `thinking_toggle_extras` → `(extra_body, top_level)`.
pub fn thinking_toggle_extras(
    cfg: Option<&Value>,
    efforts: &[&str],
    overrides: &[(&str, &str)],
    always_emit_toggle: bool,
) -> (Map<String, Value>, Map<String, Value>) {
    let mut eb = Map::new();
    let mut top = Map::new();
    if cfg.is_some_and(Value::is_object) && is_disabled(cfg) {
        eb.insert("thinking".into(), json!({"type": "disabled"}));
        return (eb, top);
    }
    let effort = requested_effort(cfg).filter(|e| e != "none");
    let clamped = clamp_opt(effort.as_deref(), efforts, overrides);
    match clamped {
        Some(c) if efforts.contains(&c.as_str()) => {
            if always_emit_toggle {
                eb.insert("thinking".into(), json!({"type": "enabled"}));
            }
            top.insert("reasoning_effort".into(), Value::String(c));
        }
        _ => {
            eb.insert("thinking".into(), json!({"type": "enabled"}));
        }
    }
    (eb, top)
}

/// `generic_nested_reasoning`.
pub fn generic_nested_reasoning(cfg: Option<&Value>) -> Map<String, Value> {
    let mut m = Map::new();
    let Some(c) = cfg.filter(|c| c.as_object().is_some_and(|o| !o.is_empty())) else {
        return m;
    };
    if is_disabled(Some(c)) {
        m.insert("reasoning".into(), json!({"enabled": false}));
    } else {
        let effort = c
            .get("effort")
            .map(py_str)
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "medium".into());
        m.insert(
            "reasoning".into(),
            json!({"enabled": true, "effort": effort}),
        );
    }
    m
}

/// `clamp_reasoning_config`: the config with its effort clamped onto `supported`.
pub fn clamp_reasoning_config(cfg: Option<&Value>, supported: &[&str]) -> Option<Value> {
    let c = cfg?;
    if !c.is_object() {
        return Some(c.clone());
    }
    let effort = effort_field(Some(c));
    if effort.is_empty() {
        return Some(c.clone());
    }
    let clamped = clamp_effort(&effort, supported, &[]);
    if clamped == effort {
        return Some(c.clone());
    }
    let mut out = c.clone();
    out["effort"] = Value::String(clamped);
    Some(out)
}

/// `dashscope_preserve_thinking_extras`.
pub fn dashscope_preserve_thinking_extras(model: &str) -> Map<String, Value> {
    let m = model.trim().to_ascii_lowercase();
    let mut out = Map::new();
    if ["qwen3.6", "qwen3.7", "qwen3.8", "kimi-k2.6", "kimi-k2.7"]
        .iter()
        .any(|t| m.contains(t))
    {
        out.insert("preserve_thinking".into(), Value::Bool(true));
    } else if m.starts_with("glm-5") {
        out.insert("clear_thinking".into(), Value::Bool(false));
    }
    out
}

/// `ox_alpha_reasoning_extras` (OpenCode Zen `x-preview-f-free`).
pub fn ox_alpha_reasoning_extras(cfg: Option<&Value>, model: &str) -> Option<String> {
    if bare(model) != "x-preview-f-free" {
        return None;
    }
    let effort = requested_effort(cfg).filter(|e| e != "none");
    clamp_opt(effort.as_deref(), OX_ALPHA_EFFORTS, MAX_OVERRIDES)
        .filter(|c| OX_ALPHA_EFFORTS.contains(&c.as_str()))
}

/// `parse_reasoning_effort`: `None` for empty/unknown; disabled for none/false/disabled/YAML false.
pub fn parse_reasoning_effort(effort: &Value) -> Option<Value> {
    match effort {
        Value::Null | Value::Bool(true) => None,
        Value::Object(o) => {
            if o.get("enabled") == Some(&Value::Bool(false)) {
                return Some(json!({"enabled": false}));
            }
            let level = o.get("effort").map(py_str).unwrap_or_default();
            let level = level.trim();
            (!level.is_empty()).then(|| json!({"enabled": true, "effort": level}))
        }
        other => {
            let s = match other {
                Value::Bool(false) => "false".to_string(),
                Value::String(s) => s.trim().to_ascii_lowercase(),
                v => v.to_string().to_ascii_lowercase(),
            };
            if ["none", "false", "disabled"].contains(&s.as_str()) {
                Some(json!({"enabled": false}))
            } else if VALID_REASONING_EFFORTS.contains(&s.as_str()) {
                Some(json!({"enabled": true, "effort": s}))
            } else {
                None
            }
        }
    }
}

fn model_variants(model: &str) -> Vec<String> {
    use std::sync::LazyLock;
    static DASH_TO_DOT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(\d)-(\d)").unwrap());
    static DOT_TO_DASH: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(\d)\.(\d)").unwrap());
    let d2d = |s: &str| DASH_TO_DOT.replace_all(s, "$1.$2").into_owned();
    let d2h = |s: &str| DOT_TO_DASH.replace_all(s, "$1-$2").into_owned();
    let mut out: Vec<String> = Vec::new();
    let add = |out: &mut Vec<String>, v: String| {
        if !v.is_empty() && !out.contains(&v) {
            out.push(v);
        }
    };
    let add_derived = |out: &mut Vec<String>, s: &str| {
        let dashed = s.replace('.', "-");
        let dotted = s.replace('-', ".");
        for v in [
            s.to_string(),
            dashed.clone(),
            dotted.clone(),
            d2d(s),
            d2h(s),
            d2d(&dashed),
            d2h(&dotted),
        ] {
            add(out, v);
        }
    };
    add_derived(&mut out, model);
    let parts: Vec<&str> = model.split('/').collect();
    if parts.len() >= 2 {
        add_derived(&mut out, parts[parts.len() - 1]);
    }
    if parts.len() >= 3 {
        add_derived(&mut out, &parts[1..].join("/"));
    }
    const PROVIDERS: &[&str] = &[
        "anthropic",
        "openai",
        "google",
        "openrouter",
        "groq",
        "mistral",
        "xai",
        "cohere",
        "perplexity",
        "together",
        "fireworks",
        "deepseek",
    ];
    for v in out.clone().iter().filter(|v| !v.contains('/')) {
        for p in PROVIDERS {
            add(&mut out, format!("{p}/{v}"));
        }
    }
    const AGGS: &[&str] = &["openrouter", "opencode", "fireworks", "groq", "together"];
    for v in out.clone().iter().filter(|v| v.matches('/').count() == 1) {
        for a in AGGS {
            add(&mut out, format!("{a}/{v}"));
        }
    }
    out
}

/// `resolve_per_model_reasoning_effort` (spelling-tolerant `agent.reasoning_overrides` lookup).
pub fn per_model_reasoning(model: &str, overrides: Option<&Value>) -> Option<Value> {
    let o = overrides?.as_object().filter(|o| !o.is_empty())?;
    if model.is_empty() {
        return None;
    }
    let variants = model_variants(model);
    for v in &variants {
        if let Some(r) = o.get(v).and_then(parse_reasoning_effort) {
            return Some(r);
        }
    }
    for (key, raw) in o {
        if !key.contains('/') {
            continue;
        }
        let parts: Vec<&str> = key.split('/').collect();
        let mut forms = model_variants(parts[parts.len() - 1]);
        if parts.len() >= 3 {
            forms.extend(model_variants(&parts[1..].join("/")));
        }
        if forms.iter().any(|f| variants.contains(f))
            && let Some(r) = parse_reasoning_effort(raw)
        {
            return Some(r);
        }
    }
    None
}

/// `resolve_reasoning_config`: per-model override, then `agent.reasoning_effort`.
pub fn resolve_reasoning_config(cfg: &Value, model: &str) -> Option<Value> {
    let agent = cfg.get("agent");
    let mut model = model.to_string();
    if model.is_empty() {
        model = match cfg.get("model") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Object(o)) => o
                .get("default")
                .or_else(|| o.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            _ => String::new(),
        };
    }
    if let Some(r) = per_model_reasoning(&model, agent.and_then(|a| a.get("reasoning_overrides"))) {
        return Some(r);
    }
    let effort = agent.and_then(|a| a.get("reasoning_effort"))?;
    let parsed = parse_reasoning_effort(effort);
    if parsed.is_none() && !py_str(effort).trim().is_empty() {
        tracing::warn!(
            "Unknown reasoning_effort '{}', using default (medium)",
            py_str(effort)
        );
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_never_escalates_and_honours_overrides() {
        assert_eq!(
            clamp_effort("medium", KIMI_K3_EFFORTS, KIMI_K3_OVERRIDES),
            "high"
        );
        assert_eq!(clamp_effort("medium", KIMI_K3_EFFORTS, &[]), "low");
        assert_eq!(
            clamp_effort("ultra", OPENAI_COMPAT_WIRE_EFFORTS, &[]),
            "max"
        );
        assert_eq!(clamp_effort("minimal", GLM52_EFFORTS, &[]), "high");
        assert_eq!(clamp_effort("bogus", GLM52_EFFORTS, &[]), "bogus");
        assert_eq!(
            clamp_effort("xhigh", DEEPSEEK_V4_EFFORTS, MAX_OVERRIDES),
            "max"
        );
    }

    #[test]
    fn parse_effort_forms() {
        assert_eq!(
            parse_reasoning_effort(&json!(false)),
            Some(json!({"enabled": false}))
        );
        assert_eq!(
            parse_reasoning_effort(&json!("None")),
            Some(json!({"enabled": false}))
        );
        assert_eq!(
            parse_reasoning_effort(&json!("HIGH")),
            Some(json!({"enabled": true, "effort": "high"}))
        );
        assert_eq!(parse_reasoning_effort(&json!("hgih")), None);
        assert_eq!(
            parse_reasoning_effort(&json!({"effort": "fast"})),
            Some(json!({"enabled": true, "effort": "fast"}))
        );
    }

    #[test]
    fn overrides_match_spelling_variants() {
        let o = json!({"claude-opus-4.5": "low", "ollama-local/qwen3.6:27b": "high"});
        assert_eq!(
            per_model_reasoning("anthropic/claude-opus-4-5", Some(&o)),
            Some(json!({"enabled": true, "effort": "low"}))
        );
        assert_eq!(
            per_model_reasoning("qwen3.6:27b", Some(&o)),
            Some(json!({"enabled": true, "effort": "high"}))
        );
    }

    #[test]
    fn kimi_k3_detection() {
        assert_eq!(kimi_supported_efforts("kimi-k3"), KIMI_K3_EFFORTS);
        assert_eq!(
            kimi_supported_efforts("moonshotai/kimi-k2.5"),
            KIMI_K2_EFFORTS
        );
    }
}
