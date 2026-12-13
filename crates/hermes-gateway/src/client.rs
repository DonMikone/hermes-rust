//! Client side of the owner model (upstream `hermes_cli/gateway_client.py`,
//! `gateway_runtime.py::ensure_gateway_runtime`, `gateway_runtime_start.py`): discover the owner
//! through the control socket, start one when absent, mint a ticket and dial `/api/ws`.
//! CLI, TUI and dashboard use [`connect`] / [`GatewayClient`].

use crate::Guard;
use crate::authority::GATEWAY_PROTOCOL;
use crate::control::{self, QueryError};
use crate::status;
use futures::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Default `ensure` deadline (`DEFAULT_ENSURE_TIMEOUT`).
pub const DEFAULT_ENSURE_TIMEOUT: Duration = Duration::from_secs(60);
/// Per-request answer budget.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Ambiguous transport failure text.
pub const DISCONNECTED: &str = "Gateway disconnected; turn outcome is unknown. Resume the printed session ID to check whether it completed or was interrupted; do not resend the work.";

/// Client errors.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The owner is not usable (`state`, `reason_code`).
    #[error("Gateway {state}: {reason}")]
    Unavailable { state: String, reason: String },
    /// A received owner refusal.
    #[error("{reason}")]
    Rpc {
        reason: String,
        code: Option<i64>,
        data: Value,
    },
    #[error("Gateway connection failed; no local fallback")]
    Connect,
    #[error("Gateway protocol mismatch; update/restart required")]
    Protocol,
    #[error("Gateway bootstrap identity changed; retry launch")]
    Identity,
    #[error("{DISCONNECTED}")]
    Disconnected,
    #[error(transparent)]
    Exit(#[from] crate::owner::ExitError),
}

/// A ready owner.
#[derive(Clone, Debug)]
pub struct Endpoint {
    pub home: PathBuf,
    pub api_origin: String,
    pub instance_id: String,
    pub profile_id: String,
    pub authority_epoch: i64,
    pub identify: Map<String, Value>,
}

/// Discovery verdict.
#[derive(Clone, Debug)]
pub enum Discovery {
    Ready(Endpoint),
    /// The lock is held but the socket does not answer yet.
    Starting,
    Absent,
    Draining(String),
    /// Something answered that this client cannot use.
    Incompatible(String),
}

/// Probe the owner serving `home` (never starts anything).
pub fn discover(home: &Path) -> Discovery {
    match control::identify(home) {
        Ok(id) => {
            let st = id.get("state").and_then(Value::as_str).unwrap_or("");
            if st == "draining" {
                return Discovery::Draining(
                    id.get("drain_reason")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                );
            }
            if id.get("runtime_protocol").and_then(Value::as_i64) != Some(1) {
                return Discovery::Incompatible("runtime_protocol".into());
            }
            let get = |k: &str| id.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            if st != "ready" || get("api_origin").is_empty() {
                return Discovery::Starting;
            }
            Discovery::Ready(Endpoint {
                home: home.to_path_buf(),
                api_origin: get("api_origin"),
                instance_id: get("instance_id"),
                profile_id: get("profile"),
                authority_epoch: id
                    .get("authority_epoch")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                identify: id,
            })
        }
        Err(QueryError::NotReached) => {
            if status::is_runtime_lock_active(home) {
                Discovery::Starting
            } else {
                Discovery::Absent
            }
        }
        Err(QueryError::Failed(e)) => Discovery::Incompatible(e),
    }
}

/// `DAEMON_STRIPPED_ENV` + `SUPERVISOR_MARKER_ENV` (gateway_runtime_start.py:33-63): one
/// launch's policy, pins and supervisor identity never become the shared owner's.
pub const DAEMON_STRIPPED_ENV: &[&str] = &[
    "HERMES_PROFILE",
    "HERMES_YOLO_MODE",
    "HERMES_IGNORE_RULES",
    "HERMES_SAFE_MODE",
    "HERMES_IGNORE_USER_CONFIG",
    "HERMES_ACCEPT_HOOKS",
    "HERMES_SESSION_SOURCE",
    "TERMINAL_CWD",
    "HERMES_KANBAN_TASK",
    "HERMES_KANBAN_WORKSPACE",
    "HERMES_KANBAN_BRANCH",
    "HERMES_KANBAN_RUN_ID",
    "HERMES_KANBAN_CLAIM_LOCK",
    "HERMES_KANBAN_CLAIM_TTL_SECONDS",
    "HERMES_KANBAN_GOAL_MODE",
    "HERMES_KANBAN_GOAL_MAX_TURNS",
    "HERMES_KANBAN_DB",
    "HERMES_KANBAN_WORKSPACES_ROOT",
    "HERMES_KANBAN_BOARD",
    "HERMES_TENANT",
    "HERMES_SESSION_SOURCE_EXPLICIT",
    "HERMES_TURN_AUTHOR",
    "HERMES_INTERACTIVE",
    "HERMES_GATEWAY_SESSION",
    "HERMES_SINGLE_QUERY_SESSION",
    "HERMES_EPHEMERAL_SYSTEM_PROMPT",
    "HERMES_PREFILL_MESSAGES_FILE",
    "HERMES_INFERENCE_PROVIDER",
    "HERMES_ENABLE_PROJECT_PLUGINS",
    "HERMES_TUI_CLIENT_ENV",
    "HERMES_SERVE_HEADLESS",
    "INVOCATION_ID",
    "JOURNAL_STREAM",
    "XPC_SERVICE_NAME",
    "LAUNCHD_SOCKET",
    "HERMES_LAUNCHD_LABEL",
    "HERMES_GATEWAY_EXTERNAL_SUPERVISOR",
    "HERMES_SUPERVISED_CHILD",
    "NOTIFY_SOCKET",
    "WATCHDOG_USEC",
    "WATCHDOG_PID",
];

/// The detached owner's environment: launch-only policy stripped, home pinned.
fn daemon_env(cmd: &mut std::process::Command, home: &Path) {
    for key in DAEMON_STRIPPED_ENV {
        cmd.env_remove(key);
    }
    cmd.env("HERMES_HOME", home)
        .env("HERMES_GATEWAY_DETACHED", "1");
}

/// Start a detached `hermes-rs gateway run` for `home` (stdio to `logs/gateway-stdio.log`).
pub fn spawn_unmanaged_gateway(
    home: &Path,
    idle_exit: bool,
    sessions_only: bool,
) -> std::io::Result<std::process::Child> {
    let exe = std::env::current_exe()?;
    let logs = home.join("logs");
    std::fs::create_dir_all(&logs)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("gateway-stdio.log"))?;
    let mut cmd = std::process::Command::new(exe);
    let is_named = home
        .parent()
        .is_some_and(|p| p.file_name().is_some_and(|n| n == "profiles"));
    if !is_named {
        cmd.args(["--profile", "default"]);
    }
    cmd.args(["gateway", "run", "--quiet"]);
    if idle_exit {
        cmd.arg("--idle-exit");
        if sessions_only {
            cmd.arg("--sessions-only");
        }
    }
    daemon_env(&mut cmd, home);
    cmd.stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn()
}

/// Ensure a ready owner for `home`, starting one at most once (upstream
/// `ensure_gateway_runtime`). The Python-owner refusal runs first.
pub async fn ensure_gateway_runtime(
    home: &Path,
    idle_exit: bool,
    timeout: Duration,
) -> Result<Endpoint, ClientError> {
    crate::owner::check_python_owner(home)?;
    let deadline = Instant::now() + timeout;
    let mut child: Option<std::process::Child> = None;
    let mut delay = Duration::from_millis(25);
    loop {
        let h = home.to_path_buf();
        let verdict = tokio::task::spawn_blocking(move || discover(&h))
            .await
            .unwrap_or(Discovery::Absent);
        match verdict {
            Discovery::Ready(ep) => return Ok(ep),
            Discovery::Incompatible(r) => {
                return Err(ClientError::Unavailable {
                    state: "incompatible".into(),
                    reason: r,
                });
            }
            Discovery::Draining(r) if r != "idle_exit" && r != "replaced" => {
                return Err(ClientError::Unavailable {
                    state: "draining".into(),
                    reason: r,
                });
            }
            Discovery::Absent => {
                if let Some(c) = child.as_mut()
                    && let Ok(Some(st)) = c.try_wait()
                {
                    return Err(ClientError::Unavailable {
                        state: "inaccessible".into(),
                        reason: format!(
                            "runtime_exited ({st}); see {}",
                            home.join("logs/gateway-stdio.log").display()
                        ),
                    });
                }
                if child.is_none() {
                    child = Some(
                        spawn_unmanaged_gateway(home, idle_exit, false).map_err(|e| {
                            ClientError::Unavailable {
                                state: "inaccessible".into(),
                                reason: format!("spawn_failed ({e})"),
                            }
                        })?,
                    );
                }
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(ClientError::Unavailable {
                state: "starting".into(),
                reason: "deadline".into(),
            });
        }
        tokio::time::sleep(delay.min(deadline.saturating_duration_since(Instant::now()))).await;
        delay = (delay * 2).min(Duration::from_millis(250));
    }
}

/// Mint one interactive ticket on the owner's control socket.
pub fn session_ticket(
    endpoint: &Endpoint,
    purpose: &str,
    subject: Option<&str>,
) -> Result<String, ClientError> {
    let mut params = json!({"profile_id": endpoint.profile_id, "instance_id": endpoint.instance_id, "purpose": purpose});
    if let Some(s) = subject {
        params["subject"] = json!(s);
    }
    let g = control::query(
        &endpoint.home,
        "session-ticket",
        Some(params),
        control::DEFAULT_TIMEOUT,
    )
    .map(Value::Object)
    .map_err(|e| ClientError::Unavailable {
        state: "inaccessible".into(),
        reason: e.to_string(),
    })?;
    if g["profile_id"] != json!(endpoint.profile_id)
        || g["instance_id"] != json!(endpoint.instance_id)
        || g["runtime_protocol"] != json!(1)
    {
        return Err(ClientError::Identity);
    }
    g["ticket"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .ok_or(ClientError::Identity)
}

/// `(ws url, subprotocols)` for a ticket.
pub fn ws_target(endpoint: &Endpoint, ticket: &str) -> (String, [String; 2]) {
    let url = endpoint
        .api_origin
        .replace("https:", "wss:")
        .replace("http:", "ws:")
        + "/api/ws";
    (
        url,
        [
            GATEWAY_PROTOCOL.to_string(),
            format!("{}{ticket}", crate::ws::TICKET_PREFIX),
        ],
    )
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

/// A connected canonical client. Events arrive on [`GatewayClient::next_event`].
pub struct GatewayClient {
    out: mpsc::UnboundedSender<Message>,
    pending: Pending,
    events: mpsc::Receiver<Value>,
    next: AtomicU64,
    /// Payload of the `gateway.ready` frame.
    pub ready: Value,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for GatewayClient {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Ensure the owner (starting it when absent), mint a ticket and dial it.
pub async fn connect(home: &Path, idle_exit: bool) -> Result<GatewayClient, ClientError> {
    let ep = ensure_gateway_runtime(home, idle_exit, DEFAULT_ENSURE_TIMEOUT).await?;
    connect_endpoint(&ep, None).await
}

/// Dial an already-discovered endpoint.
pub async fn connect_endpoint(
    ep: &Endpoint,
    subject: Option<&str>,
) -> Result<GatewayClient, ClientError> {
    let (ep2, subj) = (ep.clone(), subject.map(str::to_string));
    let ticket =
        tokio::task::spawn_blocking(move || session_ticket(&ep2, "interactive", subj.as_deref()))
            .await
            .map_err(|_| ClientError::Connect)??;
    let (url, protos) = ws_target(ep, &ticket);
    GatewayClient::dial(&url, &protos).await
}

impl GatewayClient {
    /// Dial `url` with the given subprotocols and wait for `gateway.ready`.
    pub async fn dial(url: &str, protocols: &[String]) -> Result<GatewayClient, ClientError> {
        let mut req = url
            .into_client_request()
            .map_err(|_| ClientError::Connect)?;
        req.headers_mut().insert(
            "sec-websocket-protocol",
            protocols
                .join(", ")
                .parse()
                .map_err(|_| ClientError::Connect)?,
        );
        let (ws, resp) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(req),
        )
        .await
        .map_err(|_| ClientError::Connect)?
        .map_err(|_| ClientError::Connect)?;
        let accepted = resp
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok());
        if accepted != Some(GATEWAY_PROTOCOL) {
            return Err(ClientError::Protocol);
        }
        let (mut sink, mut stream) = ws.split();
        // The first frame must be gateway.ready.
        let ready = loop {
            match tokio::time::timeout(Duration::from_secs(10), stream.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => {
                    let v: Value = serde_json::from_str(&t).map_err(|_| ClientError::Protocol)?;
                    if v["params"]["type"] == "gateway.ready" {
                        break v["params"]["payload"].clone();
                    }
                }
                Ok(Some(Ok(_))) => continue,
                _ => return Err(ClientError::Connect),
            }
        };
        let (out, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let (ev_tx, events) = mpsc::channel(crate::authority::VIEWER_BACKLOG);
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let p2 = pending.clone();
        let reply = out.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(m) = out_rx.recv() => {
                        if sink.send(m).await.is_err() { break; }
                    }
                    frame = stream.next() => {
                        let Some(Ok(frame)) = frame else { break };
                        let text = match frame {
                            Message::Text(t) => t.to_string(),
                            Message::Close(_) => break,
                            _ => continue,
                        };
                        for line in text.lines().filter(|l| !l.trim().is_empty()) {
                            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
                            if v.get("method").and_then(Value::as_str) == Some("event") {
                                if ev_tx.send(v["params"].clone()).await.is_err() { return; }
                            } else if let Some(m) = v.get("method").and_then(Value::as_str) {
                                // A server→client request this client does not serve.
                                let _ = reply.send(Message::Text(json!({"jsonrpc": "2.0", "id": v.get("id"),
                                    "error": {"code": -32601, "message": format!("unsupported: {m}")}}).to_string().into()));
                            } else if let Some(id) = v.get("id") {
                                let key = id.to_string();
                                if let Some(tx) = p2.guard().remove(&key) {
                                    let _ = tx.send(v);
                                }
                            }
                        }
                    }
                }
            }
            p2.guard().clear();
        });
        Ok(GatewayClient {
            out,
            pending,
            events,
            next: AtomicU64::new(1),
            ready,
            task,
        })
    }

    /// One JSON-RPC call; the `result` or the owner's refusal.
    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        self.rpc_timeout(method, params, DEFAULT_RPC_TIMEOUT).await
    }

    /// [`Self::rpc`] with an explicit budget.
    pub async fn rpc_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        let id = format!("c{}", self.next.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending.guard().insert(json!(id).to_string(), tx);
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.out
            .send(Message::Text(frame.to_string().into()))
            .map_err(|_| ClientError::Disconnected)?;
        let resp = tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| ClientError::Disconnected)?
            .map_err(|_| ClientError::Disconnected)?;
        if let Some(err) = resp.get("error") {
            return Err(ClientError::Rpc {
                reason: err["message"].as_str().unwrap_or("error").to_string(),
                code: err["code"].as_i64(),
                data: err.get("data").cloned().unwrap_or(Value::Null),
            });
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Next event frame's params (`{type, session_id, payload, seq, replay_epoch, …}`).
    pub async fn next_event(&mut self) -> Option<Value> {
        self.events.recv().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_owner_does_not_inherit_launch_policy() {
        let mut cmd = std::process::Command::new("x");
        daemon_env(&mut cmd, Path::new("/h"));
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        for k in [
            "HERMES_YOLO_MODE",
            "HERMES_IGNORE_USER_CONFIG",
            "HERMES_ACCEPT_HOOKS",
        ] {
            assert_eq!(
                envs.get(std::ffi::OsStr::new(k)),
                Some(&None),
                "{k} removed"
            );
        }
        assert_eq!(
            envs[std::ffi::OsStr::new("HERMES_HOME")],
            Some(std::ffi::OsStr::new("/h"))
        );
    }
}
