//! Per-attempt request assembly (`agent/turn_api_request.build_request_payload`): reasoning-echo
//! reconciliation, prompt-cache decoration, transport kwargs, session-affinity headers.
//!
//! [`build`] returns upstream's `api_kwargs` shape (SDK kwargs: body keys plus `timeout`,
//! `extra_body`, `extra_headers`) so it compares 1:1 with `provider_wire_snapshot.json`;
//! [`http`] turns it into the actual HTTP request.

pub mod anthropic;
pub mod cache;
pub mod chat;
pub mod responses;

use crate::transport::{ChatRequest, Transport};
use crate::{effort, profiles, url};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Reasoning carrier bits an assistant wire copy may carry.
pub const RC: u8 = 1;
pub const R: u8 = 2;
pub const RD: u8 = 4;
const ALL: u8 = RC | R | RD;

/// `(family, providers exact, providers lowered, model substrings, hosts)` must-echo table.
type EchoRule = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
);
const ECHO_RULES: &[EchoRule] = &[
    (
        "kimi",
        &["kimi-coding", "kimi-coding-cn"],
        &[],
        &[],
        &["api.kimi.com", "moonshot.ai", "moonshot.cn"],
    ),
    (
        "deepseek",
        &[],
        &["deepseek"],
        &["deepseek"],
        &["api.deepseek.com"],
    ),
    (
        "mimo",
        &[],
        &["xiaomi"],
        &["mimo"],
        &["api.xiaomimimo.com", "xiaomimimo.com"],
    ),
    ("missingno", &[], &[], &["stealth/missingno"], &[]),
];

/// `(carriers, providers, hosts)`; first match wins (`_REASONING_CARRIER_ROUTES`).
const CARRIER_ROUTES: &[(u8, &[&str], &[&str])] = &[
    (
        0,
        &["mistral", "groq", "cerebras", "sambanova"],
        &[
            "mistral.ai",
            "groq.com",
            "cerebras.ai",
            "sambanova.ai",
            "hunyuan.cloud.tencent.com",
        ],
    ),
    (RC, &["fireworks"], &["fireworks.ai"]),
    (
        ALL,
        &["openrouter", "kilocode", "ai-gateway", "nous"],
        &[
            "openrouter.ai",
            "kilo.ai",
            "ai-gateway.vercel.sh",
            "nousresearch.com",
        ],
    ),
    (
        RC | RD,
        &["novita", "tencent-tokenhub", "minimax", "minimax-cn"],
        &[
            "novita.ai",
            "tokenhub.tencentmaas.com",
            "tokenhub-intl.tencentcloudmaas.com",
            "minimax.io",
            "minimaxi.com",
        ],
    ),
    (
        RC | R,
        &["ollama-cloud", "lmstudio", "upstage"],
        &["ollama.com", "upstage.ai"],
    ),
];

/// `matches_reasoning_echo_family`.
pub fn echo_family_matches(family: &str, provider: &str, model: &str, base_url: &str) -> bool {
    let Some((_, raw, lowered, subs, hosts)) = ECHO_RULES.iter().find(|r| r.0 == family) else {
        return false;
    };
    let m = model.to_ascii_lowercase();
    raw.contains(&provider)
        || lowered.contains(&provider.to_ascii_lowercase().as_str())
        || subs.iter().any(|s| m.contains(s))
        || hosts.iter().any(|h| url::host_matches(base_url, h))
}

/// `needs_reasoning_echo`: the must-echo tier (DeepSeek, Kimi, MiMo).
pub fn needs_reasoning_echo(provider: &str, model: &str, base_url: &str) -> bool {
    ECHO_RULES
        .iter()
        .any(|r| echo_family_matches(r.0, provider, model, base_url))
}

/// `route_reasoning_carriers`.
pub fn route_carriers(provider: &str, base_url: &str) -> u8 {
    let p = provider.trim().to_ascii_lowercase();
    CARRIER_ROUTES
        .iter()
        .find(|(_, ps, hs)| {
            ps.contains(&p.as_str()) || hs.iter().any(|h| url::host_matches(base_url, h))
        })
        .map(|(c, ..)| *c)
        .unwrap_or_else(|| {
            if !base_url.is_empty() && url::is_local_endpoint(base_url) {
                RC | R
            } else {
                RC
            }
        })
}

/// `reasoning_replay_route` → `(pad, carriers)`; carriers `None` outside chat_completions.
pub fn replay_route(
    api_mode: &str,
    provider: &str,
    model: &str,
    base_url: &str,
    echo_opt_in: bool,
) -> (bool, Option<u8>) {
    let pad = echo_opt_in || needs_reasoning_echo(provider, model, base_url);
    if api_mode != "chat_completions" {
        return (pad, None);
    }
    let carriers = route_carriers(provider, base_url);
    (pad && carriers & RC != 0, Some(carriers))
}

fn nonblank_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

/// `apply_reasoning_content_policy` on an assistant message (source == target).
pub fn apply_reasoning_policy(msg: &mut Value, pad: bool, carriers: Option<u8>) {
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    let text =
        nonblank_str(msg.get("reasoning_content")).or_else(|| nonblank_str(msg.get("reasoning")));
    let effective = carriers.unwrap_or(if pad { RC } else { 0 });
    let Some(o) = msg.as_object_mut() else { return };
    if carriers.is_none() && pad {
        let existing = o
            .get("reasoning_content")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let reasoning = o
            .get("reasoning")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let has_calls = o
            .get("tool_calls")
            .is_some_and(|t| !t.is_null() && t.as_array().is_none_or(|a| !a.is_empty()));
        let v = match (existing, reasoning) {
            (Some(e), _) => {
                if e.is_empty() {
                    " ".to_string()
                } else {
                    e
                }
            }
            (None, Some(r)) if !has_calls => r,
            _ => " ".to_string(),
        };
        o.insert("reasoning_content".into(), Value::String(v));
    } else if effective & RC != 0 && (text.is_some() || pad) {
        o.insert(
            "reasoning_content".into(),
            Value::String(text.clone().unwrap_or_else(|| " ".into())),
        );
    } else {
        o.remove("reasoning_content");
    }
    match (&text, effective & R != 0) {
        (Some(t), true) => {
            o.insert("reasoning".into(), Value::String(t.clone()));
        }
        _ => {
            o.remove("reasoning");
        }
    }
    if let Some(c) = carriers
        && c & RD == 0
    {
        let private: Vec<Value> = o
            .remove("reasoning_details")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|d| {
                d.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.ends_with(".native_assistant"))
            })
            .collect();
        if !private.is_empty() {
            o.insert("reasoning_details".into(), Value::Array(private));
        }
    }
}

/// `reapply_reasoning_echo`.
pub fn reapply_reasoning_echo(messages: &mut [Value], pad: bool, carriers: Option<u8>) {
    for m in messages.iter_mut() {
        if m.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if carriers.is_none()
            && pad
            && m.get("reasoning_content")
                .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()))
        {
            continue;
        }
        apply_reasoning_policy(m, pad, carriers);
    }
}

/// Python `json.dumps(v, sort_keys=True, ensure_ascii=False, separators=(",", ":"))`.
pub fn canonical_json(v: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(o) => {
                let mut keys: Vec<&String> = o.keys().collect();
                keys.sort();
                Value::Object(
                    keys.into_iter()
                        .map(|k| (k.clone(), sorted(&o[k])))
                        .collect(),
                )
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string(&sorted(v)).unwrap_or_default()
}

/// Python `json.dumps(v)` with default settings (`", "`/`": "` separators, `ensure_ascii`, insertion order).
pub fn py_json(v: &Value) -> String {
    fn esc(s: &str, out: &mut String) {
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 || (c as u32) > 0x7f => {
                    let mut buf = [0u16; 2];
                    for u in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{u:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
    fn go(v: &Value, out: &mut String) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => match n.as_f64().filter(|_| n.is_f64()) {
                Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e16 => {
                    out.push_str(&format!("{f:.1}"))
                }
                _ => out.push_str(&n.to_string()),
            },
            Value::String(s) => esc(s, out),
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    go(x, out);
                }
                out.push(']');
            }
            Value::Object(o) => {
                out.push('{');
                for (i, (k, x)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    esc(k, out);
                    out.push_str(": ");
                    go(x, out);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    go(v, &mut out);
    out
}

pub(super) fn sha256_hex(s: &str) -> String {
    let d = Sha256::digest(s.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// `_cache_scope_from_session_id`: cron fires share one scope per job.
pub fn cache_scope(session_id: Option<&str>) -> String {
    let sid = session_id.unwrap_or("");
    if let Some(rest) = sid.strip_prefix("cron_")
        && rest.len() > 16
    {
        let (head, tail) = sid.split_at(sid.len() - 16);
        let b = tail.as_bytes();
        let ok = b[0] == b'_'
            && b[1..9].iter().all(u8::is_ascii_digit)
            && b[9] == b'_'
            && b[10..].iter().all(u8::is_ascii_digit)
            && head.len() > "cron_".len();
        if ok {
            return head.to_string();
        }
    }
    sid.to_string()
}

/// `_bounded_prompt_cache_key`: ≤ 64 chars, else `pck_<sha256[:24]>`.
pub fn bounded_cache_key(value: &str) -> Option<String> {
    let key = value.trim();
    if key.is_empty() {
        return None;
    }
    Some(if key.chars().count() <= 64 {
        key.to_string()
    } else {
        format!("pck_{}", &sha256_hex(key)[..24])
    })
}

/// Bound (or drop when empty) an in-place `prompt_cache_key`.
pub fn bound_cache_key_field(container: &mut Map<String, Value>) {
    if let Some(v) = container.get("prompt_cache_key") {
        let s = match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        match bounded_cache_key(&s) {
            Some(b) => {
                container.insert("prompt_cache_key".into(), Value::String(b));
            }
            None => {
                container.remove("prompt_cache_key");
            }
        }
    }
}

/// `_content_cache_key`: `pck_` + sha256(scope \0 instructions \0 name-sorted tools)[:24].
pub fn content_cache_key(instructions: &str, tools: &[Value], scope: &str) -> Option<String> {
    if instructions.is_empty() && tools.is_empty() {
        return None;
    }
    let tools_part = if tools.is_empty() {
        String::new()
    } else {
        let mut sorted: Vec<&Value> = tools.iter().filter(|t| t.is_object()).collect();
        let key = |t: &Value| -> String {
            t.get("name")
                .filter(|n| !n.is_null() && n.as_str() != Some(""))
                .or_else(|| t.get("type"))
                .map(effort::py_str)
                .unwrap_or_default()
        };
        sorted.sort_by_key(|t| key(t));
        canonical_json(&Value::Array(sorted.into_iter().cloned().collect()))
    };
    Some(format!(
        "pck_{}",
        &sha256_hex(&format!("{scope}\0{instructions}\0{tools_part}"))[..24]
    ))
}

/// Reasoning config that goes on the wire (`_reasoning_config_for_wire` + `unset_reasoning_default`).
pub fn wire_reasoning(req: &ChatRequest, transport: Transport) -> Option<Value> {
    let cfg = req.reasoning.clone().or_else(|| {
        req.reasoning_effort
            .as_deref()
            .and_then(|e| effort::parse_reasoning_effort(&Value::String(e.into())))
    });
    if cfg.is_some() || transport != Transport::ChatCompletions {
        return cfg;
    }
    match profiles::get(&req.provider).map(|p| p.name) {
        Some("custom") => Some(json!({"enabled": true, "effort": "medium"})),
        Some("tencent-tokenhub") => Some(json!({"enabled": true, "effort": "high"})),
        _ => None,
    }
}

/// Request messages as wire JSON (stored `null` content is restored for assistant turns).
pub fn messages_json(req: &ChatRequest) -> Vec<Value> {
    req.messages
        .iter()
        .map(|m| {
            let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
            if m.role == "assistant" && m.content.is_none() {
                v["content"] = Value::Null;
            }
            v
        })
        .collect()
}

/// `build_api_request(...).api_kwargs` for one attempt.
pub fn build(transport: Transport, req: &ChatRequest) -> Value {
    let mut messages = messages_json(req);
    let mut tools = req.tools.clone();
    let (pad, carriers) = replay_route(
        transport.api_mode(),
        &req.provider,
        &req.model,
        &req.base_url,
        req.reasoning_echo,
    );
    reapply_reasoning_echo(&mut messages, pad, carriers);
    if let Some(ttl) = req.cache_ttl.as_deref() {
        let (on, native) = cache::policy(
            &req.provider,
            &req.base_url,
            transport.api_mode(),
            &req.model,
            req.prompt_caching,
        );
        if on {
            let ttl = cache::effective_ttl(
                ttl,
                &req.model,
                &req.provider,
                &req.base_url,
                req.cache_ttl_auto,
                req.cache_ttl_ceilings.as_ref(),
            );
            cache::apply(
                &mut messages,
                &mut tools,
                cache::Plan {
                    ttl: &ttl,
                    native,
                    static_prefix: req.static_system_prefix.as_deref(),
                    session_prompt: req.session_system_prompt.as_deref(),
                    direct_native_tool_cache: cache::direct_native_tool_cache(
                        transport.api_mode(),
                        &req.base_url,
                    ),
                    tool_part_markers: cache::tool_part_markers(&req.provider, &req.base_url),
                },
            );
        }
    }
    let reasoning = wire_reasoning(req, transport);
    let mut kwargs = match transport {
        Transport::ChatCompletions => chat::build(req, messages, &tools, reasoning.as_ref()),
        Transport::AnthropicMessages => anthropic::build(req, messages, &tools, reasoning.as_ref()),
        Transport::Responses => responses::build(req, messages, &tools, reasoning.as_ref()),
    };
    merge_affinity_headers(&mut kwargs, req);
    kwargs
}

/// OpenCode family provider or opencode.ai host (`is_opencode_target`).
pub fn is_opencode_target(provider: &str, base_url: &str) -> bool {
    let p = provider.trim().to_ascii_lowercase();
    p.starts_with("opencode") || url::host_matches(base_url, "opencode.ai")
}

/// `merge_session_affinity_headers` (OpenCode `x-opencode-session`, custom affinity header).
fn merge_affinity_headers(kwargs: &mut Value, req: &ChatRequest) {
    let scope = cache_scope(req.session_id.as_deref());
    let mut headers: Vec<(String, String)> = Vec::new();
    if is_opencode_target(&req.provider, &req.base_url) {
        let key = if scope.is_empty() {
            format!(
                "oneshot-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..16]
            )
        } else {
            scope.clone()
        };
        headers.push(("x-opencode-session".into(), key));
    }
    if let Some(h) = req
        .session_affinity_header
        .as_deref()
        .filter(|h| !h.is_empty())
        && !scope.is_empty()
    {
        headers.push((h.to_string(), scope));
    }
    if headers.is_empty() {
        return;
    }
    let xh = kwargs
        .as_object_mut()
        .map(|o| o.entry("extra_headers").or_insert_with(|| json!({})));
    if let Some(Value::Object(m)) = xh {
        for (k, v) in headers {
            m.entry(k).or_insert(Value::String(v));
        }
    }
}

/// A concrete HTTP request derived from `api_kwargs`.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
    /// Overall request timeout in seconds.
    pub timeout: Option<f64>,
}

/// Merge `headers` over `base` case-insensitively (later wins).
pub fn merge_headers_ci(
    base: &mut Vec<(String, String)>,
    headers: impl IntoIterator<Item = (String, String)>,
) {
    for (k, v) in headers {
        base.retain(|(bk, _)| !bk.eq_ignore_ascii_case(&k));
        base.push((k, v));
    }
}

/// Client-level default headers for an OpenAI-wire route (`_HOST_DEFAULT_HEADERS`, profile headers,
/// OpenRouter Claude tool-streaming beta).
pub fn client_headers(req: &ChatRequest, openrouter_cfg: Option<&Value>) -> Vec<(String, String)> {
    let host_is = |d: &str| url::host_matches(&req.base_url, d);
    let mut h: Vec<(String, String)> = if host_is("openrouter.ai") {
        openrouter_headers(openrouter_cfg)
    } else if host_is("integrate.api.nvidia.com") {
        vec![("X-BILLING-INVOKE-ORIGIN".into(), "HermesAgent".into())]
    } else if host_is("api.routermint.com") {
        vec![("User-Agent".into(), profiles::user_agent("HermesAgent"))]
    } else if host_is("api.kimi.com") {
        vec![("User-Agent".into(), "claude-code/0.1.0".into())]
    } else if host_is("x.ai") {
        vec![("User-Agent".into(), profiles::user_agent("Hermes-Agent"))]
    } else {
        profiles::get(&req.provider)
            .map(|p| {
                profiles::default_headers(p.headers)
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect()
            })
            .unwrap_or_default()
    };
    if host_is("openrouter.ai") && req.model.to_ascii_lowercase().contains("claude") {
        h.push((
            "x-anthropic-beta".into(),
            anthropic::TOOL_STREAMING_BETA.into(),
        ));
    }
    h
}

/// `build_or_headers`: attribution plus response-cache headers (`HERMES_OPENROUTER_CACHE*` env wins).
pub fn openrouter_headers(or_cfg: Option<&Value>) -> Vec<(String, String)> {
    let mut h: Vec<(String, String)> = vec![
        (
            "HTTP-Referer".into(),
            "https://hermes-agent.nousresearch.com".into(),
        ),
        ("X-Title".into(), "Hermes Agent".into()),
        (
            "X-OpenRouter-Categories".into(),
            "productivity,cli-agent".into(),
        ),
    ];
    let env_cache = std::env::var("HERMES_OPENROUTER_CACHE")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let enabled = if env_cache.is_empty() {
        or_cfg
            .and_then(|c| c.get("response_cache"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    } else {
        ["1", "true", "yes", "on"].contains(&env_cache.as_str())
    };
    if !enabled {
        return h;
    }
    h.push(("X-OpenRouter-Cache".into(), "true".into()));
    let env_ttl = std::env::var("HERMES_OPENROUTER_CACHE_TTL")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !env_ttl.is_empty() {
        if let Ok(n) = env_ttl.parse::<u32>()
            && (1..=86400).contains(&n)
            && env_ttl.bytes().all(|b| b.is_ascii_digit())
        {
            h.push(("X-OpenRouter-Cache-TTL".into(), n.to_string()));
        }
    } else {
        let ttl = or_cfg
            .and_then(|c| c.get("response_cache_ttl"))
            .map_or(Some(300.0), Value::as_f64);
        if let Some(t) = ttl.filter(|t| (1.0..=86400.0).contains(t)) {
            h.push(("X-OpenRouter-Cache-TTL".into(), (t as i64).to_string()));
        }
    }
    h
}

/// Split `api_kwargs` into the HTTP request for `transport` (SDK behaviour: `extra_body` merged into
/// the body, `extra_headers` into the headers, `timeout` to the client).
pub fn http(
    transport: Transport,
    req: &ChatRequest,
    kwargs: Value,
    openrouter_cfg: Option<&Value>,
) -> HttpRequest {
    let Value::Object(mut body) = kwargs else {
        return HttpRequest {
            url: String::new(),
            headers: vec![],
            body: Value::Null,
            timeout: None,
        };
    };
    let timeout = body
        .remove("timeout")
        .and_then(|t| t.as_f64())
        .or(req.timeout);
    let extra_headers = body.remove("extra_headers");
    if let Some(Value::Object(eb)) = body.remove("extra_body") {
        for (k, v) in eb {
            body.insert(k, v);
        }
    }
    body.insert("stream".into(), Value::Bool(true));
    let mut headers: Vec<(String, String)> =
        vec![("Content-Type".into(), "application/json".into())];
    let url = match transport {
        Transport::ChatCompletions => {
            if !body.contains_key("stream_options")
                && !url::host_matches(&req.base_url, "generativelanguage.googleapis.com")
            {
                body.insert("stream_options".into(), json!({"include_usage": true}));
            }
            merge_headers_ci(&mut headers, client_headers(req, openrouter_cfg));
            if !req.api_key.is_empty() {
                headers.push(("Authorization".into(), format!("Bearer {}", req.api_key)));
            }
            format!("{}/chat/completions", req.base_url.trim_end_matches('/'))
        }
        Transport::Responses => {
            merge_headers_ci(&mut headers, client_headers(req, openrouter_cfg));
            if !req.api_key.is_empty() {
                headers.push(("Authorization".into(), format!("Bearer {}", req.api_key)));
            }
            format!("{}/responses", req.base_url.trim_end_matches('/'))
        }
        Transport::AnthropicMessages => {
            let (url, h) = anthropic::client(req);
            merge_headers_ci(&mut headers, h);
            url
        }
    };
    merge_headers_ci(&mut headers, req.headers.iter().cloned());
    if let Some(Value::Object(xh)) = extra_headers {
        merge_headers_ci(
            &mut headers,
            xh.into_iter().map(|(k, v)| (k, effort::py_str(&v))),
        );
    }
    HttpRequest {
        url,
        headers,
        body: Value::Object(body),
        timeout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_scope_strips_fire_timestamp() {
        assert_eq!(cache_scope(Some("cron_job1_20260101_120000")), "cron_job1");
        assert_eq!(cache_scope(Some("plain")), "plain");
        assert_eq!(cache_scope(None), "");
    }

    #[test]
    fn bounded_keys() {
        assert_eq!(bounded_cache_key("  k "), Some("k".into()));
        let long = "x".repeat(100);
        let b = bounded_cache_key(&long).unwrap();
        assert!(b.starts_with("pck_") && b.len() == 28);
        assert_eq!(bounded_cache_key(""), None);
    }

    #[test]
    fn echo_pad_and_strict_routes() {
        let mut m = vec![
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c"}], "reasoning": "r"}),
        ];
        reapply_reasoning_echo(&mut m, true, Some(RC));
        assert_eq!(m[0]["reasoning_content"], "r");
        assert!(m[0].get("reasoning").is_none());
        let mut m = vec![json!({"role": "assistant", "content": "x", "reasoning_content": " "})];
        let (pad, carriers) =
            replay_route("chat_completions", "mistral", "mistral-large", "", false);
        reapply_reasoning_echo(&mut m, pad, carriers);
        assert!(
            m[0].get("reasoning_content").is_none(),
            "strict route never gets a carrier"
        );
    }

    #[test]
    fn local_endpoints_read_both_text_carriers() {
        assert_eq!(route_carriers("custom", "http://127.0.0.1:8080/v1"), RC | R);
        assert_eq!(route_carriers("custom", "https://llm.example.com/v1"), RC);
        assert_eq!(route_carriers("", "https://openrouter.ai/api/v1"), ALL);
    }
}
