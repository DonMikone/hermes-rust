//! Wire transports. One enum, no trait: the set is closed.

use crate::Message;
use futures::stream::BoxStream;
use serde_json::Value;

/// Upstream `api_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// `chat_completions`
    ChatCompletions,
    /// `anthropic_messages`
    AnthropicMessages,
    /// `codex_responses` (API key only)
    Responses,
}

/// A fully resolved request (provider, model, credentials already chosen).
#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub messages: Vec<Message>,
    /// OpenAI function-tool schemas.
    pub tools: Vec<Value>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<String>,
    /// Merged verbatim into the body (`extra_body`).
    pub extra_body: serde_json::Map<String, Value>,
    pub headers: Vec<(String, String)>,
}

/// Normalized stream events, transport-independent.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    /// Incremental tool-call fragment; `index` groups fragments of one call.
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    Usage(Value),
    /// Final assistant message as assembled by the transport.
    Done {
        message: Box<Message>,
        finish_reason: Option<String>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("http {status}: {body}")]
    Http {
        status: u16,
        body: String,
        retry_after: Option<f64>,
    },
    #[error("transport: {0}")]
    Transport(String),
}

impl Transport {
    pub fn from_api_mode(mode: &str) -> Option<Self> {
        Some(match mode {
            "chat_completions" => Self::ChatCompletions,
            "anthropic_messages" => Self::AnthropicMessages,
            "codex_responses" => Self::Responses,
            _ => return None,
        })
    }

    /// Stream one completion. Implemented per transport in Wave 1.
    pub async fn stream(
        &self,
        _req: &ChatRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, LlmError>>, LlmError> {
        Err(LlmError::Transport(format!("{self:?} not implemented yet")))
    }
}
