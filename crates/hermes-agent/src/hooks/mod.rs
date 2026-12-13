//! Shell hooks and outbound webhooks for every hook event (`agent/shell_hooks.py`,
//! `agent/outbound_webhooks.py`, `agent/hook_output_spill.py`, the `invoke_hook` dispatch of
//! `hermes_cli/plugins*.py`). Python plugins are out of scope, so the callbacks per event are the
//! consented `hooks:` entries plus the `hooks.outbound` targets.
//!
//! Fire sites pass the upstream kwargs (in upstream order) as a JSON map; `tool_name`, `args`,
//! `session_id`, `parent_session_id` become top-level payload keys, everything else `extra`.

mod consent;
mod evaluate;
mod outbound;
mod payload;
mod spawn;
mod spec;
mod spill;
mod split;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use hermes_core::Config;
use serde_json::{Map, Value, json};
use tracing::{info, warn};

pub use consent::{
    allowlist_entry_for, allowlist_path, allowlisted_pairs, locked_update, read_allowlist,
    record_approval, revoke, save_allowlist, script_is_executable, script_mtime_iso,
};
pub use evaluate::{SpawnResult, evaluate_result, parse_response};
pub use outbound::{
    Delivery, WebhookTarget, build_delivery, hmac_sha256_hex, iter_configured_targets,
    parse_single_target,
};
pub use payload::{Payload, py_dumps, serialize_payload};
pub use spawn::spawn;
pub use spec::{ShellHookSpec, ToolMatcher, parse_hooks, parse_single_entry};
pub use spill::{SpillConfig, spill_dir, spill_if_oversized};
pub use split::{split_command, split_command_line};

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
pub const MAX_TIMEOUT_SECONDS: u64 = 300;
pub const ALLOWLIST_FILENAME: &str = "shell-hooks-allowlist.json";
pub const DEFAULT_BLOCK_MESSAGE: &str = "Blocked by shell hook.";
/// Exit code that blocks a `pre_tool_call` independent of stdout (Claude Code / Cursor).
pub const BLOCK_EXIT_CODE: i32 = 2;
pub const STDERR_MESSAGE_LIMIT: usize = 400;
/// Events whose block directive is honored; exit-2 blocking and `fail_closed` apply only here.
pub const BLOCKING_EVENTS: &[&str] = &["pre_tool_call"];
/// Events whose `matcher` is honored.
pub const TOOL_EVENTS: &[&str] = &["on_tool_start", "post_tool_call", "pre_tool_call"];
/// `hermes_cli/middleware.py::OBSERVER_SCHEMA_VERSION`.
pub const OBSERVER_SCHEMA_VERSION: &str = "hermes.observer.v1";

/// `hermes_cli/plugins.py::VALID_HOOKS` (sorted).
pub const VALID_HOOKS: &[&str] = &[
    "agent_loop_stopped",
    "api_request_error",
    "gateway_platform_event",
    "kanban_task_blocked",
    "kanban_task_claimed",
    "kanban_task_completed",
    "on_human_input_request",
    "on_human_input_resolved",
    "on_interim_message",
    "on_kanban_dispatch_tick",
    "on_kanban_task_updated",
    "on_kanban_worker_exited",
    "on_kanban_worker_spawned",
    "on_kanban_worker_stale_claim",
    "on_room_member_activity",
    "on_session_delete",
    "on_session_end",
    "on_session_finalize",
    "on_session_open",
    "on_session_prompt",
    "on_session_prompt_settled",
    "on_session_reset",
    "on_session_start",
    "on_skill_lifecycle",
    "on_stream_delta",
    "on_stream_end",
    "on_stream_start",
    "on_tool_start",
    "post_api_request",
    "post_approval_response",
    "post_auxiliary_call",
    "post_compaction",
    "post_curator_run",
    "post_gateway_admission",
    "post_llm_call",
    "post_tool_call",
    "pre_api_request",
    "pre_approval_request",
    "pre_auxiliary_call",
    "pre_command",
    "pre_gateway_dispatch",
    "pre_llm_call",
    "pre_tool_call",
    "pre_transcription",
    "pre_verify",
    "subagent_start",
    "subagent_stop",
    "transform_api_error_classification",
    "transform_llm_output",
    "transform_terminal_output",
    "transform_tool_result",
];

/// Python-plugin-only events: a shell hook has no channel for their directive.
pub const SHELL_UNSUPPORTED_HOOKS: &[&str] = &["transform_api_error_classification"];

/// Events run under `plugins.hook_callback_timeout` (`_HOOK_TIMEOUT_BOUNDED_HOOKS` + fail-closed).
const BOUNDED_HOOKS: &[&str] = &[
    "on_tool_start",
    "post_tool_call",
    "transform_terminal_output",
    "transform_tool_result",
    "transform_llm_output",
    "pre_llm_call",
    "post_llm_call",
    "pre_api_request",
    "post_api_request",
    "api_request_error",
    "pre_auxiliary_call",
    "post_auxiliary_call",
    "pre_verify",
    "on_session_start",
    "on_session_end",
    "on_session_open",
    "post_gateway_admission",
    "pre_command",
    "post_compaction",
    "pre_tool_call",
];
const HOOK_CALLBACK_TIMEOUT_SECS: f64 = 30.0;
const MAX_HOOK_CALLBACK_TIMEOUT_SECS: f64 = 600.0;
const HOOK_TIMEOUT_SUPPRESSION: Duration = Duration::from_secs(60);
const HOOK_MAX_ABANDONED_WORKERS: usize = 3;
pub const PRE_TOOL_CALL_TIMEOUT_BLOCK_MESSAGE: &str =
    "pre_tool_call plugin callback timed out or is still running";
const TRUTHY: [&str; 4] = ["1", "true", "yes", "on"];

/// `utils.env_var_enabled`.
fn env_enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| TRUTHY.contains(&v.trim().to_lowercase().as_str()))
}

/// Fail-closed message when the human gate errored (`_resolve_block_from_details`).
pub fn approval_gate_failed_message(tool: &str) -> String {
    format!("BLOCKED: plugin approval gate failed for {tool}")
}

/// Fail-closed message when the human gate denied without a message.
pub fn approval_required_message(tool: &str) -> String {
    format!("BLOCKED: plugin approval required for {tool}")
}

/// How a process registers hooks.
#[derive(Debug, Clone, Copy, Default)]
pub struct HooksOptions {
    /// `--accept-hooks` for this registration.
    pub accept_hooks: bool,
    /// Foreground CLI only: ask at the terminal for hooks not yet allowlisted.
    pub interactive: bool,
    /// Safe worker (cron safe mode): no user-configured code at all.
    pub safe_worker: bool,
}

/// `pre_tool_call` verdict.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum PreToolAction {
    #[default]
    None,
    /// Veto; the message becomes the tool result.
    Block(String),
    /// Escalate to the human-approval gate (`rule_key` defaults to the tool name there).
    Approve {
        message: Option<String>,
        rule_key: Option<String>,
    },
}

/// Aggregated `pre_tool_call` directives (`_get_pre_tool_call_directive_details`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PreToolDecision {
    pub action: PreToolAction,
    /// Original args with every `modify` shallow-merged in order; `None` when no hook modified.
    pub modified_args: Option<Map<String, Value>>,
}

/// Aggregated `pre_llm_call` results (`_collect_pre_llm_call_context`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PreLlm {
    /// Stripped block messages, in order (the turn ends before inference when non-empty).
    pub blocks: Vec<String>,
    /// Context pieces (each spilled when oversized) joined with `\n\n`; inject into the user message.
    pub context: String,
}

struct Registered {
    id: u64,
    spec: ShellHookSpec,
}

impl Registered {
    fn key(&self) -> (&str, Option<&str>, &str) {
        (
            &self.spec.event,
            self.spec.matcher.matcher.as_deref(),
            &self.spec.command,
        )
    }
}

#[derive(Default)]
struct Registry {
    shell: Vec<Arc<Registered>>,
    outbound: Vec<(String, Arc<WebhookTarget>)>,
    /// Launch `--accept-hooks` approvals the allowlist does not hold yet.
    launch_consent: HashSet<(String, String)>,
    skip_logged: HashSet<(String, String)>,
    removal_logged: bool,
    callback_timeout: f64,
    spill: SpillConfig,
    next_id: u64,
}

#[derive(Default)]
struct Gate {
    suppressed_until: HashMap<u64, Instant>,
    running: HashSet<(u64, Option<String>)>,
    abandoned: HashMap<u64, HashSet<Option<String>>>,
}

struct Inner {
    home: PathBuf,
    profile: String,
    safe_worker: bool,
    process_accept: AtomicBool,
    /// Multiplex hosting is on: hook children get a secret-scrubbed env.
    scrub_secrets: AtomicBool,
    reg: RwLock<Registry>,
    gate: Mutex<Gate>,
    outbound: outbound::Outbound,
}

/// The hooks of one Hermes home. Cheap to clone.
#[derive(Clone)]
pub struct Hooks(Arc<Inner>);

/// `get_active_profile_name` for `home`: `default`, `<name>` under `profiles/`, else `custom`.
pub(crate) fn profile_name(home: &Path) -> String {
    let r = hermes_core::home::Resolver::process();
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let home = canon(home);
    if home == canon(&r.default_root()) {
        return "default".into();
    }
    match home.strip_prefix(canon(&r.profiles_root())) {
        Ok(rel) if rel.components().count() == 1 => rel.to_string_lossy().into_owned(),
        _ => "custom".into(),
    }
}

/// `secret_scope.is_multiplex_active()`: `GATEWAY_MULTIPLEX_PROFILES` (recognized token) >
/// `gateway.multiplex_profiles` (same rule as `hermes_gateway::multiplex::multiplex_enabled`,
/// which this crate cannot depend on).
fn multiplex_active(cfg: &Config) -> bool {
    let token = |s: &str| match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "y" => Some(true),
        "0" | "false" | "no" | "off" | "n" => Some(false),
        _ => None,
    };
    if let Some(v) = std::env::var("GATEWAY_MULTIPLEX_PROFILES")
        .ok()
        .as_deref()
        .and_then(token)
    {
        return v;
    }
    match cfg.get("gateway.multiplex_profiles") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => token(s).unwrap_or(false),
        _ => false,
    }
}

fn resolve_callback_timeout(tree: &Value) -> f64 {
    let Some(v) = tree
        .get("plugins")
        .and_then(|p| p.get("hook_callback_timeout"))
        .filter(|v| !v.is_null())
    else {
        return HOOK_CALLBACK_TIMEOUT_SECS;
    };
    let t = match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match t {
        None => {
            warn!(
                "plugins.hook_callback_timeout is not a number; using default {HOOK_CALLBACK_TIMEOUT_SECS}s"
            );
            HOOK_CALLBACK_TIMEOUT_SECS
        }
        Some(t) if t < 0.0 => {
            warn!(
                "plugins.hook_callback_timeout={t} is negative; using default {HOOK_CALLBACK_TIMEOUT_SECS}s"
            );
            HOOK_CALLBACK_TIMEOUT_SECS
        }
        Some(t) if t > MAX_HOOK_CALLBACK_TIMEOUT_SECS => {
            warn!(
                "plugins.hook_callback_timeout={t} exceeds max {MAX_HOOK_CALLBACK_TIMEOUT_SECS}s; clamping"
            );
            MAX_HOOK_CALLBACK_TIMEOUT_SECS
        }
        Some(t) => t,
    }
}

/// Configured hooks, or `None` when this process must run none (safe worker / safe mode / no config).
fn hook_specs(tree: &Value, safe_worker: bool) -> Option<(Vec<ShellHookSpec>, bool)> {
    if safe_worker || !tree.is_object() {
        return None;
    }
    if env_enabled("HERMES_SAFE_MODE") {
        info!("HERMES_SAFE_MODE=1 — shell-hook registration skipped");
        return None;
    }
    Some(parse_hooks(tree.get("hooks")))
}

/// Parse config hooks without registering (`hermes hooks list` / doctor).
pub fn iter_configured_hooks(cfg: &Config) -> Vec<ShellHookSpec> {
    parse_hooks(cfg.tree.get("hooks")).0
}

/// Any truthy opt-in: explicit arg, `HERMES_ACCEPT_HOOKS`, `hooks_auto_accept` (bool or truthy string).
fn config_accepts(tree: &Value) -> bool {
    if env_enabled("HERMES_ACCEPT_HOOKS") {
        return true;
    }
    match tree.get("hooks_auto_accept") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => TRUTHY.contains(&s.trim().to_lowercase().as_str()),
        _ => false,
    }
}

impl Hooks {
    /// Register every configured, consented shell hook and every outbound webhook for `home`.
    /// Not-allowlisted hooks are skipped with a warning unless an opt-in is in force or (only with
    /// `opts.interactive`) the user approves at the TTY prompt.
    pub fn from_config(cfg: &Config, home: &Path, opts: HooksOptions) -> Hooks {
        let hooks = Hooks(Arc::new(Inner {
            home: home.to_path_buf(),
            profile: profile_name(home),
            safe_worker: opts.safe_worker,
            process_accept: AtomicBool::new(false),
            scrub_secrets: AtomicBool::new(multiplex_active(cfg)),
            reg: RwLock::new(Registry {
                callback_timeout: resolve_callback_timeout(&cfg.tree),
                spill: SpillConfig::from_tree(&cfg.tree),
                ..Registry::default()
            }),
            gate: Mutex::default(),
            outbound: outbound::Outbound::default(),
        }));
        let Some((specs, _)) = hook_specs(&cfg.tree, opts.safe_worker) else {
            return hooks;
        };
        let accept = opts.accept_hooks || config_accepts(&cfg.tree);
        let mut allowed = allowlisted_pairs(home);
        let mut consented = Vec::new();
        for spec in specs {
            if hooks.consented(&spec, accept, &mut allowed, opts.interactive) {
                consented.push(spec);
            } else {
                warn!(
                    "shell hook for {} ({}) not allowlisted in {} — skipped. Use --accept-hooks / \
                     HERMES_ACCEPT_HOOKS=1 / hooks_auto_accept: true, or approve it at a CLI prompt \
                     for this profile.",
                    spec.event,
                    spec.command,
                    allowlist_path(home).display()
                );
            }
        }
        {
            let mut reg = hooks.write();
            wire(&mut reg, consented);
            for t in iter_configured_targets(&cfg.tree) {
                let t = Arc::new(t);
                for ev in &t.events {
                    if reg.outbound.iter().any(|(e, x)| e == ev && x.url == t.url) {
                        continue;
                    }
                    info!(
                        "outbound webhook registered: {ev} -> {} (matcher={:?}, timeout={}s)",
                        t.label(),
                        t.matcher.matcher,
                        t.timeout
                    );
                    reg.outbound.push((ev.clone(), t.clone()));
                }
            }
        }
        hooks
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Registry> {
        self.0.reg.write().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Registry> {
        self.0.reg.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Allowlisted, or approved now (opt-in, or a TTY prompt when `prompt`; recorded).
    fn consented(
        &self,
        spec: &ShellHookSpec,
        accept: bool,
        allowed: &mut HashSet<(String, String)>,
        prompt: bool,
    ) -> bool {
        let pair = (spec.event.clone(), spec.command.clone());
        if allowed.contains(&pair) {
            return true;
        }
        if accept {
            record_approval(&self.0.home, &spec.event, &spec.command);
            info!(
                "shell hook auto-approved via --accept-hooks / env / config: {} -> {}",
                spec.event, spec.command
            );
        } else if !prompt || !consent::prompt_and_record(&self.0.home, &spec.event, &spec.command) {
            return false;
        }
        allowed.insert(pair);
        true
    }

    /// The Hermes home these hooks belong to.
    pub fn home(&self) -> &Path {
        &self.0.home
    }

    /// No shell hook and no outbound webhook is registered.
    pub fn is_empty(&self) -> bool {
        let r = self.read();
        r.shell.is_empty() && r.outbound.is_empty()
    }

    /// Whether any callback is registered for `event` (skip building its payload otherwise).
    pub fn has(&self, event: &str) -> bool {
        let r = self.read();
        r.shell.iter().any(|h| h.spec.event == event) || r.outbound.iter().any(|(e, _)| e == event)
    }

    /// The registered shell-hook specs, in dispatch order.
    pub fn shell_specs(&self) -> Vec<ShellHookSpec> {
        self.read().shell.iter().map(|h| h.spec.clone()).collect()
    }

    /// This process's own `--accept-hooks` (`gateway run --accept-hooks`): an opt-in for its lifetime.
    pub fn accept_for_process(&self) {
        self.0.process_accept.store(true, Ordering::SeqCst);
    }

    /// A launch's `--accept-hooks` on the gateway: record every configured hook; keep consent in
    /// memory for any pair whose allowlist write failed, so the next sync still registers it.
    pub fn accept_for_launch(&self, cfg: &Config) {
        let Some((specs, _)) = hook_specs(&cfg.tree, self.0.safe_worker) else {
            return;
        };
        let mut allowed = allowlisted_pairs(&self.0.home);
        let consented: Vec<_> = specs
            .into_iter()
            .filter(|s| self.consented(s, true, &mut allowed, false))
            .collect();
        let saved = allowlisted_pairs(&self.0.home);
        let mut reg = self.write();
        for s in consented {
            let pair = (s.event, s.command);
            if !saved.contains(&pair) {
                reg.launch_consent.insert(pair);
            }
        }
    }

    /// First-use consent without registering (a client whose turns run in a TTY-less gateway).
    pub fn record_consent_from_config(
        &self,
        cfg: &Config,
        accept_hooks: bool,
    ) -> Vec<ShellHookSpec> {
        let Some((specs, _)) = hook_specs(&cfg.tree, self.0.safe_worker) else {
            return Vec::new();
        };
        let accept = accept_hooks
            || self.0.process_accept.load(Ordering::SeqCst)
            || config_accepts(&cfg.tree);
        let mut allowed = allowlisted_pairs(&self.0.home);
        specs
            .into_iter()
            .filter(|s| self.consented(s, accept, &mut allowed, true))
            .collect()
    }

    /// Bring the registered shell hooks in step with `cfg` and the allowlist (gateway, ~30 s):
    /// newly consented hooks register, removed or revoked ones unregister. Never prompts or
    /// writes. An empty config, a malformed entry or an unreadable allowlist only adds.
    pub fn sync_from_config(&self, cfg: &Config) {
        let Some((specs, complete)) = hook_specs(&cfg.tree, self.0.safe_worker) else {
            return;
        };
        if cfg.tree.as_object().is_none_or(Map::is_empty) {
            return;
        }
        let (allowlist, readable) = read_allowlist(&self.0.home);
        let mut allowed = consent::approved_pairs(
            allowlist["approvals"]
                .as_array()
                .map_or(&[][..], Vec::as_slice),
        );
        let accept = self.0.process_accept.load(Ordering::SeqCst) || config_accepts(&cfg.tree);
        let mut reg = self.write();
        self.0
            .scrub_secrets
            .store(multiplex_active(cfg), Ordering::SeqCst);
        reg.callback_timeout = resolve_callback_timeout(&cfg.tree);
        reg.spill = SpillConfig::from_tree(&cfg.tree);
        reg.launch_consent.retain(|p| !allowed.contains(p));
        allowed.extend(reg.launch_consent.iter().cloned());
        let mut wanted = Vec::new();
        for spec in &specs {
            let pair = (spec.event.clone(), spec.command.clone());
            if accept || allowed.contains(&pair) {
                wanted.push(spec.clone());
            } else if reg.skip_logged.insert(pair) {
                warn!(
                    "shell hook for {} ({}) not allowlisted in {} — skipped. Approve it at a CLI \
                     prompt for this profile, or use --accept-hooks / HERMES_ACCEPT_HOOKS=1 / \
                     hooks_auto_accept: true.",
                    spec.event,
                    spec.command,
                    allowlist_path(&self.0.home).display()
                );
            }
        }
        let keep: HashSet<(String, Option<String>, String)> = wanted
            .iter()
            .map(|s| {
                (
                    s.event.clone(),
                    s.matcher.matcher.clone(),
                    s.command.clone(),
                )
            })
            .collect();
        wire(&mut reg, wanted);
        if !(readable && complete) {
            if !reg.removal_logged {
                reg.removal_logged = true;
                warn!(
                    "shell hooks: {}, so removed or revoked hooks stay registered until it is fixed",
                    if readable {
                        "a hooks: entry in config.yaml is malformed"
                    } else {
                        "the allowlist is unreadable"
                    }
                );
            }
            return;
        }
        let configured: HashSet<(String, String)> = specs
            .iter()
            .map(|s| (s.event.clone(), s.command.clone()))
            .collect();
        reg.launch_consent.retain(|p| configured.contains(p));
        let mut stale = Vec::new();
        reg.shell.retain(|h| {
            let (e, m, c) = h.key();
            let k = (e.to_owned(), m.map(str::to_owned), c.to_owned());
            let live = keep.contains(&k);
            if !live {
                stale.push(k);
            }
            live
        });
        drop(reg);
        for (event, _, command) in stale {
            info!(
                "shell hook unregistered (removed from config or allowlist): {event} -> {command}"
            );
        }
    }

    /// Call every callback for `event`; returns their non-`None` directive objects.
    pub async fn fire(&self, event: &str, mut kwargs: Map<String, Value>) -> Vec<Value> {
        if self.0.safe_worker {
            return Vec::new();
        }
        let (shell, outbound, cb_timeout): (Vec<_>, Vec<_>, f64) = {
            let r = self.read();
            (
                r.shell
                    .iter()
                    .filter(|h| h.spec.event == event)
                    .cloned()
                    .collect(),
                r.outbound
                    .iter()
                    .filter(|(e, _)| e == event)
                    .map(|(_, t)| t.clone())
                    .collect(),
                r.callback_timeout,
            )
        };
        if shell.is_empty() && outbound.is_empty() {
            return Vec::new();
        }
        if event != "gateway_platform_event" && !kwargs.contains_key("telemetry_schema_version") {
            kwargs.insert(
                "telemetry_schema_version".into(),
                OBSERVER_SCHEMA_VERSION.into(),
            );
        }
        let tool_name = kwargs.get("tool_name").and_then(Value::as_str);
        let is_tool_event = TOOL_EVENTS.contains(&event);
        let cwd = payload::cwd();
        let mut stdin: Option<Arc<str>> = None;
        let bounded = cb_timeout > 0.0 && BOUNDED_HOOKS.contains(&event);
        let fail_closed = event == "pre_tool_call";
        let mut results = Vec::new();
        for h in shell {
            if is_tool_event && !h.spec.matches_tool(tool_name) {
                continue;
            }
            let stdin = stdin
                .get_or_insert_with(|| {
                    serialize_payload(event, &kwargs, &self.0.profile, &cwd).into()
                })
                .clone();
            let out = if bounded {
                match self
                    .run_bounded(h, stdin, identity(event, &kwargs), cb_timeout)
                    .await
                {
                    Some(out) => out,
                    None => {
                        if fail_closed {
                            results.push(json!({"action": "block", "message": PRE_TOOL_CALL_TIMEOUT_BLOCK_MESSAGE}));
                        }
                        continue;
                    }
                }
            } else {
                evaluate_result(
                    &h.spec,
                    &spawn(
                        &h.spec,
                        &stdin,
                        &self.0.home,
                        self.0.scrub_secrets.load(Ordering::SeqCst),
                    )
                    .await,
                )
            };
            results.extend(out);
        }
        for t in outbound {
            if is_tool_event && !t.matcher.matches_tool(tool_name) {
                continue;
            }
            self.0
                .outbound
                .enqueue(build_delivery(event, &t, &kwargs, &self.0.profile, &cwd));
        }
        results
    }

    /// `_run_hook_callback_bounded`: `None` when skipped (suppressed, still running for this call,
    /// abandoned-worker cap) or timed out (worker abandoned, never joined).
    async fn run_bounded(
        &self,
        h: Arc<Registered>,
        stdin: Arc<str>,
        ident: Option<String>,
        timeout: f64,
    ) -> Option<Option<Value>> {
        let gate_key = (h.id, ident);
        {
            let mut g = self.0.gate.lock().unwrap_or_else(|e| e.into_inner());
            let suppressed = g.suppressed_until.get(&h.id).copied();
            if g.running.contains(&gate_key) || suppressed.is_some_and(|t| t > Instant::now()) {
                warn!(
                    "Hook '{}' callback shell_hook[{}:{}] (plugin 'shell hook') skipped after previous timeout or while still running",
                    h.spec.event, h.spec.event, h.spec.command
                );
                return None;
            }
            if let Some(a) = g.abandoned.get(&h.id)
                && a.len() >= HOOK_MAX_ABANDONED_WORKERS
            {
                warn!(
                    "Hook '{}' callback shell_hook[{}:{}] (plugin 'shell hook') skipped: {} abandoned worker(s) still running — \
                     the plugin is hung; fix or disable it (retried when a worker finishes)",
                    h.spec.event,
                    h.spec.event,
                    h.spec.command,
                    a.len()
                );
                return None;
            }
            if suppressed.is_some() {
                g.suppressed_until.remove(&h.id);
            }
            g.running.insert(gate_key.clone());
        }
        let inner = self.0.clone();
        let (hh, key) = (h.clone(), gate_key.clone());
        let mut task = tokio::spawn(async move {
            let out = evaluate_result(
                &hh.spec,
                &spawn(
                    &hh.spec,
                    &stdin,
                    &inner.home,
                    inner.scrub_secrets.load(Ordering::SeqCst),
                )
                .await,
            );
            let mut g = inner.gate.lock().unwrap_or_else(|e| e.into_inner());
            g.running.remove(&key);
            if let Some(a) = g.abandoned.get_mut(&key.0) {
                a.remove(&key.1);
                if a.is_empty() {
                    g.abandoned.remove(&key.0);
                }
            }
            out
        });
        match tokio::time::timeout(Duration::from_secs_f64(timeout), &mut task).await {
            Ok(Ok(out)) => Some(out),
            Ok(Err(_)) => None, // the worker panicked: isolated like a raising callback
            Err(_) => {
                let mut g = self.0.gate.lock().unwrap_or_else(|e| e.into_inner());
                g.suppressed_until
                    .insert(h.id, Instant::now() + HOOK_TIMEOUT_SUPPRESSION);
                if g.running.contains(&gate_key) {
                    g.abandoned.entry(h.id).or_default().insert(gate_key.1);
                }
                warn!(
                    "Hook '{}' callback shell_hook[{}:{}] timed out after {timeout}s — abandoned; suppressed for {}s",
                    h.spec.event,
                    h.spec.event,
                    h.spec.command,
                    HOOK_TIMEOUT_SUPPRESSION.as_secs()
                );
                None
            }
        }
    }

    /// `pre_tool_call` hooks for one tool call: precedence block > approve (first wins) > none;
    /// `modify` args shallow-merge in order onto the original args. `kwargs` must hold
    /// `tool_name` and `args` like the upstream fire site.
    pub async fn pre_tool_call(&self, kwargs: Map<String, Value>) -> PreToolDecision {
        let original = kwargs.get("args").and_then(Value::as_object).cloned();
        let results = self.fire("pre_tool_call", kwargs).await;
        aggregate_pre_tool_call(results, original)
    }

    /// `pre_llm_call`: block messages and the (spilled) context to inject into the user message.
    pub async fn pre_llm_call(&self, kwargs: Map<String, Value>) -> PreLlm {
        let session = kwargs
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let results = self.fire("pre_llm_call", kwargs).await;
        let spill = self.read().spill.clone();
        let mut out = PreLlm::default();
        let mut parts = Vec::new();
        for r in results {
            if r.get("action").and_then(Value::as_str) == Some("block") {
                if let Some(m) = r
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                {
                    out.blocks.push(m.to_owned());
                }
                continue;
            }
            let piece = match r.get("context") {
                Some(Value::String(c)) if !c.is_empty() => c.clone(),
                Some(c) if hermes_core::config::truthy(c) => hermes_core::config::py_display(c),
                _ => continue,
            };
            parts.push(spill_if_oversized(
                &piece,
                &self.0.home,
                session.as_deref(),
                "plugin hook",
                &spill,
            ));
        }
        out.context = parts.join("\n\n");
        out
    }

    /// `pre_verify`: the first non-empty continue message keeps the turn going.
    pub async fn pre_verify(&self, kwargs: Map<String, Value>) -> Option<String> {
        self.fire("pre_verify", kwargs)
            .await
            .into_iter()
            .find_map(|r| {
                let action = ["action", "decision"]
                    .iter()
                    .find_map(|k| r.get(*k).filter(|v| hermes_core::config::truthy(v)))
                    .map(hermes_core::config::py_display)
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase();
                let message = ["message", "reason"]
                    .iter()
                    .find_map(|k| r.get(*k).filter(|v| hermes_core::config::truthy(v)));
                match message {
                    Some(Value::String(m))
                        if (action == "continue" || action == "block") && !m.trim().is_empty() =>
                    {
                        Some(m.trim().to_owned())
                    }
                    _ => None,
                }
            })
    }

    /// Spill oversized text with this home's `hooks.output_spill` config.
    pub fn spill(&self, text: &str, session_id: Option<&str>, source: &str) -> String {
        let cfg = self.read().spill.clone();
        spill_if_oversized(text, &self.0.home, session_id, source, &cfg)
    }

    /// Wait until queued outbound deliveries finished; true if drained.
    pub async fn flush_outbound(&self, timeout: Duration) -> bool {
        self.0.outbound.flush(timeout).await
    }

    /// Fire one hook with synthetic kwargs through the production path (`hermes hooks test`).
    pub async fn run_once(
        &self,
        spec: &ShellHookSpec,
        kwargs: &Map<String, Value>,
    ) -> (SpawnResult, Option<Value>) {
        let stdin = serialize_payload(&spec.event, kwargs, &self.0.profile, &payload::cwd());
        let r = spawn(
            spec,
            &stdin,
            &self.0.home,
            self.0.scrub_secrets.load(Ordering::SeqCst),
        )
        .await;
        let parsed = evaluate_result(spec, &r);
        (r, parsed)
    }
}

/// Register specs not yet wired (key: event, matcher, command).
fn wire(reg: &mut Registry, specs: Vec<ShellHookSpec>) {
    for spec in specs {
        let dup = reg.shell.iter().any(|h| {
            h.spec.event == spec.event
                && h.spec.matcher.matcher == spec.matcher.matcher
                && h.spec.command == spec.command
        });
        if dup {
            continue;
        }
        info!(
            "shell hook registered: {} -> {} (matcher={:?}, timeout={}s, fail_closed={})",
            spec.event, spec.command, spec.matcher.matcher, spec.timeout, spec.fail_closed
        );
        reg.next_id += 1;
        let id = reg.next_id;
        reg.shell.push(Arc::new(Registered { id, spec }));
    }
}

/// `_hook_call_identity`: the payload field that tells concurrent calls apart.
fn identity(event: &str, kwargs: &Map<String, Value>) -> Option<String> {
    let fields: &[&str] = match event {
        "pre_command" => &["session_key"],
        "post_compaction" | "on_session_open" => &["session_id"],
        _ => &["tool_call_id", "turn_id"],
    };
    fields
        .iter()
        .find_map(|f| {
            kwargs
                .get(*f)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
}

/// Aggregate `pre_tool_call` results (`_get_pre_tool_call_directive_details`).
pub fn aggregate_pre_tool_call(
    results: Vec<Value>,
    original_args: Option<Map<String, Value>>,
) -> PreToolDecision {
    let mut modified: Option<Map<String, Value>> = None;
    let mut first_approve: Option<(Option<String>, Option<String>)> = None;
    for r in results {
        let Value::Object(mut r) = r else { continue };
        match r.get("action").and_then(Value::as_str) {
            Some("modify") => {
                if let Some(Value::Object(partial)) = r.remove("args")
                    && !partial.is_empty()
                {
                    modified
                        .get_or_insert_with(|| original_args.clone().unwrap_or_default())
                        .extend(partial);
                }
            }
            Some(action @ ("block" | "approve")) => {
                let message = r
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|m| !m.is_empty())
                    .map(str::to_owned);
                if action == "block" {
                    let Some(message) = message else { continue };
                    return PreToolDecision {
                        action: PreToolAction::Block(message),
                        modified_args: modified,
                    };
                }
                if first_approve.is_none() {
                    let rule_key = r
                        .get("rule_key")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .map(str::to_owned);
                    first_approve = Some((message, rule_key));
                }
            }
            _ => {}
        }
    }
    let action = match first_approve {
        Some((message, rule_key)) => PreToolAction::Approve { message, rule_key },
        None => PreToolAction::None,
    };
    PreToolDecision {
        action,
        modified_args: modified,
    }
}
