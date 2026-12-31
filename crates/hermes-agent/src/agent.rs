//! The agent: one per session. Holds the transcript, provider runtime, tool surface, memory,
//! hooks and counters; [`Agent::run_turn`] (in `turn.rs`) drives one user turn.

use crate::EventSink;
use crate::control::Control;
use crate::event::{Event, UsagePayload};
use crate::hooks::{Hooks, HooksOptions};
use crate::persist;
use crate::prompt::{self, Clock, PromptInputs};
use crate::runtime::{ProviderRuntime, Secrets};
use crate::subagent::Subagents;
use hermes_core::Config;
use hermes_llm::Message;
use hermes_memory::{Memory, MemoryConfig};
use hermes_state::{NewSession, Store};
use hermes_tools::spec::{ApprovalPromptFn, AuxFn, ClarifyFn, JsonHook, MemoryHandle};
use hermes_tools::state::ToolState;
use hermes_tools::todo::TodoStore;
use hermes_tools::{Registry, ToolCtx, toolsets};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// `Hooks::fire` behind a `'static` event name and an explicit `Send` box, so callers' futures
/// stay provably `Send` (rust-lang/rust#102211 with the borrowed `&str` event).
pub(crate) trait HooksExt {
    fn fire_boxed(
        &self,
        event: &'static str,
        kw: serde_json::Map<String, Value>,
    ) -> futures::future::BoxFuture<'_, Vec<Value>>;
}

impl HooksExt for Hooks {
    fn fire_boxed(
        &self,
        event: &'static str,
        kw: serde_json::Map<String, Value>,
    ) -> futures::future::BoxFuture<'_, Vec<Value>> {
        Box::pin(self.fire(event, kw))
    }
}

/// Construction errors.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("{0}")]
    Resolve(#[from] hermes_llm::resolve::ResolveError),
    #[error("{0}")]
    Memory(String),
    #[error("{0}")]
    State(#[from] hermes_state::Error),
}

/// How an agent is built. `AgentOptions::new` gives upstream defaults; set fields as needed.
#[derive(Clone)]
pub struct AgentOptions {
    pub home: PathBuf,
    pub config: Arc<Config>,
    /// `state.db`; `None` with `persist` opens `<home>/state.db`.
    pub store: Option<Arc<Store>>,
    pub persist: bool,
    /// Resume this session (history and stored prompt are loaded); `None` mints a new id.
    pub session_id: Option<String>,
    /// Parent session (delegate children, compression continuations).
    pub parent_session_id: Option<String>,
    /// `cli`, `tui`, `telegram`, `discord`, `webhook`, `cron`, `api_server`, `subagent`, …
    pub platform: String,
    pub cwd: PathBuf,
    pub interactive: bool,
    pub gateway_session: bool,
    pub unattended: Option<&'static str>,
    /// `chat -q` single query.
    pub oneshot: bool,
    /// Provider / model overrides (`-p` / `-m`).
    pub provider: Option<String>,
    pub model: Option<String>,
    /// A fixed route (skips resolution; subagents with an explicit route, tests).
    pub runtime: Option<hermes_llm::resolve::Runtime>,
    /// `agent.max_turns` override.
    pub max_iterations: Option<u64>,
    /// Caller `system_message` (context tier).
    pub system_message: Option<String>,
    pub skip_context_files: bool,
    pub load_soul_identity: bool,
    pub skip_memory: bool,
    pub skip_background_review: bool,
    pub pass_session_id: bool,
    pub enabled_toolsets: Option<Vec<String>>,
    pub disabled_toolsets: Option<Vec<String>>,
    pub approval_prompt: Option<ApprovalPromptFn>,
    pub clarify: Option<ClarifyFn>,
    pub cron: Option<JsonHook>,
    pub registry: Option<Arc<Registry>>,
    pub tool_state: Option<Arc<ToolState>>,
    pub mcp: Option<Arc<hermes_mcp::McpManager>>,
    pub hooks: Option<Hooks>,
    pub accept_hooks: bool,
    /// Delegation depth (0 = top level).
    pub delegate_depth: u32,
    /// Unattended background-review fork.
    pub background_review: bool,
    /// Dispatch-side tool whitelist and its deny message (`{tool_name}` placeholder).
    pub tool_whitelist: Option<(HashSet<String>, String)>,
    /// Appended to the system prompt at request time, never persisted (subagent role prompt).
    pub ephemeral_system_prompt: Option<String>,
    /// Tools removed from this agent's surface (`DELEGATE_BLOCKED_TOOLS` for children).
    pub blocked_tools: Vec<String>,
    /// Multiplier on every retry/backoff wait (1.0 = upstream timing; tests use 0).
    pub retry_wait_scale: f64,
    /// Session launch override of `checkpoints.enabled` (`session.create {checkpoints: true}`,
    /// `--checkpoints`); `None` follows config.
    pub checkpoints: Option<bool>,
}

impl AgentOptions {
    pub fn new(
        home: impl Into<PathBuf>,
        config: Arc<Config>,
        platform: &str,
        cwd: impl Into<PathBuf>,
    ) -> Self {
        AgentOptions {
            home: home.into(),
            config,
            store: None,
            persist: true,
            session_id: None,
            parent_session_id: None,
            platform: platform.to_string(),
            cwd: cwd.into(),
            interactive: false,
            gateway_session: false,
            unattended: None,
            oneshot: false,
            provider: None,
            model: None,
            runtime: None,
            max_iterations: None,
            system_message: None,
            skip_context_files: false,
            load_soul_identity: true,
            skip_memory: false,
            skip_background_review: false,
            pass_session_id: false,
            enabled_toolsets: None,
            disabled_toolsets: None,
            approval_prompt: None,
            clarify: None,
            cron: None,
            registry: None,
            tool_state: None,
            mcp: None,
            hooks: None,
            accept_hooks: false,
            delegate_depth: 0,
            background_review: false,
            tool_whitelist: None,
            ephemeral_system_prompt: None,
            blocked_tools: Vec::new(),
            retry_wait_scale: 1.0,
            checkpoints: None,
        }
    }
}

/// Cumulative session usage (`session_*` counters).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub api_calls: u64,
    pub last_prompt_tokens: u64,
    pub cost_usd: Option<f64>,
    pub cost_status: Option<String>,
}

impl SessionUsage {
    pub fn payload(
        &self,
        model: &str,
        provider: &str,
        context_length: Option<u64>,
        compressions: u64,
    ) -> UsagePayload {
        let prompt = self.input_tokens + self.cache_read_tokens + self.cache_write_tokens;
        UsagePayload {
            input_tokens: Some(self.input_tokens),
            output_tokens: Some(self.output_tokens),
            cache_read_tokens: Some(self.cache_read_tokens),
            cache_write_tokens: Some(self.cache_write_tokens),
            prompt_tokens: Some(prompt),
            completion_tokens: Some(self.output_tokens),
            total_tokens: Some(prompt + self.output_tokens),
            reasoning_tokens: Some(self.reasoning_tokens),
            api_calls: Some(self.api_calls),
            last_prompt_tokens: Some(self.last_prompt_tokens),
            context_tokens: Some(self.last_prompt_tokens),
            context_length,
            compression_count: Some(compressions),
            cost_usd: self.cost_usd,
            model: Some(model.to_string()),
            provider: Some(provider.to_string()),
            ..Default::default()
        }
    }
}

/// Send `e` to the turn's event sink, if one is attached.
pub(crate) fn send(events: &Mutex<Option<EventSink>>, e: Event) {
    if let Some(tx) = events.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = tx.send(e);
    }
}

/// `new_session_id`: `YYYYMMDD_HHMMSS_<6 hex>` (box-local time).
pub fn new_session_id() -> String {
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let hex = uuid::Uuid::new_v4().simple().to_string();
    format!("{stamp}_{}", &hex[..6])
}

/// One agent = one session.
pub struct Agent {
    pub(crate) opts: AgentOptions,
    pub(crate) secrets: Secrets,
    pub(crate) session_id: String,
    pub(crate) session_row: bool,
    pub(crate) store: Option<Arc<Store>>,
    pub(crate) registry: Arc<Registry>,
    pub(crate) tool_state: Arc<ToolState>,
    pub(crate) todo: Arc<Mutex<TodoStore>>,
    pub(crate) memory: Option<Arc<Mutex<MemoryHandle>>>,
    pub(crate) memory_cfg: MemoryConfig,
    pub(crate) hooks: Hooks,
    pub(crate) provider: ProviderRuntime,
    pub(crate) pending_notice: Option<String>,
    pub(crate) turn_message: Option<String>,
    pub(crate) control: Arc<Control>,
    pub(crate) messages: Vec<Message>,
    /// `messages[..flushed]` are durable in the store.
    pub(crate) flushed: usize,
    /// `hermes_rs.agent.context_messages`.
    pub(crate) context_messages: Option<usize>,
    /// Requests carry `messages[window_start..]`; set at the start of a turn, so the prompt cache
    /// holds during it.
    pub(crate) window_start: usize,
    pub(crate) system_prompt: Option<String>,
    pub(crate) system_static: Option<String>,
    pub(crate) tool_defs: Vec<Value>,
    pub(crate) valid_tools: BTreeSet<String>,
    pub(crate) max_iterations: u64,
    pub(crate) user_turn_count: u64,
    pub(crate) turns_since_memory: u64,
    pub(crate) iters_since_skill: u64,
    pub(crate) memory_nudge_interval: u64,
    pub(crate) skill_nudge_interval: u64,
    pub(crate) usage: SessionUsage,
    pub(crate) compressor: Option<crate::compress::Compressor>,
    pub(crate) subagents: Arc<Subagents>,
    pub(crate) warmer: crate::keepalive::KeepAlive,
    pub(crate) events: Arc<Mutex<Option<EventSink>>>,
    pub(crate) context_length: Option<u64>,
    pub(crate) session_start: chrono::DateTime<chrono::FixedOffset>,
    /// Filesystem checkpoint manager (`checkpoints.*`; not a tool).
    pub(crate) checkpoints: Arc<hermes_tools::checkpoint::CheckpointManager>,
}

fn u64_at(config: &Config, path: &str, default: u64) -> u64 {
    match config.get(path) {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

/// `_resolve_turn_toolsets`: `platform_toolsets.<platform>` is the allowlist of a session without
/// its own toolsets, and `agent.disabled_toolsets` is subtracted from every session. Children and
/// forks clone the parent's options, so they never gain a tool the parent lacks.
fn apply_configured_toolsets(opts: &mut AgentOptions, registry: &Registry) {
    let config = &opts.config;
    let platform = match opts.platform.as_str() {
        "local" | "tui" | "desktop" | "tool" | "oneshot" => "cli",
        p => p,
    };
    // ponytail: without an explicit allowlist the session keeps every toolset; upstream narrows to
    // the platform's default bundle.
    if opts.enabled_toolsets.is_none()
        && config
            .get("platform_toolsets")
            .and_then(|p| p.get(platform))
            .is_some_and(|v| !v.is_null())
    {
        opts.enabled_toolsets = Some(
            toolsets::get_platform_tools(registry, &config.tree, &opts.home, platform, true)
                .into_iter()
                .collect(),
        );
    }
    let configured = config
        .get("agent.disabled_toolsets")
        .map(toolsets::parse_config_string_list)
        .unwrap_or_default();
    let disabled = opts.disabled_toolsets.get_or_insert_default();
    for name in configured {
        let name = name.trim();
        if !name.is_empty() && !disabled.iter().any(|d| d == name) {
            disabled.push(name.to_owned());
        }
    }
}

impl Agent {
    /// Build an agent (and resume `opts.session_id` when the store has it).
    pub async fn new(mut opts: AgentOptions) -> Result<Agent, AgentError> {
        let config = opts.config.clone();
        let secrets = Secrets::load(&opts.home);
        let store = match (&opts.store, opts.persist) {
            (Some(s), _) => Some(s.clone()),
            (None, true) => match Store::open(opts.home.join("state.db"), Default::default()) {
                Ok(s) => Some(Arc::new(s)),
                Err(e) => {
                    tracing::warn!("state.db unavailable, session will not be persisted: {e}");
                    None
                }
            },
            (None, false) => None,
        };
        opts.store = store.clone();
        let (provider, pending_notice) = match opts.runtime.clone() {
            Some(rt) => (ProviderRuntime::fixed(&config, rt)?, None),
            None => ProviderRuntime::resolve(
                &config,
                &secrets,
                &opts.home,
                opts.provider.as_deref(),
                opts.model.as_deref(),
            )?,
        };
        let registry = opts
            .registry
            .clone()
            .unwrap_or_else(|| Arc::new(Registry::new()));
        let tool_state = opts.tool_state.clone().unwrap_or_default();
        let hooks = opts.hooks.clone().unwrap_or_else(|| {
            Hooks::from_config(
                &config,
                &opts.home,
                HooksOptions {
                    accept_hooks: opts.accept_hooks,
                    interactive: opts.interactive && opts.platform == "cli",
                    safe_worker: false,
                },
            )
        });
        if opts.mcp.is_none() {
            opts.mcp = crate::mcp::shared(&config, &opts.home).await;
        }
        if let Some(mcp) = &opts.mcp {
            crate::mcp::register_tools(&registry, mcp);
        }
        apply_configured_toolsets(&mut opts, &registry);
        let memory_cfg = MemoryConfig::from_config(&config).map_err(AgentError::Memory)?;
        let session_id = opts.session_id.clone().unwrap_or_else(new_session_id);
        let max_iterations = opts
            .max_iterations
            .unwrap_or_else(|| crate::budget::max_turns_from_config(&config));
        let mut agent = Agent {
            secrets,
            session_id,
            session_row: false,
            store,
            registry,
            tool_state,
            todo: Arc::new(Mutex::new(TodoStore::default())),
            memory: None,
            memory_cfg,
            hooks,
            provider,
            pending_notice,
            turn_message: None,
            control: Control::new(),
            messages: Vec::new(),
            flushed: 0,
            system_prompt: None,
            system_static: None,
            tool_defs: Vec::new(),
            valid_tools: BTreeSet::new(),
            max_iterations,
            user_turn_count: 0,
            turns_since_memory: 0,
            iters_since_skill: 0,
            context_messages: config.context_messages(),
            window_start: 0,
            memory_nudge_interval: u64_at(&config, "memory.nudge_interval", 10),
            skill_nudge_interval: u64_at(&config, "skills.creation_nudge_interval", 10),
            usage: SessionUsage::default(),
            compressor: None,
            subagents: Arc::new(Subagents::default()),
            warmer: Default::default(),
            events: Arc::new(Mutex::new(None)),
            context_length: None,
            session_start: chrono::Local::now().fixed_offset(),
            checkpoints: Arc::new({
                let mut m =
                    hermes_tools::checkpoint::CheckpointManager::from_config(&config, &opts.home);
                if opts.checkpoints == Some(true) {
                    m.enabled = true;
                }
                m
            }),
            opts,
        };
        let ctx_len = crate::compaction::context_length(&config, agent.provider.model());
        agent.context_length = Some(ctx_len);
        agent.compressor = crate::compaction::compressor_for(&config, &agent.provider, ctx_len);
        if !agent.opts.skip_memory && agent.memory_cfg.tool_available() {
            match Memory::open(&agent.opts.home, &agent.memory_cfg) {
                Ok(memory) => {
                    let gate = Box::new(hermes_tools::approval::write_approval::memory_write_gate(
                        &agent.tool_ctx(false),
                    ));
                    agent.memory = Some(Arc::new(Mutex::new(MemoryHandle { memory, gate })));
                }
                Err(e) => tracing::warn!("memory unavailable: {e}"),
            }
        }
        agent.refresh_tools();
        if let (Some(store), Some(sid)) = (&agent.store, agent.opts.session_id.clone()) {
            let (history, prompt) = persist::load_history(store, &sid).await?;
            if !history.is_empty() || prompt.is_some() {
                agent.session_row = true;
            }
            agent.flushed = history.len();
            agent.messages = history;
            agent.restore_system_prompt(prompt);
            agent.hydrate_counters();
        }
        Ok(agent)
    }

    /// The session id this agent writes to (changes after a non-in-place compression).
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Cross-task control (interrupt / steer / redirect).
    pub fn control(&self) -> Arc<Control> {
        self.control.clone()
    }

    /// The live transcript (no system row).
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// The assembled system prompt (after the first turn).
    pub fn system_prompt(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    pub fn usage(&self) -> &SessionUsage {
        &self.usage
    }

    pub fn model(&self) -> &str {
        self.provider.model()
    }

    pub fn provider_name(&self) -> &str {
        self.provider.provider()
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    pub(crate) fn emit(&self, e: Event) {
        send(&self.events, e);
    }

    pub(crate) fn status(&self, kind: &str, text: impl Into<String>) {
        self.emit(Event::StatusUpdate {
            kind: kind.into(),
            text: text.into(),
        });
    }

    /// `_hydrate_from_history`: nudge counters from a resumed transcript.
    fn hydrate_counters(&mut self) {
        let prior = self.messages.iter().filter(|m| m.role == "user").count() as u64;
        if prior > 0 {
            self.user_turn_count = prior;
            if self.memory_nudge_interval > 0 && self.turns_since_memory == 0 {
                self.turns_since_memory = prior % self.memory_nudge_interval;
            }
        }
        let todos = self
            .messages
            .iter()
            .rev()
            .find_map(crate::turn::todo_snapshot);
        if let Some((todos, rev)) = todos {
            let _ = self
                .todo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .restore(&todos, &rev);
        }
    }

    /// Tool definitions for this session (`get_tool_definitions` + memory schema per backend).
    pub(crate) fn refresh_tools(&mut self) {
        let ctx = self.tool_ctx(false);
        let mut defs = self.registry.tool_definitions(
            &ctx,
            self.opts.enabled_toolsets.as_deref(),
            self.opts.disabled_toolsets.as_deref(),
            true,
        );
        let schema = self
            .memory
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).memory.schema());
        let no_delegate =
            self.opts.delegate_depth >= crate::subagent::max_spawn_depth(&self.opts.config);
        defs.retain_mut(|d| {
            let Some(name) = d.pointer("/function/name").and_then(Value::as_str) else {
                return true;
            };
            let keep = match name {
                "memory" => schema.is_some(),
                "delegate_task" => !no_delegate,
                _ => true,
            } && !self.opts.blocked_tools.iter().any(|b| b == name)
                // a denylist entry may also name a single tool (`web_search`)
                && !self.opts.disabled_toolsets.iter().flatten().any(|d| d == name);
            if keep && name == "memory" {
                d["function"] = schema.clone().unwrap_or_default();
            }
            keep
        });
        self.valid_tools = defs
            .iter()
            .filter_map(|d| {
                d.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        self.tool_defs = defs;
    }

    /// The per-call tool context (hooks wired).
    /// `_session_init_model_config` carried through `with_session_yolo(…, session_key)`: a live
    /// `/yolo` bypass of `session_key` rides into the session row being created.
    pub(crate) fn session_model_config(&self, session_key: &str) -> Option<hermes_state::Record> {
        let init = (self.opts.delegate_depth > 0)
            .then_some(self.opts.parent_session_id.as_ref())
            .flatten()
            .map(|p| serde_json::json!({"_delegate_from": p}));
        match hermes_tools::approval::yolo::with_session_yolo(init, session_key) {
            Some(serde_json::Value::Object(m)) => Some(m),
            _ => None,
        }
    }

    /// Names the platform message the next turns answer ([`ToolCtx::message_id`]).
    pub fn set_turn_message(&mut self, id: Option<String>) {
        self.turn_message = id;
    }

    pub(crate) fn tool_ctx(&self, with_hooks: bool) -> ToolCtx {
        let mut ctx = ToolCtx::new(
            self.opts.config.clone(),
            self.opts.home.clone(),
            self.opts.cwd.clone(),
        );
        ctx.session_id = self.session_id.clone();
        ctx.task_id = self.session_id.clone();
        ctx.platform = self.opts.platform.clone();
        ctx.message_id = self.turn_message.clone();
        ctx.interactive = self.opts.interactive;
        ctx.gateway_session = self.opts.gateway_session;
        ctx.unattended = self.opts.unattended;
        ctx.background_review = self.opts.background_review;
        ctx.delegate_depth = self.opts.delegate_depth;
        ctx.model = self.provider.model().to_string();
        ctx.state = self.tool_state.clone();
        ctx.todo = self.todo.clone();
        ctx.memory = self.memory.clone();
        ctx.store = self.store.clone();
        ctx.clarify = self.opts.clarify.clone();
        ctx.approval_prompt = self.opts.approval_prompt.clone();
        ctx.cron_run = self.opts.cron.clone();
        ctx.checkpoints = Some(self.checkpoints.clone());
        if with_hooks {
            ctx.aux = Some(self.aux_fn());
            ctx.delegate = Some(crate::subagent::delegate_hook(self));
        }
        ctx
    }

    /// Auxiliary-LLM hook for tools (`call_llm(task=…)`), routed with the main runtime as `main`.
    pub(crate) fn aux_fn(&self) -> AuxFn {
        let config = self.opts.config.clone();
        let secrets = self.secrets.clone();
        let home = self.opts.home.display().to_string();
        let main = self.provider.active.runtime.clone();
        Arc::new(move |call: hermes_tools::spec::AuxCall| {
            let (config, secrets, home, main) =
                (config.clone(), secrets.clone(), home.clone(), main.clone());
            Box::pin(async move {
                let req = hermes_llm::auxiliary::AuxRequest {
                    messages: call
                        .messages
                        .into_iter()
                        .filter_map(|m| serde_json::from_value(m).ok())
                        .collect(),
                    max_tokens: call.max_tokens.map(u64::from),
                    temperature: call.temperature,
                    extra_body: call.extra_body,
                    ..Default::default()
                };
                crate::runtime::aux_call(
                    &config,
                    &secrets,
                    &home,
                    &call.task,
                    &Default::default(),
                    Some(&main),
                    &req,
                )
                .await
                .map(|r| hermes_llm::auxiliary::extract_content_or_reasoning(&r.message, None))
                .map_err(|e| e.to_string())
            })
        })
    }

    /// `_restore_or_build_system_prompt` (restore half): reuse the stored prompt when its runtime
    /// block names this cwd.
    fn restore_system_prompt(&mut self, stored: Option<String>) {
        let Some(p) = stored.filter(|p| !p.is_empty()) else {
            return;
        };
        let cwd = self.opts.cwd.display().to_string();
        match prompt::runtime_host_value(&p, "Current working directory") {
            Some(c) if c != cwd => {
                tracing::info!("stored system prompt was built for {c}; rebuilding for {cwd}");
            }
            _ => self.system_prompt = Some(p),
        }
    }

    /// Build (or rebuild) the system prompt from the current state.
    pub(crate) fn build_system_prompt(&mut self) -> Vec<String> {
        let config = self.opts.config.clone();
        let env = |k: &str| self.secrets.get(k);
        let clock = Clock::current(&config, &env);
        let memory_blocks = self
            .memory
            .as_ref()
            .map(|m| {
                m.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .memory
                    .prompt_blocks()
            })
            .unwrap_or_default();
        let skills_index = if ["skills_list", "skill_view", "skill_manage"]
            .iter()
            .any(|t| self.valid_tools.contains(*t))
        {
            let ctx = self.tool_ctx(false);
            let env = hermes_tools::skills::util::Env::from_ctx(&ctx);
            let tools: HashSet<String> = self.valid_tools.iter().cloned().collect();
            let toolsets: HashSet<String> = self
                .valid_tools
                .iter()
                .filter_map(|t| self.registry.toolset_for_tool(t))
                .collect();
            hermes_tools::skills::index::build_skills_system_prompt(
                &env,
                &hermes_tools::skills::index::IndexOptions {
                    available_tools: Some(&tools),
                    available_toolsets: Some(&toolsets),
                    compact_categories: &[],
                    oneshot: self.opts.oneshot,
                },
            )
        } else {
            String::new()
        };
        let root = self
            .store
            .as_ref()
            .and_then(|s| s.get_conversation_root(&self.session_id).ok());
        let model = self.provider.primary.runtime.model.clone();
        let provider = self
            .provider
            .primary
            .runtime
            .effective_provider()
            .to_string();
        let (memory_enabled, user_enabled) = (
            self.memory_cfg.memory_enabled,
            self.memory_cfg.user_profile_enabled,
        );
        let inputs = PromptInputs {
            config: &config,
            home: &self.opts.home,
            context_cwd: Some(&self.opts.cwd),
            runtime_cwd: &self.opts.cwd,
            platform: &self.opts.platform,
            model: &model,
            provider: &provider,
            session_id: &self.session_id,
            root_session_id: root.as_deref(),
            pass_session_id: self.opts.pass_session_id,
            tools: &self.valid_tools,
            system_message: self.opts.system_message.as_deref(),
            skip_context_files: self.opts.skip_context_files,
            load_soul_identity: self.opts.load_soul_identity,
            oneshot: self.opts.oneshot,
            context_length: self.context_length,
            memory_blocks: &memory_blocks,
            memory_enabled,
            user_profile_enabled: user_enabled,
            skills_index: &skills_index,
            clock: &clock,
            session_start: Some(self.session_start),
            env: &env,
        };
        let built = prompt::build(&inputs);
        self.system_static = Some(built.stable.clone());
        self.system_prompt = Some(built.to_string());
        built.warnings
    }

    /// `invalidate_system_prompt`: memory reloads from disk; the next turn rebuilds.
    pub(crate) fn invalidate_system_prompt(&mut self) {
        self.system_prompt = None;
        self.system_static = None;
        if let Some(m) = &self.memory {
            let _ = m.lock().unwrap_or_else(|e| e.into_inner()).memory.reload();
        }
    }

    /// Create the session row once (after the prompt exists, so it is never stored NULL).
    pub(crate) async fn ensure_session_row(&mut self) {
        if self.session_row {
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        let model_config = self.session_model_config(&self.session_id);
        let row = NewSession {
            id: self.session_id.clone(),
            source: self.opts.platform.clone(),
            model: Some(self.provider.model().to_string()),
            model_config,
            system_prompt: self.system_prompt.clone(),
            parent_session_id: self.opts.parent_session_id.clone(),
            cwd: Some(self.opts.cwd.display().to_string()),
            ..Default::default()
        };
        match persist::ensure_session(&store, row).await {
            Ok(()) => self.session_row = true,
            Err(e) => tracing::warn!(
                "Turn-start session row creation failed for session={}: {e}",
                self.session_id
            ),
        }
    }

    /// Append every unflushed, non-scaffolding message (`_flush_messages_to_session_db`).
    pub(crate) async fn flush(&mut self) -> bool {
        let Some(store) = self.store.clone() else {
            self.flushed = self.messages.len();
            return true;
        };
        self.flushed = self.flushed.min(self.messages.len());
        self.ensure_session_row().await;
        let rows: Vec<_> = self.messages[self.flushed..]
            .iter()
            .filter(|m| !persist::is_ephemeral(m))
            .map(persist::to_record)
            .collect();
        match persist::append(&store, &self.session_id, rows).await {
            Ok(_) => {
                self.flushed = self.messages.len();
                true
            }
            Err(e) => {
                tracing::warn!(
                    "Incremental persistence failed for session={}: {e}",
                    self.session_id
                );
                false
            }
        }
    }
}
