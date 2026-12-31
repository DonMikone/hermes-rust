//! The session runtime's view of an agent. The owner builds one agent per live session through an
//! [`AgentFactory`]; `hermes-cli` passes [`crate::agent_bridge::factory`] (the real
//! `hermes_agent::Agent`), tests pass scripted fakes. Events travel in their wire form
//! (`{"type", "payload"}`, exactly `hermes_agent::Event`'s serde shape).

use crate::platform::BoxFut;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

/// Human approval prompt: payload (`command`, `description`, `pattern_keys`, `allow_permanent`,
/// `smart_denied`, …) → `once` | `session` | `always` | `deny` (same shape as
/// `hermes_tools::spec::ApprovalPromptFn`).
pub type ApprovalHook = Arc<dyn Fn(Value) -> BoxFut<'static, String> + Send + Sync>;

/// One clarify question.
#[derive(Clone, Debug, PartialEq)]
pub struct ClarifyQuestion {
    pub qid: String,
    pub question: String,
    pub choices: Vec<String>,
}

/// Answers for a clarify batch: `outcome` = `submitted` | `cancelled` | `timed_out` |
/// `undelivered`; per question `Some(answer)` (`""` = skipped) or `None` (unanswered).
#[derive(Clone, Debug, PartialEq)]
pub struct ClarifyResponse {
    pub outcome: String,
    pub answers: Vec<Option<String>>,
}

/// Clarify hook.
pub type ClarifyHook =
    Arc<dyn Fn(Vec<ClarifyQuestion>) -> BoxFut<'static, ClarifyResponse> + Send + Sync>;

/// What the owner asks the factory to build.
#[derive(Clone)]
pub struct AgentSpec {
    pub home: PathBuf,
    pub config: Arc<hermes_core::Config>,
    pub store: Option<Arc<hermes_state::Store>>,
    /// Existing session to resume.
    pub session_id: Option<String>,
    /// `cli`, `tui`, `telegram`, `discord`, `webhook`, `cron`, `api_server`, …
    pub platform: String,
    pub cwd: PathBuf,
    pub interactive: bool,
    pub gateway_session: bool,
    pub unattended: Option<&'static str>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub enabled_toolsets: Option<Vec<String>>,
    pub approval: Option<ApprovalHook>,
    pub clarify: Option<ClarifyHook>,
    /// API-only system prompt addition for this agent's turns (never persisted).
    pub ephemeral_system_prompt: Option<String>,
    /// Explicit endpoint / key for model routing (`model_routes`); the key is never logged.
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// The owner's shared tool state (process registry for `/agents`, todo, …).
    pub tool_state: Option<Arc<hermes_tools::state::ToolState>>,
    /// `session.create {checkpoints: true}` (`--checkpoints`): checkpoints on for this session.
    pub checkpoints: Option<bool>,
    /// The session's event stream for what the agent emits outside a turn (a late
    /// `session.title`, `review.summary`), in the wire form of [`TurnRequest::events`].
    pub events: Option<UnboundedSender<Value>>,
    /// The owner's shared shell hooks for this profile (`None`: the agent builds its own).
    pub hooks: Option<hermes_agent::hooks::Hooks>,
}

/// One turn's input.
pub struct TurnRequest {
    /// Persisted user text.
    pub text: String,
    /// Model-facing content when it differs (string or content parts).
    pub content: Option<Value>,
    /// The platform's id of the message that started the turn (`None`: not a platform message).
    pub message_id: Option<String>,
    /// Wire events (`{"type", "payload"}`).
    pub events: UnboundedSender<Value>,
}

/// One turn's outcome.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnOutcome {
    pub final_response: Option<String>,
    /// `complete` | `error` | `interrupted`.
    pub status: String,
    pub error: Option<String>,
    /// The session id after the turn (changes after a compression rollover).
    pub session_id: String,
    pub usage: Option<Value>,
}

/// Out-of-band control of a running turn.
pub trait AgentControl: Send + Sync {
    fn interrupt(&self, message: Option<&str>);
    fn steer(&self, text: &str) -> bool;
    fn redirect(&self, text: &str) -> bool;
}

/// One live session's agent.
pub trait SessionAgent: Send {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome>;
    fn control(&self) -> Arc<dyn AgentControl>;
    fn session_id(&self) -> String;
    /// `/compress [focus]` outside a turn; `Ok(committed)`.
    fn compress(&mut self, _focus: Option<String>) -> BoxFut<'_, Result<bool, String>> {
        Box::pin(async { Err("compression is not available for this agent".to_string()) })
    }
    /// `/refine`: spawn the background memory/skills review now.
    fn refine(&mut self) -> Result<(), String> {
        Err("/refine is not available for this agent".to_string())
    }
    /// `/review [focus]` (`agent/review_engine.py::start_review`): the dispatch result and the
    /// future running the reviewer to its completion text (delivered back as a turn).
    fn review(&mut self, _focus: &str) -> Result<(Value, BoxFut<'static, String>), String> {
        Err("/review is not available for this agent".to_string())
    }
    /// `/btw` (`agent/side_question.py`): a detached answer over this agent's live conversation;
    /// `None` when the agent cannot fork (the owner answers from the stored transcript then).
    fn side_question(&self, _question: &str) -> Option<BoxFut<'static, Result<String, String>>> {
        None
    }
}

/// Builds agents.
pub type AgentFactory =
    Arc<dyn Fn(AgentSpec) -> BoxFut<'static, Result<Box<dyn SessionAgent>, String>> + Send + Sync>;

/// `YYYYMMDD_HHMMSS_<6 hex>` (upstream `new_session_id`).
pub fn new_session_id() -> String {
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let hex = uuid::Uuid::new_v4().simple().to_string();
    format!("{stamp}_{}", &hex[..6])
}
