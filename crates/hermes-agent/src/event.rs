//! Agent events, 1:1 with canonical `hermes-gateway-v1` notifications
//! (`tui_gateway/contracts/events.py`). Serialized as `{"type": <event>, "payload": {...}}`.
//! Approval and clarify are server *requests*, not events: they reach the surface through the
//! [`crate::AgentOptions`] `approval` / `clarify` callbacks.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `SessionUsagePayload` (mid-turn tick) / the `usage` object of `message.complete`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsagePayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_subagents: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_model: Option<String>,
}

/// `SubagentEventPayload` (every `subagent.*` frame).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SubagentPayload {
    pub goal: String,
    pub task_count: u32,
    pub task_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum Event {
    #[serde(rename = "message.start")]
    MessageStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    #[serde(rename = "message.delta")]
    MessageDelta {
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        segment: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
    },
    #[serde(rename = "message.interim")]
    MessageInterim {
        text: String,
        already_streamed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    #[serde(rename = "reasoning.delta")]
    ReasoningDelta { text: String },
    #[serde(rename = "reasoning.available")]
    ReasoningAvailable { text: String },
    #[serde(rename = "thinking.delta")]
    ThinkingDelta { text: String },
    #[serde(rename = "message.complete")]
    MessageComplete {
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<UsagePayload>,
        /// `complete` | `error` | `interrupted`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial: Option<bool>,
    },
    #[serde(rename = "tool.start")]
    ToolStart {
        tool_id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
    },
    #[serde(rename = "tool.complete")]
    ToolComplete {
        tool_id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_s: Option<f64>,
        #[serde(default)]
        result: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    #[serde(rename = "tool.generating")]
    ToolGenerating { name: String },
    #[serde(rename = "tool.output_risk")]
    ToolOutputRisk {
        tool_id: String,
        name: String,
        risk: String,
        findings: Vec<String>,
        redacted: bool,
    },
    #[serde(rename = "todo.updated")]
    TodoUpdated { todos: Vec<Value>, revision: u64 },
    #[serde(rename = "status.update")]
    StatusUpdate { kind: String, text: String },
    #[serde(rename = "notice")]
    Notice { message: String },
    #[serde(rename = "error")]
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    #[serde(rename = "session.usage")]
    SessionUsage(UsagePayload),
    #[serde(rename = "session.title")]
    SessionTitle { session_id: String, title: String },
    #[serde(rename = "review.summary")]
    ReviewSummary { text: String },
    #[serde(rename = "subagent.spawn_requested")]
    SubagentSpawnRequested(SubagentPayload),
    #[serde(rename = "subagent.start")]
    SubagentStart(SubagentPayload),
    #[serde(rename = "subagent.tool")]
    SubagentTool(SubagentPayload),
    #[serde(rename = "subagent.thinking")]
    SubagentThinking(SubagentPayload),
    #[serde(rename = "subagent.complete")]
    SubagentComplete(SubagentPayload),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_names_match_upstream() {
        let v = serde_json::to_value(Event::MessageDelta {
            text: Some("hi".into()),
            turn_id: None,
            segment: None,
            offset: None,
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type": "message.delta", "payload": {"text": "hi"}})
        );
        let v = serde_json::to_value(Event::MessageDelta {
            text: None,
            turn_id: None,
            segment: None,
            offset: None,
        })
        .unwrap();
        assert_eq!(
            v["payload"]["text"],
            Value::Null,
            "segment boundary keeps explicit null"
        );
        let v = serde_json::to_value(Event::SessionUsage(UsagePayload {
            input_tokens: Some(3),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type": "session.usage", "payload": {"input_tokens": 3}})
        );
    }
}
