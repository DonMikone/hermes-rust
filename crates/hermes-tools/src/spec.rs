//! Static tool table entry, per-call context and the hooks the agent/UI layers plug in.
//! No trait objects for tools: every built-in tool is one `ToolSpec`; MCP/plugin tools are
//! [`DynamicTool`] entries handed to the registry at runtime.

use futures::future::BoxFuture;
use hermes_core::Config;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::state::ToolState;
use crate::todo::TodoStore;

/// Tool output: the string the model sees (upstream tools return JSON strings). `Err` is an
/// exception text; dispatch wraps it as `Tool execution failed: …`.
pub type ToolResult = Result<String, String>;

/// Async JSON-in/JSON-string-out hook (delegate, cron, dynamic tools).
pub type JsonHook = Arc<dyn Fn(ToolCtx, Value) -> BoxFuture<'static, ToolResult> + Send + Sync>;

/// Human approval prompt: payload (command, description, pattern_keys, allow_permanent, …) →
/// the user's choice (`once`|`session`|`always`|`deny`|anything else).
pub type ApprovalPromptFn = Arc<dyn Fn(Value) -> BoxFuture<'static, String> + Send + Sync>;

/// One auxiliary-model call (`agent.auxiliary_client.call_llm` with a task name).
#[derive(Debug, Clone, Default)]
pub struct AuxCall {
    /// Auxiliary task (`session_search`, `approval`, `web_extract`, …).
    pub task: String,
    pub messages: Vec<Value>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub extra_body: Map<String, Value>,
}

/// Auxiliary LLM hook: returns the assistant text.
pub type AuxFn = Arc<dyn Fn(AuxCall) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// One normalized clarify question as the UI receives it (upstream dict shape).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ClarifyQuestion {
    /// `q<index>`: the key the UI answers under.
    pub qid: String,
    pub question: String,
    /// Display choices (first one suffixed ` (Recommended)`); `None` = open-ended.
    pub choices: Option<Vec<String>>,
    /// Bare choices as offered.
    pub choices_offered: Option<Vec<String>>,
    pub multi_select: bool,
}

/// What the UI returns for a clarify batch.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClarifyReply {
    /// `qid` → raw answer: a choice label (possibly with ` (Recommended)`), typed text, a list
    /// or JSON-array string for multi-select; `null`/`""` = skipped. Missing qid = unanswered.
    pub answers: Map<String, Value>,
    /// `submitted` | `cancelled` | `timed_out` | `undelivered`.
    pub outcome: String,
    pub notice: Option<String>,
}

/// Clarify hook wired by the CLI/TUI/gateway. `Err` = the UI failed (`Failed to get user input`).
pub type ClarifyFn = Arc<
    dyn Fn(Vec<ClarifyQuestion>) -> BoxFuture<'static, Result<ClarifyReply, String>> + Send + Sync,
>;

/// Memory backend handle plus its write-approval gate.
pub struct MemoryHandle {
    pub memory: hermes_memory::Memory,
    pub gate: Box<dyn hermes_memory::WriteGate + Send>,
}

/// Per-call context handed to schema builders, checks and handlers. Cheap to clone (Arcs).
#[derive(Clone)]
pub struct ToolCtx {
    pub config: Arc<Config>,
    pub home: PathBuf,
    pub session_id: String,
    /// Upstream `task_id`: keys terminal env, file-read tracking, process ownership.
    pub task_id: String,
    /// `cli`, `tui`, `telegram`, `discord`, `webhook`, `api_server`, `cron`, ...
    pub platform: String,
    /// The platform message this turn answers.
    pub message_id: Option<String>,
    pub cwd: PathBuf,
    /// A human is at a CLI/TUI prompt (`HERMES_INTERACTIVE`).
    pub interactive: bool,
    /// Messaging-gateway session (`HERMES_GATEWAY_SESSION`).
    pub gateway_session: bool,
    /// `cron` | `single_query` when no human is present (`HERMES_CRON_SESSION`, …).
    pub unattended: Option<&'static str>,
    /// Unattended background-review fork (memory/skill writes are staged).
    pub background_review: bool,
    /// Delegation depth (0 = top-level agent).
    pub delegate_depth: u32,
    /// Main model id (V4A `patch` advertising, aux defaults).
    pub model: String,
    /// Process-wide tool state (terminals, processes, read tracking, caches).
    pub state: Arc<ToolState>,
    /// The agent's todo list.
    pub todo: Arc<Mutex<TodoStore>>,
    pub memory: Option<Arc<Mutex<MemoryHandle>>>,
    /// `state.db` for session_search.
    pub store: Option<Arc<hermes_state::Store>>,
    pub clarify: Option<ClarifyFn>,
    pub approval_prompt: Option<ApprovalPromptFn>,
    pub aux: Option<AuxFn>,
    /// `delegate_task` executor (hermes-agent).
    pub delegate: Option<JsonHook>,
    /// Run a cron job now (`cronjob_manage action=run`): args `{job_id, prompt}` → the
    /// `{"claimed", "success", "error"}` JSON of the fire. `None` queues it for the next tick.
    pub cron_run: Option<JsonHook>,
    /// Delivery routing of this conversation (`HERMES_SESSION_PLATFORM`/`CHAT_ID`/`CHAT_NAME`/
    /// `THREAD_ID`/`USER_ID`/`SCOPE_ID` → `platform`, `chat_id`, ...); in a cron run the run's own
    /// delivery target (`HERMES_CRON_AUTO_DELIVER_*`).
    pub origin: Option<Map<String, Value>>,
    /// Who started this turn when Hermes did (`kanban_wake`|`process_notification`|
    /// `delegation_result`; upstream `bound_turn_origin`): approvals.unattended_mode applies.
    pub turn_origin: Option<String>,
    /// A `-q` run started by a Hermes turn, not a person (remote-VCS writes refused).
    pub hermes_launched: bool,
    /// Filesystem checkpoints taken before file-mutating calls (`agent._checkpoint_mgr`).
    pub checkpoints: Option<Arc<crate::checkpoint::CheckpointManager>>,
}

impl ToolCtx {
    /// A context with no hooks (tests, CLI introspection).
    pub fn new(config: Arc<Config>, home: PathBuf, cwd: PathBuf) -> Self {
        ToolCtx {
            config,
            home,
            session_id: String::new(),
            task_id: "default".into(),
            platform: "cli".into(),
            message_id: None,
            cwd,
            interactive: false,
            gateway_session: false,
            unattended: None,
            background_review: false,
            delegate_depth: 0,
            model: String::new(),
            state: Arc::new(ToolState::default()),
            todo: Arc::new(Mutex::new(TodoStore::default())),
            memory: None,
            store: None,
            clarify: None,
            approval_prompt: None,
            aux: None,
            delegate: None,
            cron_run: None,
            origin: None,
            turn_origin: None,
            hermes_launched: false,
            checkpoints: None,
        }
    }
}

/// A built-in tool.
#[derive(Clone, Copy)]
pub struct ToolSpec {
    pub name: &'static str,
    pub toolset: &'static str,
    pub schema: fn(&ToolCtx) -> Value,
    pub check: fn(&ToolCtx) -> bool,
    pub handler: fn(ToolCtx, Value) -> BoxFuture<'static, ToolResult>,
    /// Per-result spill threshold (`max_result_size_chars`); `None` = default, `Some(inf)` = never.
    pub max_result_size_chars: Option<f64>,
    /// Arguments accepted but not advertised (`compat_args`).
    pub compat_args: &'static [&'static str],
    /// Required arguments the handler reports itself (`self_checked_args`).
    pub self_checked_args: &'static [&'static str],
}

/// A runtime tool (MCP server, plugin): owned schema and an async call closure.
#[derive(Clone)]
pub struct DynamicTool {
    pub name: String,
    pub toolset: String,
    /// `{name, description, parameters}`.
    pub schema: Value,
    pub call: JsonHook,
    pub max_result_size_chars: Option<f64>,
}
