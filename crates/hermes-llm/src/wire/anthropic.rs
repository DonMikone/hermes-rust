//! Anthropic Messages wire: message/tool conversion (`agent/anthropic_message_convert.py`), request
//! kwargs with thinking/effort/betas (`agent/anthropic_adapter.py`) and the client's URL + auth headers.
//!
//! ponytail: no Claude Code OAuth identity transforms (OAuth is out of scope; `sk-ant-oat` tokens are
//! sent as Bearer without the identity), no SVG rasterising and no old-screenshot eviction.

use crate::effort::py_str;
use crate::transport::ChatRequest;
use crate::url;
use hermes_core::pyjson::{Style, dumps};
use serde_json::{Map, Value, json};

pub const TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";
pub const COMMON_BETAS: &[&str] = &["interleaved-thinking-2025-05-14", TOOL_STREAMING_BETA];
pub const CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";
pub const FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
const EMPTY: &str = "(empty)";

const LEGACY_MANUAL_THINKING: &[&str] = &[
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
const NO_XHIGH: &[&str] = &[
    "claude-opus-4-6",
    "claude-opus-4.6",
    "claude-sonnet-4-6",
    "claude-sonnet-4.6",
];
const MANDATORY_THINKING: &[&str] = &[
    "claude-fable",
    "claude-mythos",
    "claude-opus-5-5",
    "claude-opus-5.5",
];
const BETWEEN_TOOLS_OFF: &[&str] = &["claude-sonnet-5-5", "claude-sonnet-5.5"];
const OUTPUT_LIMITS: &[(&str, u64)] = &[
    ("claude-fable", 128_000),
    ("claude-sonnet-5", 128_000),
    ("claude-opus-4-8", 128_000),
    ("claude-opus-4-7", 128_000),
    ("claude-opus-4-6", 128_000),
    ("claude-sonnet-4-6", 64_000),
    ("claude-opus-4-5", 64_000),
    ("claude-sonnet-4-5", 64_000),
    ("claude-haiku-4-5", 64_000),
    ("claude-opus-4", 32_000),
    ("claude-sonnet-4", 64_000),
    ("claude-3-7-sonnet", 128_000),
    ("claude-3-5-sonnet", 8_192),
    ("claude-3-5-haiku", 8_192),
    ("claude-3-opus", 4_096),
    ("claude-3-sonnet", 4_096),
    ("claude-3-haiku", 4_096),
    ("minimax", 131_072),
    ("qwen3", 65_536),
];

fn matches_any(model: &str, subs: &[&str]) -> bool {
    let m = model.to_ascii_lowercase();
    subs.iter().any(|s| m.contains(s))
}

fn is_claude(model: &str) -> bool {
    model.to_ascii_lowercase().contains("claude")
}

/// `_get_anthropic_max_output`: longest substring match, default 128000.
pub fn max_output(model: &str) -> u64 {
    let m = model.to_ascii_lowercase().replace('.', "-");
    OUTPUT_LIMITS
        .iter()
        .filter(|(k, _)| m.contains(k))
        .max_by_key(|(k, _)| k.len())
        .map(|(_, v)| *v)
        .unwrap_or(128_000)
}

pub(crate) fn supports_adaptive(model: &str) -> bool {
    super::cache::is_kimi_family(model)
        || (is_claude(model) && !matches_any(model, LEGACY_MANUAL_THINKING))
}

fn claude_family_version(model: &str) -> Option<(String, (u32, u32))> {
    let re = regex::Regex::new(
        r"(?i)claude[-_.](opus|sonnet|haiku|fable|mythos)[-_.](\d+)(?:[-_.](\d{1,2}))?",
    )
    .ok()?;
    let c = re.captures_iter(model.trim()).next()?;
    let end = c.get(0)?.end();
    let minor = match c.get(3) {
        // Python lookahead `(?=$|[-_.])` after the minor digits.
        Some(m) => {
            let after = &model.trim()[end..];
            if after.is_empty() || after.starts_with(['-', '_', '.']) {
                m.as_str().parse().ok()?
            } else {
                0
            }
        }
        None => 0,
    };
    Some((c[1].to_ascii_lowercase(), (c[2].parse().ok()?, minor)))
}

fn pre_thinking_haiku(model: &str) -> bool {
    if !model.to_ascii_lowercase().contains("haiku") {
        return false;
    }
    match claude_family_version(model) {
        Some((fam, ver)) => fam != "haiku" || ver < (5, 5),
        None => true,
    }
}

fn model_preserves_prior_thinking(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    if !m.contains("claude") {
        return false;
    }
    let re = regex::Regex::new(r"(?i)claude[-_.]?3").unwrap();
    if re
        .find_iter(model)
        .any(|mm| !model[mm.end()..].starts_with(|c: char| c.is_ascii_digit()))
    {
        return false;
    }
    match claude_family_version(model) {
        None => true,
        Some((fam, ver)) => {
            let floor = match fam.as_str() {
                "opus" => (4, 5),
                "sonnet" => (4, 6),
                "haiku" => (5, 5),
                _ => (5, 0),
            };
            ver >= floor
        }
    }
}

fn normalized_lower(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Third-party endpoint: anything not on `anthropic.com`.
pub fn is_third_party(base_url: &str) -> bool {
    let n = normalized_lower(base_url);
    !n.is_empty() && !n.contains("anthropic.com")
}

fn is_minimax_endpoint(base_url: &str) -> bool {
    let n = normalized_lower(base_url);
    n.starts_with("https://api.minimax.io/anthropic")
        || n.starts_with("https://api.minimaxi.com/anthropic")
}

fn is_nous_portal(base_url: &str) -> bool {
    url::host_matches(base_url, "inference-api.nousresearch.com")
}

fn is_azure_anthropic(base_url: &str) -> bool {
    let Some(p) = url::parse(base_url) else {
        return false;
    };
    let host = format!(".{}.", p.hostname());
    (host.contains(".services.ai.azure.") || host.contains(".openai.azure."))
        && p.path.to_ascii_lowercase().contains("/anthropic")
}

fn is_claude_platform(base_url: &str) -> bool {
    let host = url::hostname(base_url);
    let bedrock = host.split('.').any(|l| l.starts_with("bedrock-runtime"))
        && (url::host_matches(&host, "amazonaws.com")
            || url::host_matches(&host, "amazonaws.com.cn"));
    let vertex =
        host == "aiplatform.googleapis.com" || host.ends_with("-aiplatform.googleapis.com");
    bedrock || vertex || is_azure_anthropic(base_url)
}

fn is_kimi_coding(base_url: &str) -> bool {
    normalized_lower(base_url).starts_with("https://api.kimi.com/coding")
}

fn deepseek_thinking_model(model: &str) -> bool {
    let name = model.trim().to_ascii_lowercase();
    let name = name.rsplit('/').next().unwrap_or("");
    [
        "deepseek-r",
        "deepseek-v4",
        "deepseek_v4",
        "deepseek-pro",
        "deepseek_pro",
        "deepseek-flash",
        "deepseek_flash",
    ]
    .iter()
    .any(|p| name.starts_with(p))
}

/// `anthropic_thinking_route`: kimi | deepseek | native | minimax | third_party.
pub fn thinking_route(base_url: &str, model: &str) -> &'static str {
    let off = is_third_party(base_url) && !is_nous_portal(base_url);
    let kimi = is_kimi_coding(base_url)
        || ["api.kimi.com", "moonshot.ai", "moonshot.cn"]
            .iter()
            .any(|d| url::host_matches(base_url, d))
        || super::cache::is_kimi_family(model);
    if kimi {
        "kimi"
    } else if (url::host_matches(base_url, "api.deepseek.com")
        && normalized_lower(base_url).contains("/anthropic"))
        || (off && deepseek_thinking_model(model))
    {
        "deepseek"
    } else if !off || is_claude_platform(base_url) {
        "native"
    } else if is_minimax_endpoint(base_url) {
        "minimax"
    } else {
        "third_party"
    }
}

/// `_is_oauth_token`.
pub fn is_oauth_token(key: &str) -> bool {
    if key.is_empty()
        || ["sk-ant-api", "sk-ant-usr", "sk-ant-svc", "sk-ant-admin"]
            .iter()
            .any(|p| key.starts_with(p))
    {
        return false;
    }
    ["sk-ant-", "eyJ", "cc-"].iter().any(|p| key.starts_with(p))
}

/// `normalize_model_name`: strip `anthropic/`, dots → hyphens for Claude ids unless preserved.
pub fn normalize_model_name(model: &str, preserve_dots: bool) -> String {
    let mut m = model.to_string();
    if m.to_ascii_lowercase().starts_with("anthropic/") {
        m = m["anthropic/".len()..].to_string();
    }
    let lower = m.to_ascii_lowercase();
    let bedrock = [
        "global.",
        "us.",
        "eu.",
        "apac.",
        "ap.",
        "au.",
        "jp.",
        "ca.",
        "sa.",
        "me.",
        "af.",
        "anthropic.",
    ]
    .iter()
    .any(|p| lower.starts_with(p));
    if !preserve_dots && !bedrock && lower.starts_with("claude-") {
        m = m.replace('.', "-");
    }
    m
}

/// `_anthropic_preserve_dots`.
pub fn preserve_dots(provider: &str, base_url: &str) -> bool {
    if [
        "alibaba",
        "minimax",
        "minimax-cn",
        "opencode-go",
        "opencode-zen",
        "zai",
        "bedrock",
        "xiaomi",
        "vertex",
    ]
    .contains(&provider.to_ascii_lowercase().as_str())
    {
        return true;
    }
    let base = base_url.to_ascii_lowercase();
    let host = url::hostname(&base);
    host.contains("dashscope")
        || url::host_matches(&base, "aliyuncs.com")
        || host.contains("minimax")
        || (url::host_matches(&base, "opencode.ai") && base.contains("/zen/"))
        || url::host_matches(&base, "bigmodel.cn")
        || url::host_matches(&base, "xiaomimimo.com")
        || url::host_matches(&base, "aiplatform.googleapis.com")
}

fn sanitize_tool_id(id: &str) -> String {
    let s: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() { "tool_0".into() } else { s }
}

fn text_block(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

fn btype(b: &Value) -> &str {
    b.get("type").and_then(Value::as_str).unwrap_or("")
}

fn is_blank_text(b: &Value) -> bool {
    btype(b) == "text"
        && !b
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.trim().is_empty())
}

fn is_thinking(b: &Value) -> bool {
    matches!(btype(b), "thinking" | "redacted_thinking")
}

fn cache_control_of(b: &Value) -> Option<Value> {
    b.get("cache_control").filter(|c| c.is_object()).cloned()
}

fn parse_args(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        Some(v) => v.clone(),
        None => json!({}),
    }
}

/// Collapse nullable `anyOf`/`oneOf` unions bottom-up (`strip_nullable_unions`, no nullable hint).
fn strip_nullable_unions(v: &Value) -> Value {
    fn collapse(mut o: Map<String, Value>) -> Value {
        for key in ["anyOf", "oneOf"] {
            let Some(Value::Array(variants)) = o.get(key) else {
                continue;
            };
            let non_null: Vec<&Value> = variants
                .iter()
                .filter(|i| i.get("type").and_then(Value::as_str) != Some("null"))
                .collect();
            if non_null.len() == 1 && non_null.len() != variants.len() {
                let mut rep = non_null[0].as_object().cloned().unwrap_or_default();
                for meta in ["title", "description", "default", "examples"] {
                    if let Some(mv) = o.get(meta)
                        && !rep.contains_key(meta)
                        && !(meta == "default" && rep.contains_key("$ref"))
                    {
                        rep.insert(meta.into(), mv.clone());
                    }
                }
                return rewrite(&Value::Object(rep));
            }
        }
        o.remove("__never__");
        Value::Object(o)
    }
    fn rewrite(v: &Value) -> Value {
        match v {
            Value::Array(a) => Value::Array(a.iter().map(rewrite).collect()),
            Value::Object(o) => collapse(o.iter().map(|(k, v)| (k.clone(), rewrite(v))).collect()),
            other => other.clone(),
        }
    }
    rewrite(v)
}

fn normalize_input_schema(schema: Option<&Value>) -> Value {
    let s = schema.filter(|s| !s.is_null() && s.as_object().is_none_or(|o| !o.is_empty()));
    let Some(s) = s else {
        return json!({"type": "object", "properties": {}});
    };
    let Value::Object(mut n) = strip_nullable_unions(s) else {
        return json!({"type": "object", "properties": {}});
    };
    if ["oneOf", "allOf", "anyOf"]
        .iter()
        .any(|k| n.contains_key(*k))
    {
        for k in ["oneOf", "allOf", "anyOf"] {
            n.remove(k);
        }
        n.entry("type").or_insert_with(|| "object".into());
    }
    if n.get("type").and_then(Value::as_str) == Some("object")
        && !n.get("properties").is_some_and(Value::is_object)
    {
        n.insert("properties".into(), json!({}));
    }
    Value::Object(n)
}

/// `convert_tools_to_anthropic`.
pub fn convert_tools(tools: &[Value]) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for t in tools {
        let empty = json!({});
        let f = t.get("function").unwrap_or(&empty);
        let name = f.get("name").and_then(Value::as_str).unwrap_or("");
        if !name.is_empty() && !seen.insert(name.to_string()) {
            tracing::warn!(
                "convert_tools_to_anthropic: duplicate tool name '{name}' — dropping second occurrence"
            );
            continue;
        }
        let mut at = Map::new();
        at.insert("name".into(), name.into());
        at.insert(
            "description".into(),
            f.get("description").cloned().unwrap_or_else(|| "".into()),
        );
        at.insert(
            "input_schema".into(),
            normalize_input_schema(f.get("parameters")),
        );
        if let Some(cc) = cache_control_of(t) {
            at.insert("cache_control".into(), cc);
        }
        out.push(Value::Object(at));
    }
    out
}

fn image_block(url_str: &str) -> Value {
    let u = url_str.trim();
    let Some(rest) = u.strip_prefix("data:") else {
        return json!({"type": "image", "source": {"type": "url", "url": u}});
    };
    let (header, data) = rest.split_once(',').unwrap_or((rest, ""));
    let mime = header
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let mut media = if mime.starts_with("image/") {
        mime
    } else {
        "image/jpeg".into()
    };
    if media == "image/jpg" {
        media = "image/jpeg".into();
    }
    if !["image/jpeg", "image/png", "image/gif", "image/webp"].contains(&media.as_str()) {
        return text_block(&format!(
            "[image omitted: {media} is not a supported image format]"
        ));
    }
    json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}})
}

fn convert_part(part: &Value) -> Option<Value> {
    let mut block = match part {
        Value::Null => return None,
        Value::String(s) => return Some(text_block(s)),
        Value::Object(o) => {
            let t = btype(part);
            match t {
                "input_text" | "text" => {
                    let mut b = Map::new();
                    b.insert("type".into(), "text".into());
                    b.insert(
                        "text".into(),
                        o.get("text").cloned().unwrap_or_else(|| "".into()),
                    );
                    if t == "text"
                        && let Some(c) = o
                            .get("citations")
                            .filter(|c| c.as_array().is_some_and(|a| !a.is_empty()))
                    {
                        b.insert("citations".into(), c.clone());
                    }
                    Value::Object(b)
                }
                "image_url" | "input_image" => {
                    let iv = o.get("image_url");
                    let u = match iv {
                        Some(Value::Object(m)) => m
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        Some(v) => py_str(v),
                        None => String::new(),
                    };
                    image_block(&u)
                }
                _ => part.clone(),
            }
        }
        other => return Some(text_block(&py_str(other))),
    };
    if let Some(cc) = cache_control_of(part)
        && let Some(b) = block.as_object_mut()
    {
        b.entry("cache_control").or_insert(cc);
    }
    Some(block)
}

fn convert_content(content: &Value) -> Value {
    match content {
        Value::Array(a) => Value::Array(a.iter().filter_map(convert_part).collect()),
        other => other.clone(),
    }
}

fn apply_cc_to_last_cacheable(blocks: &mut [Value], cc: Option<Value>) {
    let Some(cc) = cc.filter(Value::is_object) else {
        return;
    };
    if let Some(b) = blocks
        .iter_mut()
        .rev()
        .find(|b| matches!(btype(b), "text" | "tool_use"))
    {
        b.as_object_mut()
            .map(|o| o.entry("cache_control").or_insert(cc));
    }
}

fn split_blank(blocks: Vec<Value>) -> (Vec<Value>, Option<Value>) {
    let mut relocated = None;
    let mut kept = Vec::new();
    for b in blocks {
        if is_blank_text(&b) {
            if let Some(cc) = cache_control_of(&b) {
                relocated = Some(cc);
            }
        } else {
            kept.push(b);
        }
    }
    (kept, relocated)
}

/// `_sanitize_replay_block`: only API-defined fields of a captured content block.
pub fn sanitize_replay(b: &Value) -> Option<Value> {
    match btype(b) {
        "text" => {
            if is_blank_text(b) {
                return None;
            }
            let mut o = Map::new();
            o.insert("type".into(), "text".into());
            o.insert("text".into(), b["text"].clone());
            if let Some(c) = b
                .get("citations")
                .filter(|c| c.as_array().is_some_and(|a| !a.is_empty()))
            {
                o.insert("citations".into(), c.clone());
            }
            if let Some(cc) = cache_control_of(b) {
                o.insert("cache_control".into(), cc);
            }
            Some(Value::Object(o))
        }
        "thinking" => {
            let mut o = json!({"type": "thinking", "thinking": b.get("thinking").cloned().unwrap_or_else(|| "".into())});
            if let Some(sig) = b
                .get("signature")
                .filter(|s| s.as_str().is_some_and(|s| !s.is_empty()))
            {
                o["signature"] = sig.clone();
            }
            Some(o)
        }
        "redacted_thinking" => b
            .get("data")
            .filter(|d| d.as_str().is_some_and(|s| !s.is_empty()))
            .map(|d| json!({"type": "redacted_thinking", "data": d})),
        "tool_use" => {
            let mut o = json!({"type": "tool_use", "id": sanitize_tool_id(b.get("id").and_then(Value::as_str).unwrap_or("")),
                "name": b.get("name").cloned().unwrap_or_else(|| "".into()), "input": b.get("input").cloned().unwrap_or_else(|| json!({}))});
            if let Some(cc) = cache_control_of(b) {
                o["cache_control"] = cc;
            }
            Some(o)
        }
        "image" => b
            .get("source")
            .filter(|s| s.is_object())
            .map(|s| json!({"type": "image", "source": s})),
        _ => None,
    }
}

/// Signed `reasoning_details` thinking blocks to replay.
fn preserved_thinking(m: &Value) -> Vec<Value> {
    m.get("reasoning_details")
        .and_then(Value::as_array)
        .map(|d| {
            d.iter()
                .filter(|x| {
                    matches!(
                        btype(x).trim().to_ascii_lowercase().as_str(),
                        "thinking" | "redacted_thinking"
                    )
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn convert_assistant(m: &Value) -> Value {
    if let Some(Value::Array(ordered)) = m.get("anthropic_content_blocks")
        && !ordered.is_empty()
    {
        let redacted: std::collections::HashMap<String, Value> = m
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|tc| tc.is_object())
            .map(|tc| {
                (
                    sanitize_tool_id(tc.get("id").and_then(Value::as_str).unwrap_or("")),
                    parse_args(tc.get("function").and_then(|f| f.get("arguments"))),
                )
            })
            .collect();
        let mut replayed = Vec::new();
        let mut relocated = None;
        let mut dropped_text = false;
        for b in ordered {
            match sanitize_replay(b) {
                None => {
                    dropped_text |= btype(b) == "text";
                    if let Some(cc) = cache_control_of(b) {
                        relocated = Some(cc);
                    }
                }
                Some(mut c) => {
                    if btype(&c) == "tool_use"
                        && let Some(r) = c
                            .get("id")
                            .and_then(Value::as_str)
                            .and_then(|id| redacted.get(id))
                    {
                        c["input"] = r.clone();
                    }
                    replayed.push(c);
                }
            }
        }
        if !replayed
            .iter()
            .any(|b| matches!(btype(b), "text" | "tool_use"))
            && (dropped_text || relocated.is_some())
        {
            replayed.push(text_block(EMPTY));
        }
        if !replayed.is_empty() {
            apply_cc_to_last_cacheable(&mut replayed, relocated);
            apply_cc_to_last_cacheable(&mut replayed, cache_control_of(m));
            if let Some(Value::Array(parts)) = m.get("content") {
                apply_cc_to_last_cacheable(&mut replayed, parts.iter().find_map(cache_control_of));
            }
            return json!({"role": "assistant", "content": replayed});
        }
    }
    let mut blocks = preserved_thinking(m);
    let mut relocated = None;
    match m.get("content") {
        Some(Value::Array(_)) => {
            let Value::Array(conv) = convert_content(&m["content"]) else {
                unreachable!()
            };
            let (kept, rel) = split_blank(conv);
            relocated = rel;
            blocks.extend(kept);
        }
        Some(c) if !py_str(c).trim().is_empty() => blocks.push(text_block(&py_str(c))),
        _ => {}
    }
    for tc in m
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if !tc.is_object() || tc.as_object().is_some_and(|o| o.is_empty()) {
            continue;
        }
        let f = tc.get("function").cloned().unwrap_or_else(|| json!({}));
        blocks.push(json!({"type": "tool_use", "id": sanitize_tool_id(tc.get("id").and_then(Value::as_str).unwrap_or("")),
            "name": f.get("name").cloned().unwrap_or_else(|| "".into()), "input": parse_args(f.get("arguments"))}));
    }
    if let Some(rc) = m.get("reasoning_content").and_then(Value::as_str)
        && !blocks.iter().any(is_thinking)
    {
        blocks.insert(0, json!({"type": "thinking", "thinking": rc}));
    }
    if blocks.is_empty() {
        blocks.push(text_block(EMPTY));
    }
    apply_cc_to_last_cacheable(&mut blocks, relocated);
    apply_cc_to_last_cacheable(&mut blocks, cache_control_of(m));
    json!({"role": "assistant", "content": blocks})
}

fn content_parts_to_blocks(parts: &[Value]) -> Vec<Value> {
    parts
        .iter()
        .filter_map(convert_part)
        .filter_map(|b| match btype(&b) {
            "text" => b
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(text_block),
            "image" => b
                .get("source")
                .filter(|s| s.as_object().is_some_and(|o| !o.is_empty()))
                .map(|s| json!({"type": "image", "source": s})),
            _ => None,
        })
        .collect()
}

fn tool_result_content(m: &Value) -> Value {
    let content = m.get("content").cloned().unwrap_or_else(|| "".into());
    let mut blocks: Option<Vec<Value>> = None;
    match &content {
        Value::Object(o)
            if o.get("_multimodal").is_some_and(|v| {
                v.as_bool() == Some(true) || (!v.is_null() && v != &Value::Bool(false))
            }) =>
        {
            let parts = o
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut b = content_parts_to_blocks(&parts);
            if b.is_empty()
                && let Some(s) = o.get("text_summary").filter(|s| !py_str(s).is_empty())
            {
                b = vec![text_block(&py_str(s))];
            }
            blocks = Some(b);
        }
        Value::Array(parts) => {
            let conv = content_parts_to_blocks(parts);
            if conv.iter().any(|b| btype(b) == "image") {
                blocks = Some(conv);
            }
        }
        _ => {}
    }
    if blocks.is_none()
        && let Some(Value::Array(stashed)) = m.get("_anthropic_content_blocks")
        && !stashed.is_empty()
    {
        blocks = Some(match content.as_str().filter(|s| !s.trim().is_empty()) {
            Some(t) => std::iter::once(text_block(t))
                .chain(stashed.iter().cloned())
                .collect(),
            None => stashed.clone(),
        });
    }
    if let Some(b) = blocks.filter(|b| !b.is_empty()) {
        return Value::Array(b);
    }
    let s = match &content {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v if v.as_array().is_some_and(Vec::is_empty)
            || v.as_object().is_some_and(Map::is_empty) =>
        {
            String::new()
        }
        Value::Bool(false) => String::new(),
        v => dumps(v, Style::DEFAULT),
    };
    Value::String(if s.is_empty() {
        "(no output)".into()
    } else {
        s
    })
}

fn fix_blank_list(blocks: Vec<Value>, placeholder: &str) -> Vec<Value> {
    let (mut kept, relocated) = split_blank(blocks);
    if kept.is_empty() {
        kept.push(text_block(placeholder));
    }
    apply_cc_to_last_cacheable(&mut kept, relocated);
    kept
}

/// `tool_history_for_request`: a tools-free request carries tool history as text.
fn tool_history_as_text(messages: Vec<Value>) -> Vec<Value> {
    fn text_of(c: Option<&Value>) -> String {
        match c {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(a)) => a
                .iter()
                .map(|p| match p {
                    Value::String(s) => s.clone(),
                    Value::Object(o)
                        if o.get("type").is_none_or(|t| t.is_null() || t == "text") =>
                    {
                        o.get("text").map(py_str).unwrap_or_default()
                    }
                    _ => "[non-text content]".into(),
                })
                .collect::<Vec<_>>()
                .join("\n"),
            None | Some(Value::Null) => String::new(),
            Some(v) => py_str(v),
        }
    }
    if !messages.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("tool")
            || m.get("tool_calls")
                .is_some_and(|t| t.as_array().is_some_and(|a| !a.is_empty()))
    }) {
        return messages;
    }
    messages
        .into_iter()
        .map(|m| {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "tool" {
                let id = m.get("tool_call_id").map(py_str).unwrap_or_default();
                json!({"role": "assistant", "content": format!("[Tool result {id}]: {}", text_of(m.get("content")))})
            } else if role == "assistant" && m.get("tool_calls").is_some_and(|t| t.as_array().is_some_and(|a| !a.is_empty())) {
                let calls: Vec<String> = m["tool_calls"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|t| t.is_object())
                    .map(|tc| {
                        let f = tc.get("function");
                        let name = f.and_then(|f| f.get("name")).map(py_str).filter(|s| !s.is_empty()).unwrap_or_else(|| "tool".into());
                        let args = f.and_then(|f| f.get("arguments")).map(py_str).unwrap_or_default();
                        format!("  {name}({args})")
                    })
                    .collect();
                let text = text_of(m.get("content"));
                let mut r = m.clone();
                r.as_object_mut().unwrap().remove("tool_calls");
                r["content"] = Value::String(format!("{}[Tool calls:\n{}\n]", if text.is_empty() { String::new() } else { format!("{text}\n") }, calls.join("\n")));
                r
            } else {
                m
            }
        })
        .collect()
}

/// `convert_messages_to_anthropic` → `(system, messages)`.
pub fn convert_messages(
    messages: &[Value],
    base_url: &str,
    model: &str,
) -> (Option<Value>, Vec<Value>) {
    let mut system = None;
    let mut result: Vec<Value> = Vec::new();
    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        match role {
            "system" => {
                let c = m.get("content").cloned().unwrap_or_else(|| "".into());
                system = Some(match &c {
                    Value::Array(parts) => {
                        if !parts
                            .iter()
                            .any(|p| p.get("cache_control").is_some_and(|v| !v.is_null()))
                        {
                            Value::String(
                                parts
                                    .iter()
                                    .filter(|p| btype(p) == "text")
                                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                            )
                        } else {
                            Value::Array(
                                parts
                                    .iter()
                                    .filter(|p| p.is_object())
                                    .map(|p| {
                                        if is_blank_text(p)
                                            && p.get("text").is_some_and(Value::is_string)
                                        {
                                            let mut q = p.clone();
                                            q["text"] = EMPTY.into();
                                            q
                                        } else {
                                            p.clone()
                                        }
                                    })
                                    .collect(),
                            )
                        }
                    }
                    other => other.clone(),
                });
            }
            "assistant" => result.push(convert_assistant(m)),
            "tool" => {
                let mut tr = json!({"type": "tool_result", "tool_use_id": sanitize_tool_id(m.get("tool_call_id").and_then(Value::as_str).unwrap_or("")),
                    "content": tool_result_content(m)});
                if let Some(cc) = cache_control_of(m) {
                    tr["cache_control"] = cc;
                }
                let merged = result
                    .last_mut()
                    .filter(|l| l.get("role").and_then(Value::as_str) == Some("user"))
                    .and_then(|l| {
                        l.get_mut("content")
                            .and_then(Value::as_array_mut)
                            .filter(|c| c.first().is_some_and(|f| btype(f) == "tool_result"))
                    });
                match merged {
                    Some(c) => c.push(tr),
                    None => result.push(json!({"role": "user", "content": [tr]})),
                }
            }
            _ => {
                let c = m.get("content").cloned().unwrap_or(Value::Null);
                let content = match &c {
                    Value::Array(_) => {
                        let Value::Array(conv) = convert_content(&c) else {
                            unreachable!()
                        };
                        Value::Array(fix_blank_list(conv, "(empty message)"))
                    }
                    Value::String(s) if !s.trim().is_empty() => c,
                    Value::Null | Value::String(_) | Value::Bool(false) => "(empty message)".into(),
                    _ => c,
                };
                result.push(json!({"role": "user", "content": content}));
            }
        }
    }
    strip_orphaned_tool_blocks(&mut result);
    let mut result = merge_consecutive_roles(result);
    if result
        .first()
        .is_some_and(|f| f.get("role").and_then(Value::as_str) != Some("user"))
    {
        result.insert(0, json!({"role": "user", "content": [text_block(EMPTY)]}));
    }
    manage_thinking_signatures(&mut result, base_url, model);
    scrub_blank_text_blocks(&mut result);
    (system, result)
}

fn ids(blocks: &[Value], t: &str, key: &str) -> std::collections::HashSet<String> {
    blocks
        .iter()
        .filter(|b| btype(b) == t)
        .filter_map(|b| b.get(key).and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn strip_orphaned_tool_blocks(result: &mut [Value]) {
    for i in 0..result.len() {
        if result[i].get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = result[i].get("content").and_then(Value::as_array).cloned() else {
            continue;
        };
        let uses = ids(&content, "tool_use", "id");
        if uses.is_empty() {
            continue;
        }
        let adjacent = result
            .get(i + 1)
            .filter(|n| n.get("role").and_then(Value::as_str) == Some("user"))
            .and_then(|n| n.get("content").and_then(Value::as_array))
            .map(|c| ids(c, "tool_result", "tool_use_id"))
            .unwrap_or_default();
        let orphaned: Vec<&String> = uses.iter().filter(|u| !adjacent.contains(*u)).collect();
        if orphaned.is_empty() {
            continue;
        }
        let kept: Vec<Value> = content
            .iter()
            .filter(|b| {
                !(btype(b) == "tool_use"
                    && b.get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| orphaned.iter().any(|o| *o == id)))
            })
            .cloned()
            .collect();
        if kept.len() != content.len() && content.iter().any(is_thinking) {
            result[i]["_thinking_signature_invalidated"] = Value::Bool(true);
        }
        result[i]["content"] = Value::Array(if kept.is_empty() {
            vec![text_block("(tool call removed)")]
        } else {
            kept
        });
    }
    let surviving: std::collections::HashSet<String> = result
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flat_map(|c| ids(c, "tool_use", "id"))
        .collect();
    for m in result.iter_mut() {
        if m.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(c) = m.get("content").and_then(Value::as_array) else {
            continue;
        };
        let kept: Vec<Value> = c
            .iter()
            .filter(|b| {
                btype(b) != "tool_result"
                    || b.get("tool_use_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| surviving.contains(id))
            })
            .cloned()
            .collect();
        if kept.len() != c.len() {
            m["content"] = Value::Array(if kept.is_empty() {
                vec![text_block("(tool result removed)")]
            } else {
                kept
            });
        }
    }
}

fn as_blocks(c: &Value) -> Vec<Value> {
    match c {
        Value::String(s) => vec![text_block(s)],
        Value::Array(a) => a.clone(),
        _ => vec![],
    }
}

fn merge_consecutive_roles(result: Vec<Value>) -> Vec<Value> {
    let mut fixed: Vec<Value> = Vec::new();
    for mut m in result {
        let same = fixed.last().is_some_and(|l| l.get("role") == m.get("role"));
        if !same {
            fixed.push(m);
            continue;
        }
        if m.get("role").and_then(Value::as_str) != Some("user") {
            if m.get("_thinking_signature_invalidated").is_some() {
                fixed.last_mut().unwrap()["_thinking_signature_invalidated"] = Value::Bool(true);
            }
            if let Some(Value::Array(c)) = m.get_mut("content") {
                c.retain(|b| !is_thinking(b));
            }
        }
        let last = fixed.last_mut().unwrap();
        let mut merged = as_blocks(&last["content"]);
        merged.extend(as_blocks(&m["content"]));
        last["content"] = Value::Array(merged);
    }
    fixed
}

fn current_tool_loop_start(result: &[Value]) -> usize {
    for i in (0..result.len()).rev() {
        let m = &result[i];
        if m.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let has_result = m
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|c| c.iter().any(|b| btype(b) == "tool_result"));
        if !has_result {
            return i + 1;
        }
    }
    0
}

fn manage_thinking_signatures(result: &mut [Value], base_url: &str, model: &str) {
    let route = thinking_route(base_url, model);
    let last_asst = (0..result.len())
        .rev()
        .find(|&i| result[i].get("role").and_then(Value::as_str) == Some("assistant"))
        .unwrap_or(result.len());
    let loop_start = current_tool_loop_start(result).min(last_asst);
    let preserve_prior =
        route == "minimax" || (route == "native" && model_preserves_prior_thinking(model));
    for (idx, m) in result.iter_mut().enumerate() {
        if m.get("role").and_then(Value::as_str) != Some("assistant")
            || !m.get("content").is_some_and(Value::is_array)
        {
            continue;
        }
        let content = m["content"].as_array().cloned().unwrap_or_default();
        let new = match route {
            "kimi" => content,
            "deepseek" => {
                let c: Vec<Value> = content
                    .into_iter()
                    .filter(|b| {
                        !is_thinking(b)
                            || !(b.get("signature").is_some_and(|s| !py_str(s).is_empty())
                                || b.get("data").is_some_and(|s| !py_str(s).is_empty()))
                    })
                    .collect();
                if c.is_empty() {
                    vec![text_block(EMPTY)]
                } else {
                    c
                }
            }
            _ if route == "third_party" || (idx < loop_start && !preserve_prior) => {
                let c: Vec<Value> = content.into_iter().filter(|b| !is_thinking(b)).collect();
                if c.is_empty() {
                    vec![text_block("(thinking elided)")]
                } else {
                    c
                }
            }
            _ => {
                let dead = m.get("_thinking_signature_invalidated").is_some();
                let mut c = Vec::new();
                for b in content {
                    if !is_thinking(&b) {
                        c.push(b);
                        continue;
                    }
                    let redacted = btype(&b) == "redacted_thinking";
                    let signed = if redacted {
                        b.get("data")
                    } else {
                        b.get("signature")
                    }
                    .is_some_and(|s| !py_str(s).is_empty());
                    if signed && !dead {
                        c.push(b);
                    } else if (dead || !redacted)
                        && b.get("thinking").is_some_and(|t| !py_str(t).is_empty())
                    {
                        c.push(text_block(&py_str(&b["thinking"])));
                    }
                }
                if c.is_empty() {
                    vec![text_block(EMPTY)]
                } else {
                    c
                }
            }
        };
        let new: Vec<Value> = new
            .into_iter()
            .map(|mut b| {
                if is_thinking(&b) {
                    b.as_object_mut().map(|o| o.remove("cache_control"));
                }
                b
            })
            .collect();
        m["content"] = Value::Array(new);
        m.as_object_mut()
            .map(|o| o.remove("_thinking_signature_invalidated"));
    }
}

fn scrub_blank_text_blocks(result: &mut [Value]) {
    for m in result.iter_mut() {
        let role = m
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let Some(Value::Array(c)) = m.get_mut("content") else {
            continue;
        };
        if c.is_empty() {
            continue;
        }
        let blocks = std::mem::take(c);
        let mut fixed = fix_blank_list(
            blocks,
            if role == "assistant" {
                EMPTY
            } else {
                "(empty message)"
            },
        );
        for b in fixed.iter_mut() {
            if btype(b) == "tool_result"
                && let Some(Value::Array(inner)) = b.get_mut("content")
                && !inner.is_empty()
            {
                let i = std::mem::take(inner);
                *inner = fix_blank_list(i, "(no output)");
            }
        }
        *c = fixed;
    }
}

fn thinking_kwargs(rc: &Value, model: &str, effective_max: u64) -> Map<String, Value> {
    let mut k = Map::new();
    if rc.get("enabled") == Some(&Value::Bool(false)) {
        if matches_any(model, BETWEEN_TOOLS_OFF) {
            k.insert("thinking".into(), json!({"type": "between_tools"}));
        } else if is_claude(model)
            && supports_adaptive(model)
            && !matches_any(model, MANDATORY_THINKING)
            && !matches_any(model, BETWEEN_TOOLS_OFF)
        {
            k.insert("thinking".into(), json!({"type": "disabled"}));
        }
        return k;
    }
    if pre_thinking_haiku(model) {
        return k;
    }
    let raw = rc
        .get("effort")
        .map(py_str)
        .unwrap_or_else(|| "medium".into());
    let effort = if rc.get("effort").is_none() {
        "medium".to_string()
    } else {
        raw.to_ascii_lowercase()
    };
    if supports_adaptive(model) {
        let mut a = match effort.as_str() {
            "ultra" | "max" => "max",
            "xhigh" => "xhigh",
            "high" => "high",
            "medium" => "medium",
            "low" | "minimal" => "low",
            _ => "medium",
        };
        if a == "xhigh" && matches_any(model, NO_XHIGH) {
            a = "max";
        }
        k.insert(
            "thinking".into(),
            json!({"type": "adaptive", "display": "summarized"}),
        );
        k.insert("output_config".into(), json!({"effort": a}));
        return k;
    }
    let budget = match effort.as_str() {
        "xhigh" => 32000,
        "high" => 16000,
        "low" => 4000,
        _ => 8000,
    };
    k.insert(
        "thinking".into(),
        json!({"type": "enabled", "budget_tokens": budget}),
    );
    k.insert("temperature".into(), json!(1));
    k.insert("max_tokens".into(), json!(effective_max.max(budget + 4096)));
    k
}

fn is_fast_mode_model(model: &str) -> bool {
    let name = model.trim().to_ascii_lowercase();
    let name = name.split(':').next().unwrap_or("");
    let name = name.rsplit('/').next().unwrap_or("");
    let name = regex::Regex::new(r"(\d)\.(\d)")
        .unwrap()
        .replace_all(name, "$1-$2")
        .into_owned();
    let name = regex::Regex::new(r"-\d{8}$")
        .unwrap()
        .replace(&name, "")
        .into_owned();
    [
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-fable-5-2",
        "claude-mythos-5-2",
    ]
    .contains(&name.as_str())
}

fn betas_for(base_url: &str) -> Vec<&'static str> {
    let mut b: Vec<&'static str> = COMMON_BETAS.to_vec();
    if base_url.to_ascii_lowercase().contains("azure.com") {
        b.push(CONTEXT_1M_BETA);
    }
    if is_minimax_endpoint(base_url) {
        b.retain(|x| *x != TOOL_STREAMING_BETA && *x != CONTEXT_1M_BETA);
    }
    b
}

/// `build_anthropic_kwargs` (+ Nous Portal body merge on the Messages wire).
pub fn build(
    req: &ChatRequest,
    messages: Vec<Value>,
    tools: &[Value],
    reasoning: Option<&Value>,
) -> Value {
    let base_url = req.base_url.as_str();
    let tool_choice = req.tool_choice.as_deref();
    let messages = if !tools.is_empty() && tool_choice != Some("none") {
        messages
    } else {
        tool_history_as_text(messages)
    };
    let (system, msgs) = convert_messages(&messages, base_url, &req.model);
    let atools = if tools.is_empty() {
        vec![]
    } else {
        convert_tools(tools)
    };
    let model = if is_nous_portal(base_url) {
        req.model.clone()
    } else {
        normalize_model_name(&req.model, preserve_dots(&req.provider, base_url))
    };
    let mut eff = req
        .max_tokens
        .filter(|m| *m > 0)
        .unwrap_or_else(|| max_output(&model));
    if let Some(ctx) = req.context_length.filter(|c| *c > 0)
        && eff > ctx
    {
        eff = (ctx - 1).max(1);
    }
    let mut kw = Map::new();
    kw.insert("model".into(), model.clone().into());
    kw.insert("messages".into(), Value::Array(msgs));
    kw.insert("max_tokens".into(), json!(eff));
    if let Some(s) = system.filter(|s| {
        !s.is_null() && s.as_str() != Some("") && s.as_array().is_none_or(|a| !a.is_empty())
    }) {
        kw.insert("system".into(), s);
    }
    if !atools.is_empty() {
        if tool_choice == Some("none") {
            // no Anthropic "none": tools omitted
        } else {
            kw.insert("tools".into(), Value::Array(atools));
            let tc = match tool_choice {
                None | Some("auto") => json!({"type": "auto"}),
                Some("required") => json!({"type": "any"}),
                Some(name) => json!({"type": "tool", "name": name}),
            };
            kw.insert("tool_choice".into(), tc);
        }
    }
    if let Some(rc) = reasoning.filter(|r| r.as_object().is_some_and(|o| !o.is_empty())) {
        kw.extend(thinking_kwargs(rc, &model, eff));
    }
    if is_claude(&model)
        && !matches_any(&model, NO_XHIGH)
        && !matches_any(&model, LEGACY_MANUAL_THINKING)
    {
        for k in ["temperature", "top_p", "top_k"] {
            kw.remove(k);
        }
    }
    if req.fast_mode && !is_third_party(base_url) && is_fast_mode_model(&model) {
        kw.insert("extra_body".into(), json!({"speed": "fast"}));
        let mut betas = betas_for(base_url);
        betas.push(FAST_MODE_BETA);
        kw.insert(
            "extra_headers".into(),
            json!({"anthropic-beta": betas.join(",")}),
        );
    }
    if ["nous", "nous-portal", "nousresearch"].contains(&req.provider.as_str()) {
        let sid = req.session_id.as_deref().unwrap_or("");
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
        let eb = kw.entry("extra_body").or_insert_with(|| json!({}));
        eb["tags"] = Value::Array(tags);
        let sticky = super::cache_scope(req.session_id.as_deref());
        if !sticky.is_empty() {
            eb["session_id"] = sticky.into();
        }
    }
    if !req.extra_body.is_empty() {
        let eb = kw.entry("extra_body").or_insert_with(|| json!({}));
        if let Some(o) = eb.as_object_mut() {
            o.extend(req.extra_body.clone());
        }
    }
    Value::Object(kw)
}

/// Messages endpoint URL and auth/beta headers (`build_anthropic_client`).
pub fn client(req: &ChatRequest) -> (String, Vec<(String, String)>) {
    let raw = req.base_url.trim().trim_end_matches('/');
    let raw = if raw.is_empty() {
        crate::profiles::ANTHROPIC_BASE_URL
    } else {
        raw
    };
    let normalized = raw
        .strip_suffix("/v1")
        .unwrap_or(raw)
        .trim_end_matches('/')
        .to_string();
    let mut url = format!("{normalized}/v1/messages");
    if is_azure_anthropic(&normalized) && !normalized.contains("api-version") {
        url.push_str("?api-version=2025-04-15");
    }
    let bearer_endpoint = {
        let n = normalized_lower(&normalized);
        is_nous_portal(&normalized)
            || is_minimax_endpoint(&normalized)
            || n.contains("azure.com")
            || url::host_matches(&n, "palantirfoundry.com")
            || url::host_matches(&n, "api.commandcode.ai")
    };
    let style = if is_kimi_coding(&req.base_url) {
        "kimi"
    } else if bearer_endpoint {
        "bearer"
    } else if is_third_party(&req.base_url) {
        "api_key"
    } else if is_oauth_token(&req.api_key) {
        "bearer"
    } else {
        "api_key"
    };
    let mut h: Vec<(String, String)> = vec![("anthropic-version".into(), ANTHROPIC_VERSION.into())];
    if style == "kimi" {
        h.push((
            "HTTP-Referer".into(),
            "https://hermes-agent.nousresearch.com".into(),
        ));
        h.push(("X-Title".into(), "Hermes Agent".into()));
        h.push((
            "User-Agent".into(),
            crate::profiles::user_agent("HermesAgent"),
        ));
    }
    let betas = betas_for(&normalized);
    if !betas.is_empty() {
        h.push(("anthropic-beta".into(), betas.join(",")));
    }
    if url::host_matches(&req.base_url, "opencode.ai") {
        for (k, v) in [
            (
                "HTTP-Referer",
                "https://hermes-agent.nousresearch.com".to_string(),
            ),
            ("X-Title", "Hermes Agent".to_string()),
            ("User-Agent", crate::profiles::user_agent("HermesAgent")),
        ] {
            if !h.iter().any(|(hk, _)| hk.eq_ignore_ascii_case(k)) {
                h.push((k.into(), v));
            }
        }
    }
    if !req.api_key.is_empty() {
        if style == "bearer" {
            h.push(("Authorization".into(), format!("Bearer {}", req.api_key)));
        } else {
            h.push(("x-api-key".into(), req.api_key.clone()));
        }
    }
    (url, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_modes() {
        let hi = json!({"enabled": true, "effort": "high"});
        let off = json!({"enabled": false});
        assert_eq!(
            thinking_kwargs(&hi, "claude-opus-5-5", 128000)["thinking"]["type"],
            "adaptive"
        );
        assert_eq!(
            thinking_kwargs(&json!({"effort": "xhigh"}), "claude-opus-4-6", 1)["output_config"]["effort"],
            "max"
        );
        assert!(
            thinking_kwargs(&off, "claude-opus-5-5", 1).is_empty(),
            "mandatory family keeps omission"
        );
        assert_eq!(
            thinking_kwargs(&off, "claude-sonnet-5-5", 1)["thinking"]["type"],
            "between_tools"
        );
        assert_eq!(
            thinking_kwargs(&off, "claude-opus-4-8", 1)["thinking"]["type"],
            "disabled"
        );
        let legacy = thinking_kwargs(&hi, "MiniMax-M3", 1000);
        assert_eq!(legacy["thinking"]["budget_tokens"], 16000);
        assert_eq!(legacy["max_tokens"], 20096);
        assert!(thinking_kwargs(&hi, "claude-haiku-4-5", 1).is_empty());
    }

    #[test]
    fn model_names_and_limits() {
        assert_eq!(
            normalize_model_name("anthropic/claude-opus-5.5", false),
            "claude-opus-5-5"
        );
        assert_eq!(normalize_model_name("qwen3.5-plus", false), "qwen3.5-plus");
        assert_eq!(max_output("claude-sonnet-4-6"), 64000);
        assert_eq!(max_output("claude-3-5-sonnet-20241022"), 8192);
        assert_eq!(max_output("MiniMax-M3"), 131072);
    }

    #[test]
    fn auth_styles() {
        let mut r = ChatRequest {
            base_url: "https://api.anthropic.com".into(),
            api_key: "sk-ant-api03-x".into(),
            ..Default::default()
        };
        let (u, h) = client(&r);
        assert_eq!(u, "https://api.anthropic.com/v1/messages");
        assert!(h.iter().any(|(k, _)| k == "x-api-key"));
        r.base_url = "https://api.minimax.io/anthropic/v1".into();
        let (u, h) = client(&r);
        assert_eq!(u, "https://api.minimax.io/anthropic/v1/messages");
        assert!(
            h.iter()
                .any(|(k, v)| k == "Authorization" && v.starts_with("Bearer"))
        );
        assert!(
            h.iter()
                .any(|(k, v)| k == "anthropic-beta" && v == "interleaved-thinking-2025-05-14")
        );
    }

    #[test]
    fn tool_results_merge_and_orphans_drop() {
        let msgs = vec![
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": "", "tool_calls": [
                {"id": "a", "function": {"name": "f", "arguments": "{}"}},
                {"id": "b", "function": {"name": "g", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "1"}),
        ];
        let (_, out) = convert_messages(&msgs, "https://api.anthropic.com", "claude-opus-5-5");
        let asst = out[1]["content"].as_array().unwrap();
        assert_eq!(asst.len(), 1, "orphaned tool_use b dropped");
        assert_eq!(out[2]["content"][0]["tool_use_id"], "a");
    }
}
