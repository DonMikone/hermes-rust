//! Exit-code / stdout → directive (`_evaluate_result`, `_parse_response` and the per-event parsers).

use hermes_core::config::truthy;
use hermes_core::pyjson::py_str;
use serde_json::{Map, Value, json};
use tracing::{debug, info, warn};

use super::spec::ShellHookSpec;
use super::{BLOCK_EXIT_CODE, BLOCKING_EVENTS, DEFAULT_BLOCK_MESSAGE, STDERR_MESSAGE_LIMIT};

/// `_spawn` diagnostics; the same keys for every outcome.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpawnResult {
    pub returncode: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub elapsed_seconds: f64,
    pub error: Option<String>,
}

fn head(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}

fn fail_closed_block(spec: &ShellHookSpec, reason: &str) -> Value {
    json!({"action": "block", "message": format!("hook {} failed closed: {reason}", spec.command)})
}

/// The hook's contribution for one run: `None` or a Hermes wire-shape directive object.
pub fn evaluate_result(spec: &ShellHookSpec, r: &SpawnResult) -> Option<Value> {
    let (event, command) = (&spec.event, &spec.command);
    let blocking = BLOCKING_EVENTS.contains(&event.as_str());
    let fail_closed = spec.fail_closed && blocking;
    let error = r.error.as_deref().filter(|e| !e.is_empty());
    if let Some(e) = error {
        warn!("shell hook failed (event={event} command={command}): {e}");
    } else if r.timed_out {
        warn!(
            "shell hook timed out after {:.2}s (event={event} command={command})",
            r.elapsed_seconds
        );
    }
    if error.is_some() || r.timed_out {
        let reason = error.map_or_else(
            || format!("timed out after {}s", spec.timeout),
            str::to_owned,
        );
        return fail_closed.then(|| fail_closed_block(spec, &reason));
    }
    let stderr = r.stderr.trim();
    if !stderr.is_empty() {
        debug!(
            "shell hook stderr (event={event} command={command}): {}",
            head(stderr, STDERR_MESSAGE_LIMIT)
        );
    }
    if r.returncode == Some(BLOCK_EXIT_CODE) && blocking {
        if let Some(p) = parse_response(event, &r.stdout)
            && p.get("action").and_then(Value::as_str) == Some("block")
        {
            return Some(p);
        }
        let limited = head(stderr, STDERR_MESSAGE_LIMIT);
        let message = if limited.is_empty() {
            DEFAULT_BLOCK_MESSAGE
        } else {
            limited
        };
        info!(
            "shell hook exited {BLOCK_EXIT_CODE} — blocking (event={event} command={command}): {message}"
        );
        return Some(json!({"action": "block", "message": message}));
    }
    let code = r.returncode.unwrap_or(0);
    if code != 0 {
        warn!(
            "shell hook exited {code} (event={event} command={command}); stderr={}",
            head(stderr, STDERR_MESSAGE_LIMIT)
        );
    }
    let stdout = r.stdout.trim();
    let parsed = parse_response(event, stdout);
    if parsed.is_none() && fail_closed && code != 0 {
        return Some(fail_closed_block(
            spec,
            &format!("hook exited {code} with no directive"),
        ));
    }
    if parsed.is_none()
        && fail_closed
        && !stdout.is_empty()
        && !matches!(serde_json::from_str::<Value>(stdout), Ok(Value::Object(_)))
    {
        return Some(fail_closed_block(
            spec,
            "unparseable stdout (expected a JSON object)",
        ));
    }
    parsed
}

/// stdout JSON → Hermes wire-shape directive, or `None`.
pub fn parse_response(event: &str, stdout: &str) -> Option<Value> {
    let stdout = stdout.trim();
    if stdout.is_empty() {
        return None;
    }
    let data = match serde_json::from_str::<Value>(stdout) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return None,
        Err(_) => {
            warn!(
                "shell hook stdout was not valid JSON (event={event}): {}",
                head(stdout, 200)
            );
            return None;
        }
    };
    match event {
        "pre_tool_call" => parse_pre_tool_call(&data),
        "pre_verify" => parse_pre_verify(&data),
        "pre_llm_call" => parse_pre_llm_call(&data),
        _ => parse_context(&data),
    }
}

/// `pre_tool_call` dialects in check order — Hermes `action` then Claude-Code `decision` — as
/// (verb key, block-message primary, secondary, modify payload key).
const PRE_TOOL_DIALECTS: [(&str, &str, &str, &str); 2] = [
    ("action", "message", "reason", "args"),
    ("decision", "reason", "message", "tool_input"),
];

fn is_str(v: Option<&Value>, s: &str) -> bool {
    v.and_then(Value::as_str) == Some(s)
}

/// Python `a or b`.
fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if a.is_some_and(truthy) { a } else { b }
}

fn block_message(primary: Option<&Value>, secondary: Option<&Value>) -> String {
    match or(primary, secondary) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => DEFAULT_BLOCK_MESSAGE.to_owned(),
    }
}

fn parse_block(data: &Map<String, Value>) -> Option<Value> {
    PRE_TOOL_DIALECTS.iter().find_map(|(verb, primary, secondary, _)| {
        is_str(data.get(*verb), "block").then(|| {
            json!({"action": "block", "message": block_message(data.get(*primary), data.get(*secondary))})
        })
    })
}

fn parse_pre_tool_call(data: &Map<String, Value>) -> Option<Value> {
    if let Some(b) = parse_block(data) {
        return Some(b);
    }
    for (verb, _, _, payload) in PRE_TOOL_DIALECTS {
        if is_str(data.get(verb), "modify")
            && let Some(args @ Value::Object(_)) = data.get(payload)
        {
            return Some(json!({"action": "modify", "args": args}));
        }
    }
    // Hermes-only escalation to the human-approval gate; Claude-Code `decision: approve` means
    // auto-allow and is deliberately not mapped.
    if is_str(data.get("action"), "approve") {
        let mut d = Map::new();
        d.insert("action".into(), "approve".into());
        for key in ["message", "rule_key"] {
            if let Some(Value::String(v)) = data.get(key)
                && !v.trim().is_empty()
            {
                d.insert(key.into(), v.trim().into());
            }
        }
        return Some(Value::Object(d));
    }
    None
}

fn parse_pre_verify(data: &Map<String, Value>) -> Option<Value> {
    // "continue" (Hermes) / "block" (Claude-Code Stop) both mean keep going.
    let action = or(data.get("action"), data.get("decision"))
        .filter(|v| truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let action = action.trim().to_lowercase();
    let message = or(data.get("message"), data.get("reason"));
    match message {
        Some(Value::String(m))
            if (action == "continue" || action == "block") && !m.trim().is_empty() =>
        {
            Some(json!({"action": "continue", "message": m.trim()}))
        }
        _ => None,
    }
}

fn parse_context(data: &Map<String, Value>) -> Option<Value> {
    match data.get("context") {
        Some(Value::String(c)) if !c.trim().is_empty() => Some(json!({"context": c})),
        _ => None,
    }
}

fn parse_pre_llm_call(data: &Map<String, Value>) -> Option<Value> {
    parse_block(data).or_else(|| parse_context(data))
}
