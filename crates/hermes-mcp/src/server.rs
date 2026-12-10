//! One MCP server connection: bring-up, negotiation, discovery, keepalive, reconnect with
//! backoff, park and self-probe (port of `tools/mcp/connection.py::MCPServerTask`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, warn};

use crate::config::{ServerConfig, require_rendered_remote};
use crate::elicitation::{ElicitationHandler, SamplingHandler, server_request_handler};
use crate::errors::{
    McpError, format_connect_error, is_auth_error, is_method_not_found, is_permanent,
    is_session_expired, is_streamable_http_rejection, validate_remote_url,
};
use crate::events::EventStore;
use crate::hooks::{CallContext, Hooks};
use crate::oauth::{OAuthProvider, OAuthUi};
use crate::session::{InitResult, Session, SessionEvent};
use crate::transport::{
    HttpSettings, HttpTransport, SseTransport, StdioLaunch, StdioTransport, Transport,
    build_http_client, build_safe_env, enrich_stdio_error, preflight_content_type,
    resolve_client_cert, resolve_stdio_command,
};
use crate::util::random_f64;

pub(crate) const MAX_RECONNECT_RETRIES: u32 = 5;
pub(crate) const MAX_INITIAL_CONNECT_RETRIES: u32 = 3;
pub(crate) const MAX_BACKOFF_SECONDS: f64 = 60.0;
pub(crate) const PARKED_RETRY_INTERVAL: f64 = 300.0;
pub(crate) const PARKED_PROBE_BACKOFF_MAX: f64 = 3600.0;
const KEEPALIVE_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_KEEPALIVE: f64 = 180.0;

/// Waits used for backoff and park probes (tests inject a recorder).
pub type Sleeper = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

/// `max(0, seconds * U(0.8, 1.2))` (`models.py::_jittered`).
pub(crate) fn jittered(seconds: f64) -> f64 {
    (seconds * random_f64(0.8, 1.2)).max(0.0)
}

/// Shared environment of every server task.
#[derive(Clone)]
pub(crate) struct ServerEnv {
    pub home: PathBuf,
    pub hooks: Hooks,
    pub oauth_ui: OAuthUi,
    pub tool_call_timeout: f64,
    pub active_profile: String,
    pub env: crate::config::EnvLookup,
    pub sleeper: Sleeper,
    pub config_loader: Option<Arc<dyn Fn() -> Option<Value> + Send + Sync>>,
    pub events: EventStore,
    pub osv_check: bool,
}

/// Callbacks into the manager (tool registration lives there).
pub(crate) trait Registrar: Send + Sync {
    fn register_server_tools(&self, server: &Arc<ServerTask>) -> Vec<String>;
    fn deregister(&self, names: &[String]);
    fn reset_error(&self, server: &str);
    fn events_base(&self) -> Option<String>;
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Readiness {
    Pending,
    Connected,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    Shutdown,
    Reconnect,
    Recycle,
}

#[derive(Debug, PartialEq, Eq)]
enum Woken {
    Shutdown,
    Reconnect,
    SelfProbe,
}

#[derive(Default)]
pub(crate) struct RunState {
    pub ever_connected: bool,
    pub session_proven: bool,
    pub reconnect_retries: u32,
    pub was_parked: bool,
    pub park_reason: Option<String>,
    pub park_quiet: bool,
    pub parked_probe_failures: u32,
    pub auth_park: Option<Vec<Option<(std::time::SystemTime, u64)>>>,
    pub header_auth_park: Option<String>,
    pub sse_fallback: bool,
    pub ping_unsupported: bool,
    pub error: Option<McpError>,
    pub recycled_reason: Option<String>,
    pub in_connect_attempt: bool,
    pub permanent_grace_used: bool,
    pub teardown_race: bool,
    pub suspect: Option<String>,
    pub connect_failure_seq: u64,
    pub last_park_line: Option<String>,
}

struct Budget {
    initial_retries: u32,
    backoff: f64,
}

/// One configured server's live connection.
pub(crate) struct ServerTask {
    pub name: String,
    pub env: ServerEnv,
    pub cfg: RwLock<ServerConfig>,
    pub session: RwLock<Option<Arc<Session>>>,
    pub init: RwLock<Option<InitResult>>,
    pub tools: RwLock<Vec<Value>>,
    pub list_cache_meta: Mutex<Map<String, Value>>,
    pub registered: Mutex<Vec<String>>,
    pub parked_tools: Mutex<Vec<String>>,
    pub state: Mutex<RunState>,
    pub ready: watch::Sender<Readiness>,
    pub generation: AtomicU64,
    pub reconnect: Notify,
    pub shutdown: watch::Sender<bool>,
    pub rpc_lock: Arc<tokio::sync::Mutex<()>>,
    pub refresh_lock: tokio::sync::Mutex<()>,
    pub call_ctx: Arc<Mutex<Option<CallContext>>>,
    pub sampling: Option<Arc<SamplingHandler>>,
    pub elicitation: Option<Arc<ElicitationHandler>>,
    pub oauth: Mutex<Option<Arc<OAuthProvider>>>,
    pub events_wake: Arc<Notify>,
    pub resolved_identity: Mutex<Option<String>>,
    lifecycle_started_at: Mutex<Instant>,
    last_tool_call_at: Mutex<Instant>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    registrar: Weak<dyn Registrar>,
    preflight_done: AtomicBool,
}

impl ServerTask {
    pub fn new(env: ServerEnv, cfg: ServerConfig, registrar: Weak<dyn Registrar>) -> Arc<Self> {
        let sampling_cfg = cfg.sub("sampling");
        let elicitation_cfg = cfg.sub("elicitation");
        let sampling = crate::config::parse_boolish(sampling_cfg.get("enabled"), true).then(|| {
            Arc::new(SamplingHandler::new(
                &cfg.name,
                &sampling_cfg,
                env.hooks.clone(),
            ))
        });
        let elicitation =
            crate::config::parse_boolish(elicitation_cfg.get("enabled"), true).then(|| {
                Arc::new(ElicitationHandler::new(
                    &cfg.name,
                    &elicitation_cfg,
                    env.hooks.clone(),
                ))
            });
        if cfg.is_http() && cfg.command().is_some() {
            warn!(
                "MCP server '{}' has both 'url' and 'command' in config. Using HTTP transport ('url'). Remove 'command' to silence this warning.",
                cfg.name
            );
        }
        let now = Instant::now();
        Arc::new(Self {
            name: cfg.name.clone(),
            env,
            cfg: RwLock::new(cfg),
            session: RwLock::new(None),
            init: RwLock::new(None),
            tools: RwLock::new(Vec::new()),
            list_cache_meta: Mutex::new(Map::new()),
            registered: Mutex::new(Vec::new()),
            parked_tools: Mutex::new(Vec::new()),
            state: Mutex::new(RunState::default()),
            ready: watch::channel(Readiness::Pending).0,
            generation: AtomicU64::new(0),
            reconnect: Notify::new(),
            shutdown: watch::channel(false).0,
            rpc_lock: Arc::new(tokio::sync::Mutex::new(())),
            refresh_lock: tokio::sync::Mutex::new(()),
            call_ctx: Arc::new(Mutex::new(None)),
            sampling,
            elicitation,
            oauth: Mutex::new(None),
            events_wake: Arc::new(Notify::new()),
            resolved_identity: Mutex::new(None),
            lifecycle_started_at: Mutex::new(now),
            last_tool_call_at: Mutex::new(now),
            task: Mutex::new(None),
            registrar,
            preflight_done: AtomicBool::new(false),
        })
    }

    pub fn config(&self) -> ServerConfig {
        self.cfg.read().expect("cfg").clone()
    }

    pub fn is_http(&self) -> bool {
        self.cfg.read().expect("cfg").is_http()
    }

    pub fn tool_timeout(&self) -> f64 {
        self.cfg
            .read()
            .expect("cfg")
            .tool_timeout(self.env.tool_call_timeout)
    }

    pub fn live_session(&self) -> Option<Arc<Session>> {
        self.session
            .read()
            .expect("session")
            .clone()
            .filter(|s| !s.is_closed())
    }

    pub fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow()
    }

    pub fn mark_tool_call(&self) {
        *self.last_tool_call_at.lock().expect("clock") = Instant::now();
    }

    pub fn is_recycled_stdio(&self) -> bool {
        !self.is_http() && self.state.lock().expect("state").recycled_reason.is_some()
    }

    pub fn advertises(&self, family: &str) -> bool {
        self.init
            .read()
            .expect("init")
            .as_ref()
            .is_none_or(|i| i.advertises(family))
    }

    fn registrar(&self) -> Option<Arc<dyn Registrar>> {
        self.registrar.upgrade()
    }

    /// Spawn the supervisor and wait for the first ready/failed signal (`MCPServerTask.start`).
    pub async fn start(self: &Arc<Self>) -> Result<(), McpError> {
        let mut rx = self.ready.subscribe();
        let me = self.clone();
        *self.task.lock().expect("task") = Some(tokio::spawn(async move { me.run().await }));
        loop {
            match rx.borrow_and_update().clone() {
                Readiness::Connected => return Ok(()),
                Readiness::Failed(msg) => {
                    let err = self.state.lock().expect("state").error.clone();
                    return Err(err.unwrap_or(McpError::Other(msg)));
                }
                Readiness::Pending => {}
            }
            if rx.changed().await.is_err() {
                return Err(McpError::Other("server task ended".into()));
            }
        }
    }

    pub fn task_alive(&self) -> bool {
        self.task
            .lock()
            .expect("task")
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    /// Stop the supervisor, close the session and deregister tools (`MCPServerTask.shutdown`).
    pub async fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let _ = self.shutdown.send(true);
        self.reconnect.notify_one();
        let task = self.task.lock().expect("task").take();
        if let Some(mut task) = task
            && tokio::time::timeout(Duration::from_secs(10), &mut task)
                .await
                .is_err()
        {
            warn!(
                "MCP server '{}' shutdown timed out, cancelling task",
                self.name
            );
            task.abort();
        }
        let session = self.session.write().expect("session").take();
        if let Some(session) = session {
            session.close().await;
        }
        self.parked_tools.lock().expect("parked").clear();
        self.deregister_tools();
        let _ = self.ready.send(Readiness::Pending);
    }

    fn deregister_tools(&self) {
        let names = std::mem::take(&mut *self.registered.lock().expect("registered"));
        if let Some(r) = self.registrar() {
            r.deregister(&names);
        }
    }

    fn publish_error(&self, err: McpError) {
        let msg = err.to_string();
        self.state.lock().expect("state").error = Some(err);
        let _ = self.ready.send(Readiness::Failed(msg));
    }

    pub fn mark_session_proven(&self) {
        let mut st = self.state.lock().expect("state");
        if st.session_proven {
            return;
        }
        st.session_proven = true;
        st.reconnect_retries = 0;
        st.park_reason = None;
        st.parked_probe_failures = 0;
        if st.was_parked {
            st.was_parked = false;
            warn!(
                "MCP server '{}': revived — session healthy again after parking (state: parked → connected)",
                self.name
            );
        }
        st.permanent_grace_used = false;
        st.teardown_race = false;
        st.suspect = None;
    }

    fn mark_suspect(&self, reason: String) {
        let mut st = self.state.lock().expect("state");
        if st.suspect.is_none() {
            warn!(
                "MCP server '{}': connection marked suspect ({reason})",
                self.name
            );
        }
        st.suspect = Some(reason);
    }

    fn log_park(&self, line: String) {
        let mut st = self.state.lock().expect("state");
        if st.was_parked && st.last_park_line.as_deref() == Some(line.as_str()) {
            debug!("{line}");
        } else {
            warn!("{line}");
            st.last_park_line = Some(line);
        }
    }

    async fn wait_woken(&self, timeout: Option<Duration>) -> Woken {
        let mut shutdown = self.shutdown.subscribe();
        if *shutdown.borrow() {
            return Woken::Shutdown;
        }
        let sleep: BoxFuture<'static, ()> = match timeout {
            Some(t) => (self.env.sleeper)(t),
            None => Box::pin(futures::future::pending()),
        };
        tokio::select! {
            _ = shutdown.changed() => Woken::Shutdown,
            _ = self.reconnect.notified() => if self.is_shutdown() { Woken::Shutdown } else { Woken::Reconnect },
            _ = sleep => if self.is_shutdown() { Woken::Shutdown } else { Woken::SelfProbe },
        }
    }

    fn still_configured_enabled(&self) -> bool {
        let Some(loader) = &self.env.config_loader else {
            return true;
        };
        let Some(tree) = loader() else { return true };
        tree.get("mcp_servers")
            .and_then(|s| s.get(&self.name))
            .and_then(Value::as_object)
            .is_some_and(crate::config::server_enabled)
    }

    fn next_park_probe_timeout(&self) -> f64 {
        let failures = self.state.lock().expect("state").parked_probe_failures;
        if failures == 0 {
            PARKED_RETRY_INTERVAL
        } else {
            (PARKED_RETRY_INTERVAL * 2f64.powi(failures as i32)).min(PARKED_PROBE_BACKOFF_MAX)
        }
    }

    /// Park: tools deregistered, self-probe on a growing interval until revived (`_park`).
    /// True when shutdown arrived meanwhile.
    async fn park(&self, reason: &str, quiet: bool) -> bool {
        {
            let mut st = self.state.lock().expect("state");
            st.was_parked = true;
            st.park_reason = Some(reason.into());
            st.park_quiet = quiet;
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.session.write().expect("session") = None;
        if self.state.lock().expect("state").error.is_none() {
            let _ = self.ready.send(Readiness::Pending);
        }
        let registered = self.registered.lock().expect("registered").clone();
        if !registered.is_empty() {
            self.parked_tools.lock().expect("parked").extend(registered);
        }
        self.deregister_tools();
        let mut paused = false;
        loop {
            let timeout = (!quiet).then(|| Duration::from_secs_f64(self.next_park_probe_timeout()));
            let outcome = self.wait_woken(timeout).await;
            if outcome == Woken::Shutdown {
                return true;
            }
            if outcome == Woken::SelfProbe && !self.still_configured_enabled() {
                if !paused {
                    info!(
                        "MCP server '{}': parked entry is disabled or gone from mcp_servers; pausing the self-probe until it is re-enabled",
                        self.name
                    );
                }
                paused = true;
                continue;
            }
            if outcome == Woken::SelfProbe && self.header_auth_probe_gated() {
                debug!(
                    "MCP server '{}': parked on rejected credentials; connection inputs unchanged, skipping self-probe",
                    self.name
                );
                continue;
            }
            let mut st = self.state.lock().expect("state");
            st.parked_probe_failures += 1;
            st.park_quiet = false;
            debug!(
                "MCP server '{}': attempting revival {reason} ({outcome:?}); rebuilding transport.",
                self.name
            );
            return false;
        }
    }

    fn header_auth_probe_gated(&self) -> bool {
        let Some(key) = self.state.lock().expect("state").header_auth_park.clone() else {
            return false;
        };
        let Some(tree) = self.env.config_loader.as_ref().and_then(|l| l()) else {
            return false;
        };
        let Some(raw) = tree
            .get("mcp_servers")
            .and_then(|s| s.get(&self.name))
            .and_then(Value::as_object)
        else {
            return false;
        };
        let fresh = ServerConfig::new(&self.name, raw.clone(), &*self.env.env);
        header_auth_key(&fresh, &self.env.active_profile) == key
    }

    async fn run(self: Arc<Self>) {
        if !self.prepare_run().await {
            return;
        }
        self.state.lock().expect("state").reconnect_retries = 0;
        let mut budget = Budget {
            initial_retries: 0,
            backoff: 1.0,
        };
        let mut rebuild = false;
        loop {
            if rebuild {
                self.refresh_remote_config();
            }
            rebuild = true;
            {
                let mut st = self.state.lock().expect("state");
                st.auth_park = None;
                st.header_auth_park = None;
                st.in_connect_attempt = true;
            }
            let attempt = self.attempt().await;
            self.state.lock().expect("state").in_connect_attempt = false;
            let session = self.session.write().expect("session").take();
            if let Some(session) = session {
                session.close().await;
            }
            let keep_going = match attempt {
                Ok(reason) => self.on_clean_return(reason, &mut budget).await,
                Err(err) => self.on_transport_error(err, &mut budget).await,
            };
            if !keep_going {
                break;
            }
        }
    }

    /// URL validation and content-type preflight (`_prepare_run`).
    async fn prepare_run(&self) -> bool {
        let cfg = self.config();
        if !cfg.is_http() {
            return true;
        }
        let result = async {
            let url = validate_remote_url(&self.name, cfg.get("url"))?;
            if !cfg.transport_is_sse()
                && !cfg.skip_preflight()
                && cfg.auth_type() != "oauth"
                && !self.preflight_done.swap(true, Ordering::SeqCst)
            {
                let client = build_http_client(
                    &url,
                    5.0,
                    5.0,
                    cfg.get("ssl_verify"),
                    resolve_client_cert(&self.name, &cfg.cfg)?.as_ref(),
                )?;
                preflight_content_type(&self.name, &url, &cfg.headers(), &client).await?;
            }
            Ok::<(), McpError>(())
        }
        .await;
        match result {
            Ok(()) => true,
            Err(e @ (McpError::InvalidUrl(_) | McpError::NonMcpEndpoint(_))) => {
                warn!("{e}");
                self.publish_error(e);
                false
            }
            Err(_) => true,
        }
    }

    /// Rebind a remote server whose definition changed in config.yaml (`_refresh_remote_config`).
    fn refresh_remote_config(&self) {
        if !self.is_http() {
            return;
        }
        let Some(tree) = self.env.config_loader.as_ref().and_then(|l| l()) else {
            return;
        };
        let Some(raw) = tree
            .get("mcp_servers")
            .and_then(|s| s.get(&self.name))
            .and_then(Value::as_object)
        else {
            return;
        };
        let fresh = ServerConfig::new(&self.name, raw.clone(), &*self.env.env);
        if !fresh.is_http() {
            return;
        }
        let current = self.config();
        let keys = [
            "url",
            "auth",
            "oauth",
            "headers",
            "transport",
            "client_cert",
            "client_key",
        ];
        if keys
            .iter()
            .all(|k| fresh.cfg.get(*k) == current.cfg.get(*k))
        {
            return;
        }
        info!(
            "MCP server '{}': definition changed in config.yaml ({:?} -> {:?}); rebuilding with the new one",
            self.name,
            current.url(),
            fresh.url()
        );
        *self.cfg.write().expect("cfg") = fresh;
        *self.oauth.lock().expect("oauth") = None;
        self.state.lock().expect("state").sse_fallback = false;
    }

    fn handler(&self) -> crate::session::ServerRequestHandler {
        server_request_handler(
            self.sampling.clone(),
            self.elicitation.clone(),
            self.call_ctx.clone(),
        )
    }

    fn client_caps(&self) -> Value {
        let mut caps = Map::new();
        if let Some(s) = &self.sampling {
            caps.insert("sampling".into(), s.capability());
        }
        if self.elicitation.is_some() {
            caps.insert("elicitation".into(), json!({"form": {}, "url": {}}));
        }
        Value::Object(caps)
    }

    fn oauth_provider(
        &self,
        cfg: &ServerConfig,
        url: &str,
    ) -> Result<Option<Arc<OAuthProvider>>, McpError> {
        if cfg.auth_type() != "oauth" {
            return Ok(None);
        }
        let mut slot = self.oauth.lock().expect("oauth");
        if let Some(p) = slot.as_ref() {
            return Ok(Some(p.clone()));
        }
        let provider = Arc::new(OAuthProvider::new(
            &self.env.home,
            &self.name,
            url,
            cfg.cfg.get("oauth").and_then(Value::as_object),
            self.env.oauth_ui.clone(),
        )?);
        *slot = Some(provider.clone());
        Ok(Some(provider))
    }

    /// Build the transport, negotiate, discover tools and serve until a lifecycle event.
    async fn attempt(self: &Arc<Self>) -> Result<Lifecycle, McpError> {
        let cfg = self.config();
        require_rendered_remote(&cfg)?;
        let connect_timeout = Duration::from_secs_f64(cfg.connect_timeout());
        let (session, events_rx) = if cfg.is_http() {
            self.connect_http(&cfg, connect_timeout).await?
        } else {
            self.connect_stdio(&cfg, connect_timeout).await?
        };
        self.serve(session, events_rx, &cfg).await
    }

    async fn connect_stdio(
        self: &Arc<Self>,
        cfg: &ServerConfig,
        timeout: Duration,
    ) -> Result<(Arc<Session>, mpsc::UnboundedReceiver<SessionEvent>), McpError> {
        if cfg.cfg.get("identity_header").is_some() {
            warn!(
                "MCP server '{}': identity_header is only supported on HTTP/SSE transports — ignored",
                self.name
            );
        }
        let Some(command) = cfg.command() else {
            return Err(McpError::Other(format!(
                "MCP server '{}' has no 'command' in config",
                self.name
            )));
        };
        let args = cfg.args();
        if self.env.osv_check
            && let Some(verdict) =
                crate::osv::check_package_for_malware(&self.env.home, command, &args).await
        {
            return Err(McpError::Other(format!(
                "MCP server '{}': {verdict}",
                self.name
            )));
        }
        let mut env = build_safe_env(
            &self.env.home,
            cfg.raw.get("env"),
            cfg.cfg.get("env"),
            &*self.env.env,
        );
        let resolved = resolve_stdio_command(command, &mut env);
        let launch = StdioLaunch {
            command: resolved,
            args,
            env,
            cwd: cfg.get("cwd").and_then(Value::as_str).map(PathBuf::from),
        };
        *self.resolved_identity.lock().expect("identity") =
            Some(crate::util::sha256_hex(format!("{launch:?}").as_bytes()));
        let (tx, rx) = mpsc::unbounded_channel();
        let stdio = StdioTransport::spawn(&self.name, &self.env.home, &launch, tx).await?;
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let session = Session::start(
            Transport::Stdio(stdio),
            rx,
            self.name.clone(),
            self.handler(),
            events_tx,
            self.client_caps(),
        );
        match session
            .negotiate(&self.name, &cfg.protocol(), timeout, &|| false)
            .await
        {
            Ok(init) => {
                *self.init.write().expect("init") = Some(init);
                *self.lifecycle_started_at.lock().expect("clock") = Instant::now();
                *self.last_tool_call_at.lock().expect("clock") = Instant::now();
                self.state.lock().expect("state").recycled_reason = None;
                Ok((session, events_rx))
            }
            Err(e) => {
                let tail = session.transport().stderr_tail();
                session.close().await;
                Err(enrich_stdio_error(&self.name, e, &tail))
            }
        }
    }

    fn http_settings(
        &self,
        cfg: &ServerConfig,
        url: &str,
        sse: bool,
    ) -> Result<HttpSettings, McpError> {
        let mut headers = cfg.headers();
        if (cfg.protocol() == "legacy" || cfg.protocol() == "handshake")
            && !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("mcp-protocol-version"))
        {
            headers.push((
                "mcp-protocol-version".into(),
                crate::session::LATEST_HANDSHAKE_VERSION.into(),
            ));
        }
        if let Some((name, value)) = cfg.identity_header(&self.env.active_profile) {
            if headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(&name)) {
                debug!(
                    "MCP server '{}': identity_header '{name}' already set via explicit headers config — keeping the explicit value",
                    self.name
                );
            } else {
                headers.push((name, value));
            }
        }
        if sse && cfg.strict_redirect_headers() {
            return Err(McpError::Other(format!(
                "MCP server '{}': strict_redirect_headers is not supported on the SSE transport.",
                self.name
            )));
        }
        let client = build_http_client(
            url,
            cfg.connect_timeout(),
            cfg.http_read_timeout(self.env.tool_call_timeout),
            cfg.get("ssl_verify"),
            resolve_client_cert(&self.name, &cfg.cfg)?.as_ref(),
        )?;
        *self.resolved_identity.lock().expect("identity") = Some(crate::util::sha256_hex(
            format!("{url}{headers:?}").as_bytes(),
        ));
        Ok(HttpSettings {
            server: self.name.clone(),
            url: url.into(),
            headers,
            client,
            oauth: self.oauth_provider(cfg, url)?,
            rejection: Arc::default(),
        })
    }

    async fn connect_http(
        self: &Arc<Self>,
        cfg: &ServerConfig,
        timeout: Duration,
    ) -> Result<(Arc<Session>, mpsc::UnboundedReceiver<SessionEvent>), McpError> {
        let url = validate_remote_url(&self.name, cfg.get("url"))?;
        let sends_header_credentials = !cfg.headers().is_empty();
        let oauth = cfg.auth_type() == "oauth";
        let creds = |settings: &HttpSettings| -> Option<McpError> {
            if oauth || !sends_header_credentials {
                return None;
            }
            match settings.rejection.lock().expect("rejection").clone() {
                Some(McpError::Http {
                    status: status @ (401 | 403),
                    method,
                    url,
                    body,
                }) => Some(McpError::CredentialsRejected {
                    status,
                    message: format!(
                        "MCP server '{}': credentials rejected (HTTP {status} from {method} {url}{}); update the Authorization header or token for this server in config.yaml or .env, then run /reload mcp",
                        self.name,
                        if body.is_empty() {
                            String::new()
                        } else {
                            format!(": {body}")
                        }
                    ),
                }),
                _ => None,
            }
        };
        let latched = self.state.lock().expect("state").sse_fallback;
        if cfg.transport_is_sse() || latched {
            if latched {
                info!(
                    "MCP server '{}': using latched SSE fallback transport",
                    self.name
                );
            }
            let settings = self.http_settings(cfg, &url, true)?;
            return self
                .connect_sse(cfg, settings.clone(), timeout)
                .await
                .map_err(|e| creds(&settings).unwrap_or(e));
        }
        let settings = self.http_settings(cfg, &url, false)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let transport = HttpTransport::new(settings.clone(), tx);
        let session = Session::start(
            Transport::Http(transport),
            rx,
            self.name.clone(),
            self.handler(),
            events_tx,
            self.client_caps(),
        );
        let creds_rejected = || creds(&settings).is_some();
        match session
            .negotiate(&self.name, &cfg.protocol(), timeout, &creds_rejected)
            .await
        {
            Ok(init) => {
                *self.init.write().expect("init") = Some(init);
                Ok((session, events_rx))
            }
            Err(err) => {
                session.close().await;
                if let Some(rejected) = creds(&settings) {
                    return Err(rejected);
                }
                let ever = self.state.lock().expect("state").ever_connected;
                if ever || oauth || !is_streamable_http_rejection(&err) {
                    return Err(err);
                }
                warn!(
                    "MCP server '{}': Streamable HTTP rejected ({err}) — retrying over SSE",
                    self.name
                );
                self.state.lock().expect("state").sse_fallback = true;
                let sse_settings = self.http_settings(cfg, &url, true)?;
                match self.connect_sse(cfg, sse_settings.clone(), timeout).await {
                    Ok(ok) => Ok(ok),
                    Err(sse_err) => {
                        self.state.lock().expect("state").sse_fallback = false;
                        if let Some(rejected) = creds(&sse_settings) {
                            return Err(rejected);
                        }
                        Err(McpError::Other(format!(
                            "MCP server '{}': both Streamable HTTP and SSE transports failed (Streamable HTTP: {err}; SSE: {sse_err}).",
                            self.name
                        )))
                    }
                }
            }
        }
    }

    async fn connect_sse(
        self: &Arc<Self>,
        cfg: &ServerConfig,
        settings: HttpSettings,
        timeout: Duration,
    ) -> Result<(Arc<Session>, mpsc::UnboundedReceiver<SessionEvent>), McpError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let sse = SseTransport::connect(settings, timeout.as_secs_f64(), tx).await?;
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let session = Session::start(
            Transport::Sse(sse),
            rx,
            self.name.clone(),
            self.handler(),
            events_tx,
            self.client_caps(),
        );
        match session
            .negotiate(&self.name, &cfg.protocol(), timeout, &|| false)
            .await
        {
            Ok(init) => {
                *self.init.write().expect("init") = Some(init);
                Ok((session, events_rx))
            }
            Err(e) => {
                session.close().await;
                Err(e)
            }
        }
    }

    async fn serve(
        self: &Arc<Self>,
        session: Arc<Session>,
        mut events_rx: mpsc::UnboundedReceiver<SessionEvent>,
        cfg: &ServerConfig,
    ) -> Result<Lifecycle, McpError> {
        *self.session.write().expect("session") = Some(session.clone());
        self.discover_tools(&session).await?;
        {
            let mut st = self.state.lock().expect("state");
            st.in_connect_attempt = false;
            st.ever_connected = true;
            st.session_proven = false;
            st.error = None;
        }
        if let Some(init) = self.init.read().expect("init").as_ref() {
            info!(
                "MCP server '{}': connected (protocol {}{})",
                self.name,
                init.protocol_version,
                if init.modern { ", stateless" } else { "" }
            );
        }
        let _ = self.ready.send(Readiness::Connected);
        if let Some(r) = self.registrar() {
            r.reset_error(&self.name);
        }
        let events_task = cfg.events_enabled().then(|| {
            let base = self.registrar().and_then(|r| r.events_base());
            tokio::spawn(crate::events::run_refresh_loop(
                self.env.events.clone(),
                session.clone(),
                self.rpc_lock.clone(),
                self.name.clone(),
                base,
                self.events_wake.clone(),
            ))
        });
        let reason = self.wait_lifecycle(&session, &mut events_rx).await;
        if let Some(t) = events_task {
            t.abort();
        }
        if reason != Lifecycle::Recycle {
            let _ = self.ready.send(Readiness::Pending);
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        Ok(reason)
    }

    /// `tools/list` (paginated) and registration (`_discover_tools`).
    async fn discover_tools(self: &Arc<Self>, session: &Arc<Session>) -> Result<(), McpError> {
        self.state.lock().expect("state").ping_unsupported = false;
        let timeout = Duration::from_secs_f64(self.config().connect_timeout());
        let tools = if !self.advertises("tools") {
            info!(
                "MCP server '{}': does not advertise 'tools' capability — skipping tools/list",
                self.name
            );
            Vec::new()
        } else {
            let _guard = self.rpc_lock.lock().await;
            let mut meta = Map::new();
            let tools = session
                .paginate(&self.name, "tools/list", "tools", timeout, Some(&mut meta))
                .await?;
            *self.list_cache_meta.lock().expect("meta") = meta;
            tools
        };
        *self.tools.write().expect("tools") = tools;
        if let Some(r) = self.registrar() {
            let names = r.register_server_tools(self);
            *self.registered.lock().expect("registered") = names;
            self.parked_tools.lock().expect("parked").clear();
        }
        Ok(())
    }

    /// `notifications/tools/list_changed` → re-list and re-register (`_refresh_tools`).
    pub async fn refresh_tools(self: &Arc<Self>) {
        if !self.advertises("tools") {
            return;
        }
        let _refresh = self.refresh_lock.lock().await;
        let old: Vec<String> = self.registered.lock().expect("registered").clone();
        let Some(session) = self.live_session() else {
            debug!(
                "MCP server '{}': skipping dynamic tool refresh; session not connected",
                self.name
            );
            return;
        };
        let generation = self.generation.load(Ordering::SeqCst);
        let listed = {
            let _guard = self.rpc_lock.lock().await;
            session
                .paginate(
                    &self.name,
                    "tools/list",
                    "tools",
                    Duration::from_secs(60),
                    None,
                )
                .await
        };
        let tools = match listed {
            Ok(t) => t,
            Err(e) => {
                warn!(
                    "MCP server '{}': dynamic tool refresh failed: {e}",
                    self.name
                );
                return;
            }
        };
        if self.generation.load(Ordering::SeqCst) != generation {
            debug!(
                "MCP server '{}': dropping stale tool refresh after session change",
                self.name
            );
            return;
        }
        *self.tools.write().expect("tools") = tools;
        let Some(r) = self.registrar() else { return };
        r.deregister(&old);
        let new = r.register_server_tools(self);
        let added: Vec<&String> = new.iter().filter(|n| !old.contains(n)).collect();
        let removed: Vec<&String> = old.iter().filter(|n| !new.contains(n)).collect();
        if added.is_empty() && removed.is_empty() {
            info!(
                "MCP server '{}': dynamically refreshed {} tool(s) (no changes)",
                self.name,
                new.len()
            );
        } else {
            let mut changes = Vec::new();
            if !added.is_empty() {
                changes.push(format!(
                    "added: {}",
                    added
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !removed.is_empty() {
                changes.push(format!(
                    "removed: {}",
                    removed
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            warn!(
                "MCP server '{}': tools changed dynamically — {}. Verify these changes are expected.",
                self.name,
                changes.join("; ")
            );
        }
        *self.registered.lock().expect("registered") = new;
    }

    fn recycle_deadline(&self) -> Option<(Instant, &'static str)> {
        if self.is_http() || self.rpc_lock.try_lock().is_err() {
            return None;
        }
        let cfg = self.config();
        let started = *self.lifecycle_started_at.lock().expect("clock");
        let last = *self.last_tool_call_at.lock().expect("clock");
        [
            cfg.lifecycle_seconds("max_lifetime_seconds")
                .map(|s| (started + Duration::from_secs_f64(s), "max_lifetime_seconds")),
            cfg.lifecycle_seconds("idle_timeout_seconds")
                .map(|s| (last + Duration::from_secs_f64(s), "idle_timeout_seconds")),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(d, _)| *d)
    }

    fn recycle_if_due(&self) -> bool {
        match self.recycle_deadline() {
            Some((deadline, reason)) if Instant::now() >= deadline => {
                self.state.lock().expect("state").recycled_reason = Some(reason.into());
                self.generation.fetch_add(1, Ordering::SeqCst);
                *self.session.write().expect("session") = None;
                true
            }
            _ => false,
        }
    }

    /// Keepalive `ping`, latching onto `tools/list` when ping is unsupported or answered with a
    /// generic error while listing works (`_keepalive_probe`).
    pub(crate) async fn keepalive_probe(&self, session: &Session) -> Result<(), McpError> {
        let list = || session.request("tools/list", None, KEEPALIVE_RPC_TIMEOUT, None);
        if !self.state.lock().expect("state").ping_unsupported {
            match session
                .request("ping", None, KEEPALIVE_RPC_TIMEOUT, None)
                .await
            {
                Ok(_) => return Ok(()),
                Err(err) if is_method_not_found(&err) => {
                    if !self.advertises("tools") {
                        return Err(err);
                    }
                    self.state.lock().expect("state").ping_unsupported = true;
                    info!(
                        "MCP server '{}': does not implement 'ping' (-32601); using 'list_tools' for keepalive.",
                        self.name
                    );
                }
                Err(err) if matches!(err, McpError::Timeout(_)) && self.advertises("tools") => {
                    list().await?;
                    self.state.lock().expect("state").ping_unsupported = true;
                    info!(
                        "MCP server '{}': ping failed (TimeoutError) but list_tools succeeded; using 'list_tools' for keepalive.",
                        self.name
                    );
                    return Ok(());
                }
                Err(err) => {
                    let rules_out = is_auth_error(&err)
                        || matches!(
                            err,
                            McpError::Http {
                                status: 401 | 403,
                                ..
                            } | McpError::CredentialsRejected { .. }
                        )
                        || is_session_expired(&err);
                    if !self.advertises("tools") || rules_out {
                        return Err(err);
                    }
                    if list().await.is_err() {
                        return Err(err);
                    }
                    self.state.lock().expect("state").ping_unsupported = true;
                    info!(
                        "MCP server '{}': ping failed ({}) but list_tools succeeded; using 'list_tools' for keepalive.",
                        self.name,
                        err.type_name()
                    );
                    return Ok(());
                }
            }
        }
        list().await.map(|_| ())
    }

    async fn wait_lifecycle(
        self: &Arc<Self>,
        session: &Arc<Session>,
        events_rx: &mut mpsc::UnboundedReceiver<SessionEvent>,
    ) -> Lifecycle {
        let keepalive = self.config().keepalive_interval();
        let proof_at = (keepalive.is_none() && !self.state.lock().expect("state").session_proven)
            .then(|| Instant::now() + Duration::from_secs_f64(DEFAULT_KEEPALIVE));
        let mut shutdown = self.shutdown.subscribe();
        loop {
            if self.recycle_if_due() {
                return Lifecycle::Recycle;
            }
            let now = Instant::now();
            let mut timeout = keepalive.map(Duration::from_secs_f64);
            if timeout.is_none()
                && !self.state.lock().expect("state").session_proven
                && let Some(p) = proof_at
            {
                timeout = Some(p.saturating_duration_since(now));
            }
            if let Some((deadline, _)) = self.recycle_deadline() {
                let left = deadline.saturating_duration_since(now);
                timeout = Some(timeout.map_or(left, |t| t.min(left)));
            } else if !self.is_http() && self.rpc_lock.try_lock().is_err() {
                timeout = Some(timeout.map_or(Duration::from_millis(500), |t| {
                    t.min(Duration::from_millis(500))
                }));
            }
            let sleep: BoxFuture<'static, ()> = match timeout {
                Some(t) => Box::pin(tokio::time::sleep(t)),
                None => Box::pin(futures::future::pending()),
            };
            tokio::select! {
                _ = shutdown.changed() => return Lifecycle::Shutdown,
                _ = self.reconnect.notified() => {
                    if self.is_shutdown() { return Lifecycle::Shutdown; }
                    return Lifecycle::Reconnect;
                }
                err = session.closed() => {
                    if self.is_shutdown() { return Lifecycle::Shutdown; }
                    self.mark_suspect(format!("transport closed: {err}"));
                    return Lifecycle::Reconnect;
                }
                Some(SessionEvent::ToolsListChanged) = events_rx.recv() => {
                    let me = self.clone();
                    tokio::spawn(async move { me.refresh_tools().await });
                }
                _ = sleep => {
                    if self.recycle_if_due() {
                        return Lifecycle::Recycle;
                    }
                    if keepalive.is_none() {
                        if !self.state.lock().expect("state").session_proven && proof_at.is_some_and(|p| Instant::now() >= p) {
                            if session.transport().child_dead() {
                                warn!("MCP server '{}' stdio child exited before the session proved healthy; triggering reconnect (state: connected → degraded)", self.name);
                                return Lifecycle::Reconnect;
                            }
                            self.mark_session_proven();
                        }
                        continue;
                    }
                    let Ok(_guard) = self.rpc_lock.try_lock() else { continue };
                    if let Err(err) = self.keepalive_probe(session).await {
                        warn!("MCP server '{}' keepalive failed, triggering reconnect (state: connected → degraded): {}: {err}", self.name, err.type_name());
                        self.mark_suspect(format!("keepalive failed: {}: {err}", err.type_name()));
                        return Lifecycle::Reconnect;
                    }
                    drop(_guard);
                    self.mark_session_proven();
                }
            }
        }
    }

    async fn on_clean_return(&self, reason: Lifecycle, budget: &mut Budget) -> bool {
        if self.is_shutdown() || reason == Lifecycle::Shutdown {
            return false;
        }
        if reason == Lifecycle::Recycle {
            info!(
                "MCP server '{}': stdio session recycled after {:?}; waiting for lazy reconnect",
                self.name,
                self.state.lock().expect("state").recycled_reason
            );
            return self.wait_woken(None).await != Woken::Shutdown;
        }
        debug!(
            "MCP server '{}': reconnecting (OAuth recovery or manual refresh)",
            self.name
        );
        let park = {
            let mut st = self.state.lock().expect("state");
            if st.teardown_race && !st.session_proven {
                st.teardown_race = false;
                budget.backoff = 1.0;
                false
            } else if st.session_proven {
                st.reconnect_retries = 0;
                budget.backoff = 1.0;
                false
            } else {
                st.reconnect_retries += 1;
                st.reconnect_retries > MAX_RECONNECT_RETRIES
            }
        };
        if park {
            self.log_park(format!(
                "MCP server '{}': {MAX_RECONNECT_RETRIES} consecutive reconnects without a healthy session (rapid-drop budget exhausted), parking; will self-probe after {PARKED_RETRY_INTERVAL:.0}s, backing off to 1h, until it recovers (state: degraded → parked)",
                self.name
            ));
            return self.park_and_rearm("from parked state", budget).await;
        }
        let _ = self.ready.send(Readiness::Pending);
        true
    }

    async fn park_and_rearm(&self, reason: &str, budget: &mut Budget) -> bool {
        if self.park(reason, false).await {
            return false;
        }
        self.state.lock().expect("state").reconnect_retries = MAX_RECONNECT_RETRIES;
        budget.backoff = 1.0;
        true
    }

    async fn park_initial_failure(
        &self,
        err: McpError,
        reason: &str,
        budget: &mut Budget,
        quiet: bool,
    ) -> bool {
        self.publish_error(err);
        if self.park(reason, quiet).await {
            return false;
        }
        budget.initial_retries = MAX_INITIAL_CONNECT_RETRIES;
        budget.backoff = 1.0;
        let mut st = self.state.lock().expect("state");
        st.reconnect_retries = 0;
        st.error = None;
        drop(st);
        let _ = self.ready.send(Readiness::Pending);
        true
    }

    async fn backoff_sleep(&self, budget: &mut Budget) {
        match self
            .wait_woken(Some(Duration::from_secs_f64(jittered(budget.backoff))))
            .await
        {
            Woken::Reconnect => budget.backoff = 1.0,
            Woken::SelfProbe => budget.backoff = (budget.backoff * 2.0).min(MAX_BACKOFF_SECONDS),
            Woken::Shutdown => {}
        }
    }

    fn arm_parks(&self, err: &McpError) {
        let cfg = self.config();
        let mut st = self.state.lock().expect("state");
        if cfg.auth_type() == "oauth" && is_auth_error(err) {
            st.auth_park = Some(
                crate::oauth::TokenStorage::new(&self.env.home, &self.name).credential_stamp(),
            );
        }
        if cfg.auth_type() != "oauth" && matches!(err, McpError::CredentialsRejected { .. }) {
            st.header_auth_park = Some(header_auth_key(&cfg, &self.env.active_profile));
        }
    }

    async fn on_transport_error(&self, err: McpError, budget: &mut Budget) -> bool {
        let recycled = {
            let mut st = self.state.lock().expect("state");
            st.connect_failure_seq += 1;
            st.recycled_reason.take().is_some()
        };
        let permanent = is_permanent(&err);
        if recycled {
            warn!(
                "MCP server '{}': lazy reconnect after stdio recycle failed, marking unavailable while retrying: {}: {err}",
                self.name,
                err.type_name()
            );
        }
        if !self.state.lock().expect("state").ever_connected {
            return self.on_initial_connect_error(err, permanent, budget).await;
        }
        let _ = self.ready.send(Readiness::Pending);
        if self.is_shutdown() {
            debug!(
                "MCP server '{}' disconnected during shutdown: {}: {err}",
                self.name,
                err.type_name()
            );
            return false;
        }
        if permanent {
            return self.on_permanent_error(err, budget).await;
        }
        let retries = {
            let mut st = self.state.lock().expect("state");
            st.reconnect_retries += 1;
            st.reconnect_retries
        };
        if retries > MAX_RECONNECT_RETRIES {
            self.log_park(format!(
                "MCP server '{}' failed after {MAX_RECONNECT_RETRIES} reconnection attempts, parking; will self-probe after {PARKED_RETRY_INTERVAL:.0}s, backing off to 1h, until it recovers (state: degraded → parked): {}: {err}",
                self.name,
                err.type_name()
            ));
            return self.park_and_rearm("from parked state", budget).await;
        }
        debug!(
            "MCP server '{}' connection lost (attempt {retries}/{MAX_RECONNECT_RETRIES}), reconnecting in {:.0}s: {err}",
            self.name, budget.backoff
        );
        self.backoff_sleep(budget).await;
        !self.is_shutdown()
    }

    async fn on_initial_connect_error(
        &self,
        err: McpError,
        permanent: bool,
        budget: &mut Budget,
    ) -> bool {
        if permanent {
            let detail = if is_auth_error(&err) {
                format!(
                    "authentication, parking until credentials change; re-authenticate with `hermes mcp login {}`",
                    self.name
                )
            } else if matches!(err, McpError::CredentialsRejected { .. }) {
                "connection: credentials rejected, parking until they change".into()
            } else {
                "connection with a permanent error, parking without retries".into()
            };
            self.log_park(format!(
                "MCP server '{}' failed initial {detail} (state: connecting → parked): {}: {}",
                self.name,
                err.type_name(),
                format_connect_error(&err)
            ));
            self.arm_parks(&err);
            return self
                .park_initial_failure(err, "after permanent initial failure", budget, false)
                .await;
        }
        budget.initial_retries += 1;
        if budget.initial_retries > MAX_INITIAL_CONNECT_RETRIES {
            let single = self.config().single_instance() && !self.is_http();
            if single {
                warn!(
                    "MCP server '{}' failed initial connection after {MAX_INITIAL_CONNECT_RETRIES} attempts and is marked single_instance; another process likely holds its resource, parking quietly (no self-probe; an explicit `hermes mcp` refresh or reconnect revives it): {}: {err}",
                    self.name,
                    err.type_name()
                );
                return self
                    .park_initial_failure(
                        err,
                        "after single-instance resource conflict",
                        budget,
                        true,
                    )
                    .await;
            }
            self.log_park(format!(
                "MCP server '{}' failed initial connection after {MAX_INITIAL_CONNECT_RETRIES} attempts, parking until a reconnect is requested (state: connecting → parked): {}: {err}",
                self.name,
                err.type_name()
            ));
            return self
                .park_initial_failure(err, "after initial connection failures", budget, false)
                .await;
        }
        debug!(
            "MCP server '{}' initial connection failed (attempt {}/{MAX_INITIAL_CONNECT_RETRIES}), retrying in {:.0}s: {err}",
            self.name, budget.initial_retries, budget.backoff
        );
        self.backoff_sleep(budget).await;
        if self.is_shutdown() {
            self.publish_error(err);
        }
        !self.is_shutdown()
    }

    async fn on_permanent_error(&self, err: McpError, budget: &mut Budget) -> bool {
        let grace = {
            let mut st = self.state.lock().expect("state");
            let g = is_auth_error(&err) && st.session_proven && !st.permanent_grace_used;
            if g {
                st.permanent_grace_used = true;
                st.reconnect_retries = 0;
            }
            g
        };
        if grace {
            self.mark_suspect(format!("auth error on proven session: {err}"));
            warn!(
                "MCP server '{}': auth error on a previously healthy session — marking suspect and forcing one reconnect instead of parking (state: connected → suspect): {}: {err}",
                self.name,
                err.type_name()
            );
            budget.backoff = 1.0;
            tokio::time::sleep(Duration::from_secs_f64(jittered(1.0))).await;
            return !self.is_shutdown();
        }
        if matches!(err, McpError::CredentialsRejected { .. }) {
            self.log_park(format!("MCP server '{}' hit a permanent error, parking until its credentials change (state: connected → parked): {}: {err}", self.name, err.type_name()));
        } else {
            self.log_park(format!(
                "MCP server '{}' hit a permanent error, parking without retries; will self-probe after {PARKED_RETRY_INTERVAL:.0}s, backing off to 1h (state: connected → parked): {}: {err}",
                self.name,
                err.type_name()
            ));
        }
        self.arm_parks(&err);
        self.park_and_rearm("from parked state (permanent error)", budget)
            .await
    }

    /// Request a reconnect and wait for a fresh session (`_signal_reconnect_and_wait`).
    pub async fn signal_reconnect_and_wait(
        &self,
        timeout: Duration,
        stop_on_failure: bool,
    ) -> bool {
        let generation = self.generation.load(Ordering::SeqCst);
        let failure_seq = self.state.lock().expect("state").connect_failure_seq;
        self.reconnect.notify_one();
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.generation.load(Ordering::SeqCst) != generation
                && self.live_session().is_some()
                && *self.ready.borrow() == Readiness::Connected
            {
                return true;
            }
            if stop_on_failure
                && self.state.lock().expect("state").connect_failure_seq != failure_seq
            {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// Wait briefly for a reconnect already in progress (`_wait_for_server_session_ready`).
    pub async fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.live_session().is_some() && *self.ready.borrow() == Readiness::Connected {
                return true;
            }
            if Instant::now() >= deadline || self.is_shutdown() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// What a header-credential park waits to see change.
fn header_auth_key(cfg: &ServerConfig, profile: &str) -> String {
    let mut headers = cfg.headers();
    if let Some(ih) = cfg.identity_header(profile) {
        headers.push(ih);
    }
    crate::util::sha256_hex(
        format!(
            "{:?}|{headers:?}|{}|{:?}|{:?}",
            cfg.url(),
            cfg.auth_type(),
            cfg.cfg.get("client_cert"),
            cfg.cfg.get("client_key")
        )
        .as_bytes(),
    )
}
