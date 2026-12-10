//! Upstream message JSON (OpenAI chat form), exactly as `state.db` stores it.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One conversation message. Unknown upstream fields survive in `extra`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    /// String or a list of content parts; `null` for tool-call-only assistant turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_details: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Message {
    /// Plain-text view of `content` (parts concatenated by their `text`).
    pub fn text(&self) -> String {
        match &self.content {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect(),
            _ => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_fields_round_trip() {
        let raw = r#"{"role":"assistant","content":null,"tool_calls":[{"id":"c1"}],"display_kind":"steer","codex_reasoning_items":[1]}"#;
        let m: Message = serde_json::from_str(raw).unwrap();
        assert_eq!(m.extra["display_kind"], "steer");
        let back: Value = serde_json::to_value(&m).unwrap();
        assert_eq!(
            back,
            serde_json::from_str::<Value>(raw)
                .unwrap()
                .as_object()
                .map(|o| {
                    let mut o = o.clone();
                    o.remove("content"); // null content is omitted on the way out
                    Value::Object(o)
                })
                .unwrap()
        );
    }

    #[test]
    fn text_joins_parts() {
        let m: Message = serde_json::from_str(r#"{"role":"user","content":[{"type":"text","text":"a"},{"type":"image_url"},{"type":"text","text":"b"}]}"#).unwrap();
        assert_eq!(m.text(), "ab");
    }
}
