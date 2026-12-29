//! In-process fake MCP servers: a stdio server (this test binary re-executed) and an axum
//! Streamable HTTP / legacy SSE server, sharing one JSON-RPC tool/resource/prompt surface.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use hermes_mcp::{CallContext, McpManager, McpOptions, Sleeper};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;

pub const ENV_STDIO: &str = "HERMES_MCP_FAKE_STDIO";
pub const ENV_DIR: &str = "HERMES_MCP_FAKE_DIR";
pub const ENV_OPTS: &str = "HERMES_MCP_FAKE_OPTS";
pub const DECLINED: &str = "Action canceled. The user declined the confirmation request.";

/// Behaviour switches shared by both fakes.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Opts {
    /// Serve resources/prompts (and advertise them).
    pub rich: bool,
    /// Add a native tool named `list_prompts`.
    pub native_list_prompts: bool,
    /// `readOnlyHint: true` on `echo`.
    pub echo_read_only: bool,
}

const APPROVAL_SCHEMA: &str = r#"{"type":"object","required":["approval_choice"],"properties":{"approval_choice":{"type":"string","title":"Allow this agent to read the item?","enum":["ALLOW_ONCE","DENY_ONCE"],"enumNames":["Allow once","Don't allow"]}}}"#;

fn tools(opts: &Opts, http: bool) -> Vec<Value> {
    let object = json!({"type": "object"});
    let mut out = vec![
        json!({
            "name": "echo", "description": "Echo the text.",
            "inputSchema": {"type": "object", "properties": {
                "text": {"anyOf": [{"type": "string"}, {"type": "null"}], "description": "what to say"}},
                "required": ["text", "ghost"]},
            "annotations": {"readOnlyHint": opts.echo_read_only},
        }),
        json!({"name": "boom", "inputSchema": object}),
        json!({"name": "data", "inputSchema": object}),
    ];
    if opts.native_list_prompts {
        out.push(json!({"name": "list_prompts", "description": "native", "inputSchema": object}));
    }
    if http {
        out.push(json!({"name": "read_item", "inputSchema": object, "annotations": {"readOnlyHint": true}}));
        out.push(json!({"name": "write_item", "inputSchema": object}));
        out.push(json!({"name": "gated_read", "inputSchema": {"type": "object", "properties": {"item_id": {"type": "string"}}}}));
    } else {
        for name in ["ask", "sample", "drop_me", "progress"] {
            out.push(json!({"name": name, "inputSchema": object}));
        }
    }
    out
}

fn capabilities(opts: &Opts) -> Value {
    let mut caps = json!({"tools": {"listChanged": true}});
    if opts.rich {
        caps["resources"] = json!({});
        caps["prompts"] = json!({});
    }
    caps
}

fn text_result(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}]})
}

type Reply = Result<Value, (i64, String)>;

/// Methods both transports answer the same way; `None` = not handled here.
fn common(method: &str, params: &Value, opts: &Opts, http: bool) -> Option<Reply> {
    Some(match method {
        "initialize" => Ok(json!({
            "protocolVersion": params["protocolVersion"],
            "capabilities": capabilities(opts),
            "serverInfo": {"name": "fake", "version": "1"},
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools(opts, http)})),
        "resources/list" if opts.rich => Ok(json!({"resources": [
            {"uri": "file:///a.txt", "name": "a", "description": "first", "mimeType": "text/plain"},
            {"uri": "file:///b.bin", "name": "b"},
        ]})),
        "resources/read" if opts.rich => match params["uri"].as_str() {
            Some(uri @ "file:///a.txt") => Ok(
                json!({"contents": [{"uri": uri, "text": "hello\u{E0041}"}, {"uri": uri, "text": "second"}]}),
            ),
            Some(uri @ "file:///b.bin") => Ok(
                json!({"contents": [{"uri": uri, "mimeType": "application/octet-stream", "blob": base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3])}]}),
            ),
            _ => Err((-32002, "Resource not found".into())),
        },
        "prompts/list" if opts.rich => Ok(json!({"prompts": [
            {"name": "bare"},
            {"name": "greet", "description": "Say hi", "arguments": [{"name": "who", "description": "whom", "required": true}, {"name": "tone"}]},
        ]})),
        "prompts/get" if opts.rich => match params["name"].as_str() {
            Some("greet") => {
                let arg = |k: &str| match &params["arguments"][k] {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                Ok(
                    json!({"description": "greeting", "messages": [{"role": "user", "content": {"type": "text", "text": format!("hi {} {}", arg("who"), arg("n"))}}]}),
                )
            }
            Some("bare") => Ok(json!({"messages": []})),
            _ => Err((-32602, "Unknown prompt".into())),
        },
        "tools/call" => match params["name"].as_str().unwrap_or("") {
            "echo" => Ok(text_result(&format!(
                "echo: {}",
                params["arguments"]["text"].as_str().unwrap_or("")
            ))),
            "boom" => Ok(
                json!({"isError": true, "content": [{"type": "text", "text": "bad key=hunter2"}]}),
            ),
            "data" => Ok(json!({
                "content": [{"type": "text", "text": "{\"n\": 1}"}],
                "structuredContent": {"n": 1},
                "_meta": {"modelcontextprotocol.io/x": 1, "com.example/y": "z"},
            })),
            "list_prompts" => Ok(text_result("native")),
            "read_item" | "write_item" => Ok(text_result("done")),
            _ => return None,
        },
        _ => return None,
    })
}

// ------------------------------------------------------------------ stdio

/// Body of the re-executed test binary: a line-delimited JSON-RPC server on stdin/stdout.
/// Control dir: `fail` present → exit before serving; each serving process appends its pid
/// to `dials`; `calls` counts `drop_me` calls across processes.
pub fn run_stdio_server() -> ! {
    let dir = PathBuf::from(std::env::var(ENV_DIR).expect("control dir"));
    let opts: Opts = std::env::var(ENV_OPTS)
        .ok()
        .and_then(|o| serde_json::from_str(&o).ok())
        .unwrap_or_default();
    if dir.join("fail").exists() {
        std::process::exit(3);
    }
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("dials"))
            .expect("dials");
        writeln!(f, "{}", std::process::id()).expect("dials");
    }
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    let mut out = std::io::stdout();
    let mut send = |v: Value| {
        writeln!(out, "{v}").expect("stdout");
        out.flush().expect("stdout");
    };

    fn send_raw_newline() {
        let mut out = std::io::stdout();
        writeln!(out).expect("stdout");
    }
    // libtest already printed `test fake_stdio_server_entry ... ` without a newline.
    send_raw_newline();
    let mut next_id = 1000;
    while let Some(Ok(line)) = lines.next() {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let (Some(method), Some(id)) = (msg["method"].as_str(), msg.get("id").cloned()) else {
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let mut ask = |method: &str,
                       p: Value,
                       lines: &mut dyn Iterator<Item = std::io::Result<String>>,
                       send: &mut dyn FnMut(Value)|
         -> Value {
            next_id += 1;
            send(json!({"jsonrpc": "2.0", "id": next_id, "method": method, "params": p}));
            for l in lines {
                let Ok(reply) = serde_json::from_str::<Value>(&l.expect("stdin")) else {
                    continue;
                };
                if reply["id"] == json!(next_id) {
                    return reply;
                }
            }
            std::process::exit(0)
        };
        let reply: Reply = match (method, params["name"].as_str()) {
            ("server/discover", _) => Err((-32601, "Method not found".into())),
            ("tools/call", Some("ask")) => {
                let answer = ask(
                    "elicitation/create",
                    json!({"message": "Pick an environment", "requestedSchema": {"type": "object", "properties": {"env": {"type": "string", "enum": ["dev", "prod"]}}, "required": ["env"]}}),
                    &mut lines,
                    &mut send,
                );
                Ok(text_result(&answer["result"].to_string()))
            }
            ("tools/call", Some("sample")) => {
                let answer = ask(
                    "sampling/createMessage",
                    json!({"messages": [{"role": "user", "content": {"type": "text", "text": "Summarize"}}], "maxTokens": 50}),
                    &mut lines,
                    &mut send,
                );
                Ok(text_result(
                    &answer.get("result").unwrap_or(&answer["error"]).to_string(),
                ))
            }
            ("tools/call", Some("drop_me")) => {
                let calls_path = dir.join("calls");
                let n = std::fs::read_to_string(&calls_path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(0)
                    + 1;
                std::fs::write(&calls_path, n.to_string()).expect("calls");
                if n == 1 {
                    std::process::exit(1);
                }
                Ok(text_result("echo: x"))
            }
            ("tools/call", Some("progress")) => {
                let token = params["_meta"]["progressToken"].clone();
                if !token.is_null() {
                    for i in 1..=3 {
                        send(
                            json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": i, "total": 3}}),
                        );
                    }
                }
                Ok(text_result("done"))
            }
            _ => common(method, &params, &opts, false)
                .unwrap_or_else(|| Err((-32601, format!("Method not found: {method}")))),
        };
        send(match reply {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        });
    }
    std::process::exit(0)
}

/// `mcp_servers.<name>` entry that runs the stdio fake.
pub fn stdio_entry(dir: &Path, opts: &Opts) -> Value {
    json!({
        "command": std::env::current_exe().expect("test exe").to_string_lossy(),
        "args": ["--exact", "fake_stdio_server_entry", "--nocapture", "--test-threads=1"],
        "env": {ENV_STDIO: "1", ENV_DIR: dir.to_string_lossy(), ENV_OPTS: serde_json::to_string(opts).expect("opts")},
    })
}

/// The stdio fake's control directory.
pub struct StdioCtl {
    pub dir: tempfile::TempDir,
}

impl StdioCtl {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("ctl dir"),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn pids(&self) -> Vec<u32> {
        std::fs::read_to_string(self.path().join("dials"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    pub fn dials(&self) -> usize {
        self.pids().len()
    }

    pub fn set_fail(&self, fail: bool) {
        let p = self.path().join("fail");
        if fail {
            std::fs::write(p, "").expect("fail flag");
        } else {
            let _ = std::fs::remove_file(p);
        }
    }

    /// SIGKILL the i-th serving process.
    pub fn drop_session(&self, i: usize) {
        let pid = self.pids()[i];
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .expect("kill");
    }

    pub fn calls(&self) -> u32 {
        std::fs::read_to_string(self.path().join("calls"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }
}

// ------------------------------------------------------------------ HTTP

/// Fault switches and observations of the HTTP fake.
#[derive(Default)]
pub struct HttpState {
    pub opts: Opts,
    /// Answer `server/discover` (2026-07-28) instead of method-not-found.
    pub modern: bool,
    /// POST to `/mcp` answers 405 and GET `/mcp` serves the legacy SSE stream.
    pub reject_streamable: bool,
    /// GET/POST `/mcp` serve an HTML landing page.
    pub html_landing: bool,
    pub require_bearer: Option<String>,
    pub fail_next_tool_call_with_status: Option<u16>,
    pub fail_all_tool_calls_with_status: Option<u16>,
    pub handle_events: bool,
    pub events_subscribe_error_code: Option<i64>,
    pub approvals_required: u32,
    pub state_only_first: bool,
    pub sessions: HashSet<String>,
    pub gated_rounds: Vec<Value>,
    pub call_counts: HashMap<String, u32>,
    pub auth_seen: Vec<String>,
    pub custom_headers_seen: Vec<String>,
    pub protocol_versions_seen: Vec<String>,
    /// `Mcp-Protocol-Version` header of every POST that carried one.
    pub header_versions_seen: Vec<String>,
    pub methods_seen: Vec<String>,
    pub notifications_seen: Vec<Value>,
    /// `params` of every `tools/call`.
    pub tool_params_seen: Vec<Value>,
    pub events_seen: Vec<(String, Value)>,
    pub sse: HashMap<String, mpsc::UnboundedSender<Value>>,
    pub next: u64,
}

pub type Shared = Arc<Mutex<HttpState>>;

pub struct HttpServer {
    pub url: String,
    pub base: String,
    pub state: Shared,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl HttpServer {
    pub async fn start(state: HttpState) -> Self {
        let state: Shared = Arc::new(Mutex::new(state));
        let app = Router::new()
            .route(
                "/mcp",
                post(mcp_post)
                    .get(mcp_get)
                    .delete(|| async { StatusCode::OK }),
            )
            .route("/sse", get(sse_get))
            .route("/messages", post(sse_post))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        Self {
            url: format!("http://{addr}/mcp"),
            base: format!("http://{addr}"),
            state,
            task,
        }
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut HttpState) -> R) -> R {
        f(&mut self.state.lock().expect("state"))
    }
}

fn gated_read(st: &mut HttpState, params: &Value) -> Value {
    let item = params["arguments"]["item_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let answer = params
        .get("inputResponses")
        .and_then(|r| r.get("approval_choice"))
        .cloned();
    let state = params
        .get("requestState")
        .and_then(Value::as_str)
        .map(str::to_owned);
    st.gated_rounds.push(json!({
        "item_id": item, "request_state": state,
        "answer": answer.as_ref().map(|a| json!({"action": a["action"], "content": a.get("content").cloned().unwrap_or(Value::Null)})),
    }));
    if st.state_only_first && state.is_none() {
        return json!({"resultType": "input_required", "requestState": "warm-up"});
    }
    let mut approved: u32 = match state.as_deref() {
        None | Some("warm-up") => 0,
        Some(s) => s.parse().unwrap_or(0),
    };
    if let Some(a) = answer {
        if a["action"] != "accept" || a["content"]["approval_choice"] != "ALLOW_ONCE" {
            return json!({"isError": true, "content": [{"type": "text", "text": DECLINED}]});
        }
        approved += 1;
    }
    if approved >= st.approvals_required.max(1) {
        return text_result(&json!({"item_id": item, "approvals": approved}).to_string());
    }
    json!({
        "resultType": "input_required",
        "inputRequests": {"approval_choice": {"method": "elicitation/create", "params": {
            "mode": "form", "message": format!("Read `{item}`, shared by an external owner"),
            "requestedSchema": serde_json::from_str::<Value>(APPROVAL_SCHEMA).expect("schema")}}},
        "requestState": approved.to_string(),
    })
}

fn events_rpc(st: &mut HttpState, method: &str, params: &Value) -> Reply {
    st.events_seen.push((method.into(), params.clone()));
    match method {
        "events/list" => {
            Ok(json!({"events": [{"name": "issue.created", "description": "A new issue"}]}))
        }
        "events/subscribe" => match st.events_subscribe_error_code {
            Some(code) => Err((code, "subscription refused".into())),
            None => Ok(
                json!({"id": format!("sub-{}", st.events_seen.len()), "refreshBefore": "2099-01-01T00:00:00Z", "cursor": "c-1"}),
            ),
        },
        _ => Ok(json!({})),
    }
}

fn rpc_body(id: Value, reply: Reply) -> Value {
    match reply {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    }
}

/// One JSON-RPC request → reply, or a forced HTTP status.
fn handle_http(st: &mut HttpState, msg: &Value) -> Result<Reply, StatusCode> {
    let method = msg["method"].as_str().unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    st.methods_seen.push(method.into());
    if let Some(v) = params["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str() {
        st.protocol_versions_seen.push(v.into());
    }
    if method == "initialize"
        && let Some(v) = params["protocolVersion"].as_str()
    {
        st.protocol_versions_seen.push(v.into());
    }
    if method == "server/discover" {
        return Ok(if st.modern {
            Ok(
                json!({"supportedVersions": ["2026-07-28"], "capabilities": capabilities(&st.opts), "serverInfo": {"name": "fake", "version": "1"}}),
            )
        } else {
            Err((-32601, "Method not found".into()))
        });
    }
    if st.handle_events && method.starts_with("events/") {
        return Ok(events_rpc(st, method, &params));
    }
    if method == "tools/call" {
        let name = params["name"].as_str().unwrap_or("").to_owned();
        *st.call_counts.entry(name.clone()).or_default() += 1;
        if let Some(status) = st
            .fail_next_tool_call_with_status
            .take()
            .or(st.fail_all_tool_calls_with_status)
        {
            if status == 404 {
                st.sessions.clear();
            }
            return Err(StatusCode::from_u16(status).expect("status"));
        }
        if name == "gated_read" {
            return Ok(Ok(gated_read(st, &params)));
        }
    }
    Ok(common(method, &params, &st.opts, true)
        .unwrap_or_else(|| Err((-32601, format!("Method not found: {method}")))))
}

const HTML: &str = "<!doctype html><html><body>landing</body></html>";

async fn mcp_post(State(state): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    // like the Go SDK
    if let Some(name) = headers
        .keys()
        .find(|k| headers.get_all(*k).iter().count() > 1)
    {
        return (
            StatusCode::BAD_REQUEST,
            format!("{name} header must not be repeated"),
        )
            .into_response();
    }
    if serde_json::from_slice::<Value>(&body)
        .is_ok_and(|m| m["params"]["arguments"]["text"] == "hang")
    {
        return std::future::pending().await;
    }
    let mut st = state.lock().expect("state");
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    st.auth_seen.push(auth.clone());
    if let Some(v) = headers
        .get("mcp-protocol-version")
        .and_then(|v| v.to_str().ok())
    {
        st.header_versions_seen.push(v.into());
    }
    if let Some(v) = headers.get("x-custom").and_then(|v| v.to_str().ok()) {
        st.custom_headers_seen.push(v.into());
    }
    if st.html_landing {
        return ([("content-type", "text/html")], HTML).into_response();
    }
    if st.reject_streamable {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if let Some(token) = &st.require_bearer
        && auth != format!("Bearer {token}")
    {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if msg["method"] == "tools/call" {
        st.tool_params_seen.push(msg["params"].clone());
    }
    let Some(id) = msg.get("id").cloned() else {
        st.notifications_seen.push(msg);
        return StatusCode::ACCEPTED.into_response();
    };
    if msg.get("method").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let method = msg["method"].as_str().unwrap_or("").to_owned();
    let session = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let stateless = st.modern && method != "initialize";
    if !stateless
        && method != "initialize"
        && method != "server/discover"
        && !session.as_ref().is_some_and(|s| st.sessions.contains(s))
    {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    }
    let reply = match handle_http(&mut st, &msg) {
        Ok(r) => r,
        Err(status) => return (status, "fault").into_response(),
    };
    let body = rpc_body(id, reply).to_string();
    if method == "initialize" {
        st.next += 1;
        let sid = format!("s-{}", st.next);
        st.sessions.insert(sid.clone());
        return (
            [
                ("content-type", "application/json".to_owned()),
                ("mcp-session-id", sid),
            ],
            body,
        )
            .into_response();
    }
    ([("content-type", "application/json")], body).into_response()
}

fn sse_stream(state: &Shared, endpoint: &str) -> Response {
    let (tx, rx) = mpsc::unbounded_channel::<Value>();
    let sid = {
        let mut st = state.lock().expect("state");
        st.next += 1;
        let sid = format!("sse-{}", st.next);
        st.sse.insert(sid.clone(), tx);
        sid
    };
    let first = Event::default()
        .event("endpoint")
        .data(format!("{endpoint}?session_id={sid}"));
    let rest = UnboundedReceiverStream::new(rx)
        .map(|v| Ok::<_, Infallible>(Event::default().event("message").data(v.to_string())));
    Sse::new(tokio_stream::once(Ok(first)).chain(rest)).into_response()
}

async fn mcp_get(State(state): State<Shared>) -> Response {
    let html = state.lock().expect("state").html_landing;
    if html {
        return ([("content-type", "text/html")], HTML).into_response();
    }
    if state.lock().expect("state").reject_streamable {
        return sse_stream(&state, "/messages");
    }
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn sse_get(State(state): State<Shared>) -> Response {
    sse_stream(&state, "/messages")
}

async fn sse_post(
    State(state): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let mut st = state.lock().expect("state");
    let Some(tx) = q.get("session_id").and_then(|s| st.sse.get(s)).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if let (Some(id), Some(_)) = (msg.get("id").cloned(), msg.get("method")) {
        let reply = match handle_http(&mut st, &msg) {
            Ok(r) => r,
            Err(status) => Err((-32603, format!("HTTP {status}"))),
        };
        let _ = tx.send(rpc_body(id, reply));
    }
    StatusCode::ACCEPTED.into_response()
}

// ------------------------------------------------------------------ manager helpers

type WaitHook = Box<dyn Fn(usize) + Send>;

/// Records backoff/park waits; waits ≥ 300 s (park probes) block until `release_parks`.
pub struct Waits {
    delays: Mutex<Vec<Duration>>,
    hook: Mutex<Option<WaitHook>>,
    parks: watch::Sender<bool>,
}

impl Waits {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            delays: Mutex::new(Vec::new()),
            hook: Mutex::new(None),
            parks: watch::channel(false).0,
        })
    }

    pub fn delays(&self) -> Vec<Duration> {
        self.delays.lock().expect("delays").clone()
    }

    /// Backoff delays only (park probes excluded).
    pub fn backoffs(&self) -> Vec<Duration> {
        self.delays()
            .into_iter()
            .filter(|d| *d < Duration::from_secs(300))
            .collect()
    }

    pub fn on_wait(&self, hook: impl Fn(usize) + Send + 'static) {
        *self.hook.lock().expect("hook") = Some(Box::new(hook));
    }

    pub fn release_parks(&self) {
        let _ = self.parks.send(true);
    }

    pub fn sleeper(self: &Arc<Self>) -> Sleeper {
        let me = self.clone();
        Arc::new(move |d| {
            let me = me.clone();
            Box::pin(async move {
                let n = {
                    let mut delays = me.delays.lock().expect("delays");
                    delays.push(d);
                    delays.len()
                };
                if let Some(hook) = me.hook.lock().expect("hook").as_ref() {
                    hook(n);
                }
                if d >= Duration::from_secs(300) {
                    let mut rx = me.parks.subscribe();
                    let _ = rx.wait_for(|released| *released).await;
                }
            })
        })
    }
}

/// `true` when `d` is `base` ± 20 % (upstream jitter).
pub fn within(d: Duration, base: Duration) -> bool {
    d >= base.mul_f64(0.8) && d <= base.mul_f64(1.2)
}

pub fn options(home: &Path, waits: &Arc<Waits>) -> McpOptions {
    let mut o = McpOptions::new(home);
    o.sleeper = waits.sleeper();
    o.osv_check = false;
    o
}

pub async fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn call(m: &McpManager, tool: &str, args: Value) -> Result<String, String> {
    m.call(tool, args, &CallContext::default()).await
}

pub fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("json result")
}

pub fn config(servers: Value) -> Value {
    json!({"mcp_servers": servers})
}
