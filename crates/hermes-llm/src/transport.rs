//! Wire transports. One enum, no trait: the set is closed.

use crate::Message;
use futures::stream::BoxStream;
use serde_json::{Map, Value};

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
    /// Legacy effort string; used only when `reasoning` is `None` (parsed like `agent.reasoning_effort`).
    pub reasoning_effort: Option<String>,
    /// Merged verbatim into the body (`extra_body`).
    pub extra_body: serde_json::Map<String, Value>,
    /// Client headers applied last (user `model.default_headers`, `providers.<x>.extra_headers`).
    pub headers: Vec<(String, String)>,
    /// Canonical provider id (`""` for a base-URL-only route).
    pub provider: String,
    /// Upstream `reasoning_config` (`{"enabled": bool, "effort": str}`); `None` = unset (profile default).
    pub reasoning: Option<Value>,
    pub session_id: Option<String>,
    /// Rotation-stable cache scope (compression-lineage root); preferred over `session_id`.
    pub cache_scope_id: Option<String>,
    /// Request timeout in seconds (`HERMES_API_TIMEOUT`, default 1800).
    pub timeout: Option<f64>,
    /// `providers.<id>[.models.<model>]` request timeout ([`provider_request_timeout`]); overrides
    /// `timeout` and the per-chunk read timeout.
    pub provider_request_timeout: Option<f64>,
    /// `providers.<id>[.models.<model>].stale_timeout_seconds` ([`provider_stale_timeout`]).
    pub provider_stale_timeout: Option<f64>,
    /// `request_overrides`: top-level keys; `extra_body` merges into the body.
    pub request_overrides: Map<String, Value>,
    /// `provider_routing` → OpenRouter `provider` preferences.
    pub provider_preferences: Option<Value>,
    pub openrouter_min_coding_score: Option<f64>,
    pub ollama_num_ctx: Option<u64>,
    /// Model context window (Anthropic `max_tokens` clamp).
    pub context_length: Option<u64>,
    /// Effective prompt-cache tier (`5m`/`1h`); `None` disables prompt caching.
    pub cache_ttl: Option<String>,
    /// The tier came from `cache_ttl: auto`.
    pub cache_ttl_auto: bool,
    /// `prompt_caching.route_ttl_ceilings`.
    pub cache_ttl_ceilings: Option<Value>,
    /// Configured route's `capabilities.prompt_caching` for this model.
    pub prompt_caching: Option<bool>,
    /// Cache-stable system prompt prefix (two system breakpoints when it matches).
    pub static_system_prefix: Option<String>,
    /// Session system prompt before the per-call ephemeral tail.
    pub session_system_prompt: Option<String>,
    /// User-declared `providers.<x>.models.<m>.reasoning_efforts` for this route.
    pub declared_efforts: Vec<String>,
    /// `model.reasoning_echo`: pad replayed tool-call turns with `reasoning_content`.
    pub reasoning_echo: bool,
    /// Anthropic fast mode (`/fast`).
    pub fast_mode: bool,
    /// `agent.text_verbosity` (Responses `text.verbosity`).
    pub text_verbosity: Option<String>,
    /// OpenAI-style tool choice (`auto` | `required` | `none` | a tool name).
    pub tool_choice: Option<String>,
    /// `providers.<x>.session_affinity_header`.
    pub session_affinity_header: Option<String>,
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
    /// Non-2xx HTTP answer; `headers` feed `reset_at`/`Retry-After` extraction.
    #[error("http {status}: {body}")]
    Http {
        status: u16,
        body: String,
        retry_after: Option<f64>,
        headers: Vec<(String, String)>,
    },
    /// Connection, TLS, timeout or a cut stream (`ErrStreamInterrupted`; retryable).
    #[error("transport: {0}")]
    Transport(String),
    /// Stream ended without a finish reason and without data (`EmptyStreamError`).
    #[error("empty stream: {0}")]
    EmptyStream(String),
    /// Error frame inside a 2xx stream (`ProviderStreamError`).
    #[error("provider stream error: {body}")]
    ProviderStream { status: Option<u16>, body: String },
    /// Request could not be built (bad route/config).
    #[error("{0}")]
    Request(String),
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

    /// Upstream `api_mode` string.
    pub fn api_mode(&self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::AnthropicMessages => "anthropic_messages",
            Self::Responses => "codex_responses",
        }
    }

    /// Stream one completion over the shared HTTP client.
    pub async fn stream(
        &self,
        req: &ChatRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, LlmError>>, LlmError> {
        crate::client::stream(*self, req).await
    }
}

/// `_coerce_timeout`: positive float, else `None`.
fn coerce_timeout(v: Option<&Value>) -> Option<f64> {
    let t = match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }?;
    (t > 0.0).then_some(t)
}

/// `_configured_timeout`: `providers.<id>.models.<model>.<model_key>` wins over
/// `providers.<id>.<provider_key>`.
fn configured_timeout(
    config: &hermes_core::Config,
    provider: &str,
    model: &str,
    model_key: &str,
    provider_key: &str,
) -> Option<f64> {
    if provider.is_empty() {
        return None;
    }
    let p = config
        .get("providers")?
        .as_object()?
        .get(provider)?
        .as_object()?;
    if !model.is_empty()
        && let Some(t) = p
            .get("models")
            .and_then(Value::as_object)
            .and_then(|m| m.get(model))
            .and_then(Value::as_object)
            .and_then(|m| coerce_timeout(m.get(model_key)))
    {
        return Some(t);
    }
    coerce_timeout(p.get(provider_key))
}

/// `get_provider_request_timeout`.
pub fn provider_request_timeout(
    config: &hermes_core::Config,
    provider: &str,
    model: &str,
) -> Option<f64> {
    configured_timeout(
        config,
        provider,
        model,
        "timeout_seconds",
        "request_timeout_seconds",
    )
}

/// `get_provider_stale_timeout`.
pub fn provider_stale_timeout(
    config: &hermes_core::Config,
    provider: &str,
    model: &str,
) -> Option<f64> {
    configured_timeout(
        config,
        provider,
        model,
        "stale_timeout_seconds",
        "stale_timeout_seconds",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_timeouts_prefer_model_entry_and_ignore_non_positive() {
        let config = hermes_core::Config {
            tree: hermes_core::yaml11::parse(
            "providers:\n  p:\n    request_timeout_seconds: 600\n    stale_timeout_seconds: -1\n    models:\n      m:\n        timeout_seconds: '90'\n",
            )
            .unwrap(),
        };
        assert_eq!(provider_request_timeout(&config, "p", "m"), Some(90.0));
        assert_eq!(provider_request_timeout(&config, "p", "other"), Some(600.0));
        assert_eq!(provider_stale_timeout(&config, "p", "m"), None);
        assert_eq!(provider_request_timeout(&config, "", "m"), None);
    }
}
