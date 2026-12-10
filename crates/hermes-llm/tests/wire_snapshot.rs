//! Contract: `tests/fixtures/provider_wire_snapshot.json` (verbatim copy of upstream's golden wire
//! snapshot @ b071c23b). Every request body the Rust assembly builds must equal upstream's
//! `build_api_request(...).api_kwargs` for the same provider, model, base URL and reasoning setting.

use hermes_llm::profiles::{self, Profile};
use hermes_llm::wire::{self, chat};
use hermes_llm::{ChatRequest, Message, Transport};
use serde_json::{Value, json};

fn snapshot() -> serde_json::Map<String, Value> {
    serde_json::from_str(include_str!("fixtures/provider_wire_snapshot.json")).unwrap()
}

fn messages() -> Vec<Message> {
    serde_json::from_value(json!([
        {"role": "system", "content": "You are a test agent."},
        {"role": "user", "content": "list files"},
        {"role": "assistant", "content": "", "tool_calls": [{"id": "call_1", "type": "function", "function": {
            "name": "terminal", "arguments": "{\"command\": \"ls\"}"}}]},
        {"role": "tool", "tool_call_id": "call_1", "content": "a.txt\nb.txt"},
        {"role": "user", "content": "thanks, now summarize"},
    ]))
    .unwrap()
}

fn tools() -> Vec<Value> {
    vec![json!({"type": "function", "function": {
        "name": "terminal", "description": "Run a shell command.",
        "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}}})]
}

/// Mask per-run values exactly like upstream's `_scrub`.
fn scrub(v: &mut Value) {
    match v {
        Value::String(s) => {
            if let Some(i) = s.find("client=hermes-client-v") {
                s.replace_range(i.., "client=hermes-client-v<VERSION>");
            }
        }
        Value::Array(a) => a.iter_mut().for_each(scrub),
        Value::Object(o) => {
            if let Some(Value::String(p)) = o.get_mut("promptId")
                && p.len() == 36
            {
                *p = "<UUID>".into();
            }
            o.values_mut().for_each(scrub);
        }
        _ => {}
    }
}

fn first_divergence(expected: &Value, actual: &Value, path: &str) -> String {
    if let (Value::Object(e), Value::Object(a)) = (expected, actual) {
        let mut keys: Vec<&String> = e.keys().chain(a.keys()).collect();
        keys.sort();
        keys.dedup();
        for k in keys {
            match (e.get(k), a.get(k)) {
                (Some(ev), None) => return format!("{path}.{k}: missing (expected {ev})"),
                (None, Some(av)) => return format!("{path}.{k}: unexpected {av}"),
                (Some(ev), Some(av)) if ev != av => {
                    return first_divergence(ev, av, &format!("{path}.{k}"));
                }
                _ => {}
            }
        }
    }
    if let (Value::Array(e), Value::Array(a)) = (expected, actual)
        && e.len() == a.len()
    {
        for (i, (ev, av)) in e.iter().zip(a).enumerate() {
            if ev != av {
                return first_divergence(ev, av, &format!("{path}[{i}]"));
            }
        }
    }
    format!("{path}: expected {expected} got {actual}")
}

/// Cells whose wire is out of scope (plan "Out").
const OUT: &[(&str, &str)] = &[
    ("bedrock", "Bedrock Converse transport is out of scope"),
    (
        "openai-codex",
        "ChatGPT Codex OAuth backend is out of scope",
    ),
];

#[test]
fn provider_wire_matches_snapshot() {
    let snap = snapshot();
    let mut failures = Vec::new();
    let mut checked = 0;
    for (key, cell) in &snap {
        if key.starts_with("compat:") || OUT.iter().any(|(k, _)| k == key) {
            continue;
        }
        let provider = if key.starts_with("base-url:") {
            ""
        } else {
            key.as_str()
        };
        let api_mode = cell["api_mode"].as_str().unwrap();
        let transport =
            Transport::from_api_mode(api_mode).unwrap_or_else(|| panic!("{key}: {api_mode}"));
        for (label, reasoning) in [
            ("unset", None),
            ("high", Some(json!({"enabled": true, "effort": "high"}))),
            ("off", Some(json!({"enabled": false}))),
        ] {
            // agent_init normalizes non-aggregator models before any request is built.
            let raw_model = cell["model"].as_str().unwrap();
            let model = if profiles::AGGREGATORS.contains(&provider) {
                raw_model.to_string()
            } else {
                profiles::normalize_model_for_provider(raw_model, provider)
            };
            let req = ChatRequest {
                provider: provider.into(),
                model,
                base_url: cell["base_url"].as_str().unwrap().into(),
                api_key: "sk-tes...0000".into(),
                messages: messages(),
                tools: tools(),
                reasoning,
                session_id: Some("wire-snapshot".into()),
                timeout: Some(1800.0),
                cache_ttl: Some("5m".into()),
                ..Default::default()
            };
            let mut actual = wire::build(transport, &req);
            scrub(&mut actual);
            let expected = &cell[label];
            checked += 1;
            if &actual != expected {
                failures.push(format!(
                    "{key}/{label}: {}",
                    first_divergence(expected, &actual, "")
                ));
            }
        }
    }
    assert!(checked > 150, "only {checked} cells checked");
    assert!(
        failures.is_empty(),
        "{} wire divergences:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Compat cells that exercise a Python plugin hook overriding `max_tokens_param`/`prepare_messages`
/// (no plugin system in hermes-rs).
const COMPAT_OUT: &[&str] = &["named-hook", "host-hook", "profile-prepared"];

#[test]
fn request_compat_wire_matches_snapshot() {
    let snap = snapshot();
    for (key, cell) in &snap {
        let Some(case) = key.strip_prefix("compat:") else {
            continue;
        };
        if COMPAT_OUT.contains(&case) {
            continue;
        }
        let mut model = "my-model";
        let mut base_url = "https://llm.example.com/v1";
        match case {
            "direct-cap" | "legacy-openai-cache" => base_url = "https://api.openai.com/v1",
            "azure-cap" => base_url = "https://example.openai.azure.com/openai/v1",
            "legacy-lookalike" => base_url = "https://api.openai.com.attacker.example/v1",
            _ => {}
        }
        match case {
            "family-cap" | "legacy-gpt5" | "nonleading-system" => model = "gpt-5-test",
            "legacy-codex" => model = "my-codex-model",
            _ => {}
        }
        let msgs = if case == "nonleading-system" {
            json!([{"role": "user", "content": "hello"}, {"role": "system", "content": "later"}])
        } else {
            json!([{"role": "system", "content": "stable"}, {"role": "user", "content": "hello"}])
        };
        let mut req = ChatRequest {
            model: model.into(),
            base_url: base_url.into(),
            session_id: Some("compat-snapshot".into()),
            ..Default::default()
        };
        if case.ends_with("-cap") && case != "profile-default-cap" {
            req.max_tokens = Some(123);
        }
        if case == "caller-top-cache" {
            req.request_overrides
                .insert("prompt_cache_key".into(), json!("x".repeat(100)));
        }
        if case == "caller-body-cache" {
            req.extra_body
                .insert("prompt_cache_key".into(), json!("y".repeat(100)));
        }
        let profile = case.starts_with("profile-").then(|| Profile {
            name: "compat-profile",
            default_max_tokens: case.contains("cap").then_some(456),
            supports_prompt_cache_key: case == "profile-cache-on",
            ..hermes_llm::profiles::BASE
        });
        let actual = chat::build_with(
            &req,
            msgs.as_array().unwrap().clone(),
            &tools(),
            None,
            profile.as_ref(),
            case == "legacy-explicit-cache",
        );
        let mut expected = cell.clone();
        expected.as_object_mut().unwrap().remove("case");
        assert_eq!(
            actual,
            expected,
            "compat:{case}: {}",
            first_divergence(&expected, &actual, "")
        );
    }
}

#[test]
fn snapshot_covers_every_compiled_provider() {
    let snap = snapshot();
    for p in hermes_llm::profiles::PROVIDERS {
        assert!(snap.contains_key(p.name), "no recorded wire for {}", p.name);
    }
}
