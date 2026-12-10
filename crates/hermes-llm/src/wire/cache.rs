//! Anthropic-style prompt caching: route policy, TTL resolution and the 4-breakpoint plan
//! (`agent/prompt_caching.py`, `agent_runtime_helpers.anthropic_prompt_cache_policy`).
//!
//! ponytail: no skill-scaffold registry (`prompt_cache_boundary.find_stable_prefix` always None) and no
//! learned/catalog marker preference (`prompt_cache_routes`); upgrade when skills register scaffolds.

use crate::{profiles, url};
use serde_json::{Map, Value, json};

/// Session sources that resolve `cache_ttl: auto` to `5m` (machine-paced).
pub const MACHINE_PACED_SOURCES: &[&str] = &[
    "subagent",
    "cron",
    "oneshot",
    "webhook",
    "kanban",
    "api",
    "api_server",
    "tool",
    "batch",
    "curator",
    "a2a",
    "msgraph_webhook",
    "gateway_hygiene",
];
/// Providers whose Qwen routes accept envelope markers and keep only 5m.
pub const ALIBABA_FAMILY_PROVIDERS: &[&str] =
    &["opencode", "opencode-go", "opencode-zen", "alibaba"];

/// `auto_cache_ttl_for_source`.
pub fn auto_ttl_for_source(source: &str) -> &'static str {
    if MACHINE_PACED_SOURCES.contains(&source.trim().to_ascii_lowercase().as_str()) {
        "5m"
    } else {
        "1h"
    }
}

/// `cache_ttl_means_disabled`.
pub fn ttl_means_disabled(ttl: &Value) -> bool {
    match ttl {
        Value::String(s) if s == "5m" || s == "1h" => false,
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => {
            ["off", "false", "disabled", "no", "none"].contains(&s.to_ascii_lowercase().as_str())
        }
        _ => false,
    }
}

fn is_qwen(model: &str) -> bool {
    model.to_ascii_lowercase().contains("qwen")
}

fn flat_model(model: &str) -> String {
    model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Provider names a route answers to: the configured name, then the provider owning the host.
fn route_names(provider: &str, base_url: &str) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Vec::new();
    let host = url::hostname(base_url);
    let by_name = profiles::get(provider);
    let by_host = (!host.is_empty())
        .then(|| {
            profiles::PROVIDERS
                .iter()
                .find(|p| p.profile && !p.base_url.is_empty() && url::hostname(p.base_url) == host)
        })
        .flatten();
    for p in [by_name, by_host].into_iter().flatten() {
        if !names.contains(&p.name) {
            names.push(p.name);
        }
    }
    names
}

/// `route_ttl_ceiling`: config `prompt_caching.route_ttl_ceilings` wins, then the profile's
/// `prompt_cache_max_ttl`.
pub fn route_ttl_ceiling(
    provider: &str,
    base_url: &str,
    ceilings: Option<&Value>,
) -> Option<&'static str> {
    let names = route_names(provider, base_url);
    let raw_name = provider.trim().to_ascii_lowercase();
    if let Some(o) = ceilings.and_then(Value::as_object) {
        for n in std::iter::once(raw_name.as_str()).chain(names.iter().copied()) {
            if let Some(v) = o.get(n) {
                return match v.as_str() {
                    Some("5m") => Some("5m"),
                    Some("1h") => Some("1h"),
                    _ => None,
                };
            }
        }
    }
    names
        .iter()
        .find_map(|n| profiles::get(n).and_then(|p| p.prompt_cache_max_ttl))
}

/// `effective_cache_ttl`: clamp a requested tier to what the route keeps.
pub fn effective_ttl(
    ttl: &str,
    model: &str,
    provider: &str,
    base_url: &str,
    auto: bool,
    ceilings: Option<&Value>,
) -> String {
    if ttl != "1h" {
        return if ttl.is_empty() {
            "5m".into()
        } else {
            ttl.into()
        };
    }
    let p = provider.to_ascii_lowercase();
    if auto && p == "bedrock" {
        return "5m".into();
    }
    let catalog = route_names(provider, base_url)
        .iter()
        .any(|n| profiles::get(n).is_some_and(|p| p.prompt_cache_markers_from_catalog));
    let clamped = if p == "opencode-go" {
        if flat_model(model) == "minimax-m2.5" {
            "5m"
        } else {
            "1h"
        }
    } else if catalog {
        "1h"
    } else if is_qwen(model) || ALIBABA_FAMILY_PROVIDERS.contains(&p.as_str()) {
        "5m"
    } else {
        "1h"
    };
    if clamped == "5m" || route_ttl_ceiling(provider, base_url, ceilings) == Some("5m") {
        "5m".into()
    } else {
        "1h".into()
    }
}

fn is_litellm_route(provider_lower: &str, base_url: &str) -> bool {
    let tok = |s: &str, delims: &[char]| s.split(|c| delims.contains(&c)).any(|t| t == "litellm");
    tok(provider_lower, &[':', '-', '_', '/']) || tok(&url::hostname(base_url), &['.', '-'])
}

/// Kimi-family model id (`anthropic_endpoints._model_name_is_kimi_family`).
pub fn is_kimi_family(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or("");
    !m.is_empty()
        && (m == "k3"
            || [
                "kimi-",
                "kimi_",
                "moonshot-",
                "moonshot_",
                "k1.",
                "k1-",
                "k2.",
                "k2-",
                "k25",
                "k2.5",
                "k3.",
                "k3-",
            ]
            .iter()
            .any(|p| m.starts_with(p)))
}

/// `anthropic_prompt_cache_policy` → `(cache, native_layout)`. `custom_capability` is the
/// configured route's `capabilities.prompt_caching` for this model, when declared.
pub fn policy(
    provider: &str,
    base_url: &str,
    api_mode: &str,
    model: &str,
    custom_capability: Option<bool>,
) -> (bool, bool) {
    let model_lower = model.to_ascii_lowercase();
    let provider_lower = provider.to_ascii_lowercase();
    let is_claude = model_lower.contains("claude");
    let is_kimi = is_kimi_family(model) || model_lower.contains("moonshot");
    let is_openrouter = url::host_matches(base_url, "openrouter.ai");
    let is_nous = url::host_matches(base_url, "nousresearch.com");
    let wire = api_mode == "anthropic_messages";
    let native =
        wire && (provider == "anthropic" || url::hostname(base_url) == "api.anthropic.com");
    let litellm =
        api_mode == "chat_completions" && is_claude && is_litellm_route(&provider_lower, base_url);
    if matches!(api_mode, "anthropic_messages" | "chat_completions")
        && let Some(cap) = custom_capability
    {
        return (cap, cap && wire);
    }
    let minimax = ["minimax", "minimax-cn"].contains(&provider_lower.as_str())
        || url::host_matches(base_url, "api.minimax.io")
        || url::host_matches(base_url, "api.minimaxi.com");
    if wire && minimax && model_lower.contains("minimax-m3") {
        return (false, false);
    }
    if native {
        return (true, true);
    }
    if (is_openrouter || is_nous) && (is_claude || is_kimi) && !wire {
        return (true, false);
    }
    if is_nous && model_lower.contains("qwen") {
        return (true, false);
    }
    if wire && is_claude {
        return (true, true);
    }
    if litellm {
        return (true, false);
    }
    if wire && minimax {
        return (true, true);
    }
    if ALIBABA_FAMILY_PROVIDERS.contains(&provider_lower.as_str()) && is_qwen(&model_lower) {
        return (true, false);
    }
    (false, false)
}

/// Native-tool cache layout (`_direct_native_anthropic_tool_cache_capability`).
pub fn direct_native_tool_cache(api_mode: &str, base_url: &str) -> bool {
    api_mode == "anthropic_messages" && url::hostname(base_url) == "api.anthropic.com"
}

/// `envelope_tool_part_cache_markers_supported`.
pub fn tool_part_markers(provider: &str, base_url: &str) -> bool {
    !is_litellm_route(&provider.trim().to_ascii_lowercase(), base_url)
}

fn marker(ttl: &str) -> Value {
    if ttl == "1h" {
        json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        json!({"type": "ephemeral"})
    }
}

fn text_part(text: &str, m: Option<&Value>) -> Value {
    let mut p = Map::new();
    p.insert("type".into(), "text".into());
    p.insert("text".into(), text.into());
    if let Some(m) = m {
        p.insert("cache_control".into(), m.clone());
    }
    Value::Object(p)
}

fn content_is_empty(c: Option<&Value>) -> bool {
    matches!(c, None | Some(Value::Null)) || c == Some(&Value::String(String::new()))
}

fn apply_marker(msg: &mut Value, m: &Value, native: bool, tool_part_markers: bool) {
    let role = msg
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if role == "tool" && !native && !tool_part_markers {
        return;
    }
    let content = msg.get("content");
    if (role == "tool" && native) || content_is_empty(content) {
        if !(matches!(role.as_str(), "tool" | "assistant") && !native) {
            msg["cache_control"] = m.clone();
        }
        return;
    }
    match msg.get_mut("content") {
        Some(Value::String(s)) => {
            let s = std::mem::take(s);
            msg["content"] = json!([text_part(&s, Some(m))]);
        }
        Some(Value::Array(parts)) => {
            if let Some(last) = parts.last_mut().filter(|p| p.is_object()) {
                last["cache_control"] = m.clone();
            }
        }
        _ => {}
    }
}

fn can_carry(msg: &Value, native: bool, tool_part_markers: bool) -> bool {
    if native {
        return true;
    }
    if msg.get("role").and_then(Value::as_str) == Some("tool") && !tool_part_markers {
        return false;
    }
    match msg.get("content") {
        Some(Value::Array(a)) => a.last().is_some_and(Value::is_object),
        Some(Value::String(s)) => !s.is_empty(),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_system_markers(
    msg: &mut Value,
    m: &Value,
    static_prefix: Option<&str>,
    native: bool,
    mark_suffix: bool,
    fallback_to_whole: bool,
    session_prompt: Option<&str>,
    mark_session_end: bool,
) -> usize {
    let content = msg
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let (Some(prefix), Some(content)) =
        (static_prefix.filter(|p| !p.is_empty()), content.as_deref())
        && content.starts_with(prefix)
    {
        let suffix = &content[prefix.len()..];
        if let Some(sp) = session_prompt
            && mark_suffix
            && content.starts_with(sp)
            && sp.len() >= prefix.len()
            && !sp[prefix.len()..].trim().is_empty()
            && !content[sp.len()..].trim().is_empty()
        {
            msg["content"] = json!([
                text_part(prefix, Some(m)),
                text_part(&sp[prefix.len()..], mark_session_end.then_some(m)),
                text_part(&content[sp.len()..], Some(m)),
            ]);
            return if mark_session_end { 3 } else { 2 };
        }
        if !suffix.trim().is_empty() {
            msg["content"] = json!([
                text_part(prefix, Some(m)),
                text_part(suffix, mark_suffix.then_some(m))
            ]);
            return if mark_suffix { 2 } else { 1 };
        }
    } else if !fallback_to_whole {
        return 0;
    }
    apply_marker(msg, m, native, true);
    1
}

fn has_part_marker(c: Option<&Value>) -> bool {
    c.and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|p| p.get("cache_control").is_some()))
}

/// `strip_anthropic_cache_control` for one message (undo decoration-produced shapes).
pub fn strip_message(msg: &mut Value) {
    let Some(o) = msg.as_object_mut() else { return };
    o.remove("cache_control");
    let role = o
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(Value::Array(content)) = o.get_mut("content") else {
        return;
    };
    let first_system_marked = role == "system"
        && content
            .first()
            .is_some_and(|p| p.get("cache_control").is_some());
    for p in content.iter_mut() {
        if let Some(po) = p.as_object_mut() {
            po.remove("cache_control");
        }
    }
    let plain = !content.is_empty()
        && content.iter().all(|p| {
            p.as_object().is_some_and(|po| {
                po.get("type").and_then(Value::as_str).unwrap_or("text") == "text"
                    && po.get("text").is_some_and(Value::is_string)
                    && po.keys().all(|k| k == "type" || k == "text")
            })
        });
    if !plain {
        return;
    }
    let planner_split =
        role == "system" && (content.len() == 2 || (content.len() == 3 && first_system_marked));
    if content.len() == 1 || planner_split {
        let joined: String = content.iter().filter_map(|p| p["text"].as_str()).collect();
        o.insert("content".into(), Value::String(joined));
    }
}

/// Strip markers from every message and tool (re-planning start point).
pub fn strip(messages: &mut [Value], tools: &mut [Value]) {
    for m in messages.iter_mut() {
        if m.get("cache_control").is_some() || m.get("content").is_some_and(Value::is_array) {
            strip_message(m);
        }
    }
    for t in tools.iter_mut() {
        if let Some(o) = t.as_object_mut() {
            o.remove("cache_control");
        }
    }
}

/// Inputs to one cache plan.
#[derive(Debug, Clone, Copy)]
pub struct Plan<'a> {
    pub ttl: &'a str,
    pub native: bool,
    pub static_prefix: Option<&'a str>,
    pub session_prompt: Option<&'a str>,
    pub direct_native_tool_cache: bool,
    pub tool_part_markers: bool,
}

fn completed_endpoints(messages: &[Value]) -> Vec<usize> {
    let role = |i: usize| {
        messages[i]
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let tool_run_end = |start: usize| {
        let mut end = start;
        while end < messages.len() && role(end) == "tool" {
            end += 1;
        }
        end
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        let r = role(i);
        if r == "system" || !messages[i].is_object() {
            i += 1;
            continue;
        }
        let has_calls = messages[i]
            .get("tool_calls")
            .is_some_and(|t| t.as_array().is_some_and(|a| !a.is_empty()));
        if r == "assistant" && has_calls {
            let end = tool_run_end(i + 1);
            if end > i + 1 {
                out.push(end - 1);
            }
            i = end;
            continue;
        }
        if r == "tool" {
            i = tool_run_end(i);
            continue;
        }
        let open = (r == "user" && i + 1 < messages.len())
            || (r == "assistant" && content_is_empty(messages[i].get("content")));
        if !open {
            out.push(i);
        }
        i += 1;
    }
    out
}

/// `build_prompt_cache_plan`: decorates `messages`/`tools` in place (prior markers stripped first).
pub fn apply(messages: &mut [Value], tools: &mut [Value], plan: Plan<'_>) {
    strip(messages, tools);
    if messages.is_empty() {
        return;
    }
    let m = marker(plan.ttl);
    let first_is_system = messages[0].get("role").and_then(Value::as_str) == Some("system");
    if plan.direct_native_tool_cache && !tools.is_empty() {
        if first_is_system {
            apply_system_markers(
                &mut messages[0],
                &m,
                plan.static_prefix,
                true,
                false,
                false,
                None,
                false,
            );
        }
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = m.clone();
        }
        let ends = completed_endpoints(messages);
        for &i in ends.iter().rev().take(2) {
            apply_marker(&mut messages[i], &m, true, true);
        }
        return;
    }
    let non_sys: Vec<usize> = (0..messages.len())
        .filter(|&i| {
            messages[i].get("role").and_then(Value::as_str) != Some("system")
                && can_carry(&messages[i], plan.native, plan.tool_part_markers)
        })
        .collect();
    let mut used = 0;
    if first_is_system {
        used = apply_system_markers(
            &mut messages[0],
            &m,
            plan.static_prefix,
            plan.native,
            true,
            true,
            plan.session_prompt,
            non_sys.len() < 2,
        );
    }
    let budget = 4usize.saturating_sub(used);
    for &i in non_sys.iter().skip(non_sys.len().saturating_sub(budget)) {
        apply_marker(&mut messages[i], &m, plan.native, plan.tool_part_markers);
    }
}

/// `is_one_shot_request`: no tools, no assistant/tool turns, ≤ 1 user turn, no prior markers.
pub fn is_one_shot(messages: &[Value], tools: &[Value]) -> bool {
    if !tools.is_empty() {
        return false;
    }
    if messages
        .iter()
        .any(|m| m.get("cache_control").is_some() || has_part_marker(m.get("content")))
    {
        return false;
    }
    let roles: Vec<&str> = messages
        .iter()
        .filter_map(|m| m.get("role").and_then(Value::as_str))
        .collect();
    roles.iter().filter(|r| **r == "user").count() <= 1
        && !roles.iter().any(|r| *r == "assistant" || *r == "tool")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msgs() -> Vec<Value> {
        vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "1"}),
            json!({"role": "assistant", "content": "2"}),
            json!({"role": "user", "content": "3"}),
            json!({"role": "assistant", "content": "4"}),
            json!({"role": "user", "content": "5"}),
        ]
    }

    fn count(ms: &[Value]) -> usize {
        ms.iter()
            .map(|m| {
                m.get("cache_control").is_some() as usize
                    + m.get("content")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter(|p| p.get("cache_control").is_some())
                                .count()
                        })
                        .unwrap_or(0)
            })
            .sum()
    }

    #[test]
    fn system_and_last_three_without_static_prefix() {
        let mut m = msgs();
        let plan = Plan {
            ttl: "1h",
            native: false,
            static_prefix: None,
            session_prompt: None,
            direct_native_tool_cache: false,
            tool_part_markers: true,
        };
        apply(&mut m, &mut [], plan);
        assert_eq!(count(&m), 4);
        assert_eq!(m[0]["content"][0]["cache_control"]["ttl"], "1h");
        assert!(
            m[3]["content"].is_array() && m[2]["content"].is_string(),
            "system + last three non-system turns"
        );
        // idempotent: a second plan never exceeds 4 markers
        apply(&mut m, &mut [], plan);
        assert_eq!(count(&m), 4);
    }

    #[test]
    fn static_prefix_takes_two_system_breakpoints() {
        let mut m = msgs();
        m[0]["content"] = "stable volatile".into();
        let plan = Plan {
            ttl: "5m",
            native: true,
            static_prefix: Some("stable "),
            session_prompt: None,
            direct_native_tool_cache: false,
            tool_part_markers: true,
        };
        apply(&mut m, &mut [], plan);
        assert_eq!(m[0]["content"].as_array().unwrap().len(), 2);
        assert_eq!(count(&m), 4);
        assert!(m[4].get("content").unwrap().is_array() && m[3]["content"].is_string());
    }

    #[test]
    fn strip_restores_strings() {
        let mut m = msgs();
        let plan = Plan {
            ttl: "5m",
            native: false,
            static_prefix: None,
            session_prompt: None,
            direct_native_tool_cache: false,
            tool_part_markers: true,
        };
        apply(&mut m, &mut [], plan);
        strip(&mut m, &mut []);
        assert_eq!(m, msgs());
    }

    #[test]
    fn ttl_clamps() {
        assert_eq!(
            effective_ttl("1h", "qwen3.5-plus", "alibaba", "", false, None),
            "5m"
        );
        assert_eq!(
            effective_ttl("1h", "kimi-k2.5", "opencode-go", "", false, None),
            "1h"
        );
        assert_eq!(
            effective_ttl("1h", "minimax-m2.5", "opencode-go", "", false, None),
            "5m"
        );
        assert_eq!(
            effective_ttl("1h", "claude", "anthropic", "", false, None),
            "1h"
        );
        let ceil = json!({"anthropic": "5m"});
        assert_eq!(
            effective_ttl("1h", "claude", "anthropic", "", false, Some(&ceil)),
            "5m"
        );
        assert_eq!(auto_ttl_for_source("cron"), "5m");
        assert_eq!(auto_ttl_for_source("cli"), "1h");
    }

    #[test]
    fn policy_table() {
        assert_eq!(
            policy(
                "anthropic",
                "https://api.anthropic.com",
                "anthropic_messages",
                "claude-opus-5-5",
                None
            ),
            (true, true)
        );
        assert_eq!(
            policy(
                "openrouter",
                "https://openrouter.ai/api/v1",
                "chat_completions",
                "anthropic/claude-x",
                None
            ),
            (true, false)
        );
        assert_eq!(
            policy(
                "minimax",
                "https://api.minimax.io/anthropic",
                "anthropic_messages",
                "MiniMax-M3",
                None
            ),
            (false, false)
        );
        assert_eq!(
            policy(
                "minimax",
                "https://api.minimax.io/anthropic",
                "anthropic_messages",
                "MiniMax-M2.7",
                None
            ),
            (true, true)
        );
        assert_eq!(
            policy("alibaba", "", "chat_completions", "qwen3.5-plus", None),
            (true, false)
        );
        assert_eq!(
            policy("custom", "http://x", "chat_completions", "qwen", Some(true)),
            (true, false)
        );
        assert_eq!(
            policy("deepseek", "", "chat_completions", "deepseek-v4", None),
            (false, false)
        );
    }
}
