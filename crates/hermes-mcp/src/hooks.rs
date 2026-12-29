//! Callbacks the embedding crates supply: the agent owns the LLM (sampling), the user
//! surfaces (consent, clarify forms) and approval state; the MCP client only calls them.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::Value;

pub use crate::session::ProgressFn;

/// One clarify-style question (`elicitation.py::_question`).
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub qid: String,
    pub question: String,
    pub choices: Option<Vec<String>>,
    pub choices_offered: Option<Vec<String>>,
    pub multi_select: bool,
}

/// The user's reply to a batch of questions: `outcome` is `submitted`, `cancelled`,
/// `timed_out` or `undelivered`; `answers` maps `qid` to a string or a list of strings.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FormReply {
    pub outcome: String,
    pub answers: HashMap<String, Value>,
}

/// Asks the user a batch of questions (the clarify surface).
pub type FormAsker = Arc<dyn Fn(Vec<Question>) -> BoxFuture<'static, FormReply> + Send + Sync>;

/// Answer of an approval/consent prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentAnswer {
    Accept,
    Decline,
    Cancel,
}

/// `approval.prompt.request_elicitation_consent` arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsentRequest {
    pub message: String,
    pub description: String,
    pub surface: String,
    pub title: Option<String>,
    /// Key a remembered grant is stored under (`None` = ask every time).
    pub remember_key: Option<String>,
    pub timeout_seconds: Option<u64>,
    pub session_key: String,
}

/// Shows a consent prompt; `Err` means the approval system is unavailable (fail closed).
pub type ConsentFn =
    Arc<dyn Fn(ConsentRequest) -> BoxFuture<'static, Result<ConsentAnswer, String>> + Send + Sync>;

/// `(session_key, approval_key)` → a remembered grant or an approval bypass (yolo) is active.
pub type TrustGrantedFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// Auxiliary LLM call for `sampling/createMessage` (`agent.auxiliary_client.call_llm(task="mcp")`).
#[derive(Debug, Clone, PartialEq)]
pub struct SamplingRequest {
    pub task: &'static str,
    pub model: Option<String>,
    /// OpenAI chat messages.
    pub messages: Vec<Value>,
    pub max_tokens: u64,
    pub temperature: Option<f64>,
    /// OpenAI function tools offered by the server.
    pub tools: Option<Vec<Value>>,
    pub timeout: f64,
}

/// One tool call the sampling LLM made.
#[derive(Debug, Clone, PartialEq)]
pub struct SamplingToolCall {
    pub id: String,
    pub name: String,
    /// JSON-encoded arguments, as the chat API returns them.
    pub arguments: String,
}

/// The first choice of the sampling LLM response.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SamplingResponse {
    pub model: String,
    pub content: Option<String>,
    pub tool_calls: Vec<SamplingToolCall>,
    pub finish_reason: String,
    pub total_tokens: Option<u64>,
}

pub type SamplingFn = Arc<
    dyn Fn(SamplingRequest) -> BoxFuture<'static, Result<SamplingResponse, String>> + Send + Sync,
>;

/// Process-wide hooks.
#[derive(Clone, Default)]
pub struct Hooks {
    pub sampling: Option<SamplingFn>,
    pub consent: Option<ConsentFn>,
    pub trust_granted: Option<TrustGrantedFn>,
}

/// Per-call context the tools crate passes with every MCP call.
#[derive(Clone, Default)]
pub struct CallContext {
    /// Approval/session key (`approval.context.get_current_session_key`); also the cost tally key.
    pub session_key: String,
    /// The clarify surface for elicitation forms; `None` falls back to a consent prompt.
    pub form_asker: Option<FormAsker>,
    /// Receives `notifications/progress`, throttled to one update per 500 ms.
    pub progress: Option<ProgressFn>,
    /// No user can answer (cron, unattended runs): elicitation declines without prompting.
    pub unattended: bool,
    /// The conversation of this call, sent as `_meta` [`crate::META_SESSION`] to servers with
    /// `session_meta: true`.
    pub session: Option<Value>,
}
