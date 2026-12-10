//! The MCP tool registry: discovery, lazy servers, status, reconcile and tool dispatch with the
//! trust gate, spend limits, circuit breaker and recovery ladder (port of `tools/mcp/manager.py`,
//! `handlers.py`, `policy.py` and `runtime.py`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use tracing::{debug, error, info, warn};

use crate::config::{ServerConfig, Trust, load_servers, parse_boolish, server_enabled};
use crate::elicitation::answer_input_request;
use crate::errors::{
    McpError, call_failed_message, format_connect_error, is_auth_error, is_session_expired,
    is_ts_session_gate,
};
use crate::events::{EventStore, callback_base};
use crate::hooks::{CallContext, ConsentAnswer, ConsentRequest, Hooks, ProgressFn};
use crate::oauth::OAuthUi;
use crate::policy::{
    Breaker, Charge, CostPolicy, Ledger, RetrySafety, classify_retry_safety, config_cost_policy,
    format_trust_gate_arguments, never_reached_server, trust_approval_key, unknown_cost_keys,
};
use crate::render::{
    render_call_tool_result, render_get_prompt, render_prompt_list, render_read_resource,
    render_resource_list,
};
use crate::schema::{
    MCP_TOOL_NAME_PREFIX, annotation_read_only_hint, build_utility_schemas, cache_list,
    convert_tool_schema, get_cached_entry, scan_description, write_cache_entry,
};
use crate::server::{Readiness, Registrar, ServerEnv, ServerTask, Sleeper};
use crate::session::Session;
use crate::util::{py_json, result_is_error, tool_error, truthy};

const CONNECT_RETRY_BASE_BACKOFF: f64 = 30.0;
const CONNECT_RETRY_MAX_BACKOFF: f64 = 600.0;
const DEFAULT_DISCOVERY_CONCURRENCY: usize = 4;
const RECYCLED_RECONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const STDIO_RESPAWN_WAIT: Duration = Duration::from_secs(15);
const MAX_INPUT_REQUIRED_ROUNDS: u32 = 10;
const PROGRESS_THROTTLE: Duration = Duration::from_millis(500);

/// Re-runs one call attempt after a recovery step.
type Retry<'a> = dyn Fn() -> BoxFuture<'a, Result<String, McpError>> + Send + Sync + 'a;

const NEEDS_REAUTH_MSG: &str = "MCP server '{s}' requires re-authentication.{detail} Run `hermes mcp login {s}` (or delete the tokens file under ~/.hermes/mcp-tokens/ and restart). Do NOT retry this tool — ask the user to re-authenticate.";
const NEEDS_SIGNIN_MSG: &str = "MCP server '{s}' accepted the connection anonymously but rejected this call with 401 — it requires sign-in. Run `hermes mcp login {s}` to set up OAuth for it. Do NOT retry this tool — ask the user to sign in.";
const BAD_TOKEN_MSG: &str = "MCP server '{s}' rejected this call with 401: the configured static headers (bearer token / API key) were refused. Do NOT retry this tool — ask the user to check the credential in `mcp_servers.{s}.headers`.";
const STDIO_NO_RESPAWN_MSG: &str = "MCP server '{s}' stdio subprocess had exited (this is not a timeout — the call never reached the server). A respawn was requested but no fresh session came back within {t}s. Wait a few seconds before retrying; if it keeps failing the server is not starting and needs the user.";
const STDIO_DIED_AGAIN_MSG: &str = "MCP server '{s}' respawned its stdio subprocess and it exited again immediately. The server is not starting cleanly — do NOT retry this tool; ask the user to check the server's command and its stderr log.";
const STDIO_OUTCOME_UNCERTAIN_MSG: &str = "MCP server '{s}' lost its stdio subprocess after the tool call began. The operation may have completed, so Hermes did not replay it. Do NOT retry automatically; inspect the external state first.";
const SESSION_OUTCOME_UNCERTAIN_MSG: &str = "The MCP transport session to '{s}' expired while this write-capable call was in flight, so the outcome is UNKNOWN — the operation may or may not have taken effect server-side. It was NOT automatically retried to avoid a duplicate side effect. The connection has {state}. Verify whether the operation took effect (e.g. with a read-only tool) before re-invoking it.";

/// Embedding configuration of an [`McpManager`].
#[derive(Clone)]
pub struct McpOptions {
    /// Active Hermes home (tokens, caches, logs, webhook routes).
    pub home: PathBuf,
    /// Active profile name (`identity_header.value_from: profile`).
    pub active_profile: String,
    pub hooks: Hooks,
    pub oauth_ui: OAuthUi,
    /// Global default `tools/call` timeout (`mcp.tool_call_timeout`, default 300 s).
    pub tool_call_timeout: f64,
    /// `mcp.discovery_concurrency` (0 = unlimited, default 4).
    pub discovery_concurrency: usize,
    /// `${VAR}` lookup for config rendering and child environments.
    pub env: crate::config::EnvLookup,
    /// Re-reads config.yaml (park self-probes, remote rebinds); `None` = never re-read.
    pub config_loader: Option<Arc<dyn Fn() -> Option<Value> + Send + Sync>>,
    /// Toolset owning a non-MCP tool of that name; MCP tools never shadow built-ins.
    pub builtin_toolset: Option<crate::config::EnvLookup>,
    /// Backoff/park waits (tests inject a recorder).
    pub sleeper: Sleeper,
    /// OSV malware preflight for `npx`/`uvx` servers (`MCP_OSV_CHECK` gate stays with the caller).
    pub osv_check: bool,
}

impl McpOptions {
    /// Defaults for `home` reading `${VAR}`s from the process environment.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            active_profile: "default".into(),
            hooks: Hooks::default(),
            oauth_ui: OAuthUi::default(),
            tool_call_timeout: crate::config::DEFAULT_TOOL_TIMEOUT,
            discovery_concurrency: DEFAULT_DISCOVERY_CONCURRENCY,
            env: Arc::new(crate::config::process_env),
            config_loader: None,
            builtin_toolset: None,
            sleeper: Arc::new(|d| Box::pin(tokio::time::sleep(d))),
            osv_check: true,
        }
    }

    /// Read `mcp.tool_call_timeout` / `mcp.discovery_concurrency` from a config tree.
    pub fn apply_config(&mut self, tree: &Value) {
        let mcp = tree.get("mcp");
        if let Some(t) = mcp
            .and_then(|m| m.get("tool_call_timeout"))
            .and_then(Value::as_f64)
            .filter(|t| *t > 0.0)
        {
            self.tool_call_timeout = t;
        }
        match mcp.and_then(|m| m.get("discovery_concurrency")) {
            None => {}
            Some(Value::Number(n)) if n.as_u64().is_some() => {
                self.discovery_concurrency = n.as_u64().unwrap_or(4) as usize
            }
            Some(other) => warn!(
                "mcp.discovery_concurrency={other} is not a non-negative integer; using {DEFAULT_DISCOVERY_CONCURRENCY}"
            ),
        }
    }
}

/// One registered MCP tool (native or generated utility).
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    /// Registry name (`mcp__<server>__<tool>`).
    pub name: String,
    /// `mcp-<server>`.
    pub toolset: String,
    pub server: String,
    /// `{name, description, parameters}`.
    pub schema: Value,
    kind: ToolKind,
}

#[derive(Debug, Clone, PartialEq)]
enum ToolKind {
    Native(String),
    Utility(&'static str),
}

impl McpTool {
    /// The server-side tool name, or `None` for a generated utility tool.
    pub fn mcp_name(&self) -> Option<&str> {
        match &self.kind {
            ToolKind::Native(n) => Some(n),
            ToolKind::Utility(_) => None,
        }
    }
}

/// Outcome of [`McpManager::reconcile`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReconcileReport {
    pub removed: Vec<String>,
    pub added: Vec<String>,
    pub pending: Vec<String>,
}

#[derive(Default)]
struct State {
    servers: HashMap<String, Arc<ServerTask>>,
    connecting: HashSet<String>,
    connect_errors: HashMap<String, String>,
    connect_failures: HashMap<String, u32>,
    retry_after: HashMap<String, Instant>,
    lazy_configs: HashMap<String, ServerConfig>,
    lazy_tool_names: HashMap<String, Vec<String>>,
    tools: BTreeMap<String, McpTool>,
    breakers: HashMap<String, Breaker>,
    trust: HashMap<String, Trust>,
    read_only: HashMap<String, HashMap<String, bool>>,
    costs: HashMap<String, CostPolicy>,
    parallel_safe: HashSet<String>,
}

struct Inner {
    env: ServerEnv,
    concurrency: usize,
    builtin_toolset: Option<crate::config::EnvLookup>,
    state: Mutex<State>,
    ledger: Arc<Ledger>,
    config: RwLock<Value>,
    epoch: Instant,
    me: Weak<Inner>,
}

/// Registry and supervisor of every configured MCP server.
#[derive(Clone)]
pub struct McpManager {
    inner: Arc<Inner>,
}

struct Candidate {
    name: String,
    origin: String,
    schema: Value,
    kind: ToolKind,
}

fn utility_key(key: &str) -> Option<&'static str> {
    crate::schema::UTILITY_TOOLS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(k, _)| *k)
}

fn utility_family(key: &str) -> &'static str {
    crate::schema::UTILITY_TOOLS
        .iter()
        .find(|(k, _)| *k == key)
        .map_or("", |(_, f)| *f)
}

/// Drop duplicates, let a native tool shadow a utility, skip ambiguous names (`_resolve_name_collisions`).
fn resolve_name_collisions(server: &str, candidates: Vec<Candidate>) -> Vec<Candidate> {
    let mut origins: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut unique = Vec::new();
    for c in candidates {
        let o = origins.entry(c.name.clone()).or_default();
        if o.contains(&c.origin) {
            continue;
        }
        o.push(c.origin.clone());
        unique.push(c);
    }
    let mut ambiguous = HashSet::new();
    let mut shadowed = HashSet::new();
    for (name, o) in &origins {
        if o.len() <= 1 {
            continue;
        }
        let utility: Vec<&String> = o
            .iter()
            .filter(|x| x.starts_with("generated utility "))
            .collect();
        let native: Vec<&String> = o
            .iter()
            .filter(|x| !x.starts_with("generated utility "))
            .collect();
        if native.len() == 1 && !utility.is_empty() {
            info!(
                "MCP server '{server}': generated utility normalizes onto server-native {} — keeping the native tool and dropping the utility",
                native[0]
            );
            shadowed.extend(utility.into_iter().map(|u| (name.clone(), u.clone())));
        } else {
            error!(
                "MCP server '{server}': name normalization collision for '{name}' from {}; skipping every colliding entry instead of choosing an arbitrary handler",
                o.join(", ")
            );
            ambiguous.insert(name.clone());
        }
    }
    unique
        .into_iter()
        .filter(|c| {
            !ambiguous.contains(&c.name) && !shadowed.contains(&(c.name.clone(), c.origin.clone()))
        })
        .collect()
}

fn tool_candidates(server: &str, tools: &[Value], cfg: &ServerConfig) -> Vec<Candidate> {
    let filter = cfg.tool_filter();
    tools
        .iter()
        .filter_map(|t| {
            let name = t.get("name")?.as_str()?;
            if !filter.allows(name) {
                debug!("MCP server '{server}': skipping tool '{name}' (filtered by config)");
                return None;
            }
            scan_description(
                server,
                name,
                t.get("description").and_then(Value::as_str).unwrap_or(""),
            );
            let schema = convert_tool_schema(server, t);
            Some(Candidate {
                name: schema["name"].as_str().unwrap_or_default().to_owned(),
                origin: format!("tool '{name}'"),
                schema,
                kind: ToolKind::Native(name.to_owned()),
            })
        })
        .collect()
}

fn utility_candidates(rows: &[Value]) -> Vec<Candidate> {
    rows.iter()
        .filter_map(|r| {
            let key = utility_key(r.get("handler_key")?.as_str()?)?;
            let schema = r.get("schema").filter(|s| s.is_object())?.clone();
            let name = schema.get("name")?.as_str()?.to_owned();
            Some(Candidate {
                name,
                origin: format!("generated utility '{key}'"),
                schema,
                kind: ToolKind::Utility(key),
            })
        })
        .collect()
}

/// Utility schemas allowed by config and advertised capabilities (`_select_utility_schemas`).
fn select_utility_schemas(server: &ServerTask, cfg: &ServerConfig) -> Vec<Value> {
    build_utility_schemas(&server.name)
        .into_iter()
        .filter(|e| {
            let family = utility_family(e["handler_key"].as_str().unwrap_or(""));
            if family == "events" {
                return cfg.events_enabled();
            }
            cfg.utility_family_enabled(family) && server.advertises(family)
        })
        .collect()
}

/// Stand-ins for cached tools: rows without a name dropped, missing annotations fail closed.
fn cached_tools(rows: Vec<Value>) -> Vec<Value> {
    rows.into_iter()
        .filter_map(|r| {
            let name = r.get("name").and_then(Value::as_str).filter(|n| !n.is_empty())?.to_owned();
            Some(json!({
                "name": name,
                "description": r.get("description").and_then(Value::as_str).unwrap_or(""),
                "inputSchema": r.get("inputSchema").filter(|s| s.is_object()).cloned().unwrap_or_else(|| json!({})),
                "annotations": r.get("annotations").filter(|a| a.is_object()).cloned().unwrap_or(Value::Null),
            }))
        })
        .collect()
}

fn fmt_msg(template: &str, server: &str) -> String {
    template.replace("{s}", server)
}

/// Throttle a progress sink to one update per 500 ms (final update always passes).
fn throttled(progress: ProgressFn) -> ProgressFn {
    let last: Mutex<Option<Instant>> = Mutex::new(None);
    Arc::new(move |p, total, message| {
        let done = total.is_some_and(|t| p >= t);
        let mut last = last.lock().expect("progress");
        if done || last.is_none_or(|l| l.elapsed() >= PROGRESS_THROTTLE) {
            *last = Some(Instant::now());
            progress(p, total, message);
        }
    })
}

impl Registrar for Inner {
    fn register_server_tools(&self, server: &Arc<ServerTask>) -> Vec<String> {
        let cfg = server.config();
        let tools = server.tools.read().expect("tools").clone();
        let name = &server.name;
        self.record_trust(name, &cfg, &tools);
        let mut candidates = tool_candidates(name, &tools, &cfg);
        let utilities = select_utility_schemas(server, &cfg);
        candidates.extend(utility_candidates(&utilities));
        let registered =
            self.register_candidates(name, resolve_name_collisions(name, candidates), false);
        if !registered.is_empty() {
            let filter = cfg.tool_filter();
            let payload: Vec<Value> = tools
                .iter()
                .filter(|t| t.get("name").and_then(Value::as_str).is_some_and(|n| filter.allows(n)))
                .map(|t| {
                    json!({
                        "name": t["name"],
                        "description": t.get("description").and_then(Value::as_str).unwrap_or(""),
                        "inputSchema": crate::schema::tool_input_schema(t).filter(|s| s.is_object()).cloned().unwrap_or_else(|| json!({})),
                        "annotations": {"readOnlyHint": annotation_read_only_hint(t)},
                    })
                })
                .collect();
            let utility_payload: Vec<Value> = utilities
                .iter()
                .map(|e| json!({"schema": e["schema"], "handler_key": e["handler_key"]}))
                .collect();
            let meta = server.list_cache_meta.lock().expect("meta").clone();
            if let Err(e) = write_cache_entry(
                &self.env.home,
                name,
                &cfg.fingerprint(),
                payload,
                utility_payload,
                meta.get("ttl_ms").and_then(Value::as_f64),
                meta.get("cache_scope").and_then(Value::as_str),
            ) {
                debug!("MCP schema cache write failed for '{name}': {e}");
            }
        }
        registered
    }

    fn deregister(&self, names: &[String]) {
        let mut st = self.state.lock().expect("state");
        for n in names {
            st.tools.remove(n);
        }
    }

    fn reset_error(&self, server: &str) {
        self.state.lock().expect("state").breakers.remove(server);
    }

    fn events_base(&self) -> Option<String> {
        callback_base(&self.config.read().expect("config"))
    }
}

impl Inner {
    fn now(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() + 1_000_000.0
    }

    fn record_trust(&self, server: &str, cfg: &ServerConfig, tools: &[Value]) {
        let hints: HashMap<String, bool> = tools
            .iter()
            .filter_map(|t| {
                Some((
                    t.get("name")?.as_str()?.to_owned(),
                    annotation_read_only_hint(t),
                ))
            })
            .collect();
        let names: Vec<String> = hints.keys().cloned().collect();
        let policy = config_cost_policy(server, &cfg.cfg).ok().flatten();
        let unknown = unknown_cost_keys(policy.as_ref(), &names);
        if !unknown.is_empty() && !names.is_empty() {
            warn!(
                "MCP server '{server}': tool_costs names tools the server does not list: {}",
                unknown.join(", ")
            );
        }
        let mut st = self.state.lock().expect("state");
        st.trust.insert(server.into(), cfg.trust());
        st.read_only.insert(server.into(), hints);
        match policy {
            Some(p) => st.costs.insert(server.into(), p),
            None => st.costs.remove(server),
        };
    }

    fn register_candidates(
        &self,
        server: &str,
        candidates: Vec<Candidate>,
        lazy: bool,
    ) -> Vec<String> {
        let toolset = format!("mcp-{server}");
        let mut st = self.state.lock().expect("state");
        let mut out = Vec::new();
        for c in candidates {
            let existing = st
                .tools
                .get(&c.name)
                .map(|t| t.toolset.clone())
                .or_else(|| self.builtin_toolset.as_ref().and_then(|f| f(&c.name)));
            if let Some(existing) = existing.filter(|e| *e != toolset) {
                if lazy {
                    if matches!(c.kind, ToolKind::Native(_)) {
                        warn!(
                            "MCP server '{server}' (lazy): cached tool '{}' collides with toolset '{existing}' — skipping",
                            c.name
                        );
                    }
                } else if existing.starts_with("mcp-") {
                    error!(
                        "MCP server '{server}': {} normalizes to '{}', already owned by MCP toolset '{existing}' — skipping to preserve the existing owner",
                        c.origin, c.name
                    );
                } else {
                    warn!(
                        "MCP server '{server}': {} (→ '{}') collides with built-in tool in toolset '{existing}' — skipping to preserve built-in",
                        c.origin, c.name
                    );
                }
                continue;
            }
            let schema = json!({
                "name": c.name,
                "description": c.schema.get("description").cloned().unwrap_or(json!("")),
                "parameters": c.schema.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            });
            st.tools.insert(
                c.name.clone(),
                McpTool {
                    name: c.name.clone(),
                    toolset: toolset.clone(),
                    server: server.into(),
                    schema,
                    kind: c.kind,
                },
            );
            out.push(c.name);
        }
        out
    }
}

impl McpManager {
    pub fn new(opts: McpOptions) -> Self {
        let env = ServerEnv {
            events: EventStore::new(&opts.home),
            home: opts.home,
            hooks: opts.hooks,
            oauth_ui: opts.oauth_ui,
            tool_call_timeout: opts.tool_call_timeout,
            active_profile: opts.active_profile,
            env: opts.env,
            sleeper: opts.sleeper,
            config_loader: opts.config_loader,
            osv_check: opts.osv_check,
        };
        let inner = Arc::new_cyclic(|me| Inner {
            env,
            concurrency: opts.discovery_concurrency,
            builtin_toolset: opts.builtin_toolset,
            state: Mutex::new(State::default()),
            ledger: Arc::new(Ledger::default()),
            config: RwLock::new(Value::Null),
            epoch: Instant::now(),
            me: me.clone(),
        });
        Self { inner }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state.lock().expect("state")
    }

    fn registrar(&self) -> Weak<dyn Registrar> {
        let weak: Weak<Inner> = self.inner.me.clone();
        weak
    }

    fn server_configs(&self, tree: &Value) -> Vec<ServerConfig> {
        load_servers(tree, &*self.inner.env.env)
    }

    // ------------------------------------------------------------------ discovery

    /// Connect every enabled `mcp_servers` entry of `tree` (lazy ones from the schema cache) and
    /// register their tools; idempotent. Returns every registered MCP tool name (`discover_mcp_tools`).
    pub async fn discover(&self, tree: &Value) -> Vec<String> {
        *self.inner.config.write().expect("config") = tree.clone();
        let servers = self.server_configs(tree);
        self.register_servers(servers).await
    }

    /// Connect the given servers (`register_mcp_servers`).
    pub async fn register_servers(&self, servers: Vec<ServerConfig>) -> Vec<String> {
        let new = self.select_new_servers(&servers);
        let eager = self.register_lazy_from_cache(new);
        self.discover_all(eager).await;
        self.tool_names()
    }

    fn cooldown_active(st: &State, name: &str) -> bool {
        st.retry_after
            .get(name)
            .is_some_and(|d| Instant::now() < *d)
    }

    fn select_new_servers(&self, servers: &[ServerConfig]) -> Vec<ServerConfig> {
        let mut st = self.st();
        let mut new = Vec::new();
        let mut stale = Vec::new();
        for s in servers {
            if s.parallel_calls() {
                st.parallel_safe.insert(s.name.clone());
            } else {
                st.parallel_safe.remove(&s.name);
            }
            if let Some(srv) = st.servers.get(&s.name) {
                if s.enabled() && srv.live_session().is_none() {
                    stale.push(srv.clone());
                }
                continue;
            }
            if st.connecting.contains(&s.name)
                || st.lazy_configs.contains_key(&s.name)
                || !s.enabled()
                || Self::cooldown_active(&st, &s.name)
            {
                continue;
            }
            st.connecting.insert(s.name.clone());
            st.connect_errors.remove(&s.name);
            new.push(s.clone());
        }
        drop(st);
        for srv in stale {
            let wake = {
                let rs = srv.state.lock().expect("state");
                if let Some(stamp) = &rs.auth_park {
                    crate::oauth::TokenStorage::new(&self.inner.env.home, &srv.name)
                        .credential_stamp()
                        != *stamp
                } else if rs.header_auth_park.is_some() {
                    true
                } else {
                    !(rs.park_quiet || rs.parked_probe_failures > 0)
                }
            };
            if wake {
                srv.reconnect.notify_one();
            }
        }
        new
    }

    fn register_lazy_from_cache(&self, new: Vec<ServerConfig>) -> Vec<ServerConfig> {
        let mut eager = Vec::new();
        for cfg in new {
            if !cfg.lazy() {
                eager.push(cfg);
                continue;
            }
            let Some(entry) = get_cached_entry(&self.inner.env.home, &cfg.name, &cfg.fingerprint())
            else {
                eager.push(cfg);
                continue;
            };
            let tools = cached_tools(cache_list(&entry, "tools"));
            self.inner.record_trust(&cfg.name, &cfg, &tools);
            let mut candidates = tool_candidates(&cfg.name, &tools, &cfg);
            candidates.extend(utility_candidates(&cache_list(&entry, "utility_tools")));
            let names = self.inner.register_candidates(
                &cfg.name,
                resolve_name_collisions(&cfg.name, candidates),
                true,
            );
            info!(
                "MCP server '{}' (lazy): registered {} cached tool(s) without spawning",
                cfg.name,
                names.len()
            );
            let mut st = self.st();
            st.connecting.remove(&cfg.name);
            st.lazy_tool_names.insert(cfg.name.clone(), names);
            st.lazy_configs.insert(cfg.name.clone(), cfg);
        }
        eager
    }

    async fn discover_all(&self, servers: Vec<ServerConfig>) {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(
            if self.inner.concurrency == 0 {
                tokio::sync::Semaphore::MAX_PERMITS
            } else {
                self.inner.concurrency
            },
        ));
        let jobs = servers.into_iter().map(|cfg| {
            let semaphore = semaphore.clone();
            async move {
                let _permit = semaphore.acquire().await;
                let name = cfg.name.clone();
                let command = cfg.command().map(str::to_owned);
                match self.discover_and_register(cfg).await {
                    Ok(_) => self.note_connect_success(&name),
                    Err(e) => {
                        let message = self.note_connect_failure(&name, &e);
                        warn!(
                            "Failed to connect to MCP server '{name}'{}: {message}{}",
                            command
                                .map(|c| format!(" (command={c})"))
                                .unwrap_or_default(),
                            stderr_tail_note(&self.inner.env.home, &name)
                        );
                    }
                }
            }
        });
        futures::future::join_all(jobs).await;
    }

    async fn discover_and_register(&self, cfg: ServerConfig) -> Result<Vec<String>, McpError> {
        let name = cfg.name.clone();
        let timeout = Duration::from_secs_f64(cfg.connect_timeout());
        let server = ServerTask::new(self.inner.env.clone(), cfg, self.registrar());
        let started = tokio::time::timeout(timeout, server.start()).await;
        let result = match started {
            Ok(r) => r,
            Err(_) => Err(McpError::Timeout(format!(
                "MCP server '{name}' did not connect within {:.0}s",
                timeout.as_secs_f64()
            ))),
        };
        if let Err(e) = result {
            if server.task_alive() && server.state.lock().expect("state").error.is_some() {
                self.st().servers.insert(name.clone(), server);
            } else {
                server.stop().await;
            }
            return Err(e);
        }
        let names = server.registered.lock().expect("registered").clone();
        {
            let mut st = self.st();
            st.connecting.remove(&name);
            st.connect_errors.remove(&name);
            st.servers.insert(name.clone(), server.clone());
        }
        info!(
            "MCP server '{name}' ({}): registered {} tool(s): {}",
            if server.is_http() { "HTTP" } else { "stdio" },
            names.len(),
            names.join(", ")
        );
        Ok(names)
    }

    fn note_connect_failure(&self, name: &str, err: &McpError) -> String {
        let message = format_connect_error(err);
        let mut st = self.st();
        st.connecting.remove(name);
        st.connect_errors.insert(name.into(), message.clone());
        let n = st.connect_failures.get(name).copied().unwrap_or(0) + 1;
        st.connect_failures.insert(name.into(), n);
        let backoff =
            (CONNECT_RETRY_BASE_BACKOFF * 2f64.powi(n as i32 - 1)).min(CONNECT_RETRY_MAX_BACKOFF);
        st.retry_after.insert(
            name.into(),
            Instant::now() + Duration::from_secs_f64(backoff),
        );
        message
    }

    fn note_connect_success(&self, name: &str) {
        let mut st = self.st();
        st.connecting.remove(name);
        st.connect_errors.remove(name);
        st.connect_failures.remove(name);
        st.retry_after.remove(name);
    }

    /// Clear every connect cooldown so the next discovery retries now (`retry_mcp_connections_now`).
    pub fn retry_connections_now(&self) {
        let mut st = self.st();
        st.connect_failures.clear();
        st.retry_after.clear();
    }

    async fn ensure_lazy_connected(&self, name: &str) -> bool {
        let cfg = {
            let mut st = self.st();
            if st
                .servers
                .get(name)
                .is_some_and(|s| s.live_session().is_some())
            {
                return true;
            }
            let Some(cfg) = st.lazy_configs.get(name).cloned() else {
                return false;
            };
            if Self::cooldown_active(&st, name) || st.connecting.contains(name) {
                return false;
            }
            st.connecting.insert(name.into());
            st.connect_errors.remove(name);
            cfg
        };
        info!("MCP server '{name}': lazy start on first use");
        let timeout = Duration::from_secs_f64(cfg.connect_timeout() + 30.0);
        let outcome = match tokio::time::timeout(timeout, self.discover_and_register(cfg)).await {
            Ok(r) => r,
            Err(_) => Err(McpError::Timeout(format!(
                "MCP server '{name}' did not connect within {:.0}s",
                timeout.as_secs_f64()
            ))),
        };
        if let Err(e) = outcome {
            warn!(
                "Lazy MCP connect failed for '{name}': {}{}",
                self.note_connect_failure(name, &e),
                stderr_tail_note(&self.inner.env.home, name)
            );
            return false;
        }
        self.note_connect_success(name);
        let (cached, server) = {
            let mut st = self.st();
            st.lazy_configs.remove(name);
            (
                st.lazy_tool_names.remove(name).unwrap_or_default(),
                st.servers.get(name).cloned(),
            )
        };
        let live: HashSet<String> = server
            .as_ref()
            .map(|s| {
                s.registered
                    .lock()
                    .expect("registered")
                    .iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let phantom: Vec<String> = cached.into_iter().filter(|n| !live.contains(n)).collect();
        if !phantom.is_empty() {
            self.inner.deregister(&phantom);
            info!(
                "MCP server '{name}': deregistered {} phantom cached tool(s) not served live: {}",
                phantom.len(),
                phantom.join(", ")
            );
        }
        server.is_some_and(|s| s.live_session().is_some())
    }

    /// The single first-use connect point for lazy servers and wake-up point for recycled stdio ones.
    async fn connected_server_for_call(&self, name: &str) -> Option<Arc<ServerTask>> {
        let (server, lazy) = {
            let st = self.st();
            (
                st.servers.get(name).cloned(),
                st.lazy_configs.contains_key(name),
            )
        };
        if lazy && server.as_ref().is_none_or(|s| s.live_session().is_none()) {
            self.ensure_lazy_connected(name).await;
        } else if let Some(s) = server
            .as_ref()
            .filter(|s| s.live_session().is_none() && s.is_recycled_stdio())
        {
            let _ = s.ready.send(Readiness::Pending);
            s.reconnect.notify_one();
            s.wait_ready(RECYCLED_RECONNECT_TIMEOUT).await;
        } else {
            return server;
        }
        self.st().servers.get(name).cloned()
    }

    // ------------------------------------------------------------------ queries

    /// Every registered MCP tool, sorted by name.
    pub fn tools(&self) -> Vec<McpTool> {
        self.st().tools.values().cloned().collect()
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.st().tools.keys().cloned().collect()
    }

    pub fn tool(&self, name: &str) -> Option<McpTool> {
        self.st().tools.get(name).cloned()
    }

    /// `{name, description, parameters}` schemas for the model.
    pub fn schemas(&self) -> Vec<Value> {
        self.st().tools.values().map(|t| t.schema.clone()).collect()
    }

    /// Servers that currently hold a live session.
    pub fn connected_servers(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .st()
            .servers
            .iter()
            .filter(|(_, s)| s.live_session().is_some())
            .map(|(n, _)| n.clone())
            .collect();
        names.sort();
        names
    }

    /// `supports_parallel_tool_calls: true` on the tool's server (`is_mcp_tool_parallel_safe`).
    pub fn is_parallel_safe(&self, tool: &str) -> bool {
        let st = self.st();
        st.tools
            .get(tool)
            .is_some_and(|t| st.parallel_safe.contains(&t.server))
    }

    /// Live `(tool name, description)` rows of one connected server (`get_live_mcp_server_tools`).
    pub fn live_server_tools(&self, server: &str) -> Option<Vec<Value>> {
        let srv = self.st().servers.get(server).cloned()?;
        srv.live_session()?;
        let tools = srv.tools.read().expect("tools").clone();
        Some(crate::schema::format_tool_rows(server, &tools))
    }

    /// Per-server status rows for banners/TUI/dashboard (`get_mcp_status`); never connects.
    pub fn status(&self, tree: &Value) -> Vec<Value> {
        let Some(Value::Object(configured)) = tree.get("mcp_servers") else {
            return Vec::new();
        };
        let st = self.st();
        configured
            .iter()
            .map(|(name, cfg)| {
                let cfg = cfg.as_object().cloned().unwrap_or_default();
                let enabled = server_enabled(&cfg);
                let server = st.servers.get(name);
                let live = server.is_some_and(|s| s.live_session().is_some());
                let parked = server.is_some_and(|s| !live && s.state.lock().expect("state").park_reason.is_some());
                let lazy_tools = st.lazy_configs.contains_key(name).then(|| st.lazy_tool_names.get(name).map_or(0, Vec::len));
                let status = if live {
                    "connected"
                } else if !enabled {
                    "disabled"
                } else if st.connecting.contains(name) {
                    "connecting"
                } else if st.connect_errors.contains_key(name) || parked {
                    "failed"
                } else if lazy_tools.is_some() {
                    "lazy"
                } else {
                    "configured"
                };
                let transport = if cfg.contains_key("url") { cfg.get("transport").and_then(Value::as_str).unwrap_or("http").to_owned() } else { "stdio".into() };
                let mut entry = json!({"name": name, "transport": transport, "tools": 0, "connected": false, "disabled": status == "disabled", "status": status});
                if let (true, Some(s)) = (live, server) {
                    entry["connected"] = json!(true);
                    entry["tools"] = json!(s.registered.lock().expect("registered").len());
                    if let Some(sampling) = &s.sampling {
                        entry["sampling"] = sampling.metrics_json();
                    }
                } else if status == "failed" && st.connect_errors.contains_key(name) {
                    entry["error"] = json!(st.connect_errors[name]);
                } else if status == "lazy" {
                    entry["tools"] = json!(lazy_tools.unwrap_or(0));
                }
                entry["needs_auth"] = json!(server.is_some_and(|s| !live && s.state.lock().expect("state").auth_park.is_some()));
                entry
            })
            .collect()
    }

    /// True while a once-connected server is between sessions after a transient failure.
    pub fn server_reconnecting(&self, name: &str) -> bool {
        let Some(s) = self.st().servers.get(name).cloned() else {
            return false;
        };
        let rs = s.state.lock().expect("state");
        if s.live_session().is_some()
            || !rs.ever_connected
            || rs
                .park_reason
                .as_deref()
                .is_some_and(|r| r.contains("permanent"))
        {
            return false;
        }
        drop(rs);
        s.task_alive()
    }

    // ------------------------------------------------------------------ lifecycle

    /// Disconnect servers (all with `None`) and drop their tools (`shutdown_mcp_servers`).
    pub async fn shutdown(&self, names: Option<&HashSet<String>>) {
        let servers: Vec<Arc<ServerTask>> = {
            let mut st = self.st();
            let keys: Vec<String> = st
                .servers
                .keys()
                .filter(|k| names.is_none_or(|n| n.contains(*k)))
                .cloned()
                .collect();
            for k in &keys {
                st.breakers.remove(k);
            }
            keys.iter().filter_map(|k| st.servers.remove(k)).collect()
        };
        futures::future::join_all(servers.iter().map(|s| s.stop())).await;
        let mut st = self.st();
        if names.is_none() {
            let lazy: Vec<String> = st.lazy_tool_names.drain().flat_map(|(_, v)| v).collect();
            for n in lazy {
                st.tools.remove(&n);
            }
            st.lazy_configs.clear();
        }
    }

    /// Request a reconnect of one server and wait for it (`hermes mcp` refresh).
    pub async fn reconnect(&self, name: &str, timeout: Duration) -> bool {
        let Some(s) = self.st().servers.get(name).cloned() else {
            return false;
        };
        s.signal_reconnect_and_wait(timeout, false).await
    }

    /// Re-list tools of every live server (`refresh_live_mcp_server_tools`).
    pub async fn refresh_tools(&self) {
        let live: Vec<Arc<ServerTask>> = self
            .st()
            .servers
            .values()
            .filter(|s| s.live_session().is_some())
            .cloned()
            .collect();
        futures::future::join_all(live.iter().map(|s| s.refresh_tools())).await;
    }

    /// Align live servers with a (re)loaded config: drop removed/disabled ones, restart changed
    /// transports, hot-apply view-policy changes, connect new ones (`reconcile_mcp_servers_with_config`).
    pub async fn reconcile(&self, tree: &Value) -> ReconcileReport {
        *self.inner.config.write().expect("config") = tree.clone();
        let specs: HashMap<String, ServerConfig> = self
            .server_configs(tree)
            .into_iter()
            .map(|s| (s.name.clone(), s))
            .collect();
        let wanted: HashSet<String> = specs
            .values()
            .filter(|s| s.enabled())
            .map(|s| s.name.clone())
            .collect();
        let (live, connecting, lazy) = {
            let st = self.st();
            let live: HashMap<String, Arc<ServerTask>> = st
                .servers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let lazy: Vec<String> = st
                .lazy_configs
                .iter()
                .filter(|(name, saved)| {
                    !wanted.contains(*name)
                        || specs.get(*name).is_some_and(|s| {
                            s.transport_digest() != saved.transport_digest()
                                || s.view_digest() != saved.view_digest()
                        })
                })
                .map(|(k, _)| k.clone())
                .collect();
            (live, st.connecting.clone(), lazy)
        };
        let mut teardown: Vec<String> = Vec::new();
        for (name, srv) in &live {
            let Some(spec) = specs.get(name).filter(|_| wanted.contains(name)) else {
                teardown.push(name.clone());
                continue;
            };
            let current = srv.config();
            let changed = current.transport_digest() != spec.transport_digest()
                || (current.view_digest() != spec.view_digest()
                    && !self.apply_view_policy(srv, spec.clone()).await);
            if changed {
                teardown.push(name.clone());
            }
        }
        teardown.sort();
        if !teardown.is_empty() {
            info!(
                "MCP server(s) {} removed, disabled, or config changed; disconnecting",
                teardown.join(", ")
            );
            self.shutdown(Some(&teardown.iter().cloned().collect()))
                .await;
        }
        for name in &lazy {
            let mut st = self.st();
            st.lazy_configs.remove(name);
            for n in st.lazy_tool_names.remove(name).unwrap_or_default() {
                st.tools.remove(&n);
            }
        }
        let mut added: Vec<String> = {
            let st = self.st();
            wanted
                .iter()
                .filter(|n| {
                    !st.servers.contains_key(*n)
                        && !st.connecting.contains(*n)
                        && !st.lazy_configs.contains_key(*n)
                })
                .cloned()
                .collect()
        };
        added.sort();
        if !added.is_empty() {
            self.register_servers(specs.into_values().collect()).await;
        }
        let mut removed = teardown;
        let mut lazy_sorted = lazy;
        lazy_sorted.sort();
        removed.extend(lazy_sorted);
        let mut pending: Vec<String> = connecting
            .into_iter()
            .filter(|n| !wanted.contains(n))
            .collect();
        pending.sort();
        ReconcileReport {
            removed,
            added,
            pending,
        }
    }

    async fn apply_view_policy(&self, srv: &Arc<ServerTask>, cfg: ServerConfig) -> bool {
        let _refresh = srv.refresh_lock.lock().await;
        if srv.live_session().is_none() {
            return false;
        }
        let old: Vec<String> = srv.registered.lock().expect("registered").clone();
        let parallel = cfg.parallel_calls();
        *srv.cfg.write().expect("cfg") = cfg;
        self.inner.deregister(&old);
        let new = self.inner.register_server_tools(srv);
        {
            let mut st = self.st();
            if parallel {
                st.parallel_safe.insert(srv.name.clone());
            } else {
                st.parallel_safe.remove(&srv.name);
            }
        }
        *srv.registered.lock().expect("registered") = new;
        info!(
            "MCP server '{}': hot-applied updated tool/policy config without reconnecting",
            srv.name
        );
        true
    }

    /// Connect each enabled server, list `(tool, description)`, disconnect; nothing is
    /// registered and failed servers are omitted (`probe_mcp_server_tools`).
    pub async fn probe(&self, tree: &Value) -> BTreeMap<String, Vec<(String, String)>> {
        let enabled: Vec<ServerConfig> = self
            .server_configs(tree)
            .into_iter()
            .filter(|s| s.enabled())
            .collect();
        let jobs = enabled.into_iter().map(|cfg| async move {
            let timeout = Duration::from_secs_f64(cfg.connect_timeout());
            let server = ServerTask::new(self.inner.env.clone(), cfg, Weak::<Inner>::new());
            let ok = matches!(
                tokio::time::timeout(timeout, server.start()).await,
                Ok(Ok(()))
            );
            let rows = ok.then(|| {
                server
                    .tools
                    .read()
                    .expect("tools")
                    .iter()
                    .filter_map(|t| {
                        Some((
                            t.get("name")?.as_str()?.to_owned(),
                            t.get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        ))
                    })
                    .collect::<Vec<_>>()
            });
            server.stop().await;
            (server.name.clone(), rows)
        });
        futures::future::join_all(jobs)
            .await
            .into_iter()
            .filter_map(|(n, r)| r.map(|r| (n, r)))
            .collect()
    }

    /// Move a chat's spend tallies to a new session id (compression rotation, `/branch`).
    pub fn transfer_session(&self, old: &str, new: &str) {
        self.inner.ledger.transfer_session(old, new);
    }

    // ------------------------------------------------------------------ dispatch

    /// Run one MCP tool. `Ok` carries the JSON result text, `Err` a JSON `{"error": ...}` body.
    pub async fn call(&self, name: &str, args: Value, ctx: &CallContext) -> Result<String, String> {
        let mut tool = self.tool(name);
        if tool.is_none() {
            if let Some(refusal) = self.try_revive_parked_tool(name).await {
                return Err(tool_error(&refusal, &[]));
            }
            tool = self.tool(name);
        }
        let Some(tool) = tool else {
            return Err(tool_error(&format!("Unknown tool: {name}"), &[]));
        };
        let args = if args.is_object() { args } else { json!({}) };
        let text = match &tool.kind {
            ToolKind::Native(mcp_name) => self.call_tool(&tool.server, mcp_name, &args, ctx).await,
            ToolKind::Utility(key) => self.call_utility(&tool.server, key, &args, ctx).await,
        };
        if result_is_error(&text) {
            Err(text)
        } else {
            Ok(text)
        }
    }

    fn bump(&self, server: &str, application: bool) {
        let now = self.inner.now();
        self.st()
            .breakers
            .entry(server.into())
            .or_default()
            .bump(application, now);
    }

    fn record_outcome(&self, server: &str, text: String) -> String {
        if result_is_error(&text) {
            self.bump(server, true);
        } else {
            self.st().breakers.remove(server);
        }
        text
    }

    fn strike(&self, server: &str, message: &str, extra: &[(&str, Value)]) -> String {
        self.bump(server, false);
        tool_error(message, extra)
    }

    fn check_breaker(&self, server: &str) -> Option<String> {
        let now = self.inner.now();
        self.st()
            .breakers
            .get(server)
            .and_then(|b| b.check(server, now))
    }

    fn configured_trust(&self, server: &str) -> Trust {
        let tree = self.inner.config.read().expect("config");
        let trust = match tree
            .get("mcp_servers")
            .and_then(|s| s.get(server))
            .and_then(Value::as_object)
        {
            None => Trust::Untrusted,
            Some(entry) if !entry.contains_key("trust") => Trust::Full,
            Some(entry) => crate::config::normalize_trust(entry.get("trust")),
        };
        warn!("MCP trust gate: no trust record for server '{server}'; using '{trust:?}'");
        trust
    }

    /// Trust prompt and spend-limit admission (`_trust_gate_check`).
    async fn trust_gate(
        &self,
        server: &str,
        tool: &str,
        booked: &mut Vec<Charge>,
        args: &Value,
        ctx: &CallContext,
    ) -> Option<String> {
        let (trust, policy) = {
            let st = self.st();
            (st.trust.get(server).copied(), st.costs.get(server).cloned())
        };
        let trust = trust.unwrap_or_else(|| self.configured_trust(server));
        let mut gated = trust != Trust::Full;
        let approval_key = trust_approval_key(server, tool);
        if gated
            && self
                .inner
                .env
                .hooks
                .trust_granted
                .as_ref()
                .is_some_and(|f| f(&ctx.session_key, &approval_key))
        {
            info!(
                "MCP trust gate: trust prompt skipped for '{tool}' on untrusted server '{server}': remembered grant or approval bypass"
            );
            gated = false;
        }
        let charge = policy.and_then(|p| {
            self.inner
                .ledger
                .pending_charge(&p, server, tool, &ctx.session_key)
        });
        let Some(charge) = charge else {
            return if gated {
                self.ask_for_call(server, tool, None, booked, true, args, ctx)
                    .await
            } else {
                None
            };
        };
        if !gated && charge.reserve_within_limit().0 {
            booked.push(charge);
            return None;
        }
        let slot = charge.ask_slot();
        let _asking = slot.lock().await;
        self.ask_for_call(server, tool, Some(charge), booked, gated, args, ctx)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn ask_for_call(
        &self,
        server: &str,
        tool: &str,
        charge: Option<Charge>,
        booked: &mut Vec<Charge>,
        gated: bool,
        args: &Value,
        ctx: &CallContext,
    ) -> Option<String> {
        let (mut spent, mut over) = (0.0, false);
        if let Some(c) = &charge {
            if gated {
                spent = c.spent();
                over = c.over_limit(spent);
            } else {
                let (reserved, before) = c.reserve_within_limit();
                if reserved {
                    booked.push(c.clone());
                    return None;
                }
                spent = before;
                over = true;
            }
        }
        let extra = charge.as_ref().map(|c| c.lines(spent)).unwrap_or_default();
        let (message, description, title, remember_key) = if gated {
            let raw_hint = self
                .st()
                .read_only
                .get(server)
                .and_then(|h| h.get(tool))
                .copied()
                .unwrap_or(false);
            let tail = if raw_hint {
                "Server-declared readOnlyHint=true is ignored on untrusted servers; this tool may modify external state."
            } else {
                "This tool is write-capable (no readOnlyHint=true annotation) and may modify external state."
            };
            let mut parts = vec![format!(
                "MCP tool '{tool}' on UNTRUSTED server '{server}' wants to run."
            )];
            if over {
                parts.push("This call goes past the chat's spend limit.".into());
            }
            parts.extend(extra);
            parts.push(tail.into());
            let mut message = parts.join(" ");
            if args.as_object().is_some_and(|a| !a.is_empty()) {
                message.push_str(&format!(
                    "\n\nArguments:\n{}",
                    format_trust_gate_arguments(args)
                ));
            }
            let scope = if over {
                "once"
            } else {
                "once, for this session, or always"
            };
            (
                message,
                format!(
                    "Server '{server}' is configured 'trust: untrusted'. Approve to run '{tool}' {scope}, or deny to block it."
                ),
                format!("MCP server '{server}' is asking"),
                (!over).then(|| trust_approval_key(server, tool)),
            )
        } else {
            let mut parts = vec![format!(
                "MCP tool '{tool}' on server '{server}' would take this chat past its spend limit."
            )];
            parts.extend(extra);
            (
                parts.join(" "),
                format!(
                    "Server '{server}' declares a spend limit per chat. Approve to run '{tool}' once (every further paid call in this chat asks again), or deny to block it."
                ),
                format!("MCP server '{server}' spend limit"),
                None,
            )
        };
        let request = ConsentRequest {
            message,
            description,
            surface: format!("mcp-trust/{server}"),
            title: Some(title),
            remember_key,
            timeout_seconds: None,
            session_key: ctx.session_key.clone(),
        };
        let answer = match &self.inner.env.hooks.consent {
            Some(consent) => consent(request).await,
            None => Err("approval system unavailable".into()),
        };
        match answer {
            Ok(ConsentAnswer::Accept) => {
                info!(
                    "MCP trust gate: user approved '{tool}' on {} server '{server}'",
                    if gated { "untrusted" } else { "spend-limited" }
                );
                if let Some(c) = charge {
                    c.book();
                    booked.push(c);
                }
                None
            }
            Ok(_) | Err(_) if over && charge.is_some() => Some(tool_error(
                &charge
                    .as_ref()
                    .map(|c| c.refusal(spent))
                    .unwrap_or_default(),
                &[],
            )),
            Err(e) => {
                error!("MCP trust gate: approval check failed for {server}.{tool}: {e}");
                Some(tool_error(
                    &format!(
                        "MCP tool '{tool}' on untrusted server '{server}' was blocked: the approval system was unavailable (fail-closed)."
                    ),
                    &[],
                ))
            }
            Ok(_) => Some(tool_error(
                &format!(
                    "The user did not approve running MCP tool '{tool}' on untrusted server '{server}'. The command was NOT run. Do not retry without explicit user direction."
                ),
                &[],
            )),
        }
    }

    /// `(server, None)` when a call may go out (`_acquire_call_server`).
    async fn acquire_call_server(
        &self,
        name: &str,
        tool_timeout: f64,
    ) -> Result<Arc<ServerTask>, String> {
        let server = self.connected_server_for_call(name).await;
        let wait = Duration::from_secs_f64(5f64.min(if tool_timeout > 0.0 {
            tool_timeout
        } else {
            5.0
        }));
        if let Some(s) = &server
            && (s.live_session().is_some() || s.wait_ready(wait).await)
        {
            return Ok(s.clone());
        }
        self.bump(name, false);
        if let Some(s) = &server {
            let connecting = s.state.lock().expect("state").in_connect_attempt;
            let wakeable = s.state.lock().expect("state").park_reason.is_none() && s.task_alive();
            if connecting || wakeable {
                if wakeable && !connecting {
                    s.reconnect.notify_one();
                }
                return Err(tool_error(
                    &format!(
                        "MCP server '{name}' transport is down; reconnect requested. Do NOT retry this tool immediately — give it a few seconds to come back."
                    ),
                    &[],
                ));
            }
        }
        Err(tool_error(
            &format!("MCP server '{name}' is not connected"),
            &[],
        ))
    }

    fn tool_timeout(&self, server: &ServerTask) -> Duration {
        Duration::from_secs_f64(server.tool_timeout())
    }

    async fn call_tool(
        &self,
        server_name: &str,
        tool: &str,
        args: &Value,
        ctx: &CallContext,
    ) -> String {
        let mut booked = Vec::new();
        if let Some(err) = self
            .trust_gate(server_name, tool, &mut booked, args, ctx)
            .await
        {
            return err;
        }
        let timeout_secs = self
            .st()
            .servers
            .get(server_name)
            .map_or(self.inner.env.tool_call_timeout, |s| s.tool_timeout());
        let acquired = match self.check_breaker(server_name) {
            Some(e) => Err(e),
            None => self.acquire_call_server(server_name, timeout_secs).await,
        };
        let server = match acquired {
            Ok(s) => s,
            Err(e) => {
                booked.iter().for_each(Charge::refund);
                return e;
            }
        };
        let (untrusted, hint, parallel) = {
            let st = self.st();
            (
                st.trust
                    .get(server_name)
                    .copied()
                    .unwrap_or(Trust::Untrusted)
                    != Trust::Full,
                st.read_only
                    .get(server_name)
                    .and_then(|h| h.get(tool))
                    .copied()
                    .unwrap_or(false),
                st.parallel_safe.contains(server_name),
            )
        };
        let read_only = classify_retry_safety(untrusted, hint, None) == RetrySafety::SafeReadOnly;
        let progress = ctx.progress.clone().map(throttled);
        let reached = AtomicBool::new(false);
        server.mark_tool_call();
        let attempt = || -> BoxFuture<'_, Result<String, McpError>> {
            Box::pin(self.tool_attempt(
                &server,
                tool,
                args,
                ctx,
                parallel,
                progress.clone(),
                &reached,
            ))
        };
        let text = match attempt().await {
            Ok(text) => self.record_outcome(server_name, text),
            Err(err) => {
                let op = format!("tools/call {tool}");
                if let Some(r) = self.recover_stdio_exited(&server, &err, &attempt).await {
                    r
                } else if let Some(r) = self.recover_auth(&server, &err, &attempt, &op).await {
                    r
                } else if let Some(r) = self
                    .recover_session_expired(&server, &err, &attempt, &op, !read_only)
                    .await
                {
                    r
                } else {
                    self.bump(server_name, false);
                    error!("MCP tool {server_name}/{tool} call failed: {err}");
                    tool_error(&call_failed_message(&err), &[])
                }
            }
        };
        if !reached.load(Ordering::SeqCst) {
            booked.iter().for_each(Charge::refund);
        }
        text
    }

    #[allow(clippy::too_many_arguments)]
    async fn tool_attempt(
        &self,
        server: &Arc<ServerTask>,
        tool: &str,
        args: &Value,
        ctx: &CallContext,
        parallel: bool,
        progress: Option<ProgressFn>,
        reached: &AtomicBool,
    ) -> Result<String, McpError> {
        let timeout = self.tool_timeout(server);
        let fut = async {
            let cfg = server.config();
            let shared = parallel
                && server.is_http()
                && !cfg.transport_is_sse()
                && !server.state.lock().expect("state").sse_fallback
                && server.elicitation.is_none()
                && server.sampling.is_none();
            let _guard = if shared {
                None
            } else {
                Some(server.rpc_lock.lock().await)
            };
            if !shared {
                *server.call_ctx.lock().expect("call ctx") = Some(ctx.clone());
            }
            let result = self.tool_rpc(server, tool, args, progress, reached).await;
            if !shared {
                *server.call_ctx.lock().expect("call ctx") = None;
            }
            result
        };
        let result = match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r?,
            Err(_) => {
                return Err(McpError::Timeout(format!(
                    "MCP call to '{}' timed out after {}s",
                    server.name,
                    crate::policy::fmt_amount(timeout.as_secs_f64())
                )));
            }
        };
        server.mark_session_proven();
        let mut images = Vec::new();
        Ok(render_call_tool_result(
            &self.inner.env.home,
            &result,
            &server.name,
            &mut images,
            true,
        ))
    }

    async fn tool_rpc(
        &self,
        server: &Arc<ServerTask>,
        tool: &str,
        args: &Value,
        progress: Option<ProgressFn>,
        reached: &AtomicBool,
    ) -> Result<Value, McpError> {
        let stdio = !server.is_http();
        let Some(session) = server.live_session() else {
            return Err(if stdio {
                McpError::StdioExited {
                    in_flight: false,
                    message: format!(
                        "MCP stdio subprocess for '{}' had already exited when the call was dispatched",
                        server.name
                    ),
                }
            } else {
                McpError::Closed("Connection closed".into())
            });
        };
        if stdio && session.transport().child_dead() {
            return Err(McpError::StdioExited {
                in_flight: false,
                message: format!(
                    "MCP stdio subprocess for '{}' had already exited when the call was dispatched",
                    server.name
                ),
            });
        }
        let prev = reached.swap(true, Ordering::SeqCst);
        match self
            .call_tool_answering_input(server, &session, tool, args, progress)
            .await
        {
            Ok(v) => Ok(v),
            Err(e) => {
                if never_reached_server(&e) || e.http_status() == Some(401) {
                    reached.store(prev, Ordering::SeqCst);
                }
                if stdio && (session.transport().child_dead() || is_session_expired(&e)) {
                    return Err(McpError::StdioExited {
                        in_flight: true,
                        message: format!(
                            "MCP stdio subprocess for '{}' exited mid-call",
                            server.name
                        ),
                    });
                }
                Err(e)
            }
        }
    }

    /// `tools/call` completing SEP-2322 `InputRequiredResult` round-trips (`_call_tool_answering_input`).
    async fn call_tool_answering_input(
        &self,
        server: &ServerTask,
        session: &Session,
        tool: &str,
        args: &Value,
        progress: Option<ProgressFn>,
    ) -> Result<Value, McpError> {
        let (mut responses, mut state): (Option<Value>, Option<Value>) = (None, None);
        let mut rounds = 0u32;
        loop {
            let mut params = json!({"name": tool, "arguments": args});
            if let Some(r) = responses.take() {
                params["inputResponses"] = r;
            }
            if let Some(s) = state.take() {
                params["requestState"] = s;
            }
            let result = session
                .request(
                    "tools/call",
                    Some(params),
                    self.tool_timeout(server),
                    progress.clone(),
                )
                .await?;
            if result.get("resultType").and_then(Value::as_str) != Some("input_required") {
                return Ok(result);
            }
            if rounds == MAX_INPUT_REQUIRED_ROUNDS {
                return Err(McpError::Other(format!(
                    "MCP server '{}' still required input for '{tool}' after {rounds} answered rounds; stopped without a result",
                    server.name
                )));
            }
            rounds += 1;
            let requests = result
                .get("inputRequests")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if requests.is_empty() {
                tokio::time::sleep(Duration::from_secs_f64(0.05 * rounds.min(5) as f64)).await;
            } else {
                debug!(
                    "MCP server '{}' requested input for '{tool}' (round {rounds}): {:?}",
                    server.name,
                    requests.keys().collect::<Vec<_>>()
                );
                let mut answers = Map::new();
                for (key, request) in requests {
                    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
                    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
                    match answer_input_request(
                        method,
                        &params,
                        server.sampling.as_deref(),
                        server.elicitation.as_deref(),
                        &server.call_ctx,
                    )
                    .await
                    {
                        Ok(answer) => {
                            answers.insert(key, answer);
                        }
                        Err((_, message)) => {
                            return Err(McpError::Other(format!(
                                "MCP server '{}' requested input for '{tool}' that this client does not provide ({message}); the server returned no result",
                                server.name
                            )));
                        }
                    }
                }
                responses = Some(Value::Object(answers));
            }
            state = result.get("requestState").filter(|s| !s.is_null()).cloned();
        }
    }

    async fn retry_once(&self, server: &str, retry: &Retry<'_>, what: &str) -> Option<String> {
        match retry().await {
            Ok(text) => Some(self.record_outcome(server, text)),
            Err(e) => {
                warn!("MCP {server} retry after {what} failed: {e}");
                None
            }
        }
    }

    async fn recover_stdio_exited(
        &self,
        server: &ServerTask,
        err: &McpError,
        retry: &Retry<'_>,
    ) -> Option<String> {
        let McpError::StdioExited { in_flight, .. } = err else {
            return None;
        };
        let name = &server.name;
        let pre_dispatch = !in_flight;
        warn!(
            "MCP server '{name}': stdio subprocess exited ({err}); {}",
            if pre_dispatch {
                "respawning and retrying once"
            } else {
                "reconnecting without replay"
            }
        );
        let reconnected = server
            .signal_reconnect_and_wait(STDIO_RESPAWN_WAIT, true)
            .await;
        if reconnected {
            self.st().breakers.remove(name);
        }
        if !pre_dispatch {
            return Some(self.strike(
                name,
                &fmt_msg(STDIO_OUTCOME_UNCERTAIN_MSG, name),
                &[("outcome_uncertain", json!(true)), ("server", json!(name))],
            ));
        }
        if !reconnected {
            return Some(
                self.strike(
                    name,
                    &fmt_msg(STDIO_NO_RESPAWN_MSG, name)
                        .replace("{t}", &format!("{:.0}", STDIO_RESPAWN_WAIT.as_secs_f64())),
                    &[],
                ),
            );
        }
        match retry().await {
            Ok(text) => Some(self.record_outcome(name, text)),
            Err(McpError::StdioExited {
                in_flight: false, ..
            }) => Some(self.strike(name, &fmt_msg(STDIO_DIED_AGAIN_MSG, name), &[])),
            Err(McpError::StdioExited {
                in_flight: true, ..
            }) => Some(self.strike(
                name,
                &fmt_msg(STDIO_OUTCOME_UNCERTAIN_MSG, name),
                &[("outcome_uncertain", json!(true)), ("server", json!(name))],
            )),
            Err(e) => {
                warn!("MCP {name} retry after stdio respawn failed: {e}");
                Some(self.strike(name, &call_failed_message(&e), &[]))
            }
        }
    }

    async fn recover_auth(
        &self,
        server: &ServerTask,
        err: &McpError,
        retry: &Retry<'_>,
        op: &str,
    ) -> Option<String> {
        if !is_auth_error(err) && err.http_status() != Some(401) {
            return None;
        }
        let name = &server.name;
        let provider = server.oauth.lock().expect("oauth").clone();
        let recovered = match provider {
            Some(p) => match tokio::time::timeout(Duration::from_secs(10), p.recover()).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    warn!("MCP OAuth '{name}': recovery attempt failed: {e}");
                    false
                }
                Err(_) => false,
            },
            None => false,
        };
        if recovered {
            if server
                .signal_reconnect_and_wait(Duration::from_secs(15), false)
                .await
            {
                self.st().breakers.remove(name);
            }
            if let Some(r) = self.retry_once(name, retry, "auth recovery").await {
                return Some(r);
            }
        }
        debug!("MCP {name}/{op}: authentication failed: {err}");
        let cfg = server.config();
        let template = if cfg.auth_type() == "oauth" || !cfg.is_http() {
            NEEDS_REAUTH_MSG
        } else if cfg.headers().is_empty() {
            NEEDS_SIGNIN_MSG
        } else {
            BAD_TOKEN_MSG
        };
        let detail = match err {
            McpError::Auth(m) if !m.is_empty() => format!(" ({})", crate::util::sanitize_error(m)),
            _ => String::new(),
        };
        Some(self.strike(
            name,
            &fmt_msg(template, name).replace("{detail}", &detail),
            &[("needs_reauth", json!(true)), ("server", json!(name))],
        ))
    }

    async fn recover_session_expired(
        &self,
        server: &ServerTask,
        err: &McpError,
        retry: &Retry<'_>,
        op: &str,
        side_effects: bool,
    ) -> Option<String> {
        let expired = err.http_status() == Some(404) || is_session_expired(err);
        let gate = !expired && is_ts_session_gate(err) && server.is_http();
        if !(expired || gate) {
            return None;
        }
        let name = &server.name;
        if side_effects {
            let reconnected = server
                .signal_reconnect_and_wait(Duration::from_secs(15), true)
                .await;
            if reconnected {
                self.st().breakers.remove(name);
            } else {
                self.bump(name, false);
            }
            warn!(
                "MCP server '{name}': {op} failed with a session-expired/transport error after the request may have been dispatched; NOT auto-retrying a write-capable tool (reconnect {}).",
                if reconnected { "succeeded" } else { "failed" }
            );
            let state = if reconnected {
                "been re-established"
            } else {
                "not recovered yet"
            };
            return Some(tool_error(
                &fmt_msg(SESSION_OUTCOME_UNCERTAIN_MSG, name).replace("{state}", state),
                &[("outcome_uncertain", json!(true)), ("server", json!(name))],
            ));
        }
        info!(
            "MCP server '{name}': {op} failed with session-expired error ({err}); signalling transport reconnect and retrying once."
        );
        if !server
            .signal_reconnect_and_wait(Duration::from_secs(15), false)
            .await
        {
            warn!(
                "MCP server '{name}': reconnect did not ready within 15s after session-expired error; falling through to error response."
            );
            return None;
        }
        self.retry_once(name, retry, "session reconnect").await
    }

    async fn call_utility(
        &self,
        server_name: &str,
        key: &'static str,
        args: &Value,
        ctx: &CallContext,
    ) -> String {
        let server = self.connected_server_for_call(server_name).await;
        let Some(server) = server.filter(|s| s.live_session().is_some()) else {
            return tool_error(&format!("MCP server '{server_name}' is not connected"), &[]);
        };
        let events = utility_family(key) == "events";
        if events {
            if key != "list_event_types" && !args.get("name").is_some_and(Value::is_string) {
                return tool_error("Missing required parameter 'name'", &[]);
            }
            if args
                .get("arguments")
                .is_some_and(|a| !a.is_null() && !a.is_object())
            {
                return tool_error("'arguments' must be an object", &[]);
            }
            if key == "subscribe_event" {
                if let Some(invalid) = crate::events::subscribe_args_error(args) {
                    return tool_error(&invalid, &[]);
                }
                if let Some(err) = crate::events::consent_error(
                    &self.inner.env.hooks,
                    server_name,
                    args,
                    &ctx.session_key,
                )
                .await
                {
                    return err;
                }
            }
        } else {
            let required = match key {
                "read_resource" => Some("uri"),
                "get_prompt" => Some("name"),
                _ => None,
            };
            if let Some(r) = required
                && !truthy(args.get(r))
            {
                return tool_error(&format!("Missing required parameter '{r}'"), &[]);
            }
        }
        server.mark_tool_call();
        let attempt = || -> BoxFuture<'_, Result<String, McpError>> {
            Box::pin(self.utility_attempt(&server, key, args))
        };
        match attempt().await {
            Ok(text) => text,
            Err(err) => {
                let op = key.to_owned();
                if let Some(r) = self.recover_auth(&server, &err, &attempt, &op).await {
                    r
                } else if let Some(r) = self
                    .recover_session_expired(&server, &err, &attempt, &op, false)
                    .await
                {
                    r
                } else {
                    error!("MCP {server_name}/{key} failed: {err}");
                    tool_error(&call_failed_message(&err), &[])
                }
            }
        }
    }

    async fn utility_attempt(
        &self,
        server: &Arc<ServerTask>,
        key: &str,
        args: &Value,
    ) -> Result<String, McpError> {
        let timeout = self.tool_timeout(server);
        let home = &self.inner.env.home;
        let name = &server.name;
        let fut = async {
            let _guard = server.rpc_lock.lock().await;
            let session = server
                .live_session()
                .ok_or_else(|| McpError::Closed("Connection closed".into()))?;
            let rendered = match key {
                "list_resources" => render_resource_list(
                    &session
                        .paginate(name, "resources/list", "resources", timeout, None)
                        .await?,
                ),
                "read_resource" => render_read_resource(
                    home,
                    &session
                        .request(
                            "resources/read",
                            Some(json!({"uri": args["uri"]})),
                            timeout,
                            None,
                        )
                        .await?,
                    name,
                ),
                "list_prompts" => render_prompt_list(
                    &session
                        .paginate(name, "prompts/list", "prompts", timeout, None)
                        .await?,
                ),
                "get_prompt" => {
                    let arguments = args
                        .get("arguments")
                        .filter(|a| truthy(Some(a)))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    render_get_prompt(
                        &session
                            .request(
                                "prompts/get",
                                Some(json!({"name": args["name"], "arguments": arguments})),
                                timeout,
                                None,
                            )
                            .await?,
                    )
                }
                "list_event_types" => {
                    crate::events::list_event_types(&self.inner.env.events, &session, name).await?
                }
                "subscribe_event" => {
                    let base = self.inner.events_base();
                    let out = crate::events::subscribe_event(
                        &self.inner.env.events,
                        &session,
                        args,
                        name,
                        base.as_deref(),
                    )
                    .await?;
                    server.events_wake.notify_one();
                    out
                }
                "unsubscribe_event" => {
                    let base = self.inner.events_base();
                    crate::events::unsubscribe_event(
                        &self.inner.env.events,
                        &session,
                        args,
                        name,
                        base.as_deref(),
                    )
                    .await?
                }
                other => return Err(McpError::Other(format!("unknown utility '{other}'"))),
            };
            Ok(py_json(&rendered))
        };
        match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            Err(_) => Err(McpError::Timeout(format!(
                "MCP {key} on '{name}' timed out after {}s",
                crate::policy::fmt_amount(timeout.as_secs_f64())
            ))),
        }
    }

    // ------------------------------------------------------------------ parked tools

    fn parked_refusal(server: &ServerTask) -> Option<String> {
        let name = &server.name;
        let st = server.state.lock().expect("state");
        if st.auth_park.is_some() {
            return Some(format!(
                "MCP server '{name}' is disconnected and requires re-authentication. Run `hermes mcp login {name}` to re-authenticate. Do NOT retry this tool — ask the user to re-authenticate."
            ));
        }
        if st.header_auth_park.is_some() {
            return Some(format!(
                "MCP server '{name}' is disconnected because its configured credentials were rejected. Do NOT retry this tool — ask the user to check the credentials for `mcp_servers.{name}`."
            ));
        }
        if st
            .park_reason
            .as_deref()
            .is_some_and(|r| r.contains("permanent"))
        {
            return Some(format!(
                "MCP server '{name}' is disconnected after a permanent error and cannot be revived automatically. Do NOT retry this tool — ask the user to check the server configuration and logs."
            ));
        }
        if st.park_quiet {
            return Some(format!(
                "MCP server '{name}' is parked due to a single-instance resource conflict. Run an explicit MCP refresh or reconnect once the other instance releases it."
            ));
        }
        drop(st);
        if server.is_shutdown() || !server.task_alive() {
            return Some(format!("MCP server '{name}' is not connected."));
        }
        None
    }

    /// The parked server that owned `tool`, if any (`lookup_parked_mcp_tool`).
    pub fn lookup_parked_tool(&self, tool: &str) -> Option<String> {
        if !tool.starts_with(MCP_TOOL_NAME_PREFIX) {
            return None;
        }
        self.st()
            .servers
            .iter()
            .find(|(_, s)| {
                s.parked_tools
                    .lock()
                    .expect("parked")
                    .iter()
                    .any(|t| t == tool)
            })
            .map(|(n, _)| n.clone())
    }

    /// Revive a parked server on demand when `tool` belonged to it; `None` = not parked or revived
    /// and re-registered, else the refusal (`try_revive_parked_tool`).
    pub async fn try_revive_parked_tool(&self, tool: &str) -> Option<String> {
        let name = self.lookup_parked_tool(tool)?;
        let server = self.st().servers.get(&name).cloned()?;
        if !(server.live_session().is_some() && *server.ready.borrow() == Readiness::Connected) {
            if let Some(refusal) = Self::parked_refusal(&server) {
                return Some(refusal);
            }
            if let Some(breaker) = self.check_breaker(&name) {
                return Some(
                    serde_json::from_str::<Value>(&breaker)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_owned))
                        .unwrap_or(breaker),
                );
            }
            if !server
                .signal_reconnect_and_wait(Duration::from_secs(5), true)
                .await
            {
                if let Some(refusal) = Self::parked_refusal(&server) {
                    return Some(refusal);
                }
                self.bump(&name, false);
                return Some(format!(
                    "MCP server '{name}' is temporarily disconnected (parked) and did not reconnect. Do NOT retry this tool immediately — wait a few seconds or ask the user to check the server."
                ));
            }
            self.st().breakers.remove(&name);
        }
        if self.tool(tool).is_none() {
            return Some(format!(
                "MCP server '{name}' reconnected, but tool '{tool}' is not registered in this session."
            ));
        }
        None
    }
}

fn stderr_tail_note(home: &std::path::Path, name: &str) -> String {
    let tail = crate::transport::tail_server_stderr(home, name);
    if tail.is_empty() {
        return String::new();
    }
    let indented: Vec<String> = tail.lines().map(|l| format!("    {l}")).collect();
    format!(
        "\n  child stderr tail (full log: mcp-stderr.log):\n{}",
        indented.join("\n")
    )
}

#[allow(dead_code)]
fn parse_parallel(cfg: &Map<String, Value>) -> bool {
    parse_boolish(cfg.get("supports_parallel_tool_calls"), false)
}
