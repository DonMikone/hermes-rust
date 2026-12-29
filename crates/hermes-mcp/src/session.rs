//! JSON-RPC session over one transport: request correlation, protocol negotiation
//! (2026-07-28 `server/discover` with handshake fallback), notifications and
//! server-initiated requests (replacing the `mcp` SDK `ClientSession`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::errors::{McpError, UNSUPPORTED_PROTOCOL_VERSION};
use crate::transport::{Inbound, Transport};

pub const LATEST_HANDSHAKE_VERSION: &str = "2025-11-25";
pub const MODERN_VERSION: &str = "2026-07-28";
const HANDSHAKE_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const META_PROTOCOL: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_CLIENT_CAPS: &str = "io.modelcontextprotocol/clientCapabilities";
pub(crate) const LIST_MAX_PAGES: usize = 50;

/// Answer to a server-initiated request: a result, or a JSON-RPC error `(code, message)`.
pub(crate) type ServerReply = Result<Value, (i64, String)>;

/// Handles `sampling/createMessage`, `elicitation/create` and `roots/list` from the server.
pub(crate) type ServerRequestHandler =
    Arc<dyn Fn(String, Value) -> BoxFuture<'static, ServerReply> + Send + Sync>;

/// Throttled `notifications/progress` sink: `(progress, total, message)`.
pub type ProgressFn = Arc<dyn Fn(f64, Option<f64>, Option<String>) + Send + Sync>;

/// Events the server task reacts to.
#[derive(Debug)]
pub(crate) enum SessionEvent {
    ToolsListChanged,
}

#[derive(Clone)]
enum Era {
    None,
    Handshake(String),
    Modern {
        version: String,
        client_info: Value,
        caps: Value,
    },
}

/// Negotiated server identity and capabilities.
#[derive(Debug, Clone, Default)]
pub struct InitResult {
    pub capabilities: Value,
    pub protocol_version: String,
    pub modern: bool,
}

impl InitResult {
    /// True when the capability family is advertised (sub-object present).
    pub fn advertises(&self, family: &str) -> bool {
        self.capabilities.get(family).is_some_and(|v| !v.is_null())
    }
}

pub(crate) struct Session {
    transport: Transport,
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value, McpError>>>>,
    progress: Mutex<HashMap<String, ProgressFn>>,
    next_id: AtomicU64,
    era: Mutex<Era>,
    closed: watch::Sender<Option<McpError>>,
    is_closed: AtomicBool,
    pub(crate) client_info: Value,
    pub(crate) client_caps: Value,
}

/// `_meta` key naming the conversation a tool call comes from: `{"id", "source", "key"}`.
pub const META_SESSION: &str = "hermes-agent/session";

/// Tells an HTTP server that nobody waits for a tool call any more (the turn was interrupted).
/// Without it the server keeps working on an answer that is thrown away.
struct Abandoned<'a> {
    session: &'a Session,
    id: u64,
    key: &'a str,
    armed: bool,
}

impl Drop for Abandoned<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let s = self.session;
        s.pending.lock().expect("pending").remove(self.key);
        s.progress.lock().expect("progress").remove(self.key);
        if let Transport::Http(t) = &s.transport
            && !s.is_modern()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            t.clone().send(
                json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": {"requestId": self.id, "reason": "interrupted"}}),
                s.stamp_headers(None, None),
            );
        }
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        other => format!("n:{other}"),
    }
}

impl Session {
    /// Wire a transport's inbound channel to a new session; spawns the dispatcher.
    pub fn start(
        transport: Transport,
        mut inbound: mpsc::UnboundedReceiver<Inbound>,
        server: String,
        handler: ServerRequestHandler,
        events: mpsc::UnboundedSender<SessionEvent>,
        client_caps: Value,
    ) -> Arc<Self> {
        let (closed, _) = watch::channel(None);
        let session = Arc::new(Self {
            transport,
            pending: Mutex::new(HashMap::new()),
            progress: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            era: Mutex::new(Era::None),
            closed,
            is_closed: AtomicBool::new(false),
            client_info: json!({"name": "hermes-agent", "version": env!("CARGO_PKG_VERSION")}),
            client_caps,
        });
        let weak = Arc::downgrade(&session);
        tokio::spawn(async move {
            while let Some(msg) = inbound.recv().await {
                let Some(s) = weak.upgrade() else { return };
                match msg {
                    Inbound::Message(m) => s.dispatch(m, &server, &handler, &events),
                    Inbound::RequestFailed { id, err } => {
                        if let Some(tx) = s.pending.lock().expect("pending").remove(&id_key(&id)) {
                            let _ = tx.send(Err(err));
                        }
                    }
                    Inbound::Closed(err) => {
                        s.mark_closed(err);
                        return;
                    }
                }
            }
        });
        session
    }

    fn mark_closed(&self, err: McpError) {
        if self.is_closed.swap(true, Ordering::SeqCst) {
            return;
        }
        for (_, tx) in self.pending.lock().expect("pending").drain() {
            let _ = tx.send(Err(err.clone()));
        }
        let _ = self.closed.send(Some(err));
    }

    pub fn is_closed(&self) -> bool {
        self.is_closed.load(Ordering::SeqCst)
    }

    /// Resolves when the transport closes.
    pub async fn closed(&self) -> McpError {
        let mut rx = self.closed.subscribe();
        loop {
            if let Some(err) = rx.borrow().clone() {
                return err;
            }
            if rx.changed().await.is_err() {
                return McpError::Closed("Connection closed".into());
            }
        }
    }

    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    pub fn is_modern(&self) -> bool {
        matches!(*self.era.lock().expect("era"), Era::Modern { .. })
    }

    fn dispatch(
        self: &Arc<Self>,
        msg: Value,
        server: &str,
        handler: &ServerRequestHandler,
        events: &mpsc::UnboundedSender<SessionEvent>,
    ) {
        let method = msg.get("method").and_then(Value::as_str).map(str::to_owned);
        match (method, msg.get("id").cloned()) {
            (None, Some(id)) => {
                let Some(tx) = self.pending.lock().expect("pending").remove(&id_key(&id)) else {
                    debug!("MCP server '{server}': response for unknown id {id}");
                    return;
                };
                let result = match msg.get("error") {
                    Some(err) => Err(McpError::Rpc {
                        code: err.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                        message: err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        data: err.get("data").cloned().filter(|d| !d.is_null()),
                    }),
                    None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = tx.send(result);
            }
            (Some(method), Some(id)) => {
                let (me, handler) = (self.clone(), handler.clone());
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                tokio::spawn(async move {
                    let reply = match method.as_str() {
                        "ping" => Ok(json!({})),
                        "sampling/createMessage" | "elicitation/create" | "roots/list" => {
                            handler(method, params).await
                        }
                        other => Err((-32601, format!("Method not found: {other}"))),
                    };
                    let body = match reply {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        Err((code, message)) => {
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                        }
                    };
                    let headers = me.stamp_headers(None, None);
                    if let Err(e) = me.transport.send(body, headers).await {
                        debug!("failed to answer a server request: {e}");
                    }
                });
            }
            (Some(method), None) => {
                self.on_notification(&method, msg.get("params"), server, events)
            }
            (None, None) => debug!("MCP server '{server}': ignoring malformed message"),
        }
    }

    fn on_notification(
        &self,
        method: &str,
        params: Option<&Value>,
        server: &str,
        events: &mpsc::UnboundedSender<SessionEvent>,
    ) {
        match method {
            "notifications/progress" => {
                let Some(p) = params else { return };
                let token = p.get("progressToken").map(id_key).unwrap_or_default();
                let sink = self.progress.lock().expect("progress").get(&token).cloned();
                if let Some(sink) = sink {
                    let progress = p.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
                    let total = p.get("total").and_then(Value::as_f64);
                    let message = p.get("message").and_then(Value::as_str).map(str::to_owned);
                    sink(progress, total, message);
                }
            }
            "notifications/tools/list_changed" => {
                info!("MCP server '{server}': received tools/list_changed notification");
                let _ = events.send(SessionEvent::ToolsListChanged);
            }
            "notifications/prompts/list_changed" => {
                debug!("MCP server '{server}': prompts/list_changed (ignored)")
            }
            "notifications/resources/list_changed" => {
                debug!("MCP server '{server}': resources/list_changed (ignored)")
            }
            "notifications/message" => log_server_message(server, params),
            other => debug!("MCP server '{server}': notification {other} (ignored)"),
        }
    }

    fn stamp_headers(&self, method: Option<&str>, params: Option<&Value>) -> Vec<(String, String)> {
        if !self.transport.is_http() {
            return Vec::new();
        }
        match &*self.era.lock().expect("era") {
            Era::None => Vec::new(),
            Era::Handshake(v) => vec![("mcp-protocol-version".into(), v.clone())],
            Era::Modern { version, .. } => {
                let mut h = vec![("mcp-protocol-version".into(), version.clone())];
                if let Some(m) = method {
                    h.push(("mcp-method".into(), m.into()));
                    let name_key = match m {
                        "tools/call" | "prompts/get" => Some("name"),
                        "resources/read" => Some("uri"),
                        _ => None,
                    };
                    if let Some(name) = name_key
                        .and_then(|k| params.and_then(|p| p.get(k)))
                        .and_then(Value::as_str)
                    {
                        h.push(("mcp-name".into(), encode_header_value(name)));
                    }
                }
                h
            }
        }
    }

    fn stamp_params(&self, params: &mut Map<String, Value>) {
        if let Era::Modern {
            version,
            client_info,
            caps,
        } = &*self.era.lock().expect("era")
        {
            let meta = params.entry("_meta").or_insert_with(|| json!({}));
            if let Some(meta) = meta.as_object_mut() {
                meta.insert(META_PROTOCOL.into(), Value::String(version.clone()));
                meta.insert(META_CLIENT_INFO.into(), client_info.clone());
                meta.insert(META_CLIENT_CAPS.into(), caps.clone());
            }
        }
    }

    /// Send a request and await its answer within `timeout`.
    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        progress: Option<ProgressFn>,
    ) -> Result<Value, McpError> {
        if self.is_closed() {
            return Err(McpError::Closed("Connection closed".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let id_value = json!(id);
        let key = id_key(&id_value);
        let mut params = match params {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        if let Some(p) = progress {
            params.entry("_meta").or_insert_with(|| json!({}))["progressToken"] = id_value.clone();
            self.progress
                .lock()
                .expect("progress")
                .insert(key.clone(), p);
        }
        self.stamp_params(&mut params);
        let headers = self.stamp_headers(Some(method), Some(&Value::Object(params.clone())));
        let mut msg = json!({"jsonrpc": "2.0", "id": id_value, "method": method});
        if !params.is_empty() {
            msg["params"] = Value::Object(params);
        }
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending")
            .insert(key.clone(), tx);
        let cleanup = || {
            self.pending.lock().expect("pending").remove(&key);
            self.progress.lock().expect("progress").remove(&key);
        };
        if let Err(e) = self.transport.send(msg, headers).await {
            cleanup();
            return Err(e);
        }
        let mut guard = Abandoned {
            session: self,
            id,
            key: &key,
            armed: method == "tools/call",
        };
        let out = tokio::time::timeout(timeout, rx).await;
        guard.armed = false;
        let out = match out {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(McpError::Closed("Connection closed".into())),
            Err(_) => {
                cleanup();
                if !self.is_modern() {
                    let _ = self
                        .notify(
                            "notifications/cancelled",
                            json!({"requestId": id, "reason": "timeout"}),
                        )
                        .await;
                }
                return Err(McpError::Timeout(format!(
                    "Timed out while waiting for response to ClientRequest. Waited {} seconds.",
                    timeout.as_secs_f64()
                )));
            }
        };
        self.progress.lock().expect("progress").remove(&key);
        out
    }

    /// Fire-and-forget notification; the 2026 HTTP wire carries none.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        if self.is_modern() && self.transport.is_http() {
            return Ok(());
        }
        let mut msg = json!({"jsonrpc": "2.0", "method": method});
        if params.as_object().is_some_and(|m| !m.is_empty()) {
            msg["params"] = params;
        }
        let headers = self.stamp_headers(None, None);
        self.transport.send(msg, headers).await
    }

    fn adopt_handshake(&self, version: &str) {
        *self.era.lock().expect("era") = Era::Handshake(version.to_owned());
    }

    async fn initialize(&self, timeout: Duration) -> Result<InitResult, McpError> {
        *self.era.lock().expect("era") = Era::None;
        let params = json!({"protocolVersion": LATEST_HANDSHAKE_VERSION, "capabilities": self.client_caps, "clientInfo": self.client_info});
        let result = self
            .request("initialize", Some(params), timeout, None)
            .await?;
        let answered = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("");
        // An unknown answered version is completed at the offered one, as
        // `connection.py::_complete_handshake_at_offered_version` does.
        let version = if HANDSHAKE_VERSIONS.contains(&answered) {
            answered.to_owned()
        } else {
            info!(
                "MCP server answered protocolVersion {answered:?}; completing handshake at {LATEST_HANDSHAKE_VERSION}"
            );
            LATEST_HANDSHAKE_VERSION.to_owned()
        };
        self.adopt_handshake(&version);
        self.notify("notifications/initialized", json!({})).await?;
        Ok(InitResult {
            capabilities: result
                .get("capabilities")
                .cloned()
                .unwrap_or_else(|| json!({})),
            protocol_version: version,
            modern: false,
        })
    }

    async fn discover(&self, timeout: Duration) -> Result<InitResult, McpError> {
        let send = |version: String| async move {
            let params = json!({"_meta": {META_PROTOCOL: version, META_CLIENT_INFO: self.client_info, META_CLIENT_CAPS: self.client_caps}});
            *self.era.lock().expect("era") = Era::None;
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let key = id_key(&json!(id));
            let msg =
                json!({"jsonrpc": "2.0", "id": id, "method": "server/discover", "params": params});
            let headers = if self.transport.is_http() {
                vec![
                    ("mcp-protocol-version".to_owned(), version.clone()),
                    ("mcp-method".to_owned(), "server/discover".to_owned()),
                ]
            } else {
                Vec::new()
            };
            let (tx, rx) = oneshot::channel();
            self.pending
                .lock()
                .expect("pending")
                .insert(key.clone(), tx);
            if let Err(e) = self.transport.send(msg, headers).await {
                self.pending.lock().expect("pending").remove(&key);
                return Err(e);
            }
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(McpError::Closed("Connection closed".into())),
                Err(_) => {
                    self.pending.lock().expect("pending").remove(&key);
                    Err(McpError::Timeout("server/discover timed out".into()))
                }
            }
        };
        let raw = match send(MODERN_VERSION.to_owned()).await {
            Err(McpError::Rpc {
                code,
                data: Some(data),
                message,
            }) if code == UNSUPPORTED_PROTOCOL_VERSION => {
                let supported = data
                    .get("supported")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if supported.iter().any(|v| v.as_str() == Some(MODERN_VERSION)) {
                    send(MODERN_VERSION.to_owned()).await?
                } else {
                    return Err(McpError::Rpc {
                        code,
                        message,
                        data: Some(data),
                    });
                }
            }
            other => other?,
        };
        let supported: Vec<&str> = raw
            .get("supportedVersions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !supported.contains(&MODERN_VERSION) {
            return Err(McpError::Other(format!(
                "No mutually supported modern protocol version (server: {supported:?}, client: [\"{MODERN_VERSION}\"])"
            )));
        }
        *self.era.lock().expect("era") = Era::Modern {
            version: MODERN_VERSION.into(),
            client_info: self.client_info.clone(),
            caps: self.client_caps.clone(),
        };
        Ok(InitResult {
            capabilities: raw
                .get("capabilities")
                .cloned()
                .unwrap_or_else(|| json!({})),
            protocol_version: MODERN_VERSION.into(),
            modern: true,
        })
    }

    /// `connection.py::_negotiate_session`: `legacy`/`handshake` → initialize; otherwise
    /// `server/discover` first, falling back to initialize unless it timed out or the
    /// configured credentials were rejected.
    pub async fn negotiate(
        &self,
        server: &str,
        mode: &str,
        timeout: Duration,
        creds_rejected: &(dyn Fn() -> bool + Sync),
    ) -> Result<InitResult, McpError> {
        if matches!(mode, "legacy" | "handshake") {
            return self.initialize(timeout).await;
        }
        if !matches!(mode, "auto" | "stateless" | "modern" | "2026-07-28") {
            warn!("MCP server '{server}': unknown protocol={mode:?} — treating as 'auto'");
        }
        match self.discover(timeout).await {
            Ok(r) => Ok(r),
            Err(e) if matches!(e, McpError::Timeout(_)) || creds_rejected() => Err(e),
            Err(e) if self.is_closed() => Err(e),
            Err(e) => {
                info!(
                    "MCP server '{server}': server/discover rejected ({e}) under protocol={mode} — falling back to legacy initialize"
                );
                self.initialize(timeout).await
            }
        }
    }

    /// Drain a paginated list (≤ 50 pages); first-page cache hints go to `meta_out`.
    pub async fn paginate(
        &self,
        server: &str,
        method: &str,
        items_key: &str,
        timeout: Duration,
        mut meta_out: Option<&mut Map<String, Value>>,
    ) -> Result<Vec<Value>, McpError> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        for page in 0..LIST_MAX_PAGES {
            let params = cursor.as_ref().map(|c| json!({"cursor": c}));
            let result = self.request(method, params, timeout, None).await?;
            if page == 0
                && let Some(meta) = meta_out.as_deref_mut()
            {
                for (key, camel) in [("ttl_ms", "ttlMs"), ("cache_scope", "cacheScope")] {
                    if let Some(v) = result.get(camel).filter(|v| !v.is_null()) {
                        meta.insert(key.into(), v.clone());
                    }
                }
            }
            items.extend(
                result
                    .get(items_key)
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                return Ok(items);
            }
        }
        warn!(
            "MCP server '{server}': {items_key} pagination exceeded {LIST_MAX_PAGES} pages; truncating at {} items",
            items.len()
        );
        Ok(items)
    }

    pub async fn close(&self) {
        self.transport.close().await;
        self.mark_closed(McpError::Closed("Connection closed".into()));
    }
}

/// RFC 2047-style `=?base64?...?=` for header values outside visible ASCII (`encode_header_value`).
fn encode_header_value(value: &str) -> String {
    if value.bytes().all(|b| (0x20..0x7f).contains(&b)) && value.trim() == value {
        return value.to_owned();
    }
    use base64::Engine;
    format!(
        "=?base64?{}?=",
        base64::engine::general_purpose::STANDARD.encode(value.as_bytes())
    )
}

fn log_server_message(server: &str, params: Option<&Value>) {
    let Some(p) = params else { return };
    let level = p
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or("info")
        .to_lowercase();
    let data = match p.get("data") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    let data = if data.chars().count() > 2000 {
        format!(
            "{}... [truncated]",
            data.chars().take(2000).collect::<String>()
        )
    } else {
        data
    };
    let origin = match p.get("logger").and_then(Value::as_str) {
        Some(l) => format!("{server}/{l}"),
        None => server.to_owned(),
    };
    match level.as_str() {
        "debug" => debug!("MCP server log [{origin}]: {data}"),
        "warning" => warn!("MCP server log [{origin}]: {data}"),
        "error" | "critical" | "alert" | "emergency" => {
            tracing::error!("MCP server log [{origin}]: {data}")
        }
        _ => info!("MCP server log [{origin}]: {data}"),
    }
}
