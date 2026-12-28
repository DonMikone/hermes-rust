//! Wire transports: stdio, Streamable HTTP (with the GET stream) and legacy HTTP+SSE
//! (replacing the `mcp` SDK clients `tools/mcp/transport.py` builds on).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::errors::{McpError, node_abi_error};
use crate::oauth::OAuthProvider;
use crate::util::sanitize_error;

/// Per-response body cap (`errors.py::_MCP_HTTP_MAX_BODY_BYTES`).
pub(crate) const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
const HTTP_REJECTION_BODY_CHARS: usize = 300;
const STDERR_TAIL_BYTES: usize = 16_384;
const MCP_CONTENT_TYPES: [&str; 2] = ["application/json", "text/event-stream"];
pub(crate) const PROBE_INITIALIZE_BODY: &str = r#"{"jsonrpc":"2.0","id":"_probe","method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"hermes-probe","version":"0.1"}}}"#;

/// What the session dispatcher receives from a transport.
#[derive(Debug)]
pub(crate) enum Inbound {
    Message(Value),
    /// A request failed at the transport layer before any JSON-RPC answer.
    RequestFailed {
        id: Value,
        err: McpError,
    },
    Closed(McpError),
}

pub(crate) type InboundTx = mpsc::UnboundedSender<Inbound>;

/// One open connection.
pub(crate) enum Transport {
    Stdio(StdioTransport),
    Http(Arc<HttpTransport>),
    Sse(Arc<SseTransport>),
}

impl Transport {
    pub async fn send(&self, msg: Value, headers: Vec<(String, String)>) -> Result<(), McpError> {
        match self {
            Self::Stdio(t) => t.send(&msg).await,
            Self::Http(t) => {
                t.clone().send(msg, headers);
                Ok(())
            }
            Self::Sse(t) => {
                t.clone().send(msg);
                Ok(())
            }
        }
    }

    pub async fn close(&self) {
        match self {
            Self::Stdio(t) => t.close().await,
            Self::Http(t) => t.close().await,
            Self::Sse(t) => t.close(),
        }
    }

    pub fn is_http(&self) -> bool {
        !matches!(self, Self::Stdio(_))
    }

    /// True when the stdio child has exited (always false for HTTP).
    pub fn child_dead(&self) -> bool {
        match self {
            Self::Stdio(t) => t.exited.load(Ordering::SeqCst),
            _ => false,
        }
    }

    /// Captured tail of the child's stderr (stdio only).
    pub fn stderr_tail(&self) -> String {
        match self {
            Self::Stdio(t) => String::from_utf8_lossy(
                &t.tail
                    .lock()
                    .expect("tail")
                    .iter()
                    .copied()
                    .collect::<Vec<u8>>(),
            )
            .into_owned(),
            _ => String::new(),
        }
    }
}

// ---------------------------------------------------------------- stdio

/// Inputs a stdio child is spawned with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdioLaunch {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
}

pub(crate) struct StdioTransport {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    child: Arc<tokio::sync::Mutex<Child>>,
    exited: Arc<AtomicBool>,
    tail: Arc<Mutex<VecDeque<u8>>>,
}

const SAFE_ENV_KEYS: &[&str] = &[
    "PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "SHELL", "TMPDIR",
];
const SAFE_ENV_KEYS_CI: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "COMPUTERNAME",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PUBLIC",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
    "NODEFAULTCURRENTDIRECTORYINEXEPATH",
];

/// Filtered child environment (`transport.py::_build_safe_env`): the safe baseline, `XDG_*`,
/// `HERMES_HOME` and the config's own `env`; an entry that was one unset `${VAR}` is absent.
// ponytail: no external secret-source passthrough (`secret_source_names`); the parent process env
// already holds `.env` values and only the baseline keys are forwarded from it.
pub fn build_safe_env(
    home: &Path,
    raw_env: Option<&Value>,
    rendered_env: Option<&Value>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            SAFE_ENV_KEYS.contains(&k.as_str())
                || SAFE_ENV_KEYS_CI.contains(&k.to_uppercase().as_str())
                || k.starts_with("XDG_")
        })
        .collect();
    for key in ["HERMES_KANBAN_DB", "HERMES_KANBAN_BOARD"] {
        if let Some(v) = env(key) {
            out.push((key.into(), v));
        }
    }
    set_env(&mut out, "HERMES_HOME", &home.display().to_string());
    if let Some(Value::Object(rendered)) = rendered_env {
        for (key, value) in rendered {
            let template = raw_env.and_then(|r| r.get(key)).and_then(Value::as_str);
            if let Some(t) = template
                && crate::config::render_template(t, env).1
            {
                continue;
            }
            let value = match value {
                Value::String(s) => s.clone(),
                Value::Null => "None".into(),
                other => other.to_string(),
            };
            set_env(&mut out, key, &value);
        }
    }
    out
}

fn set_env(env: &mut Vec<(String, String)>, key: &str, value: &str) {
    match env.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 = value.to_owned(),
        None => env.push((key.to_owned(), value.to_owned())),
    }
}

fn env_get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// Resolve a bare command on the CHILD's `PATH` and prepend its directory
/// (`transport.py::_resolve_stdio_command`).
// ponytail: no Hermes-managed npx/node/uv (`pm`) swap; bare launchers resolve on the child PATH.
pub fn resolve_stdio_command(command: &str, env: &mut Vec<(String, String)>) -> String {
    let expanded = expand_user(command.trim());
    let mut resolved = expanded.clone();
    if !expanded.contains(['/', '\\'])
        && let Some(path) = env_get(env, "PATH").map(str::to_owned)
        && let Some(hit) = which_in(&expanded, &path, env_get(env, "PATHEXT"))
    {
        resolved = hit;
    }
    if let Some(dir) = Path::new(&resolved)
        .parent()
        .map(|p| p.display().to_string())
        .filter(|d| !d.is_empty())
    {
        let sep = if cfg!(windows) { ';' } else { ':' };
        let current = env_get(env, "PATH").unwrap_or("").to_owned();
        let mut parts: Vec<&str> = current.split(sep).filter(|p| !p.is_empty()).collect();
        if !parts.contains(&dir.as_str()) {
            parts.insert(0, &dir);
            let joined = parts.join(&sep.to_string());
            set_env(env, "PATH", &joined);
        }
    }
    resolved
}

fn expand_user(path: &str) -> String {
    if let Some(rest) = path.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with(['/', '\\']))
        && let Some(home) = std::env::home_dir()
    {
        return format!("{}{rest}", home.display());
    }
    path.to_owned()
}

fn which_in(command: &str, path: &str, pathext: Option<&str>) -> Option<String> {
    let sep = if cfg!(windows) { ';' } else { ':' };
    let exts: Vec<String> = if cfg!(windows) {
        pathext
            .unwrap_or(".COM;.EXE;.BAT;.CMD")
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in path.split(sep).filter(|d| !d.is_empty()) {
        for ext in &exts {
            let candidate = Path::new(dir).join(format!("{command}{ext}"));
            if is_executable(&candidate) {
                return Some(candidate.display().to_string());
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    true
}

/// `YYYY-MM-DD HH:MM:SS,mmm` local time (`hermes_cli/stderr_timestamp.py::timestamp`).
pub(crate) fn log_timestamp() -> String {
    chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S,%3f")
        .to_string()
}

fn stamp_line(line: &str) -> String {
    let rendered = line.trim_end_matches(['\r', '\n']);
    let has_stamp = rendered.len() >= 23
        && rendered.as_bytes()[..23]
            .iter()
            .enumerate()
            .all(|(i, b)| match i {
                4 | 7 => *b == b'-',
                10 => *b == b' ',
                13 | 16 => *b == b':',
                19 => *b == b',',
                _ => b.is_ascii_digit(),
            });
    if has_stamp {
        format!("{rendered}\n")
    } else {
        format!("{} {rendered}\n", log_timestamp())
    }
}

/// `<home>/logs/mcp-stderr.log`.
pub fn stderr_log_path(home: &Path) -> PathBuf {
    home.join("logs").join("mcp-stderr.log")
}

fn append_log(home: &Path, text: &str) {
    let path = stderr_log_path(home);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let _ = f.write_all(text.as_bytes());
    }
}

/// Trailing lines this server last wrote to the shared stderr log (`_tail_server_stderr`).
pub fn tail_server_stderr(home: &Path, server: &str) -> String {
    let Ok(bytes) = std::fs::read(stderr_log_path(home)) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(8192);
    let chunk = String::from_utf8_lossy(&bytes[start..]);
    let Some(cut) = chunk.rfind(&format!("starting MCP server '{server}'")) else {
        return String::new();
    };
    let lines: Vec<&str> = chunk[cut..]
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(8)..].join("\n")
}

impl StdioTransport {
    pub async fn spawn(
        server: &str,
        home: &Path,
        launch: &StdioLaunch,
        inbound: InboundTx,
    ) -> Result<Self, McpError> {
        append_log(
            home,
            &format!(
                "\n{} ===== starting MCP server '{server}' =====\n",
                log_timestamp()
            ),
        );
        let mut cmd = tokio::process::Command::new(&launch.command);
        cmd.args(&launch.args)
            .env_clear()
            .envs(launch.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &launch.cwd {
            cmd.current_dir(cwd);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                McpError::NotFound {
                    path: launch.command.clone(),
                    message: format!("[Errno 2] No such file or directory: '{}'", launch.command),
                }
            } else {
                McpError::Other(format!("failed to spawn '{}': {e}", launch.command))
            }
        })?;
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::other("child stdout unavailable"))?;
        let stderr = child.stderr.take();
        let exited = Arc::new(AtomicBool::new(false));
        let tail: Arc<Mutex<VecDeque<u8>>> = Arc::default();

        if let Some(mut stderr) = stderr {
            let (tail, home) = (tail.clone(), home.to_owned());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let mut pending = String::new();
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            {
                                let mut t = tail.lock().expect("tail");
                                t.extend(&buf[..n]);
                                let excess = t.len().saturating_sub(STDERR_TAIL_BYTES);
                                t.drain(..excess);
                            }
                            pending.push_str(&String::from_utf8_lossy(&buf[..n]));
                            if let Some(idx) = pending.rfind('\n') {
                                let complete: String = pending.drain(..=idx).collect();
                                append_log(
                                    &home,
                                    &complete
                                        .split('\n')
                                        .filter(|l| !l.is_empty())
                                        .map(stamp_line)
                                        .collect::<String>(),
                                );
                            }
                        }
                    }
                }
                if !pending.is_empty() {
                    append_log(&home, &stamp_line(&pending));
                }
            });
        }

        let child = Arc::new(tokio::sync::Mutex::new(child));
        {
            let (exited, inbound, child, server) = (
                exited.clone(),
                inbound.clone(),
                child.clone(),
                server.to_owned(),
            );
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Value>(&line) {
                        Ok(msg) => {
                            let _ = inbound.send(Inbound::Message(msg));
                        }
                        Err(e) => {
                            debug!("MCP server '{server}': ignoring non-JSON stdout line ({e})")
                        }
                    }
                }
                // EOF: the child closed stdout (normally because it exited).
                let status = tokio::time::timeout(Duration::from_secs(2), async {
                    child.lock().await.wait().await
                })
                .await;
                if status.is_ok() {
                    exited.store(true, Ordering::SeqCst);
                }
                let _ = inbound.send(Inbound::Closed(McpError::Closed(
                    "Connection closed".into(),
                )));
            });
        }
        Ok(Self {
            stdin: tokio::sync::Mutex::new(stdin),
            child,
            exited,
            tail,
        })
    }

    async fn send(&self, msg: &Value) -> Result<(), McpError> {
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(McpError::Closed("Connection closed".into()));
        };
        let mut line = msg.to_string();
        line.push('\n');
        if let Err(e) = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        }
        .await
        {
            return Err(McpError::Closed(format!(
                "Broken pipe writing to the MCP server: {e}"
            )));
        }
        Ok(())
    }

    /// Close stdin, give the child 2 s to exit, then kill it (the SDK's stdio shutdown).
    async fn close(&self) {
        self.stdin.lock().await.take();
        let mut child = self.child.lock().await;
        if tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_err()
        {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        self.exited.store(true, Ordering::SeqCst);
    }
}

/// A Node ABI error recognised in the stderr tail, else the original error.
pub(crate) fn enrich_stdio_error(server: &str, err: McpError, tail: &str) -> McpError {
    node_abi_error(server, tail).unwrap_or(err)
}

// ---------------------------------------------------------------- HTTP common

/// Shared HTTP settings for one server connection.
#[derive(Clone)]
pub(crate) struct HttpSettings {
    pub server: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub client: reqwest::Client,
    pub oauth: Option<Arc<OAuthProvider>>,
    /// Last 4xx/5xx seen (status, method, url, body head): names the cause of opaque failures.
    pub rejection: Arc<Mutex<Option<McpError>>>,
}

/// Same-origin redirects keeping the method (307/308), like the SDK's `stream_within_origin`.
fn redirect_policy(origin: reqwest::Url) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.stop();
        }
        let next = attempt.url();
        let same = next.host_str() == origin.host_str()
            && (next.port_or_known_default() == origin.port_or_known_default()
                || (origin.scheme() == "http"
                    && next.scheme() == "https"
                    && origin.port().is_none()
                    && next.port().is_none()))
            && (next.scheme() == origin.scheme()
                || (origin.scheme() == "http" && next.scheme() == "https"));
        if same && matches!(attempt.status().as_u16(), 307 | 308) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// Build the per-server HTTP client: timeouts, TLS policy, mTLS, redirect boundary, proxies
/// (`transport.py::_build_mcp_http_client`). Loopback never goes through a proxy.
pub(crate) fn build_http_client(
    url: &str,
    connect_timeout: f64,
    read_timeout: f64,
    ssl_verify: Option<&Value>,
    client_cert: Option<&ClientCert>,
) -> Result<reqwest::Client, McpError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| McpError::InvalidUrl(format!("Invalid MCP URL: {e}")))?;
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs_f64(connect_timeout.max(0.1)))
        .read_timeout(Duration::from_secs_f64(read_timeout.max(0.1)))
        .redirect(redirect_policy(parsed.clone()));
    match ssl_verify {
        Some(Value::Bool(false)) => builder = builder.danger_accept_invalid_certs(true),
        Some(Value::String(path)) if !path.is_empty() => {
            let pem = std::fs::read(expand_user(path)).map_err(|e| McpError::NotFound {
                path: path.clone(),
                message: format!("ssl_verify CA bundle {path}: {e}"),
            })?;
            for cert in reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|e| McpError::Other(format!("invalid CA bundle {path}: {e}")))?
            {
                builder = builder.add_root_certificate(cert);
            }
        }
        _ => {}
    }
    if let Some(cert) = client_cert {
        let mut pem = std::fs::read(&cert.cert)
            .map_err(|e| McpError::Other(format!("client_cert {}: {e}", cert.cert)))?;
        if let Some(key) = &cert.key {
            pem.push(b'\n');
            pem.extend(
                std::fs::read(key)
                    .map_err(|e| McpError::Other(format!("client_key {key}: {e}")))?,
            );
        }
        let identity = reqwest::Identity::from_pem(&pem)
            .map_err(|e| McpError::Other(format!("client certificate: {e}")))?;
        builder = builder.identity(identity);
    }
    if parsed.host_str().is_some_and(is_loopback_host) {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| McpError::Other(format!("HTTP client: {e}")))
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let h = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    h == "localhost"
        || h.ends_with(".localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// `client_cert` / `client_key` paths (`errors.py::_resolve_client_cert`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCert {
    pub cert: String,
    pub key: Option<String>,
}

pub fn resolve_client_cert(
    server: &str,
    cfg: &serde_json::Map<String, Value>,
) -> Result<Option<ClientCert>, McpError> {
    let raw_cert = cfg.get("client_cert").filter(|v| !v.is_null());
    let raw_key = cfg.get("client_key").filter(|v| !v.is_null());
    if raw_cert.is_none() && raw_key.is_none() {
        return Ok(None);
    }
    let prefix = format!("MCP server '{server}': ");
    let expand = |v: Option<&Value>, label: &str| -> Result<String, McpError> {
        let Some(Value::String(p)) = v.filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
        else {
            return Err(McpError::Other(format!(
                "{prefix}{label} must be a non-empty string path (got {})",
                v.map_or("NoneType", hermes_core::pyjson::py_type_name)
            )));
        };
        let expanded = expand_user(p.trim());
        if !Path::new(&expanded).is_file() {
            return Err(McpError::NotFound {
                path: expanded.clone(),
                message: format!("{prefix}{label} not found at '{expanded}'"),
            });
        }
        Ok(expanded)
    };
    if let Some(Value::Array(items)) = raw_cert {
        if raw_key.is_some() {
            return Err(McpError::Other(format!(
                "{prefix}specify either client_cert as a list [cert, key] OR client_cert + client_key, not both"
            )));
        }
        if !(2..=3).contains(&items.len()) {
            return Err(McpError::Other(format!(
                "{prefix}client_cert list form must have 2 or 3 elements (got {})",
                items.len()
            )));
        }
        if items.len() == 3 {
            // ponytail: encrypted private keys are not supported by the rustls identity loader.
            return Err(McpError::Other(format!(
                "{prefix}client_cert key passphrases are not supported; decrypt the key first"
            )));
        }
        return Ok(Some(ClientCert {
            cert: expand(items.first(), "client_cert[0]")?,
            key: Some(expand(items.get(1), "client_cert[1]")?),
        }));
    }
    let cert = expand(raw_cert, "client_cert")?;
    let key = match raw_key {
        Some(k) => Some(expand(Some(k), "client_key")?),
        None => None,
    };
    Ok(Some(ClientCert { cert, key }))
}

fn redact_url(url: &str) -> String {
    sanitize_error(url)
}

fn content_type(resp: &reqwest::Response) -> String {
    resp.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

/// Read a body up to the cap.
async fn read_capped(resp: reqwest::Response, url: &str) -> Result<Vec<u8>, McpError> {
    if let Some(len) = resp.content_length()
        && len as usize > MAX_BODY_BYTES
    {
        return Err(McpError::Other(format!(
            "MCP HTTP response declares Content-Length {len} > {MAX_BODY_BYTES} bytes cap (from {})",
            redact_url(url)
        )));
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport_err(&e))?;
        out.extend_from_slice(&chunk);
        if out.len() > MAX_BODY_BYTES {
            return Err(McpError::Other(format!(
                "MCP HTTP response exceeds {MAX_BODY_BYTES} bytes (from {})",
                redact_url(url)
            )));
        }
    }
    Ok(out)
}

/// Set `name`, replacing an earlier value (header names compare case-insensitively).
fn set_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<(), McpError> {
    let parsed = (
        name.parse::<HeaderName>(),
        HeaderValue::from_str(value).ok(),
    );
    let (Ok(name), Some(value)) = parsed else {
        return Err(McpError::Other(format!("Invalid HTTP header '{name}'")));
    };
    headers.insert(name, value);
    Ok(())
}

pub(crate) fn transport_err(e: &reqwest::Error) -> McpError {
    if e.is_timeout() {
        McpError::Timeout(format!("timed out: {e}"))
    } else if e.is_connect() {
        McpError::Other(format!("All connection attempts failed: {e}"))
    } else {
        McpError::Closed(format!("connection closed: {e}"))
    }
}

fn rejection_from(status: u16, method: &str, url: &str, body: &[u8]) -> McpError {
    let text = String::from_utf8_lossy(&body[..body.len().min(HTTP_REJECTION_BODY_CHARS * 4)]);
    let squeezed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    McpError::Http {
        status,
        method: method.into(),
        url: redact_url(url),
        body: sanitize_error(
            &squeezed
                .chars()
                .take(HTTP_REJECTION_BODY_CHARS)
                .collect::<String>(),
        ),
    }
}

/// Incremental SSE parser (CR, LF or CRLF line ends) with a per-event byte cap.
#[derive(Default)]
pub(crate) struct SseParser {
    line: Vec<u8>,
    last_cr: bool,
    event: String,
    data: String,
    has_data: bool,
    bytes: usize,
}

pub(crate) struct SseEvent {
    pub event: String,
    pub data: String,
}

impl SseParser {
    pub fn push(&mut self, chunk: &[u8], out: &mut Vec<SseEvent>) -> Result<(), McpError> {
        for &b in chunk {
            if self.last_cr && b == b'\n' {
                self.last_cr = false;
                continue;
            }
            self.last_cr = b == b'\r';
            if b == b'\r' || b == b'\n' {
                let line = std::mem::take(&mut self.line);
                self.line_done(&line, out);
                continue;
            }
            self.line.push(b);
            self.bytes += 1;
            if self.bytes > MAX_BODY_BYTES {
                return Err(McpError::Other(format!(
                    "MCP SSE event exceeds {MAX_BODY_BYTES} bytes"
                )));
            }
        }
        Ok(())
    }

    fn line_done(&mut self, line: &[u8], out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if self.has_data {
                let data = std::mem::take(&mut self.data);
                let event = if self.event.is_empty() {
                    "message".to_owned()
                } else {
                    std::mem::take(&mut self.event)
                };
                out.push(SseEvent { event, data });
            }
            self.event.clear();
            self.has_data = false;
            self.bytes = 0;
            return;
        }
        let text = String::from_utf8_lossy(line);
        if text.starts_with(':') {
            return;
        }
        let (field, value) = match text.split_once(':') {
            Some((f, v)) => (f.to_owned(), v.strip_prefix(' ').unwrap_or(v).to_owned()),
            None => (text.into_owned(), String::new()),
        };
        match field.as_str() {
            "event" => self.event = value,
            "data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(&value);
                self.has_data = true;
            }
            _ => {}
        }
    }
}

fn parse_messages(body: &[u8]) -> Result<Vec<Value>, McpError> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Array(items)) => Ok(items),
        Ok(v) => Ok(vec![v]),
        Err(e) => Err(McpError::Rpc {
            code: -32700,
            message: format!("Failed to parse JSON response: {e}"),
            data: None,
        }),
    }
}

/// Reject a definite non-MCP 2xx web page before the session starts (`_preflight_content_type_url`).
pub(crate) async fn preflight_content_type(
    server: &str,
    url: &str,
    headers: &[(String, String)],
    client: &reqwest::Client,
) -> Result<(), McpError> {
    let timeout = Duration::from_secs(5);
    let with_headers = |mut rb: reqwest::RequestBuilder| {
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        rb.timeout(timeout)
    };
    let non_mcp_2xx = |r: &reqwest::Response| {
        let ct = content_type(r);
        r.status().is_success() && !ct.is_empty() && !MCP_CONTENT_TYPES.contains(&ct.as_str())
    };
    let Ok(mut resp) = with_headers(client.head(url)).send().await else {
        return Ok(());
    };
    if matches!(resp.status().as_u16(), 405 | 501) {
        let Ok(r) = with_headers(client.get(url)).send().await else {
            return Ok(());
        };
        resp = r;
    }
    if non_mcp_2xx(&resp) {
        if let Ok(post) = with_headers(client.post(url))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(PROBE_INITIALIZE_BODY)
            .send()
            .await
            && post.status().is_success()
            && MCP_CONTENT_TYPES.contains(&content_type(&post).as_str())
        {
            return Ok(());
        }
    } else {
        return Ok(());
    }
    let ct = content_type(&resp);
    Err(McpError::NonMcpEndpoint(format!(
        "MCP server '{server}' at {} returned Content-Type '{ct}', not an MCP response (expected one of: {}). The URL most \
         likely points at a web page rather than an MCP endpoint — check it resolves to a Streamable HTTP / SSE endpoint \
         (e.g. https://host/mcp, not https://host/).",
        redact_url(url),
        MCP_CONTENT_TYPES.join(", ")
    )))
}

// ---------------------------------------------------------------- Streamable HTTP

pub(crate) struct HttpTransport {
    settings: HttpSettings,
    session_id: Mutex<Option<String>>,
    protocol_header: Mutex<Option<String>>,
    inbound: InboundTx,
    closed: AtomicBool,
    get_started: AtomicBool,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl HttpTransport {
    pub fn new(settings: HttpSettings, inbound: InboundTx) -> Arc<Self> {
        Arc::new(Self {
            settings,
            session_id: Mutex::new(None),
            protocol_header: Mutex::new(None),
            inbound,
            closed: AtomicBool::new(false),
            get_started: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
        })
    }

    /// Every header name once, later sources winning: configured, OAuth, session id, negotiated
    /// protocol version, `extra`. Strict servers (Go SDK) refuse a repeated header.
    async fn base_request(
        &self,
        method: reqwest::Method,
        accept: &'static str,
        extra: &[(String, String)],
    ) -> Result<reqwest::RequestBuilder, McpError> {
        let mut headers = HeaderMap::new();
        for (k, v) in &self.settings.headers {
            set_header(&mut headers, k, v)?;
        }
        if let Some(p) = &self.settings.oauth
            && let Some(token) = p.bearer().await?
        {
            set_header(&mut headers, "authorization", &format!("Bearer {token}"))?;
        }
        if let Some(sid) = self.session_id.lock().expect("sid").as_deref() {
            set_header(&mut headers, "mcp-session-id", sid)?;
        }
        if let Some(v) = self.protocol_header.lock().expect("proto").as_deref() {
            set_header(&mut headers, "mcp-protocol-version", v)?;
        }
        for (k, v) in extra {
            set_header(&mut headers, k, v)?;
        }
        headers.insert(ACCEPT, HeaderValue::from_static(accept));
        Ok(self
            .settings
            .client
            .request(method, &self.settings.url)
            .headers(headers))
    }

    pub fn send(self: Arc<Self>, msg: Value, headers: Vec<(String, String)>) {
        if self.closed.load(Ordering::SeqCst) {
            if let Some(id) = msg
                .get("id")
                .filter(|_| msg.get("method").is_some())
                .cloned()
            {
                let _ = self.inbound.send(Inbound::RequestFailed {
                    id,
                    err: McpError::Closed("transport is closed".into()),
                });
            }
            return;
        }
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if method == "initialize" {
            *self.protocol_header.lock().expect("proto") = None;
        } else if let Some((_, v)) = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("mcp-protocol-version"))
        {
            *self.protocol_header.lock().expect("proto") = Some(v.clone());
        }
        let me = self.clone();
        let handle = tokio::spawn(async move {
            let id = msg
                .get("id")
                .filter(|_| msg.get("method").is_some())
                .cloned();
            if let Err(err) = me.post(&msg, &method, &headers).await
                && let Some(id) = id
            {
                let _ = me.inbound.send(Inbound::RequestFailed { id, err });
            }
            if method == "notifications/initialized" {
                me.clone().start_get_stream();
            }
        });
        let mut tasks = self.tasks.lock().expect("tasks");
        tasks.retain(|t| !t.is_finished());
        tasks.push(handle);
    }

    async fn post(
        &self,
        msg: &Value,
        method: &str,
        extra: &[(String, String)],
    ) -> Result<(), McpError> {
        let is_request = msg.get("id").is_some() && msg.get("method").is_some();
        let mut resp = self.post_once(msg, extra).await?;
        if resp.status().as_u16() == 401
            && let Some(provider) = &self.settings.oauth
        {
            let challenge = resp
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            provider.on_unauthorized(challenge.as_deref()).await?;
            resp = self.post_once(msg, extra).await?;
        }
        let status = resp.status().as_u16();
        let url = self.settings.url.clone();
        if status == 202 {
            if is_request {
                return Err(McpError::Rpc {
                    code: -32600,
                    message: "server answered a request with 202 Accepted".into(),
                    data: None,
                });
            }
            return Ok(());
        }
        if method == "initialize"
            && let Some(sid) = resp
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
        {
            *self.session_id.lock().expect("sid") = Some(sid.to_owned());
        }
        if status >= 400 {
            let ct = content_type(&resp);
            let body = read_capped(resp, &url).await.unwrap_or_default();
            let rejection = rejection_from(status, "POST", &url, &body);
            *self.settings.rejection.lock().expect("rejection") = Some(rejection.clone());
            if !is_request {
                return Ok(());
            }
            if ct == "application/json"
                && let Ok(parsed) = serde_json::from_slice::<Value>(&body)
                && let Some(error) = parsed.get("error")
            {
                let mut reply = json!({"jsonrpc": "2.0", "error": error});
                reply["id"] = msg["id"].clone();
                let _ = self.inbound.send(Inbound::Message(reply));
                return Ok(());
            }
            if status == 404 && self.session_id.lock().expect("sid").is_some() {
                return Err(McpError::Closed("Session terminated".into()));
            }
            if status == 404 {
                return Err(McpError::Http {
                    status,
                    method: "POST".into(),
                    url: redact_url(&url),
                    body: "Not Found".into(),
                });
            }
            return Err(rejection);
        }
        if !is_request {
            return Ok(());
        }
        let ct = content_type(&resp);
        if ct == "application/json" {
            let body = read_capped(resp, &url).await?;
            for m in parse_messages(&body)? {
                let _ = self.inbound.send(Inbound::Message(m));
            }
            return Ok(());
        }
        if ct == "text/event-stream" {
            return self.pump_sse(resp, Some(msg["id"].clone())).await;
        }
        Err(McpError::Rpc {
            code: -32600,
            message: format!("Unexpected content type: {ct}"),
            data: None,
        })
    }

    async fn post_once(
        &self,
        msg: &Value,
        extra: &[(String, String)],
    ) -> Result<reqwest::Response, McpError> {
        self.base_request(
            reqwest::Method::POST,
            "application/json, text/event-stream",
            extra,
        )
        .await?
        .headers(HeaderMap::from_iter([(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )])) // replaces a configured one
        .body(msg.to_string())
        .send()
        .await
        .map_err(|e| transport_err(&e))
    }

    /// Forward every SSE `message` event; a request stream that ends without its response fails it.
    async fn pump_sse(
        &self,
        resp: reqwest::Response,
        request_id: Option<Value>,
    ) -> Result<(), McpError> {
        let mut parser = SseParser::default();
        let mut stream = resp.bytes_stream();
        let mut answered = false;
        let mut events = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    if answered {
                        return Ok(());
                    }
                    return Err(transport_err(&e));
                }
            };
            parser.push(&chunk, &mut events)?;
            for ev in events.drain(..) {
                if ev.event != "message" || ev.data.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(&ev.data) {
                    Ok(m) => {
                        if request_id
                            .as_ref()
                            .is_some_and(|id| m.get("id") == Some(id) && m.get("method").is_none())
                        {
                            answered = true;
                        }
                        let _ = self.inbound.send(Inbound::Message(m));
                    }
                    Err(e) => debug!(
                        "MCP server '{}': unparsable SSE message ({e})",
                        self.settings.server
                    ),
                }
            }
            if answered && request_id.is_some() {
                return Ok(());
            }
        }
        if request_id.is_some() && !answered {
            return Err(McpError::Closed(
                "SSE stream ended without a response (connection closed)".into(),
            ));
        }
        Ok(())
    }

    /// GET stream for server-initiated messages (handshake era, with a session id).
    fn start_get_stream(self: Arc<Self>) {
        if self.get_started.swap(true, Ordering::SeqCst)
            || self.session_id.lock().expect("sid").is_none()
        {
            return;
        }
        let me = self.clone();
        let handle = tokio::spawn(async move {
            for attempt in 0..2 {
                if me.closed.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(rb) = me
                    .base_request(reqwest::Method::GET, "text/event-stream", &[])
                    .await
                else {
                    return;
                };
                match rb.send().await {
                    Ok(resp)
                        if resp.status().is_success()
                            && content_type(&resp) == "text/event-stream" =>
                    {
                        let _ = me.pump_sse(resp, None).await;
                    }
                    Ok(resp) => {
                        debug!(
                            "MCP server '{}': GET stream not available (HTTP {})",
                            me.settings.server,
                            resp.status()
                        );
                        return;
                    }
                    Err(e) => debug!("MCP server '{}': GET stream error: {e}", me.settings.server),
                }
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        });
        self.tasks.lock().expect("tasks").push(handle);
    }

    async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        for t in self.tasks.lock().expect("tasks").drain(..) {
            t.abort();
        }
        if self.session_id.lock().expect("sid").is_some()
            && let Ok(rb) = self.base_request(reqwest::Method::DELETE, "*/*", &[]).await
        {
            let _ = rb.timeout(Duration::from_secs(5)).send().await;
        }
    }
}

// ---------------------------------------------------------------- legacy HTTP+SSE

pub(crate) struct SseTransport {
    settings: HttpSettings,
    endpoint: String,
    inbound: InboundTx,
    reader: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SseTransport {
    /// Open the GET stream and wait for the `endpoint` event (bounded by `connect_timeout`).
    pub async fn connect(
        settings: HttpSettings,
        connect_timeout: f64,
        inbound: InboundTx,
    ) -> Result<Arc<Self>, McpError> {
        let mut rb = settings
            .client
            .get(&settings.url)
            .header("accept", "text/event-stream");
        for (k, v) in &settings.headers {
            rb = rb.header(k, v);
        }
        if let Some(p) = &settings.oauth
            && let Some(token) = p.bearer().await?
        {
            rb = rb.header("Authorization", format!("Bearer {token}"));
        }
        let mut resp = tokio::time::timeout(Duration::from_secs_f64(connect_timeout), rb.send())
            .await
            .map_err(|_| McpError::Timeout("SSE connect timed out".into()))?
            .map_err(|e| transport_err(&e))?;
        if resp.status().as_u16() == 401
            && let Some(p) = &settings.oauth
        {
            let challenge = resp
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            p.on_unauthorized(challenge.as_deref()).await?;
            let mut rb = settings
                .client
                .get(&settings.url)
                .header("accept", "text/event-stream");
            for (k, v) in &settings.headers {
                rb = rb.header(k, v);
            }
            if let Some(token) = p.bearer().await? {
                rb = rb.header("Authorization", format!("Bearer {token}"));
            }
            resp = rb.send().await.map_err(|e| transport_err(&e))?;
        }
        let status = resp.status().as_u16();
        if status >= 400 {
            let body = read_capped(resp, &settings.url).await.unwrap_or_default();
            let err = rejection_from(status, "GET", &settings.url, &body);
            *settings.rejection.lock().expect("rejection") = Some(err.clone());
            return Err(err);
        }
        let base =
            reqwest::Url::parse(&settings.url).map_err(|e| McpError::InvalidUrl(e.to_string()))?;
        let (endpoint_tx, endpoint_rx) =
            tokio::sync::oneshot::channel::<Result<String, McpError>>();
        let reader_inbound = inbound.clone();
        let server = settings.server.clone();
        let reader = tokio::spawn(async move {
            let mut endpoint_tx = Some(endpoint_tx);
            let mut parser = SseParser::default();
            let mut events = Vec::new();
            let mut stream = resp.bytes_stream();
            let mut closed_with = McpError::Closed("Connection closed".into());
            while let Some(chunk) = stream.next().await {
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(e) => {
                        closed_with = transport_err(&e);
                        break;
                    }
                };
                if let Err(e) = parser.push(&chunk, &mut events) {
                    closed_with = e;
                    break;
                }
                for ev in events.drain(..) {
                    match ev.event.as_str() {
                        "endpoint" => {
                            let result = base
                                .join(ev.data.trim())
                                .map_err(|e| McpError::Other(e.to_string()))
                                .and_then(|u| {
                                    if u.scheme() == base.scheme()
                                        && u.host_str() == base.host_str()
                                        && u.port_or_known_default() == base.port_or_known_default()
                                    {
                                        Ok(u.to_string())
                                    } else {
                                        Err(McpError::Other(format!(
                                            "Endpoint origin does not match connection origin: {u}"
                                        )))
                                    }
                                });
                            if let Some(tx) = endpoint_tx.take() {
                                let _ = tx.send(result);
                            }
                        }
                        "message" => match serde_json::from_str::<Value>(&ev.data) {
                            Ok(m) => {
                                let _ = reader_inbound.send(Inbound::Message(m));
                            }
                            Err(e) => debug!("MCP server '{server}': unparsable SSE message ({e})"),
                        },
                        other => warn!("Unknown SSE event: {other}"),
                    }
                }
            }
            if let Some(tx) = endpoint_tx.take() {
                let _ = tx.send(Err(closed_with.clone()));
            }
            let _ = reader_inbound.send(Inbound::Closed(closed_with));
        });
        let endpoint =
            match tokio::time::timeout(Duration::from_secs_f64(connect_timeout), endpoint_rx).await
            {
                Ok(Ok(Ok(endpoint))) => endpoint,
                Ok(Ok(Err(e))) => {
                    reader.abort();
                    return Err(e);
                }
                Ok(Err(_)) => {
                    reader.abort();
                    return Err(McpError::Closed(
                        "SSE stream closed before the endpoint event".into(),
                    ));
                }
                Err(_) => {
                    reader.abort();
                    return Err(McpError::Timeout(
                        "timed out waiting for the SSE endpoint event".into(),
                    ));
                }
            };
        Ok(Arc::new(Self {
            settings,
            endpoint,
            inbound,
            reader: Mutex::new(Some(reader)),
        }))
    }

    pub fn send(self: Arc<Self>, msg: Value) {
        tokio::spawn(async move {
            let id = msg
                .get("id")
                .filter(|_| msg.get("method").is_some())
                .cloned();
            let mut rb = self
                .settings
                .client
                .post(&self.endpoint)
                .header("content-type", "application/json");
            for (k, v) in &self.settings.headers {
                rb = rb.header(k, v);
            }
            let result = async {
                if let Some(p) = &self.settings.oauth
                    && let Some(token) = p.bearer().await?
                {
                    rb = rb.header("Authorization", format!("Bearer {token}"));
                }
                let resp = rb
                    .body(msg.to_string())
                    .send()
                    .await
                    .map_err(|e| transport_err(&e))?;
                let status = resp.status().as_u16();
                if status >= 400 {
                    let body = read_capped(resp, &self.endpoint).await.unwrap_or_default();
                    return Err(rejection_from(status, "POST", &self.endpoint, &body));
                }
                Ok(())
            }
            .await;
            if let (Err(err), Some(id)) = (result, id) {
                let _ = self.inbound.send(Inbound::RequestFailed { id, err });
            }
        });
    }

    fn close(&self) {
        if let Some(r) = self.reader.lock().expect("reader").take() {
            r.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_mixed_line_endings_and_multiline_data() {
        let mut p = SseParser::default();
        let mut out = Vec::new();
        p.push(b"event: endpoint\r\ndata: /messages?s=1\r\n\r\ndata: {\"a\":\ndata: 1}\n\n: comment\r\r", &mut out).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(
            (out[0].event.as_str(), out[0].data.as_str()),
            ("endpoint", "/messages?s=1")
        );
        assert_eq!(
            (out[1].event.as_str(), out[1].data.as_str()),
            ("message", "{\"a\":\n1}")
        );
    }

    #[test]
    fn stamp_line_keeps_existing_stamps() {
        assert_eq!(
            stamp_line("2026-01-02 03:04:05,678 hello\n"),
            "2026-01-02 03:04:05,678 hello\n"
        );
        assert!(stamp_line("plain").ends_with(" plain\n"));
    }

    #[test]
    fn client_cert_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let empty = serde_json::Map::new();
        assert_eq!(resolve_client_cert("s", &empty).unwrap(), None);
        let missing = serde_json::json!({"client_cert": dir.path().join("missing.pem").display().to_string()});
        assert!(matches!(
            resolve_client_cert("s", missing.as_object().unwrap()),
            Err(McpError::NotFound { .. })
        ));
        let cert = dir.path().join("c.pem");
        let key = dir.path().join("k.pem");
        std::fs::write(&cert, "CERT").unwrap();
        std::fs::write(&key, "KEY").unwrap();
        let one = serde_json::json!({"client_cert": cert.display().to_string()});
        assert_eq!(
            resolve_client_cert("s", one.as_object().unwrap())
                .unwrap()
                .unwrap()
                .key,
            None
        );
        let both = serde_json::json!({"client_cert": cert.display().to_string(), "client_key": key.display().to_string()});
        assert_eq!(
            resolve_client_cert("s", both.as_object().unwrap())
                .unwrap()
                .unwrap()
                .key,
            Some(key.display().to_string())
        );
    }

    #[test]
    fn safe_env_drops_unset_whole_refs_and_sets_home() {
        let env = |k: &str| (k == "SET").then(|| "v".to_owned());
        let raw = serde_json::json!({"A": "${UNSET}", "B": "x${UNSET}", "C": "${SET}"});
        let rendered = crate::config::interpolate_env_vars(&raw, &env);
        let out = build_safe_env(Path::new("/h"), Some(&raw), Some(&rendered), &env);
        let get = |k: &str| out.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        assert_eq!(get("A"), None);
        assert_eq!(get("B"), Some("x${UNSET}".into()));
        assert_eq!(get("C"), Some("v".into()));
        assert_eq!(get("HERMES_HOME"), Some("/h".into()));
    }
}
