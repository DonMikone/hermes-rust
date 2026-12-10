//! Upstream text constants (prompt guidance, loop nudges, review/title prompts), dumped from
//! upstream @ pin by `tools/fixtures/dump_agent_strings.py` into `upstream.json`.

use serde_json::Value;
use std::sync::LazyLock;

static UPSTREAM: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("upstream.json"))
        .expect("embedded upstream.json is valid JSON")
});

/// The raw value under `key`.
pub fn value(key: &str) -> &'static Value {
    let v = &UPSTREAM[key];
    assert!(!v.is_null(), "upstream.json lacks {key}");
    v
}

/// The string under `key`.
pub fn s(key: &str) -> &'static str {
    value(key)
        .as_str()
        .unwrap_or_else(|| panic!("upstream.json {key} is not a string"))
}

/// The string list under `key`.
pub fn list(key: &str) -> Vec<&'static str> {
    value(key)
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// `prompt_builder.format_steer_marker`.
pub fn format_steer_marker(text: &str) -> String {
    format!(
        "\n\n{}\n{text}\n{}",
        s("STEER_MARKER_OPEN"),
        s("STEER_MARKER_CLOSE")
    )
}
