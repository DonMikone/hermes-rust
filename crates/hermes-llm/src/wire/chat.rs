//! OpenAI Chat Completions request kwargs (`agent/transports/chat_completions.py`) with every
//! provider profile hook (`plugins/model-providers/*`).

use super::{R, RC, RD, bound_cache_key_field, cache_scope, content_cache_key};
use crate::effort::{self as e, py_str};
use crate::profiles::{self, Profile};
use crate::transport::ChatRequest;
use crate::url;
use hermes_core::pyjson::{Style, dumps};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const STRIP_MSG_KEYS: &[&str] = &[
    "codex_reasoning_items",
    "codex_message_items",
    "tool_name",
    "effect_disposition",
    "timestamp",
    "platform_message_id",
    "message_id",
    "api_content",
    "anthropic_content_blocks",
    "bedrock_content_blocks",
    "message_uid",
    "data_use",
];
const RESPONSES_TOOL_CALL_FIELDS: &[&str] = &["call_id", "response_item_id", "_codex_output_index"];
/// Models that take the `developer` system role (`DEVELOPER_ROLE_MODELS`).
pub const DEVELOPER_ROLE_MODELS: &[&str] = &["gpt-5", "codex"];

/// Resolved request-compat knobs (`agent/request_compat.RequestCompat`).
#[derive(Debug, Clone)]
pub struct Compat {
    pub max_tokens_param: Option<&'static str>,
    pub system_role: &'static str,
    pub prompt_cache_key: bool,
}

/// `resolve_request_compat` without per-model declarations (none ship built in).
pub fn compat(
    model: &str,
    base_url: &str,
    profile: Option<&Profile>,
    supports_prompt_cache_key: bool,
) -> Compat {
    let m = model.to_ascii_lowercase();
    let role = if DEVELOPER_ROLE_MODELS.iter().any(|p| m.contains(p)) {
        "developer"
    } else {
        "system"
    };
    let cache = match profile {
        Some(p) => p.supports_prompt_cache_key,
        None => supports_prompt_cache_key || url::hostname(base_url) == "api.openai.com",
    };
    Compat {
        max_tokens_param: None,
        system_role: role,
        prompt_cache_key: cache,
    }
}

/// Gemini route (keeps tool-call `extra_content` thought signatures).
fn consumes_thought_signature(model: &str, base_url: &str, provider: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("gemini")
        || m.contains("gemma")
        || ["gemini", "vertex"].contains(&provider.trim().to_ascii_lowercase().as_str())
        || [
            "generativelanguage.googleapis.com",
            "aiplatform.googleapis.com",
        ]
        .iter()
        .any(|h| url::host_matches(base_url, h))
}

fn requires_mistral_ids(provider: &str, model: &str, base_url: &str) -> bool {
    let m = model.to_ascii_lowercase();
    provider.trim().eq_ignore_ascii_case("mistral")
        || url::host_matches(base_url, "mistral.ai")
        || [
            "mistral",
            "magistral",
            "mixtral",
            "devstral",
            "codestral",
            "ministral",
            "pixtral",
            "voxtral",
        ]
        .iter()
        .any(|k| m.contains(k))
}

/// 9-char base62 id Mistral accepts (stable digest of the source id).
pub fn mistral_tool_id(key: &str) -> String {
    if key.len() == 9 && key.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return key.to_string();
    }
    const ALPHA: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let d = Sha256::digest(key.as_bytes());
    let mut n = u64::from_be_bytes(d[..8].try_into().unwrap());
    (0..9)
        .map(|_| {
            let c = ALPHA[(n % 62) as usize] as char;
            n /= 62;
            c
        })
        .collect()
}

/// `coalesce_tool_call_id`: `call_id` first, call half of `call|item`.
pub fn coalesce_tool_call_id(tc: &Value) -> String {
    for k in ["call_id", "id"] {
        if let Some(v) = tc
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let head = v.split('|').next().unwrap_or("").trim();
            return if head.is_empty() {
                v.to_string()
            } else {
                head.to_string()
            };
        }
    }
    String::new()
}

fn replayable_signature(extra: &Value) -> bool {
    let cand = extra
        .get("thought_signature")
        .or_else(|| extra.get("google").and_then(|g| g.get("thought_signature")));
    cand.and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// `ChatCompletionsTransport.convert_messages` sanitization.
fn sanitize(messages: &mut [Value], provider: &str, model: &str, base_url: &str) {
    let strip_extra = !consumes_thought_signature(model, base_url, provider);
    let carriers = super::route_carriers(provider, base_url);
    let strip_reasoning: Vec<&str> = [
        ("reasoning_content", RC),
        ("reasoning", R),
        ("reasoning_details", RD),
    ]
    .into_iter()
    .filter(|(_, bit)| carriers & bit == 0)
    .map(|(k, _)| k)
    .collect();
    let mistral = requires_mistral_ids(provider, model, base_url);
    for msg in messages.iter_mut() {
        let Some(o) = msg.as_object_mut() else {
            continue;
        };
        let role = o
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        o.retain(|k, _| !STRIP_MSG_KEYS.contains(&k.as_str()) && !k.starts_with('_'));
        if role == "assistant" {
            for k in &strip_reasoning {
                o.remove(*k);
            }
        }
        if let Some(Value::Array(details)) = o.get_mut("reasoning_details") {
            details.retain(|d| {
                !d.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.ends_with(".native_assistant"))
            });
        }
        if role == "tool" {
            o.remove("name");
            if mistral {
                let key = coalesce_tool_call_id(&json!({"id": o.get("tool_call_id")}));
                if !key.is_empty() {
                    o.insert("tool_call_id".into(), Value::String(mistral_tool_id(&key)));
                }
            }
        }
        let empty_calls = role == "assistant"
            && o.get("tool_calls")
                .is_some_and(|t| t.is_null() || t.as_array().is_some_and(Vec::is_empty));
        if empty_calls {
            o.remove("tool_calls");
        } else if let Some(Value::Array(calls)) = o.get_mut("tool_calls") {
            for tc in calls.iter_mut() {
                let key = if mistral {
                    coalesce_tool_call_id(tc)
                } else {
                    String::new()
                };
                let Some(t) = tc.as_object_mut() else {
                    continue;
                };
                for k in RESPONSES_TOOL_CALL_FIELDS {
                    t.remove(*k);
                }
                if t.get("extra_content")
                    .is_some_and(|x| strip_extra || !replayable_signature(x))
                {
                    t.remove("extra_content");
                }
                if !key.is_empty() {
                    t.insert("id".into(), Value::String(mistral_tool_id(&key)));
                }
            }
        }
    }
}

fn swap_developer_role(messages: &mut [Value], role: &str) {
    if role == "developer"
        && let Some(first) = messages.first_mut()
        && first.get("role").and_then(Value::as_str) == Some("system")
    {
        first["role"] = "developer".into();
    }
}

/// `is_moonshot_model`.
pub fn is_moonshot_model(model: &str) -> bool {
    let b = model.trim().to_ascii_lowercase();
    if b.is_empty() {
        return false;
    }
    let tail = b.rsplit('/').next().unwrap_or("");
    tail.starts_with("kimi-")
        || tail == "kimi"
        || tail == "k3"
        || tail.starts_with("k3.")
        || tail.starts_with("k3-")
        || b.contains("moonshot")
        || b.contains("/kimi")
        || b.starts_with("kimi")
}

fn repair_schema(node: &Value) -> Value {
    const MAP_KEYS: &[&str] = &["properties", "patternProperties", "$defs", "definitions"];
    const LIST_KEYS: &[&str] = &["anyOf", "oneOf", "allOf", "prefixItems"];
    const NODE_KEYS: &[&str] = &[
        "items",
        "contains",
        "not",
        "additionalProperties",
        "propertyNames",
        "if",
        "then",
        "else",
    ];
    match node {
        Value::Array(a) => Value::Array(a.iter().map(repair_schema).collect()),
        Value::Object(o) => {
            let mut r = Map::new();
            for (k, v) in o {
                let nv = match v {
                    Value::Object(m) if MAP_KEYS.contains(&k.as_str()) => Value::Object(
                        m.iter()
                            .map(|(sk, sv)| (sk.clone(), repair_schema(sv)))
                            .collect(),
                    ),
                    Value::Array(_) if LIST_KEYS.contains(&k.as_str()) => repair_schema(v),
                    Value::Object(_) if NODE_KEYS.contains(&k.as_str()) => repair_schema(v),
                    _ => v.clone(),
                };
                r.insert(k.clone(), nv);
            }
            if let Some(Value::Array(any)) = r.get("anyOf").cloned() {
                r.remove("type");
                let non_null: Vec<Value> = any
                    .iter()
                    .filter(|b| {
                        b.is_object() && b.get("type").and_then(Value::as_str) != Some("null")
                    })
                    .cloned()
                    .collect();
                if non_null.is_empty() || non_null.len() == any.len() {
                    return Value::Object(r);
                }
                if non_null.len() > 1 {
                    r.insert("anyOf".into(), Value::Array(non_null));
                    return Value::Object(r);
                }
                r.remove("anyOf");
                if let Value::Object(only) = &non_null[0] {
                    for (k, v) in only {
                        r.insert(k.clone(), v.clone());
                    }
                }
            }
            r.remove("nullable");
            if !r.contains_key("$ref") {
                fill_missing_type(&mut r);
            }
            let scalar = r
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| ["string", "integer", "number", "boolean"].contains(&t));
            if scalar && let Some(Value::Array(en)) = r.get("enum").cloned() {
                let cleaned: Vec<Value> = en
                    .into_iter()
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .collect();
                if cleaned.is_empty() {
                    r.remove("enum");
                } else {
                    r.insert("enum".into(), Value::Array(cleaned));
                }
            }
            if r.get("type").and_then(Value::as_str) == Some("object") {
                ensure_required(&mut r);
            }
            Value::Object(r)
        }
        other => other.clone(),
    }
}

fn ensure_required(node: &mut Map<String, Value>) {
    let props: Option<Vec<String>> = node
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| p.keys().cloned().collect());
    match node.get("required").and_then(Value::as_array).cloned() {
        Some(req) => {
            if let Some(props) = props {
                let kept: Vec<Value> = req
                    .into_iter()
                    .filter(|r| r.as_str().is_some_and(|s| props.iter().any(|p| p == s)))
                    .collect();
                node.insert("required".into(), Value::Array(kept));
            }
        }
        None => {
            node.insert("required".into(), json!([]));
        }
    }
}

fn fill_missing_type(node: &mut Map<String, Value>) {
    match node.get("type") {
        Some(Value::Array(ts)) => {
            let concrete = ts
                .iter()
                .filter_map(Value::as_str)
                .find(|t| !t.is_empty() && *t != "null")
                .unwrap_or("string")
                .to_string();
            node.insert("type".into(), Value::String(concrete));
            return;
        }
        Some(t) if !t.is_null() && t.as_str() != Some("") => return,
        _ => {}
    }
    let inferred = if ["properties", "required", "additionalProperties"]
        .iter()
        .any(|k| node.contains_key(*k))
    {
        "object"
    } else if node.contains_key("items") || node.contains_key("prefixItems") {
        "array"
    } else if let Some(sample) = node
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        match sample {
            Value::Bool(_) => "boolean",
            Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
            Value::Number(_) => "number",
            _ => "string",
        }
    } else if ["if", "then", "else"].iter().any(|k| node.contains_key(*k)) {
        return;
    } else {
        "string"
    };
    node.insert("type".into(), inferred.into());
}

/// `sanitize_moonshot_tools`: Moonshot's stricter JSON-Schema flavour.
pub fn sanitize_moonshot_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            let Some(f) = t.get("function").filter(|f| f.is_object()) else {
                return t.clone();
            };
            let params = match f.get("parameters") {
                Some(p @ Value::Object(_)) => {
                    let mut r = repair_schema(p);
                    if let Value::Object(o) = &mut r {
                        o.insert("type".into(), "object".into());
                        o.entry("properties").or_insert_with(|| json!({}));
                        ensure_required(o);
                    }
                    r
                }
                _ => json!({"type": "object", "properties": {}, "required": []}),
            };
            let mut t2 = t.clone();
            t2["function"]["parameters"] = params;
            t2
        })
        .collect()
}

// ── Gemini thinking (shared with OpenRouter/Vertex/custom Gemini routes) ──

fn gemini_version(bare: &str) -> (u32, u32) {
    let Some(rest) = bare.strip_prefix("gemini-") else {
        return (0, 0);
    };
    let major: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let Ok(maj) = major.parse() else {
        return (0, 0);
    };
    let after = &rest[major.len()..];
    let minor = after
        .strip_prefix('.')
        .map(|s| {
            s.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (maj, minor)
}

fn bare_gemini(model: &str) -> String {
    let name = model.trim();
    for p in ["google/", "gemini/"] {
        if name.to_ascii_lowercase().starts_with(p) {
            let s = name[p.len()..].trim();
            return if s.is_empty() {
                name.to_string()
            } else {
                s.to_string()
            };
        }
    }
    name.to_string()
}

fn gemini_uses_level(model: &str) -> bool {
    let b = bare_gemini(model).to_ascii_lowercase();
    (b.starts_with("gemini-") && b.ends_with("-latest")) || gemini_version(&b) >= (3, 0)
}

/// `build_gemini_thinking_config` (camelCase, Gemini models only).
pub fn gemini_thinking_config(
    model: &str,
    reasoning: Option<&Value>,
) -> Option<Map<String, Value>> {
    let rc = reasoning.filter(|r| r.is_object())?;
    let nm = model.trim().to_ascii_lowercase();
    let nm = nm.strip_prefix("google/").unwrap_or(&nm).to_string();
    if !nm.starts_with("gemini") {
        return None;
    }
    let raw_effort = py_str(rc.get("effort").unwrap_or(&Value::Null));
    let mut eff = if raw_effort.is_empty() {
        "medium".to_string()
    } else {
        raw_effort.trim().to_ascii_lowercase()
    };
    let disabled = e::is_disabled(Some(rc)) || eff == "none";
    let mut c = Map::new();
    if nm.starts_with("gemini-4") {
        let levels = ["low", "medium", "high"];
        let level = if disabled {
            "low".to_string()
        } else {
            e::clamp_effort(&eff, &levels, &[])
        };
        c.insert("includeThoughts".into(), Value::Bool(!disabled));
        c.insert(
            "thinkingLevel".into(),
            Value::String(if levels.contains(&level.as_str()) {
                level
            } else {
                "medium".into()
            }),
        );
        return Some(c);
    }
    if disabled {
        c.insert("includeThoughts".into(), Value::Bool(false));
        if nm.starts_with("gemini-2.5-") {
            c.insert("thinkingBudget".into(), json!(0));
        } else if gemini_uses_level(&nm) {
            c.insert("thinkingLevel".into(), "low".into());
        }
        return Some(c);
    }
    c.insert("includeThoughts".into(), Value::Bool(true));
    if nm.starts_with("gemini-2.5-") {
        return Some(c);
    }
    if !e::VALID_REASONING_EFFORTS.contains(&eff.as_str()) {
        eff = "medium".into();
    }
    let high = ["high", "xhigh", "max", "ultra"].contains(&eff.as_str());
    if gemini_uses_level(&nm) {
        let lvl = if nm.contains("pro") {
            if high { "high" } else { "low" }
        } else if eff == "minimal" || eff == "low" {
            "low"
        } else if high {
            "high"
        } else {
            "medium"
        };
        c.insert("thinkingLevel".into(), lvl.into());
    }
    Some(c)
}

/// `snake_case_gemini_thinking_config`.
pub fn gemini_snake(c: &Map<String, Value>) -> Option<Value> {
    let mut t = Map::new();
    if let Some(Value::Bool(b)) = c.get("includeThoughts") {
        t.insert("include_thoughts".into(), Value::Bool(*b));
    }
    if let Some(l) = c
        .get("thinkingLevel")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        t.insert(
            "thinking_level".into(),
            Value::String(l.trim().to_ascii_lowercase()),
        );
    }
    if let Some(b) = c.get("thinkingBudget").and_then(Value::as_f64) {
        t.insert("thinking_budget".into(), json!(b as i64));
    }
    (!t.is_empty()).then_some(Value::Object(t))
}

fn raise_gemini_max_tokens(model: &str, reasoning: Option<&Value>, requested: u64) -> u64 {
    let Some(tc) = gemini_thinking_config(model, reasoning) else {
        return requested;
    };
    let hidden = tc.get("includeThoughts") == Some(&Value::Bool(false));
    let budget = tc.get("thinkingBudget").and_then(Value::as_i64);
    let headroom =
        !hidden && !(budget.is_some_and(|b| b <= 0) && !tc.contains_key("thinkingLevel"));
    if requested == 0 || headroom {
        requested.max(65535)
    } else {
        requested
    }
}

fn is_native_gemini(base_url: &str) -> bool {
    let n = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
    !n.ends_with("/openai") && n.contains("generativelanguage.googleapis.com")
}

// ── profile hooks ──

/// Inputs every profile hook may read.
struct HookCtx<'a> {
    model: &'a str,
    base_url: &'a str,
    session_id: Option<&'a str>,
    cache_scope_id: Option<&'a str>,
    reasoning: Option<&'a Value>,
    supports_reasoning: bool,
    ollama_num_ctx: Option<u64>,
    qwen_meta: Option<Value>,
}

type Extras = (Map<String, Value>, Map<String, Value>);

fn one(k: &str, v: Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(k.into(), v);
    m
}

fn flat(model: &str) -> String {
    model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn deepseek_extras(rc: Option<&Value>, model: &str) -> Extras {
    let m = model.trim().to_ascii_lowercase();
    let v4 = m.starts_with("deepseek-v") && !m.starts_with("deepseek-v3");
    if !v4 && m != "deepseek-flash" {
        return Default::default();
    }
    let (eb, top) = e::thinking_toggle_extras(rc, e::DEEPSEEK_V4_EFFORTS, e::MAX_OVERRIDES, true);
    if rc.is_some() && ["none", "false", "disabled"].contains(&e::effort_field(rc).as_str()) {
        return (one("thinking", json!({"type": "disabled"})), Map::new());
    }
    (eb, top)
}

fn looks_like_ollama(base_url: &str) -> bool {
    let Some(p) = url::parse(base_url) else {
        return false;
    };
    match p.port() {
        Err(()) => return false,
        Ok(Some(11434)) => return true,
        _ => {}
    }
    let host = p.hostname();
    !host.is_empty()
        && (host == "ollama.com"
            || host.ends_with(".ollama.com")
            || host.split('.').any(|l| l == "ollama"))
}

fn glm_supports_thinking(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    let Some(rest) = m.strip_prefix("glm-") else {
        return false;
    };
    let major: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let Ok(maj) = major.parse::<u32>() else {
        return false;
    };
    let minor = rest[major.len()..]
        .strip_prefix('.')
        .map(|s| {
            s.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    (maj, minor) >= (4, 5)
}

fn has_token(model: &str, tokens: &[&str]) -> bool {
    let m = model.trim().to_ascii_lowercase();
    tokens.iter().any(|t| m.contains(t))
}

const GLM53: &[&str] = &["glm-5.3", "glm-5-3", "glm-5p3"];
const GLM52: &[&str] = &[
    "glm-5.2", "glm-5-2", "glm-5p2", "glm-5.3", "glm-5-3", "glm-5p3",
];

/// OpenRouter Claude models whose reasoning is optional (the rest are mandatory-thinking).
const OR_ANTHROPIC_OPTIONAL: &[&str] = &[
    "claude-3",
    "claude-opus-4-0",
    "claude-opus-4.0",
    "claude-opus-4-1",
    "claude-opus-4.1",
    "claude-sonnet-4-0",
    "claude-sonnet-4.0",
    "claude-opus-4-2025",
    "claude-sonnet-4-2025",
    "claude-opus-4-5",
    "claude-opus-4.5",
    "claude-sonnet-4-5",
    "claude-sonnet-4.5",
    "claude-haiku-4-5",
    "claude-haiku-4.5",
];

fn or_reasoning_mandatory(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    if !(m.starts_with("anthropic/") || m.starts_with("claude")) && !m.contains("claude") {
        return false;
    }
    !OR_ANTHROPIC_OPTIONAL.iter().any(|s| m.contains(s))
}

/// OpenRouter speed-tier endpoint pins (`OPENROUTER_ENDPOINT_PINS`).
fn or_pin(model: &str) -> Option<(&'static str, &'static [&'static str])> {
    const BASES: &[&str] = &["openai/gpt-6-astra", "openai/gpt-6-astra-pro"];
    const TIERS: &[(&str, &[&str])] = &[
        ("", &["openai", "azure", "azure/us"]),
        ("-fast", &["openai/fast"]),
        ("-flex", &["openai/flex"]),
    ];
    for b in BASES {
        for (suffix, tags) in TIERS {
            if model.strip_prefix(b) == Some(suffix) {
                return Some((b, tags));
            }
        }
    }
    None
}

fn pareto_score(raw: Option<f64>) -> Option<f64> {
    raw.filter(|s| (0.0..=1.0).contains(s))
}

/// `build_api_kwargs_extras` per profile → `(extra_body, top_level)`.
fn profile_extras(p: &Profile, c: &HookCtx<'_>) -> Extras {
    let rc = c.reasoning;
    let rc_dict = rc.filter(|r| r.is_object());
    match p.name {
        "actual" => {
            let Some(rc) = rc_dict else {
                return Default::default();
            };
            if !e::is_disabled(Some(rc)) && e::effort_field(Some(rc)) == "none" {
                return (
                    one("thinking", json!({"type": "disabled"})),
                    one("reasoning_effort", "none".into()),
                );
            }
            e::thinking_toggle_extras(Some(rc), e::ACTUAL_RELAY_EFFORTS, &[], true)
        }
        "ai-gateway" => {
            if !c.supports_reasoning {
                return Default::default();
            }
            let r = rc
                .cloned()
                .unwrap_or_else(|| json!({"enabled": true, "effort": "medium"}));
            (one("reasoning", r), Map::new())
        }
        "alibaba"
        | "alibaba-cn"
        | "alibaba-token-plan"
        | "alibaba-token-plan-cn"
        | "alibaba-coding-plan"
        | "alibaba-coding-plan-cn" => (e::dashscope_preserve_thinking_extras(c.model), Map::new()),
        "commandcode" | "commandcode-anthropic" => {
            let m = c.model.trim();
            if !m.to_ascii_lowercase().starts_with("deepseek/") {
                return Default::default();
            }
            deepseek_extras(rc, m.split_once('/').map_or(m, |x| x.1))
        }
        "custom" => {
            let mut eb = Map::new();
            let mut top = Map::new();
            if let Some(n) = c.ollama_num_ctx.filter(|n| *n > 0) {
                eb.insert("options".into(), json!({"num_ctx": n}));
            }
            if let Some(rc) = rc_dict.filter(|r| r.as_object().is_some_and(|o| !o.is_empty())) {
                let eff = e::effort_field(Some(rc));
                if eff == "none" || e::is_disabled(Some(rc)) {
                    let always =
                        ["minimax-m4", "minimax-m3.1-flash"].contains(&flat(c.model).as_str());
                    top.insert(
                        "reasoning_effort".into(),
                        (if always { "low" } else { "none" }).into(),
                    );
                    if looks_like_ollama(c.base_url) {
                        eb.insert("think".into(), Value::Bool(false));
                    }
                } else if !eff.is_empty() && url::host_matches(c.base_url, "api.groq.com") {
                    top.insert("reasoning_effort".into(), "default".into());
                } else if !eff.is_empty() {
                    top.insert(
                        "reasoning_effort".into(),
                        e::clamp_effort(&eff, e::OPENAI_COMPAT_WIRE_EFFORTS, &[]).into(),
                    );
                }
            }
            (eb, top)
        }
        "deepinfra" => {
            if rc_dict.is_some() && e::is_disabled(rc) {
                return (Map::new(), one("reasoning_effort", "none".into()));
            }
            match e::requested_effort(rc)
                .map(|r| e::clamp_effort(&r, e::OPENAI_COMPAT_WIRE_EFFORTS, &[]))
            {
                Some(cl) if e::OPENAI_COMPAT_WIRE_EFFORTS.contains(&cl.as_str()) => {
                    (Map::new(), one("reasoning_effort", cl.into()))
                }
                _ => Default::default(),
            }
        }
        "deepseek" => deepseek_extras(rc, c.model),
        "fireworks" => {
            let Some(rc) = rc_dict else {
                return Default::default();
            };
            if e::is_disabled(Some(rc)) {
                return (Map::new(), one("reasoning_effort", "none".into()));
            }
            match rc.get("effort").filter(|v| !py_str(v).is_empty()) {
                Some(eff) => (Map::new(), one("reasoning_effort", eff.clone())),
                None => Default::default(),
            }
        }
        "kimi-coding" | "kimi-coding-cn" => {
            let (mut eb, top) =
                e::thinking_toggle_extras(rc, e::KIMI_K3_EFFORTS, e::KIMI_K3_OVERRIDES, false);
            if let Some(Value::Object(t)) = eb.get_mut("thinking")
                && t.get("type").and_then(Value::as_str) == Some("enabled")
                && c.model.to_ascii_lowercase().contains("k2")
            {
                t.insert("keep".into(), "all".into());
            }
            (eb, top)
        }
        "lmstudio" => {
            // ponytail: no LM Studio `allowed_options` probe; unknown options = no reasoning param
            // (upstream's offline answer). Upgrade: probe `/api/v1/models` and clamp like resolve_lmstudio_effort.
            Default::default()
        }
        "minimax" | "minimax-cn" | "minimax-oauth" => {
            let name = c.model.trim().to_ascii_lowercase();
            let name = name.strip_prefix("minimax/").unwrap_or(&name).to_string();
            let global_v1 =
                url::hostname(c.base_url) == "api.minimax.io" && url::path(c.base_url) == "/v1";
            if !global_v1
                || !["minimax-m3", "minimax-m4", "minimax-m3.1-flash"].contains(&name.as_str())
            {
                return Default::default();
            }
            let mut eb = one("reasoning_split", Value::Bool(true));
            if name == "minimax-m3" && rc_dict.is_some() && e::is_disabled(rc) {
                eb.insert("thinking".into(), json!({"type": "disabled"}));
            } else if rc.is_some() {
                eb.insert("thinking".into(), json!({"type": "adaptive"}));
            }
            (eb, Map::new())
        }
        "nebius-token-factory" => {
            const MARKERS: &[&str] = &[
                "deepseek-r1",
                "deepseek-v4",
                "deepseek-reasoner",
                "gpt-oss",
                "glm-5",
                "kimi-k2",
                "minimax-m2",
                "qwen3",
            ];
            let name = flat(c.model);
            if !c.supports_reasoning && !MARKERS.iter().any(|m| name.contains(m)) {
                return Default::default();
            }
            let empty = json!({});
            let rc = rc_dict.unwrap_or(&empty);
            let eff = rc
                .get("effort")
                .map(py_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "medium".into())
                .trim()
                .to_ascii_lowercase();
            if e::is_disabled(Some(rc)) || ["none", "off", "disabled"].contains(&eff.as_str()) {
                return Default::default();
            }
            let cl = e::clamp_effort(&eff, e::NEBIUS_EFFORTS, &[]);
            (
                Map::new(),
                one(
                    "reasoning_effort",
                    (if cl.is_empty() { "medium".into() } else { cl }).into(),
                ),
            )
        }
        "nous" => {
            if !c.supports_reasoning {
                return Default::default();
            }
            let Some(rc) = rc else {
                return (
                    one("reasoning", json!({"enabled": true, "effort": "medium"})),
                    Map::new(),
                );
            };
            // ponytail: Nous reasoning-caps catalog not fetched; unknown caps = cannot disable (upstream's cold answer).
            if e::is_disabled(Some(rc)) {
                return Default::default();
            }
            (one("reasoning", rc.clone()), Map::new())
        }
        "ollama-cloud" => {
            let Some(rc) = rc_dict
                .filter(|r| c.supports_reasoning && r.as_object().is_some_and(|o| !o.is_empty()))
            else {
                return Default::default();
            };
            let eff = e::effort_field(Some(rc));
            if e::is_disabled(Some(rc)) || eff == "none" {
                return (Map::new(), one("reasoning_effort", "none".into()));
            }
            if eff.is_empty() {
                return Default::default();
            }
            let cl = e::clamp_effort(&eff, e::OLLAMA_CLOUD_EFFORTS, e::MAX_OVERRIDES);
            if e::OLLAMA_CLOUD_EFFORTS.contains(&cl.as_str()) {
                (Map::new(), one("reasoning_effort", cl.into()))
            } else {
                Default::default()
            }
        }
        "opencode-zen" => match e::ox_alpha_reasoning_extras(rc, c.model) {
            Some(eff) => (Map::new(), one("reasoning_effort", eff.into())),
            None => Default::default(),
        },
        "opencode-go" => {
            let fm = flat(c.model);
            if ["glm-5.2", "glm-5-2", "glm-5p2"]
                .iter()
                .any(|t| fm.contains(t))
            {
                let eff = e::requested_effort(rc);
                return match eff.as_deref() {
                    None | Some("none") => Default::default(),
                    Some(eff) => {
                        let cl = e::clamp_effort(eff, e::GLM52_EFFORTS, e::MAX_OVERRIDES);
                        let v = if e::GLM52_EFFORTS.contains(&cl.as_str()) {
                            cl
                        } else {
                            "high".into()
                        };
                        (Map::new(), one("reasoning_effort", v.into()))
                    }
                };
            }
            if fm.starts_with("kimi-k2") {
                return match rc_dict {
                    Some(rc) => e::thinking_toggle_extras(Some(rc), e::KIMI_K2_EFFORTS, &[], false),
                    None => Default::default(),
                };
            }
            let ds = (fm.starts_with("deepseek-v") && !fm.starts_with("deepseek-v3"))
                || ["deepseek-reasoner", "deepseek-flash"].contains(&fm.as_str());
            if ds {
                return e::thinking_toggle_extras(
                    rc,
                    e::DEEPSEEK_V4_EFFORTS,
                    e::MAX_OVERRIDES,
                    false,
                );
            }
            Default::default()
        }
        "openrouter" => {
            let mut eb = Map::new();
            let mut top = Map::new();
            if let Some((base, _)) = or_pin(c.model)
                && base != c.model
            {
                top.insert("model".into(), base.into());
            }
            if c.supports_reasoning {
                if or_reasoning_mandatory(c.model) {
                    let empty = json!({});
                    let cfg = rc.unwrap_or(&empty);
                    let eff = cfg.get("effort").map(py_str).unwrap_or_default();
                    if !e::is_disabled(Some(cfg)) && !eff.is_empty() && eff != "none" {
                        top.insert("verbosity".into(), Value::String(eff));
                    }
                } else if let Some(rc) = rc {
                    // ponytail: OpenRouter reasoning-caps catalog not fetched (cold-cache answer: config as-is).
                    eb.insert("reasoning".into(), rc.clone());
                } else {
                    eb.insert(
                        "reasoning".into(),
                        json!({"enabled": true, "effort": "medium"}),
                    );
                }
            }
            let mut grok_conv = cache_scope(c.session_id);
            if let Some(scope) = c.cache_scope_id.filter(|s| s.contains("::")) {
                grok_conv = scope.to_string();
            }
            let ml = c.model;
            if !grok_conv.is_empty()
                && (ml.starts_with("x-ai/grok-") || ml.starts_with("xai/grok-"))
            {
                top.insert("extra_headers".into(), json!({"x-grok-conv-id": grok_conv}));
            }
            (eb, top)
        }
        "qwen-oauth" => match &c.qwen_meta {
            Some(meta) => (Map::new(), one("metadata", meta.clone())),
            None => Default::default(),
        },
        "tencent-tokenhub" => {
            if rc_dict.is_none_or(|r| r.as_object().is_some_and(|o| o.is_empty()))
                || e::is_disabled(rc)
            {
                return Default::default();
            }
            (
                Map::new(),
                one(
                    "reasoning_effort",
                    e::tokenhub_effort(e::requested_effort(rc).as_deref()).into(),
                ),
            )
        }
        "upstage" => {
            let m = c.model.trim().to_ascii_lowercase();
            let non_reasoning = m.contains("syn-pro")
                || m.match_indices("solar-mini").any(|(i, s)| {
                    let next = m[i + s.len()..].chars().next();
                    next.is_none_or(|ch| ['-', ':', '.', '@'].contains(&ch))
                });
            if non_reasoning {
                return Default::default();
            }
            let Some(rc) = rc_dict.filter(|r| r.as_object().is_some_and(|o| !o.is_empty())) else {
                return (Map::new(), one("reasoning_effort", "medium".into()));
            };
            if e::is_disabled(Some(rc)) {
                return Default::default();
            }
            let eff = e::effort_field(Some(rc));
            if eff.is_empty() {
                return (Map::new(), one("reasoning_effort", "medium".into()));
            }
            if eff == "minimal" {
                return Default::default();
            }
            let mut mapped = Some(e::clamp_effort(&eff, e::SOLAR_EFFORTS, &[]));
            if !mapped
                .as_deref()
                .is_some_and(|m| e::SOLAR_EFFORTS.contains(&m))
            {
                mapped = (!e::EFFORT_LADDER.contains(&eff.as_str())).then(|| "high".to_string());
            }
            match mapped {
                Some(m) => (Map::new(), one("reasoning_effort", m.into())),
                None => Default::default(),
            }
        }
        "zai" => {
            let mut eb = Map::new();
            let mut top = Map::new();
            let is52 = has_token(c.model, GLM52);
            if !glm_supports_thinking(c.model) && !is52 {
                return (eb, top);
            }
            if let Some(rc) = rc_dict {
                let mut enabled = !e::is_disabled(Some(rc));
                if !enabled && has_token(c.model, GLM53) {
                    enabled = true;
                    top.insert("reasoning_effort".into(), "low".into());
                }
                eb.insert(
                    "thinking".into(),
                    if enabled {
                        json!({"type": "enabled", "clear_thinking": false})
                    } else {
                        json!({"type": "disabled"})
                    },
                );
            }
            if is52 {
                let eff = e::requested_effort(rc);
                if let Some(eff) = eff.filter(|e| e != "none") {
                    let (efforts, floor) = if has_token(c.model, GLM53) {
                        (e::GLM53_EFFORTS, "low")
                    } else {
                        (e::GLM52_EFFORTS, "high")
                    };
                    let cl = e::clamp_effort(&eff, efforts, e::MAX_OVERRIDES);
                    top.insert(
                        "reasoning_effort".into(),
                        (if efforts.contains(&cl.as_str()) {
                            cl
                        } else {
                            floor.into()
                        })
                        .into(),
                    );
                }
            }
            (eb, top)
        }
        _ => Default::default(),
    }
}

/// `build_extra_body` per profile.
fn profile_body(p: &Profile, c: &HookCtx<'_>, req: &ChatRequest) -> Map<String, Value> {
    match p.name {
        "nous" => {
            let sid = c.session_id.unwrap_or("");
            let mut tags = vec![
                json!("product=hermes-agent"),
                json!(format!(
                    "client=hermes-client-v{}",
                    env!("CARGO_PKG_VERSION")
                )),
            ];
            if !sid.is_empty() {
                tags.push(json!(format!("conversation={sid}")));
            }
            let mut b = one("tags", Value::Array(tags));
            let sticky = cache_scope(c.session_id);
            if !sticky.is_empty() {
                b.insert("session_id".into(), sticky.into());
            }
            b
        }
        "openrouter" => {
            let mut b = Map::new();
            let sticky = cache_scope(c.session_id);
            if !sticky.is_empty() {
                b.insert("session_id".into(), sticky.into());
            }
            let mut prefs = req
                .provider_preferences
                .clone()
                .filter(|p| p.as_object().is_some_and(|o| !o.is_empty()));
            if let Some((base, tags)) = or_pin(c.model) {
                let pinned_only = base == c.model
                    && prefs
                        .as_ref()
                        .and_then(|p| p.get("only"))
                        .is_some_and(|v| !v.is_null());
                if !pinned_only {
                    let mut pm = prefs
                        .and_then(|p| p.as_object().cloned())
                        .unwrap_or_default();
                    pm.insert("only".into(), json!(tags));
                    prefs = Some(Value::Object(pm));
                }
            }
            if let Some(p) = prefs {
                b.insert("provider".into(), p);
            }
            if c.model == "openrouter/pareto-code"
                && let Some(s) = pareto_score(req.openrouter_min_coding_score)
            {
                b.insert(
                    "plugins".into(),
                    json!([{"id": "pareto-router", "min_coding_score": s}]),
                );
            }
            b
        }
        "qwen-oauth" => one("vl_high_resolution_images", Value::Bool(true)),
        "vertex" => {
            let Some(mut raw) = gemini_thinking_config(c.model, c.reasoning) else {
                return Map::new();
            };
            let name = c.model.trim().to_ascii_lowercase();
            let name = name.strip_prefix("google/").unwrap_or(&name).to_string();
            let eff = e::effort_field(c.reasoning);
            let above_high = e::EFFORT_LADDER
                .iter()
                .position(|l| *l == eff)
                .is_some_and(|i| i >= 5);
            if ["gemini-4-hydrogen", "gemini-4-neon"]
                .iter()
                .any(|p| name.starts_with(p))
                && above_high
                && raw.get("thinkingLevel").and_then(Value::as_str) == Some("high")
            {
                raw.insert("thinkingLevel".into(), "xhigh".into());
            }
            match gemini_snake(&raw) {
                Some(tc) => one("extra_body", json!({"google": {"thinking_config": tc}})),
                None => Map::new(),
            }
        }
        _ => Map::new(),
    }
}

/// `prepare_messages` per profile.
fn prepare_messages(p: &Profile, messages: &mut [Value]) {
    match p.name {
        "nvidia" => {
            for m in messages.iter_mut() {
                if m.get("role").and_then(Value::as_str) == Some("tool")
                    && let Some(o) = m.as_object_mut()
                {
                    o.remove("name");
                    o.remove("tool_name");
                }
            }
        }
        "qwen-oauth" => {
            let mut system_idx = None;
            for (i, m) in messages.iter_mut().enumerate() {
                if system_idx.is_none() && m.get("role").and_then(Value::as_str) == Some("system") {
                    system_idx = Some(i);
                }
                match m.get_mut("content") {
                    Some(Value::String(s)) => {
                        let s = std::mem::take(s);
                        m["content"] = json!([{"type": "text", "text": s}]);
                    }
                    Some(Value::Array(parts)) => {
                        let mut out = Vec::new();
                        for part in parts.drain(..) {
                            match part {
                                Value::String(s) => out.push(json!({"type": "text", "text": s})),
                                Value::Object(_) => out.push(part),
                                _ => {}
                            }
                        }
                        *parts = out;
                    }
                    _ => {}
                }
            }
            if let Some(i) = system_idx
                && let Some(Value::Array(parts)) = messages[i].get_mut("content")
                && let Some(last) = parts.last_mut().filter(|p| p.is_object())
            {
                last["cache_control"] = json!({"type": "ephemeral"});
            }
        }
        _ => {}
    }
}

/// `_supports_reasoning_extra_body` (offline answers for live-probed routes).
pub fn supports_reasoning_extra_body(provider: &str, model: &str, base_url: &str) -> bool {
    if url::host_matches(base_url, "nousresearch.com")
        || url::host_matches(base_url, "ai-gateway.vercel.sh")
    {
        return true;
    }
    if provider.trim().eq_ignore_ascii_case("lmstudio") {
        return false; // ponytail: LM Studio options probe not ported (unknown = unsupported)
    }
    if url::host_matches(base_url, "ollama.com") {
        return false; // ponytail: Ollama /api/show probe not ported (unknown = no thinking capability)
    }
    if !url::host_matches(base_url, "openrouter.ai")
        || url::host_matches(base_url, "api.mistral.ai")
    {
        return false;
    }
    // ponytail: OpenRouter live capability catalog not fetched; static prefix list (upstream cold fallback).
    const PREFIXES: &[&str] = &[
        "deepseek/",
        "anthropic/",
        "openai/",
        "x-ai/",
        "google/gemini-2",
        "google/gemma-4",
        "qwen/qwen3",
        "tencent/hy",
        "xiaomi/",
    ];
    let m = model.to_ascii_lowercase();
    PREFIXES.iter().any(|p| m.starts_with(p))
}

/// `_max_tokens_param`: which body key carries the output cap.
pub fn max_tokens_key(model: &str, base_url: &str) -> &'static str {
    if url::hostname(base_url) == "api.openai.com"
        || url::host_matches(base_url, "openai.azure.com")
    {
        return "max_completion_tokens";
    }
    let m = model.trim().to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or("");
    if ["gpt-4o", "gpt-4.1", "gpt-5", "o1", "o3", "o4"]
        .iter()
        .any(|p| m.starts_with(p))
    {
        "max_completion_tokens"
    } else {
        "max_tokens"
    }
}

fn static_instructions(messages: &[Value]) -> String {
    let Some(first) = messages.first() else {
        return String::new();
    };
    if !matches!(
        first.get("role").and_then(Value::as_str),
        Some("system" | "developer")
    ) {
        return String::new();
    }
    match first.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => dumps(other, Style::UNICODE.sorted().compact()),
    }
}

/// Chat-completions `api_kwargs` for a request.
pub fn build(
    req: &ChatRequest,
    messages: Vec<Value>,
    tools: &[Value],
    reasoning: Option<&Value>,
) -> Value {
    build_with(
        req,
        messages,
        tools,
        reasoning,
        profiles::get(&req.provider),
        false,
    )
}

/// [`build`] with an explicit profile (`None` = legacy host-detected path).
pub fn build_with(
    req: &ChatRequest,
    mut messages: Vec<Value>,
    tools: &[Value],
    reasoning: Option<&Value>,
    profile: Option<&Profile>,
    supports_prompt_cache_key: bool,
) -> Value {
    let model = req.model.as_str();
    let base_url = req.base_url.as_str();
    let provider = profile.map(|p| p.name).unwrap_or(req.provider.as_str());
    let compat = compat(model, base_url, profile, supports_prompt_cache_key);
    sanitize(&mut messages, provider, model, base_url);
    if let Some(p) = profile {
        prepare_messages(p, &mut messages);
    }
    swap_developer_role(&mut messages, compat.system_role);

    let mut kw = Map::new();
    kw.insert("model".into(), model.into());
    if let Some(p) = profile
        && !p.omit_temperature
        && let Some(t) = req.temperature
    {
        kw.insert("temperature".into(), json!(t));
    }
    if let Some(t) = req.timeout {
        kw.insert("timeout".into(), json!(t));
    }
    if !tools.is_empty() {
        let t = if is_moonshot_model(model) {
            sanitize_moonshot_tools(tools)
        } else {
            tools.to_vec()
        };
        kw.insert("tools".into(), Value::Array(t));
    }

    let mut declared: Vec<&str> = req.declared_efforts.iter().map(String::as_str).collect();
    if !declared.is_empty() && !declared.contains(&"none") {
        declared.insert(0, "none");
    }
    let supported: &[&str] = if declared.is_empty() {
        e::OPENAI_COMPAT_WIRE_EFFORTS
    } else {
        &declared
    };
    let reasoning = e::clamp_reasoning_config(reasoning, supported);
    let rc = reasoning.as_ref();

    let cap = req
        .max_tokens
        .or_else(|| profile.and_then(|p| p.default_max_tokens));
    if let Some(v) = cap {
        let v = raise_gemini_max_tokens(model, rc, v);
        let key = compat
            .max_tokens_param
            .unwrap_or_else(|| max_tokens_key(model, base_url));
        kw.insert(key.into(), json!(v));
    }

    let supports_reasoning = supports_reasoning_extra_body(&req.provider, model, base_url);
    let mut extra_body = Map::new();
    if let Some(p) = profile {
        let qwen_meta = url::host_matches(base_url, "portal.qwen.ai").then(|| {
            json!({"sessionId": req.session_id.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "hermes".into()),
                   "promptId": uuid::Uuid::new_v4().to_string()})
        });
        let hc = HookCtx {
            model,
            base_url,
            session_id: req.session_id.as_deref(),
            cache_scope_id: req.cache_scope_id.as_deref(),
            reasoning: rc,
            supports_reasoning,
            ollama_num_ctx: req.ollama_num_ctx,
            qwen_meta,
        };
        let (eb_profile, top) = profile_extras(p, &hc);
        for (k, v) in top {
            kw.insert(k, v);
        }
        for part in [
            profile_body(p, &hc, req),
            eb_profile,
            req.extra_body.clone(),
        ] {
            extra_body.extend(part);
        }
        for (k, v) in &req.request_overrides {
            match (k.as_str(), v) {
                ("extra_body", Value::Object(o)) => extra_body.extend(o.clone()),
                _ => {
                    kw.insert(k.clone(), v.clone());
                }
            }
        }
        if is_native_gemini(base_url) {
            extra_body.retain(|k, _| {
                ["thinking_config", "thinkingConfig", "max_output_tokens"].contains(&k.as_str())
            });
        }
    } else {
        let host = |d: &str| url::host_matches(base_url, d);
        let is_kimi = ["api.kimi.com", "moonshot.ai", "moonshot.cn"]
            .iter()
            .any(|h| host(h));
        let thinking_off = rc.is_some_and(|r| r.is_object()) && e::is_disabled(rc);
        let req_eff = e::requested_effort(rc);
        if is_kimi && !thinking_off {
            let sup = e::kimi_supported_efforts(model);
            let k3 = sup == e::KIMI_K3_EFFORTS;
            let v = match &req_eff {
                None => (if k3 { "high" } else { "medium" }).to_string(),
                Some(r) => e::clamp_effort(r, sup, if k3 { e::KIMI_K3_OVERRIDES } else { &[] }),
            };
            kw.insert("reasoning_effort".into(), v.into());
        }
        if host("tokenhub.tencentmaas.com") && !thinking_off {
            kw.insert(
                "reasoning_effort".into(),
                e::tokenhub_effort(req_eff.as_deref()).into(),
            );
        }
        let is_or = host("openrouter.ai");
        if is_or
            && let Some(p) = req
                .provider_preferences
                .clone()
                .filter(|p| p.as_object().is_some_and(|o| !o.is_empty()))
        {
            extra_body.insert("provider".into(), p);
        }
        if is_or
            && model == "openrouter/pareto-code"
            && let Some(s) = pareto_score(req.openrouter_min_coding_score)
        {
            extra_body.insert(
                "plugins".into(),
                json!([{"id": "pareto-router", "min_coding_score": s}]),
            );
        }
        if is_kimi {
            extra_body.insert(
                "thinking".into(),
                json!({"type": if thinking_off { "disabled" } else { "enabled" }}),
            );
        }
        if supports_reasoning {
            let eff = rc
                .and_then(|r| r.get("effort"))
                .map(py_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "medium".into());
            let off = thinking_off || eff == "none";
            extra_body.insert(
                "reasoning".into(),
                json!({"enabled": !off, "effort": if off { "none".to_string() } else { eff }}),
            );
        }
        if req.provider.trim().eq_ignore_ascii_case("gemini")
            && let Some(raw) = gemini_thinking_config(model, rc)
        {
            let lower = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
            if lower.contains("generativelanguage.googleapis.com") && lower.ends_with("/openai") {
                if let Some(tc) = gemini_snake(&raw) {
                    extra_body.insert(
                        "extra_body".into(),
                        json!({"google": {"thinking_config": tc}}),
                    );
                }
            } else {
                extra_body.insert("thinking_config".into(), Value::Object(raw));
            }
        }
        extra_body.extend(req.extra_body.clone());
        for (k, v) in &req.request_overrides {
            kw.insert(k.clone(), v.clone());
        }
    }
    if !extra_body.is_empty() {
        let existing = kw.remove("extra_body");
        match existing {
            // A legacy-path `request_overrides.extra_body` replaces the assembled body (dict.update).
            Some(v) if profile.is_none() => {
                kw.insert("extra_body".into(), v);
            }
            _ => {
                kw.insert("extra_body".into(), Value::Object(extra_body));
            }
        }
    }
    kw.insert("messages".into(), Value::Array(messages));

    // `_finish_kwargs`: bound a caller key, else a content-addressed key for capable endpoints.
    let has_top = kw.contains_key("prompt_cache_key");
    let has_body = kw
        .get("extra_body")
        .is_some_and(|b| b.get("prompt_cache_key").is_some());
    if has_top || has_body {
        bound_cache_key_field(&mut kw);
        if let Some(Value::Object(b)) = kw.get_mut("extra_body") {
            bound_cache_key_field(b);
        }
    } else if compat.prompt_cache_key {
        let msgs = kw["messages"].as_array().cloned().unwrap_or_default();
        let tools: Vec<Value> = kw
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let scope = cache_scope(req.cache_scope_id.as_deref().or(req.session_id.as_deref()));
        if let Some(key) = content_cache_key(&static_instructions(&msgs), &tools, &scope) {
            kw.insert("prompt_cache_key".into(), key.into());
        }
    }
    Value::Object(kw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mistral_ids_are_stable_base62() {
        assert_eq!(mistral_tool_id("abcDEF123"), "abcDEF123");
        let a = mistral_tool_id("call_1");
        assert_eq!(a.len(), 9);
        assert!(a.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_eq!(a, mistral_tool_id("call_1"));
    }

    #[test]
    fn moonshot_schema_repair() {
        let tools = vec![
            json!({"type": "function", "function": {"name": "f", "parameters": {
            "properties": {"a": {"anyOf": [{"type": "string"}, {"type": "null"}]}, "b": {"enum": ["x", ""]}},
            "required": ["a", "zzz"]}}}),
        ];
        let out = sanitize_moonshot_tools(&tools);
        let p = &out[0]["function"]["parameters"];
        assert_eq!(p["type"], "object");
        assert_eq!(p["required"], json!(["a"]));
        assert_eq!(p["properties"]["a"], json!({"type": "string"}));
        assert_eq!(
            p["properties"]["b"],
            json!({"enum": ["x"], "type": "string"})
        );
    }

    #[test]
    fn max_tokens_param_by_route() {
        assert_eq!(
            max_tokens_key("my-model", "https://api.openai.com/v1"),
            "max_completion_tokens"
        );
        assert_eq!(
            max_tokens_key("openai/gpt-5.5", "https://openrouter.ai/api/v1"),
            "max_completion_tokens"
        );
        assert_eq!(max_tokens_key("llama", "http://x"), "max_tokens");
    }

    #[test]
    fn gemini_thinking() {
        let hi = json!({"enabled": true, "effort": "high"});
        let c = gemini_thinking_config("gemini-3-pro", Some(&hi)).unwrap();
        assert_eq!(
            gemini_snake(&c),
            Some(json!({"include_thoughts": true, "thinking_level": "high"}))
        );
        assert!(gemini_thinking_config("gemma-3", Some(&hi)).is_none());
        assert_eq!(
            raise_gemini_max_tokens("gemini-3-flash", Some(&hi), 4096),
            65535
        );
    }
}
