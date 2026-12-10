//! OpenAI Responses wire (`codex_responses`, API-key routes: OpenAI, xAI, Meta, Ramp Router, relays):
//! history → input items (`agent/codex_responses_adapter.py`) and request kwargs (`transports/codex.py`).
//!
//! ponytail: no native server-side compaction (`context_management`) and no web-search backend
//! swap; ChatGPT-Codex OAuth backend specifics are out of scope.

use super::{bound_cache_key_field, cache_scope, content_cache_key};
use crate::effort::{self as e, py_str};
use crate::transport::ChatRequest;
use crate::url;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// `DEFAULT_AGENT_IDENTITY`: instructions when the history carries no system prompt.
pub const DEFAULT_AGENT_IDENTITY: &str = "You are Hermes Agent, built by Nous Research. Be direct: match the length of your reply to the weight of the ask \u{2014} a one-line question gets a one-line answer, and finished work gets a short report of what changed, what's verified, and what's left, never a replay of the process. No filler (\"Great question,\" \"I'd be happy to\"), no restating the request back, no re-summarizing what you already said, no narrating tool calls the user can see. Plain claims over adjectives; when unsure, say so plainly. Agree because it's right, not because the user said it. Depth is earned \u{2014} give it when the user asks for detail, teaches, or the stakes demand it, not by default.";

const MAX_ITEM_ID: usize = 64;
const ASSISTANT_IMAGE_PLACEHOLDER: &str = "[Assistant image omitted during replay]";

fn nonblank(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn clamp_call_id(id: &str) -> String {
    if id.chars().count() <= MAX_ITEM_ID {
        id.to_string()
    } else {
        format!("call_{}", &sha256_hex(id)[..32])
    }
}

/// `_split_responses_tool_id` → `(call_id, response_item_id)`.
pub fn split_tool_id(raw: Option<&Value>) -> (Option<String>, Option<String>) {
    let v = raw.and_then(Value::as_str).unwrap_or("").trim();
    if let Some((c, i)) = v.split_once('|') {
        let c = c.trim();
        let i = i.trim();
        return (
            (!c.is_empty()).then(|| c.into()),
            (!i.is_empty()).then(|| i.into()),
        );
    }
    if v.is_empty() {
        (None, None)
    } else if v.starts_with("fc_") {
        (None, Some(v.into()))
    } else {
        (Some(v.into()), None)
    }
}

fn canonical_from_fc(item: Option<&str>) -> Option<String> {
    item.filter(|i| i.starts_with("fc_") && i.len() > 3)
        .map(|i| format!("call_{}", &i[3..]))
}

/// `deterministic_call_id`.
pub fn deterministic_call_id(name: &str, args: &str, index: usize) -> String {
    format!(
        "call_{}",
        &sha256_hex(&format!("{name}:{args}:{index}"))[..12]
    )
}

/// `coerce_tool_name`: `^[A-Za-z0-9_-]{1,64}$`, else collapse invalid runs to `_`.
pub fn coerce_tool_name(name: &str, fallback: &str) -> String {
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if valid(name) {
        return name.to_string();
    }
    let replaced: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut collapsed = String::new();
    for c in replaced.chars() {
        if !(c == '_' && collapsed.ends_with('_')) {
            collapsed.push(c);
        }
    }
    let t: String = collapsed.trim_matches('_').chars().take(64).collect();
    if t.is_empty() { fallback.into() } else { t }
}

fn coerce_arguments(a: Option<&Value>) -> String {
    let s = match a {
        Some(Value::String(s)) => s.clone(),
        Some(v @ Value::Object(_)) => v.to_string(),
        Some(Value::Null) | None => "{}".into(),
        Some(v) => py_str(v),
    };
    let t = s.trim();
    if t.is_empty() { "{}".into() } else { t.into() }
}

fn image_part(part: &Value, role: &str, keep_empty: bool) -> Option<Value> {
    if role == "assistant" {
        return Some(json!({"type": "output_text", "text": ASSISTANT_IMAGE_PLACEHOLDER}));
    }
    let (mut url_v, mut detail) = (part.get("image_url").cloned(), part.get("detail").cloned());
    if let Some(Value::Object(o)) = &url_v {
        detail = o.get("detail").cloned().or(detail);
        url_v = o.get("url").cloned();
    }
    let u = url_v
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if u.is_empty() && !keep_empty {
        return None;
    }
    if let Some(rest) = u.strip_prefix("data:") {
        let mime = rest
            .split([';', ','])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if mime.starts_with("image/")
            && ![
                "image/jpeg",
                "image/jpg",
                "image/png",
                "image/gif",
                "image/webp",
            ]
            .contains(&mime.as_str())
        {
            return Some(
                json!({"type": "input_text", "text": format!("[image omitted: {mime} is not a supported image format]")}),
            );
        }
    }
    let mut p = json!({"type": "input_image", "image_url": u});
    if let Some(d) = nonblank(detail.as_ref()) {
        p["detail"] = d.trim().into();
    }
    Some(p)
}

fn content_parts(content: Option<&Value>, role: &str) -> Vec<Value> {
    let Some(Value::Array(parts)) = content else {
        return vec![];
    };
    let text_type = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    let mut out = Vec::new();
    for part in parts {
        match part {
            Value::String(s) if !s.is_empty() => out.push(json!({"type": text_type, "text": s})),
            Value::Object(_) => {
                let pt = part
                    .get("type")
                    .map(py_str)
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if ["text", "input_text", "output_text"].contains(&pt.as_str()) {
                    if let Some(t) = part
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                    {
                        out.push(json!({"type": text_type, "text": t}));
                    }
                } else if ["image_url", "input_image"].contains(&pt.as_str())
                    && let Some(p) = image_part(part, role, false)
                {
                    out.push(p);
                }
            }
            _ => {}
        }
    }
    out
}

fn role_item(role: &str, content: Value, phase: Option<&Value>) -> Value {
    let mut item = json!({"type": "message", "role": role, "content": content});
    if role == "assistant"
        && let Some(p) = phase
            .and_then(Value::as_str)
            .map(|p| p.trim().to_ascii_lowercase())
        && (p == "commentary" || p == "final_answer")
    {
        item["phase"] = p.into();
    }
    item
}

/// Wire call ids for replayed pairs (`_WireCallIds`: duplicates get `_dup<n>`).
#[derive(Default)]
struct WireIds {
    seen: std::collections::HashMap<String, usize>,
    queue: std::collections::HashMap<String, std::collections::VecDeque<String>>,
}

impl WireIds {
    fn for_call(&mut self, id: &str) -> String {
        let base = clamp_call_id(id);
        let n = self.seen.entry(base.clone()).or_insert(0);
        let wire = if *n == 0 {
            base.clone()
        } else {
            clamp_call_id(&format!("{base}_dup{n}"))
        };
        *n += 1;
        self.queue.entry(base).or_default().push_back(wire.clone());
        wire
    }

    fn for_output(&mut self, id: &str) -> String {
        let base = clamp_call_id(id);
        self.queue
            .get_mut(&base)
            .and_then(|q| q.pop_front())
            .unwrap_or(base)
    }
}

fn normalize_status(v: Option<&Value>) -> String {
    let s = v
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase().replace(['-', ' '], "_"))
        .unwrap_or_default();
    if ["completed", "incomplete", "in_progress"].contains(&s.as_str()) {
        s
    } else {
        "completed".into()
    }
}

/// Positioned replay item (stable sort by `_codex_output_index`; legacy calls last).
struct Replay {
    pos: f64,
    wire: Value,
}

fn position(raw: &Value, wire_type: &str) -> f64 {
    match raw.get("_codex_output_index").and_then(Value::as_i64) {
        Some(i) if i >= 0 => i as f64,
        _ if wire_type == "function_call" => f64::INFINITY,
        _ => -1.0,
    }
}

/// Convert chat-style history into Responses input items.
pub fn convert_messages(
    messages: &[Value],
    issuer_kind: &str,
    issuer_model: &str,
    drop_item_ids: bool,
    replay_reasoning: bool,
) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = Default::default();
    let mut ids = WireIds::default();
    let typed_only = issuer_kind == "codex_backend";
    for msg in messages.iter().filter(|m| m.is_object()) {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "tool" {
            let (mut call_id, item_id) = split_tool_id(msg.get("tool_call_id"));
            if call_id.is_none() {
                call_id = canonical_from_fc(item_id.as_deref())
                    .or_else(|| nonblank(msg.get("tool_call_id")).map(|s| s.trim().to_string()));
            }
            let Some(call_id) = call_id else { continue };
            let output = match msg.get("content") {
                Some(c @ Value::Array(_)) => {
                    let p = content_parts(Some(c), "user");
                    if p.is_empty() {
                        Value::String(String::new())
                    } else {
                        Value::Array(p)
                    }
                }
                Some(c) => Value::String(py_str(c)),
                None => Value::String(String::new()),
            };
            items.push(json!({"type": "function_call_output", "call_id": ids.for_output(&call_id), "output": output}));
            continue;
        }
        if role != "user" && role != "assistant" {
            continue;
        }
        let content = msg.get("content");
        let parts = content_parts(content, role);
        let text_type = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        let content_text = match content {
            Some(Value::Array(_)) => parts
                .iter()
                .filter(|p| p["type"] == text_type)
                .filter_map(|p| p["text"].as_str())
                .collect::<String>(),
            Some(c) => py_str(c),
            None => String::new(),
        };
        let wire_content = |v: Value| -> Value {
            match v {
                Value::String(s) if typed_only => json!([{"type": text_type, "text": s}]),
                other => other,
            }
        };
        if role == "user" {
            let c = if parts.is_empty() {
                Value::String(content_text)
            } else {
                Value::Array(parts)
            };
            items.push(role_item(role, wire_content(c), None));
            continue;
        }
        let mut replay: Vec<Replay> = Vec::new();
        if replay_reasoning {
            for ri in msg
                .get("codex_reasoning_items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if !ri
                    .get("encrypted_content")
                    .is_some_and(|c| !c.is_null() && c.as_str() != Some(""))
                {
                    continue;
                }
                let id = ri.get("id").and_then(Value::as_str).map(str::to_owned);
                if id.as_ref().is_some_and(|i| seen.contains(i))
                    || ri.get("type").and_then(Value::as_str) == Some("compaction")
                {
                    continue;
                }
                let item_issuer = ri
                    .get("_issuer_kind")
                    .and_then(Value::as_str)
                    .map(canonical_issuer);
                let item_model = ri.get("_issuer_model").and_then(Value::as_str);
                let foreign_issuer = item_issuer.as_deref().is_some_and(|k| k != issuer_kind);
                let foreign_model = item_model.is_some_and(|m| {
                    m != issuer_model && !same_family(issuer_kind, m, issuer_model)
                });
                if foreign_issuer || foreign_model {
                    continue;
                }
                let mut wire = ri.clone();
                if let Some(o) = wire.as_object_mut() {
                    for k in ["id", "_issuer_kind", "_issuer_model", "_codex_output_index"] {
                        o.remove(k);
                    }
                }
                replay.push(Replay {
                    pos: position(ri, "reasoning"),
                    wire,
                });
                if let Some(i) = id {
                    seen.insert(i);
                }
            }
        }
        let n_reasoning = replay.len();
        let linked = msg
            .get("codex_reasoning_trimmed")
            .is_some_and(|v| v.as_bool() == Some(true))
            || msg
                .get("codex_reasoning_items")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter().any(|r| {
                        r.get("encrypted_content")
                            .is_some_and(|c| !c.is_null() && c.as_str() != Some(""))
                    })
                });
        let mut n_messages = 0;
        for raw in msg
            .get("codex_message_items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if raw.get("type").and_then(Value::as_str) != Some("message")
                || raw.get("role").and_then(Value::as_str) != Some("assistant")
            {
                continue;
            }
            let c: Vec<Value> = raw
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|p| matches!(p.get("type").and_then(Value::as_str).map(str::trim), Some("output_text" | "text")))
                .map(|p| json!({"type": "output_text", "text": p.get("text").map(py_str).unwrap_or_default()}))
                .collect();
            if c.is_empty() {
                continue;
            }
            let id = (!linked).then(|| nonblank(raw.get("id"))).flatten();
            let keep_id = !drop_item_ids
                && id.is_some_and(|i| {
                    i.trim().chars().count() <= MAX_ITEM_ID
                        && !(issuer_kind == "codex_backend" && !i.trim().starts_with("msg"))
                });
            let mut item = json!({"type": "message", "role": "assistant", "status": normalize_status(raw.get("status")), "content": c});
            if keep_id {
                item["id"] = id.unwrap().trim().into();
            }
            if let Some(p) = nonblank(raw.get("phase")) {
                item["phase"] = p.trim().into();
            }
            replay.push(Replay {
                pos: position(raw, "message"),
                wire: item,
            });
            n_messages += 1;
        }
        let fallback: Option<Value> = if n_messages == 0 {
            if !parts.is_empty() {
                Some(Value::Array(parts.clone()))
            } else if !content_text.trim().is_empty() {
                Some(Value::String(content_text.clone()))
            } else if n_reasoning > 0 {
                Some(Value::String(String::new()))
            } else {
                None
            }
        } else {
            None
        };
        let start = items.len() + replay.len() + fallback.is_some() as usize;
        let mut n_calls = 0;
        for tc in msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|t| t.is_object())
        {
            let f = tc.get("function").cloned().unwrap_or_else(|| json!({}));
            let Some(name) = nonblank(f.get("name")) else {
                continue;
            };
            let args = coerce_arguments(f.get("arguments"));
            let index = start + n_calls;
            let (emb_call, emb_item) = split_tool_id(tc.get("id"));
            let call_id = nonblank(tc.get("call_id"))
                .map(|s| s.to_string())
                .or(emb_call)
                .or_else(|| canonical_from_fc(emb_item.as_deref()))
                .unwrap_or_else(|| {
                    deterministic_call_id(
                        name,
                        &py_str(f.get("arguments").unwrap_or(&json!("{}"))),
                        index,
                    )
                });
            let wire = json!({"type": "function_call", "call_id": ids.for_call(call_id.trim()), "name": coerce_tool_name(name, "fn"), "arguments": args});
            replay.push(Replay {
                pos: position(tc, "function_call"),
                wire,
            });
            n_calls += 1;
        }
        replay.sort_by(|a, b| {
            a.pos
                .partial_cmp(&b.pos)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut wire: Vec<Value> = replay.into_iter().map(|r| r.wire).collect();
        if let Some(fb) = fallback
            && !(fb.as_str() == Some("") && n_calls > 0)
        {
            let follower = if fb.as_str() == Some("") {
                Value::String(" ".into())
            } else {
                fb
            };
            let at = wire
                .iter()
                .position(|i| i["type"] == "function_call")
                .unwrap_or(wire.len());
            wire.insert(
                at,
                role_item("assistant", wire_content(follower), msg.get("phase")),
            );
        }
        items.extend(wire);
    }
    items
}

fn canonical_issuer(kind: &str) -> String {
    match kind.strip_prefix("other:") {
        Some(u) => format!("other:{}", url::normalize_route(u.trim())),
        None => kind.to_string(),
    }
}

fn openai_family(model: &str) -> Option<&'static str> {
    let n = model.trim().to_ascii_lowercase();
    ["gpt-5.4", "gpt-5.5", "gpt-5.6", "gpt-6"]
        .into_iter()
        .find(|f| n == *f || n.starts_with(&format!("{f}-")) || n.starts_with(&format!("{f}.")))
}

fn same_family(issuer_kind: &str, item_model: &str, current: &str) -> bool {
    let api = issuer_kind
        .strip_prefix("other:")
        .is_some_and(|u| url::hostname(u) == "api.openai.com");
    api && openai_family(current).is_some() && openai_family(current) == openai_family(item_model)
}

/// `_responses_tools`.
pub fn convert_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function")?;
            let name = nonblank(f.get("name"))?;
            Some(json!({
                "type": "function", "name": name, "description": f.get("description").cloned().unwrap_or_else(|| "".into()),
                "strict": f.get("strict").and_then(Value::as_bool).unwrap_or(false),
                "parameters": f.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            }))
        })
        .collect()
}

/// Alias provider-reserved function names; returns the `{alias: original}` map of this request.
pub fn alias_reserved(tools: &mut [Value], reserved: &[&str]) -> Vec<(String, String)> {
    let mut taken: std::collections::HashSet<String> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut map = Vec::new();
    for t in tools.iter_mut() {
        let Some(name) = t.get("name").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        if !reserved.contains(&name.as_str()) {
            continue;
        }
        let base = format!("hermes_{name}");
        let mut alias = base.clone();
        let mut n = 2;
        while taken.contains(&alias) {
            alias = format!("{base}_{n}");
            n += 1;
        }
        taken.insert(alias.clone());
        t["name"] = alias.clone().into();
        map.push((alias, name));
    }
    map
}

/// Route flags (`classify_responses_route`).
pub fn route_flags(provider: &str, base_url: &str) -> (bool, bool) {
    let host = url::hostname(base_url);
    let host_is = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    let codex = provider == "openai-codex"
        || (host_is("chatgpt.com") && base_url.to_ascii_lowercase().contains("/backend-api/codex"));
    let xai = ["xai", "xai-oauth"].contains(&provider)
        || ["api.x.ai", "cli-chat-proxy.grok.com"].contains(&host.as_str());
    (codex, xai)
}

fn strip_ctx_variant(model: &str) -> String {
    let raw = model.trim();
    if raw.to_ascii_lowercase().ends_with("-900k") {
        raw[..raw.len() - 5].to_string()
    } else {
        raw.to_string()
    }
}

fn openai_rejects_reasoning(model: &str) -> bool {
    let n = model.trim().to_ascii_lowercase();
    let n = n.rsplit('/').next().unwrap_or("");
    let n = n.strip_prefix("ft:").unwrap_or(n);
    n.starts_with("gpt-3.5")
        || n.starts_with("chatgpt-")
        || (n.starts_with("gpt-4") && !n[5..].starts_with(|c: char| c.is_ascii_digit())
            || n == "gpt-4")
}

fn grok_effort_capable(model: &str) -> bool {
    let n = model.trim().to_ascii_lowercase();
    let n = n.rsplit('/').next().unwrap_or("");
    [
        "grok-3-mini",
        "grok-4.20-multi-agent",
        "grok-4.3",
        "grok-4.5",
        "grok-4.6",
    ]
    .iter()
    .any(|p| n.starts_with(p))
}

fn is_grok46(model: &str) -> bool {
    let n = model.trim().to_ascii_lowercase().replace('_', "-");
    let n = n.rsplit('/').next().unwrap_or("");
    n == "grok-4.6" || n.starts_with("grok-4.6-")
}

fn uses_developer_instructions(model: &str) -> bool {
    let re =
        regex::Regex::new(r"(?:^|[/:.])gpt-(?:6\.(?:[2-9]|[1-9]\d+)|[7-9]|[1-9]\d+)(?:[-.]|$)")
            .unwrap();
    re.is_match(&model.trim().to_ascii_lowercase())
}

fn official_openai_strict_route(model: &str, base_url: &str) -> bool {
    if e::is_gpt62_model(model) {
        let host = url::hostname(base_url);
        return host == "api.openai.com"
            || host == "us.api.openai.com"
            || host == "eu.api.openai.com";
    }
    e::is_astra_model(model) && url::hostname(base_url) == "api.openai.com"
}

/// `_resolve_reasoning` → `(effort, enabled)`.
fn resolve_reasoning(
    model: &str,
    req: &ChatRequest,
    rc: Option<&Value>,
    codex: bool,
    xai: bool,
) -> (Option<String>, bool) {
    let mut effort = "medium".to_string();
    let mut enabled = true;
    if let Some(r) = rc.filter(|r| r.as_object().is_some_and(|o| !o.is_empty())) {
        if e::is_disabled(Some(r)) {
            enabled = false;
        } else if let Some(v) = r.get("effort").filter(|v| !py_str(v).is_empty()) {
            effort = py_str(v);
        }
    }
    let declared: Vec<&str> = req.declared_efforts.iter().map(String::as_str).collect();
    let supported: Vec<&str> = if xai {
        (if is_grok46(model) {
            e::XAI_GROK46_EFFORTS
        } else {
            e::XAI_LEGACY_EFFORTS
        })
        .to_vec()
    } else if !declared.is_empty() && !codex && url::hostname(&req.base_url) != "api.openai.com" {
        let mut d = declared.clone();
        if !d.contains(&"none") {
            d.insert(0, "none");
        }
        d
    } else {
        if !codex
            && url::hostname(&req.base_url) == "api.openai.com"
            && openai_rejects_reasoning(model)
        {
            return (None, false);
        }
        if e::is_astra_model(model)
            && !(codex || official_openai_strict_route(model, &req.base_url))
        {
            e::CODEX_LEGACY_EFFORTS.to_vec()
        } else {
            e::codex_supported_efforts(model).to_vec()
        }
    };
    if !enabled {
        let has_none = supported
            .iter()
            .any(|l| l.trim().eq_ignore_ascii_case("none"));
        if !has_none {
            tracing::warn!(
                "reasoning_effort: none cannot be sent for {model} — its route accepts only {}",
                supported.join(", ")
            );
        }
        return (has_none.then(|| "none".into()), false);
    }
    (Some(e::clamp_effort(&effort, &supported, &[])), true)
}

fn retention(model: &str, base_url: &str) -> Option<&'static str> {
    let host = url::hostname(base_url);
    if host == "api.meta.ai" {
        return Some("24h");
    }
    let parts: Vec<&str> = host.split('.').collect();
    let mantle = parts.len() == 4
        && parts[0] == "bedrock-mantle"
        && !parts[1].is_empty()
        && parts[2] == "api"
        && parts[3] == "aws";
    if !mantle {
        return None;
    }
    let n = model.trim().to_ascii_lowercase().replace('_', "-");
    let re = regex::Regex::new(r"(?:^|[./:])(?:gpt-5\.5-pro|gpt-5\.5|gpt-5\.4|gpt-5\.2|gpt-5\.1-codex-max|gpt-5\.1-codex-mini|gpt-5\.1-chat-latest|gpt-5\.1-codex|gpt-5\.1|gpt-5-codex|gpt-5|gpt-4\.1)(?:-\d{4}-\d{2}-\d{2})?$").unwrap();
    re.is_match(&n).then_some("24h")
}

/// Reasoning-item issuer for replay provenance (`xai_responses` | `codex_backend` | `other:<route>`).
pub fn issuer_kind(req: &ChatRequest) -> String {
    let (codex, xai) = route_flags(&req.provider, &req.base_url);
    if xai {
        "xai_responses".into()
    } else if codex {
        "codex_backend".into()
    } else if req.base_url.trim().is_empty() {
        "other".into()
    } else {
        format!("other:{}", url::normalize_route(req.base_url.trim()))
    }
}

/// Responses `api_kwargs`.
pub fn build(
    req: &ChatRequest,
    messages: Vec<Value>,
    tools: &[Value],
    reasoning: Option<&Value>,
) -> Value {
    let (codex, xai) = route_flags(&req.provider, &req.base_url);
    let mut payload: &[Value] = &messages;
    let mut instructions = String::new();
    if let Some(first) = messages.first()
        && first.get("role").and_then(Value::as_str) == Some("system")
    {
        instructions = first
            .get("content")
            .map(py_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        payload = &messages[1..];
    }
    if instructions.is_empty() {
        instructions = DEFAULT_AGENT_IDENTITY.to_string();
    }
    let (effort, enabled) = resolve_reasoning(&req.model, req, reasoning, codex, xai);
    let mut rtools = convert_tools(tools);
    let host = url::hostname(&req.base_url);
    if !rtools.is_empty() && (req.provider.starts_with("opencode") || host == "opencode.ai") {
        alias_reserved(&mut rtools, &["web_search", "search_files"]);
    }
    if !rtools.is_empty() && host == "api.perplexity.ai" {
        alias_reserved(
            &mut rtools,
            &[
                "web_search",
                "search_files",
                "fetch_url",
                "people_search",
                "finance_search",
            ],
        );
    }
    if xai
        && rtools
            .iter()
            .any(|t| t.get("name").and_then(Value::as_str) == Some("web_search"))
    {
        alias_reserved(&mut rtools, &["web_search"]);
    }
    if !rtools.is_empty()
        && (xai || codex || ["api.openai.com", "chatgpt.com"].contains(&host.as_str()))
    {
        alias_reserved(&mut rtools, &["tool_search"]);
    }
    let overrides = &req.request_overrides;
    let wire_model = strip_ctx_variant(
        overrides
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&req.model),
    );
    let issuer = issuer_kind(req);
    let mut kw = Map::new();
    kw.insert("model".into(), wire_model.clone().into());
    kw.insert("instructions".into(), instructions.clone().into());
    kw.insert(
        "input".into(),
        Value::Array(convert_messages(payload, &issuer, &wire_model, false, true)),
    );
    kw.insert("store".into(), Value::Bool(false));
    if !rtools.is_empty() {
        kw.insert("tools".into(), Value::Array(rtools.clone()));
        kw.insert("tool_choice".into(), "auto".into());
        kw.insert("parallel_tool_calls".into(), Value::Bool(true));
    }
    let scope = cache_scope(req.cache_scope_id.as_deref().or(req.session_id.as_deref()));
    let cache_key =
        content_cache_key(&instructions, &rtools, &scope).unwrap_or_else(|| scope.clone());
    if !xai && !cache_key.is_empty() {
        kw.insert("prompt_cache_key".into(), cache_key.clone().into());
    }
    if let Some(r) = retention(&req.model, &req.base_url) {
        kw.entry("prompt_cache_retention").or_insert(r.into());
    }
    let all_turns =
        enabled && !codex && host == "api.openai.com" && openai_family(&wire_model).is_some();
    let include = json!(["reasoning.encrypted_content"]);
    if enabled && xai {
        kw.insert("include".into(), include);
        if grok_effort_capable(&req.model) {
            kw.insert("reasoning".into(), json!({"effort": effort}));
        }
    } else if enabled {
        let mut r = json!({"effort": effort, "summary": "auto"});
        if all_turns {
            r["context"] = "all_turns".into();
        }
        kw.insert("reasoning".into(), r);
        kw.insert("include".into(), include);
    } else if !xai {
        kw.insert("include".into(), json!([]));
        if effort.as_deref() == Some("none") {
            kw.insert("reasoning".into(), json!({"effort": "none"}));
        }
    }
    if let Some(v) = req.text_verbosity.as_deref().filter(|v| !v.is_empty())
        && !xai
    {
        kw.insert("text".into(), json!({"verbosity": v}));
    }
    if !overrides.is_empty() {
        for (k, v) in overrides {
            kw.insert(k.clone(), v.clone());
        }
        kw.insert("model".into(), wire_model.clone().into());
    }
    if uses_developer_instructions(&wire_model) && !xai {
        let keep = overrides.contains_key("instructions");
        let prompt = if keep {
            kw.get("instructions").cloned()
        } else {
            kw.remove("instructions")
        };
        let text = Some(instructions.clone())
            .or_else(|| prompt.as_ref().map(py_str))
            .unwrap_or_default();
        if !text.trim().is_empty()
            && let Some(Value::Array(input)) = kw.get_mut("input")
            && !input
                .iter()
                .any(|i| i.get("role").and_then(Value::as_str) == Some("developer"))
        {
            let at = input
                .iter()
                .take_while(|i| i.get("type").and_then(Value::as_str) == Some("compaction"))
                .count();
            input.insert(at, json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}]}));
        }
    }
    if kw.remove("prompt_cache_options").is_some() {
        tracing::warn!(
            "Dropped prompt_cache_options: not a Responses.create() kwarg (use request_overrides={{'extra_body': ...}} for wire-only fields)."
        );
    }
    if official_openai_strict_route(&req.model, &req.base_url) {
        if let Some(Value::Object(r)) = kw.get_mut("reasoning") {
            let requested = r
                .get("effort")
                .map(py_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            r.insert(
                "effort".into(),
                (if requested.is_empty() {
                    "low".into()
                } else {
                    e::clamp_effort(&requested, e::CODEX_ASTRA_EFFORTS, &[])
                })
                .into(),
            );
        }
        for k in [
            "temperature",
            "top_p",
            "top_logprobs",
            "logprobs",
            "prompt_cache_retention",
        ] {
            kw.remove(k);
        }
        if let Some(Value::Array(inc)) = kw.get_mut("include") {
            inc.retain(|i| !py_str(i).to_ascii_lowercase().contains("logprob"));
        }
    }
    bound_cache_key_field(&mut kw);
    if xai
        && !(is_grok46(&req.model)
            && kw.get("service_tier").and_then(Value::as_str) == Some("priority"))
    {
        kw.remove("service_tier");
    }
    match kw
        .get("timeout")
        .and_then(Value::as_f64)
        .or(req.timeout)
        .filter(|t| *t > 0.0 && t.is_finite())
    {
        Some(t) => {
            kw.insert("timeout".into(), json!(t));
        }
        None => {
            kw.remove("timeout");
        }
    }
    if codex {
        let mut xh = kw
            .remove("extra_headers")
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if let Some(sid) = req.session_id.as_deref().filter(|s| !s.is_empty()) {
            xh.insert("session_id".into(), sid.into());
        }
        let xid = kw
            .get("prompt_cache_key")
            .map(py_str)
            .or_else(|| super::bounded_cache_key(&scope));
        if let Some(x) = xid.filter(|x| !x.is_empty()) {
            xh.insert("x-client-request-id".into(), x.into());
        }
        if !xh.is_empty() {
            kw.insert("extra_headers".into(), Value::Object(xh));
        }
    } else if let Some(m) = req.max_tokens {
        kw.insert("max_output_tokens".into(), json!(m));
    }
    if xai && req.session_id.as_deref().is_some_and(|s| !s.is_empty()) {
        let xh = kw.entry("extra_headers").or_insert_with(|| json!({}));
        xh["x-grok-conv-id"] = scope.clone().into();
        let top_key = kw
            .get("prompt_cache_key")
            .cloned()
            .unwrap_or_else(|| cache_key.clone().into());
        let eb = kw.entry("extra_body").or_insert_with(|| json!({}));
        if let Some(o) = eb.as_object_mut() {
            o.entry("prompt_cache_key").or_insert(top_key);
        }
    }
    if !req.extra_body.is_empty() {
        let eb = kw.entry("extra_body").or_insert_with(|| json!({}));
        if let Some(o) = eb.as_object_mut() {
            for (k, v) in &req.extra_body {
                o.entry(k.clone()).or_insert(v.clone());
            }
        }
    }
    if let Some(Value::Object(eb)) = kw.get_mut("extra_body") {
        bound_cache_key_field(eb);
    }
    Value::Object(kw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_ids_and_names() {
        assert_eq!(
            split_tool_id(Some(&json!("call_1|fc_2"))),
            (Some("call_1".into()), Some("fc_2".into()))
        );
        assert_eq!(
            split_tool_id(Some(&json!("fc_9"))),
            (None, Some("fc_9".into()))
        );
        assert_eq!(coerce_tool_name("a b!!c", "fn"), "a_b_c");
        assert_eq!(coerce_tool_name("!!!", "fn"), "fn");
    }

    #[test]
    fn duplicate_call_ids_get_wire_suffixes() {
        let msgs = vec![
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "t:0", "function": {"name": "f", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "t:0", "content": "a"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "t:0", "function": {"name": "f", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "t:0", "content": "b"}),
        ];
        let items = convert_messages(&msgs, "other", "m", false, true);
        let ids: Vec<&str> = items.iter().filter_map(|i| i["call_id"].as_str()).collect();
        assert_eq!(ids, ["t:0", "t:0", "t:0_dup1", "t:0_dup1"]);
    }

    #[test]
    fn reasoning_only_turn_gets_nonempty_follower() {
        let msgs = vec![
            json!({"role": "assistant", "content": "", "codex_reasoning_items": [{"type": "reasoning", "encrypted_content": "x", "id": "rs_1"}]}),
        ];
        let items = convert_messages(&msgs, "other", "m", false, true);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "reasoning");
        assert!(items[0].get("id").is_none());
        assert_eq!(items[1]["content"], " ");
    }
}
