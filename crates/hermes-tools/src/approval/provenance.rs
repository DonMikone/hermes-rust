//! Why a flagged command ran without a prompt (`approval/provenance.py`).

use serde_json::{Map, Value, json};

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// Approved result for findings an earlier answer covers; `scope_of(key)` is permanent | session.
pub fn preapproved_result(
    findings: &[(String, String)],
    scope_of: impl Fn(&str) -> &'static str,
) -> Map<String, Value> {
    let entries: Vec<Value> = findings
        .iter()
        .map(|(k, d)| json!({"description": d, "scope": scope_of(k)}))
        .collect();
    obj(json!({"approved": true, "message": null, "pre_approved": entries}))
}

/// Approved result for a flagged command waved through by a `command_allowlist` entry.
pub fn allowlisted_result(rule: &str, description: &str) -> Map<String, Value> {
    obj(json!({"approved": true, "message": null,
        "pre_approved": [{"description": description, "scope": "allowlist", "rule": rule}]}))
}

/// One-sentence `approval` note for a guard result's `pre_approved` entries.
pub fn preapproval_note(entries: &[Value]) -> String {
    let desc = |e: &Value| {
        e.get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let flagged: Vec<String> = entries.iter().map(desc).collect();
    let mut reasons: Vec<String> = Vec::new();
    for e in entries {
        let scope = e.get("scope").and_then(Value::as_str).unwrap_or("");
        let mut phrase = match scope {
            "allowlist" => format!(
                "the command_allowlist entry `{}` in config.yaml",
                e.get("rule").and_then(Value::as_str).unwrap_or("")
            ),
            "permanent" => "an 'always' approval the user saved earlier".to_string(),
            _ => "an approval the user gave earlier in this session".to_string(),
        };
        if entries.len() > 1 {
            phrase = format!("{}: {phrase}", desc(e));
        }
        if !reasons.contains(&phrase) {
            reasons.push(phrase);
        }
    }
    format!(
        "Command was flagged ({}) and auto-approved by {}.",
        flagged.join("; "),
        reasons.join("; ")
    )
}
