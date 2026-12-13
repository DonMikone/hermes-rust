//! `/v1/runs` (upstream `api_server_runs.py`, `api_server_authority_runs.py`,
//! `api_server_run_idempotency.py`): background runs admitted to the session authority, a
//! pollable status, an SSE event stream with replay, approval/clarify answers, steer, stop and
//! `resolve-unknown`, and durable `Idempotency-Key` reservations in `runs_idempotency.db`.

use super::turn::{self, TurnEvent, TurnSpec};
use super::{ApiState, sse_response};
use crate::util::ok_or_return;
use crate::util::{self, json_response, openai_error};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use hermes_gateway::authority::{LiveSession, RpcError};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// `RunIdempotencyStore.RETENTION_SECONDS`.
pub const IDEMPOTENCY_RETENTION_SECONDS: u64 = 24 * 60 * 60;
/// `TERMINAL_STATUSES`.
pub const TERMINAL_STATUSES: [&str; 4] = ["completed", "failed", "cancelled", "interrupted"];
const BACKLOG_LIMIT: usize = 1000;
const SUBSCRIBER_QUEUE_LIMIT: usize = 256;
/// `_RUN_STREAM_TTL` / `_RUN_STATUS_TTL`.
const RUN_STREAM_TTL: f64 = 3600.0;
const RUN_STATUS_TTL: f64 = 3600.0;
/// `_TOOL_COMPLETED_PREVIEW_MAX_CHARS`.
const TOOL_PREVIEW_MAX: usize = 500;

type Frame = (u64, Option<Value>);

/// `_RunStream`: sequenced, retained events fanned out to SSE subscribers.
#[derive(Default)]
pub struct RunStream {
    backlog: VecDeque<Frame>,
    subscribers: Vec<mpsc::Sender<Option<Frame>>>,
    next_seq: u64,
    pub terminal: bool,
}

impl RunStream {
    /// `put_nowait` (`None` closes the stream).
    pub fn put(&mut self, event: Option<Value>) {
        if self.terminal {
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.backlog.len() == BACKLOG_LIMIT {
            self.backlog.pop_front();
        }
        self.backlog.push_back((seq, event.clone()));
        self.terminal = event.is_none();
        // A full subscriber is detached with the overflow marker (`None` frame).
        self.subscribers
            .retain(|q| match q.try_send(Some((seq, event.clone()))) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    let q = q.clone();
                    tokio::spawn(async move {
                        let _ = q.send(None).await;
                    });
                    false
                }
                Err(_) => false,
            });
    }

    /// `attach`: a queue plus the replay after `last_seq`.
    pub fn attach(&mut self, last_seq: i64) -> (mpsc::Receiver<Option<Frame>>, Vec<Frame>) {
        let replay: Vec<Frame> = self
            .backlog
            .iter()
            .filter(|(s, _)| (*s as i64) > last_seq)
            .cloned()
            .collect();
        let (tx, rx) = mpsc::channel(SUBSCRIBER_QUEUE_LIMIT + replay.len() + 1);
        self.subscribers.push(tx);
        (rx, replay)
    }
}

/// One run's live state.
pub struct RunEntry {
    pub owner: String,
    pub status: Map<String, Value>,
    pub stream: Option<RunStream>,
    pub stream_created: f64,
    pub live: Option<Arc<LiveSession>>,
    pub admission_id: Option<String>,
    pub task: Option<tokio::task::AbortHandle>,
    pub stopping: bool,
    /// Approval is answered by the canonical authority (`approval.respond`).
    pub approvals_active: bool,
}

/// All runs of this listener plus the durable idempotency store.
pub struct RunRegistry {
    runs: Mutex<HashMap<String, RunEntry>>,
    idem: Mutex<Option<Connection>>,
}

impl Default for RunRegistry {
    fn default() -> Self {
        Self {
            runs: Mutex::new(HashMap::new()),
            idem: Mutex::new(None),
        }
    }
}

/// `_run_event`: key order is part of the wire format.
pub fn run_event(run_id: &str, name: &str, fields: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    m.insert("event".into(), json!(name));
    m.insert("run_id".into(), json!(run_id));
    m.insert("timestamp".into(), json!(hermes_core::now()));
    for (k, v) in fields {
        m.insert(k.into(), v);
    }
    Value::Object(m)
}

/// `terminal_run_status`.
pub fn terminal_run_status(result: &Value) -> (String, Vec<(&'static str, Value)>) {
    let b = |k: &str| crate::util::coerce_bool(result.get(k), false);
    let interrupted = b("interrupted");
    let finished = !interrupted
        && !b("failed")
        && !b("partial")
        && result.get("completed") != Some(&json!(false));
    let status = if interrupted {
        "cancelled"
    } else if finished {
        "completed"
    } else {
        "failed"
    };
    let mut fields = vec![
        ("completed", json!(finished)),
        ("partial", json!(b("partial"))),
        ("interrupted", json!(interrupted)),
    ];
    if !finished
        && let Some(r) = result
            .get("turn_exit_reason")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        fields.push(("turn_exit_reason", json!(hermes_core::pyjson::py_str(r))));
    }
    if let Some(p) = result
        .get("pending_steer")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        fields.push(("pending_steer", p.clone()));
    }
    (status.into(), fields)
}

/// `_tool_completed_preview`.
pub fn tool_completed_preview(result: &Value) -> String {
    if result.is_null() {
        return String::new();
    }
    let text = match result {
        Value::String(s) => s.clone(),
        other => hermes_core::pyjson::dumps(other, hermes_core::pyjson::Style::UNICODE),
    };
    let preview = util::redact(&text);
    if preview.chars().count() <= TOOL_PREVIEW_MAX {
        preview
    } else {
        format!(
            "{}...",
            preview
                .chars()
                .take(TOOL_PREVIEW_MAX - 3)
                .collect::<String>()
        )
    }
}

fn json_error(message: &str, code: Option<&str>, status: u16) -> Response {
    json_response(
        status,
        openai_error(message, "invalid_request_error", None, code),
        &[],
    )
}

fn run_not_found(run_id: &str) -> Response {
    json_error(
        &format!("Run not found: {run_id}"),
        Some("run_not_found"),
        404,
    )
}

/// `store_error_response`.
pub fn store_error(e: &RpcError) -> Response {
    let reason = e
        .data
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(&e.message)
        .to_string();
    let status = match reason.as_str() {
        "invalid_params" => 400,
        "runtime_draining" | "storage_unavailable" | "chain_moved" => 503,
        _ => 409,
    };
    let retry = [("Retry-After", "1".to_string())];
    json_response(
        status,
        openai_error(&reason, "invalid_request_error", None, Some(&reason)),
        if status == 503 { &retry } else { &[] },
    )
}

impl RunRegistry {
    fn with<T>(&self, f: impl FnOnce(&mut HashMap<String, RunEntry>) -> T) -> T {
        f(&mut self.runs.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Register a new run (queued status, fresh stream).
    pub fn register(
        &self,
        run_id: &str,
        owner: &str,
        fields: Vec<(&str, Value)>,
        with_stream: bool,
    ) {
        let now = hermes_core::now();
        self.with(|m| {
            m.insert(
                run_id.into(),
                RunEntry {
                    owner: owner.into(),
                    status: Map::new(),
                    stream: with_stream.then(RunStream::default),
                    stream_created: now,
                    live: None,
                    admission_id: None,
                    task: None,
                    stopping: false,
                    approvals_active: false,
                },
            )
        });
        self.set_status(run_id, "queued", fields);
    }

    /// `_set_run_status`.
    pub fn set_status(&self, run_id: &str, status: &str, fields: Vec<(&str, Value)>) -> Value {
        let now = hermes_core::now();
        let snapshot = self.with(|m| {
            let e = m.get_mut(run_id)?;
            let cur = &mut e.status;
            cur.insert("object".into(), json!("hermes.run"));
            cur.insert("run_id".into(), json!(run_id));
            cur.insert("status".into(), json!(status));
            cur.insert("updated_at".into(), json!(now));
            let mut created = None;
            let mut rest = Vec::new();
            for (k, v) in fields {
                if k == "created_at" {
                    created = Some(v);
                } else {
                    rest.push((k, v));
                }
            }
            if !cur.contains_key("created_at") {
                cur.insert("created_at".into(), created.unwrap_or(json!(now)));
            }
            for (k, v) in rest {
                cur.insert(k.into(), v);
            }
            if status != "waiting_for_approval" {
                cur.remove("approval");
            }
            Some(Value::Object(cur.clone()))
        });
        let snapshot = snapshot.unwrap_or(Value::Null);
        if !snapshot.is_null() {
            self.idem_update_status(run_id, &snapshot);
        }
        snapshot
    }

    /// Push one event on the run's stream (`None` closes it).
    pub fn push(&self, run_id: &str, event: Option<Value>) {
        if let Some(ev) = &event
            && let Some(name) = ev.get("event").cloned()
        {
            self.with(|m| {
                if let Some(e) = m.get_mut(run_id) {
                    e.status.insert("last_event".into(), name);
                }
            });
        }
        self.with(|m| {
            if let Some(s) = m.get_mut(run_id).and_then(|e| e.stream.as_mut()) {
                s.put(event);
            }
        });
    }

    fn status_of(&self, run_id: &str) -> Option<Value> {
        self.with(|m| m.get(run_id).map(|e| Value::Object(e.status.clone())))
    }

    fn owner_of(&self, run_id: &str) -> Option<String> {
        self.with(|m| m.get(run_id).map(|e| e.owner.clone()))
    }

    /// Attach a live session + admission to a run (approval, steer and stop route through it).
    pub fn bind(&self, run_id: &str, live: Arc<LiveSession>, admission_id: &str) {
        self.with(|m| {
            if let Some(e) = m.get_mut(run_id) {
                e.live = Some(live);
                e.admission_id = Some(admission_id.into());
                e.approvals_active = true;
            }
        });
    }

    /// Run task handle (for cancellation).
    pub fn set_task(&self, run_id: &str, h: tokio::task::AbortHandle) {
        self.with(|m| {
            if let Some(e) = m.get_mut(run_id) {
                e.task = Some(h);
            }
        });
    }

    /// The run's turn ended: release live control references.
    pub fn retire(&self, run_id: &str) {
        self.with(|m| {
            if let Some(e) = m.get_mut(run_id) {
                e.task = None;
                e.approvals_active = false;
            }
        });
    }

    fn live_of(&self, run_id: &str) -> Option<(Arc<LiveSession>, String, bool)> {
        self.with(|m| {
            m.get(run_id)
                .and_then(|e| Some((e.live.clone()?, e.admission_id.clone()?, e.approvals_active)))
        })
    }

    fn stopping(&self, run_id: &str) -> bool {
        self.with(|m| m.get(run_id).is_some_and(|e| e.stopping))
    }

    /// `_sweep_orphaned_runs_once`.
    pub fn sweep(&self, now: f64) {
        self.with(|m| {
            m.retain(|_, e| {
                let subscribed = e.stream.as_ref().is_some_and(|s| !s.subscribers.is_empty());
                if now - e.stream_created > RUN_STREAM_TTL && !subscribed {
                    e.stream = None;
                }
                let st = e.status.get("status").and_then(Value::as_str).unwrap_or("");
                let upd = e
                    .status
                    .get("updated_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                !(matches!(st, "completed" | "failed" | "cancelled")
                    && now - upd > RUN_STATUS_TTL
                    && e.stream.is_none())
            })
        });
    }

    // ── durable idempotency (`RunIdempotencyStore`) ─────────────────────────────────────

    /// Open `<home>/runs_idempotency.db` (falls back to memory).
    pub fn open_idempotency(&self, home: &std::path::Path) {
        let path = home.join("runs_idempotency.db");
        let conn = Connection::open(&path)
            .or_else(|e| {
                tracing::warn!("Run idempotency storage is unavailable; falling back to process memory, so replay will not survive a restart: {e}");
                Connection::open_in_memory()
            })
            .ok();
        if let Some(c) = &conn {
            let _ = c.pragma_update(None, "journal_mode", "WAL");
            let _ = c.execute_batch(
                "CREATE TABLE IF NOT EXISTS run_idempotency (
                    scope TEXT NOT NULL,
                    idempotency_key TEXT NOT NULL,
                    fingerprint TEXT NOT NULL,
                    run_id TEXT NOT NULL,
                    status_json TEXT NOT NULL,
                    owner_pid INTEGER NOT NULL DEFAULT 0,
                    owner_started INTEGER NOT NULL DEFAULT 0,
                    retention_until REAL NOT NULL DEFAULT 0,
                    acknowledged_at REAL,
                    created_at REAL NOT NULL,
                    updated_at REAL NOT NULL,
                    PRIMARY KEY (scope, idempotency_key)
                );
                CREATE UNIQUE INDEX IF NOT EXISTS run_idempotency_run_id ON run_idempotency(run_id);",
            );
            #[cfg(unix)]
            for suffix in ["", "-wal", "-shm"] {
                use std::os::unix::fs::PermissionsExt;
                let p = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
            }
        }
        *self.idem.lock().unwrap_or_else(|e| e.into_inner()) = conn;
    }

    fn idem<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Option<T> {
        let g = self.idem.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().and_then(|c| f(c).ok())
    }

    fn idem_purge(&self) {
        let cutoff = hermes_core::now() - IDEMPOTENCY_RETENTION_SECONDS as f64;
        self.idem(|c| {
            c.execute(
                "DELETE FROM run_idempotency WHERE updated_at < ?1 AND retention_until < ?2",
                params![cutoff, hermes_core::now()],
            )
        });
    }

    /// `lookup`: `("reused"|"conflict", record)` for an existing key.
    pub fn idem_lookup(&self, scope: &str, key: &str, fp: &str) -> Option<(&'static str, Value)> {
        self.idem_purge();
        self.idem(|c| {
            c.query_row(
                "SELECT fingerprint, run_id, status_json FROM run_idempotency WHERE scope=?1 AND idempotency_key=?2",
                params![scope, key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()
        })
        .flatten()
        .map(|(f, run_id, st)| {
            let outcome = if hermes_core::secrets_match(&f, fp) { "reused" } else { "conflict" };
            let status: Value = serde_json::from_str(&st).unwrap_or(json!({}));
            (outcome, json!({"run_id": run_id, "status": status}))
        })
    }

    /// `reserve`: `Ok(())` when created, else the existing `(outcome, record)`.
    pub fn idem_reserve(
        &self,
        scope: &str,
        key: &str,
        fp: &str,
        run_id: &str,
        status: &Value,
    ) -> Result<(), (&'static str, Value)> {
        let now = hermes_core::now();
        let inserted = self.idem(|c| {
            c.execute(
                "INSERT OR IGNORE INTO run_idempotency(scope,idempotency_key,fingerprint,run_id,status_json,owner_pid,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?7)",
                params![scope, key, fp, run_id, hermes_core::pyjson::dumps(status, hermes_core::pyjson::Style::DEFAULT.sorted()), std::process::id(), now],
            )
        });
        match inserted {
            Some(1) | None => Ok(()),
            _ => Err(self
                .idem_lookup(scope, key, fp)
                .unwrap_or(("conflict", json!({"run_id": run_id, "status": status})))),
        }
    }

    fn idem_update_status(&self, run_id: &str, status: &Value) {
        self.idem(|c| {
            c.execute(
                "UPDATE run_idempotency SET status_json=?1, updated_at=?2 WHERE run_id=?3",
                params![
                    hermes_core::pyjson::dumps(
                        status,
                        hermes_core::pyjson::Style::DEFAULT.sorted()
                    ),
                    hermes_core::now(),
                    run_id
                ],
            )
        });
    }

    fn idem_status(&self, scope: &str, run_id: &str) -> Option<Value> {
        self.idem(|c| {
            c.query_row(
                "SELECT status_json FROM run_idempotency WHERE scope=?1 AND run_id=?2",
                params![scope, run_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
        })
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
    }

    fn idem_forget(&self, scope: &str, key: &str) {
        self.idem(|c| {
            c.execute(
                "DELETE FROM run_idempotency WHERE scope=?1 AND idempotency_key=?2",
                params![scope, key],
            )
        });
    }
}

/// Start the periodic sweeper.
pub fn spawn_sweeper(st: ApiState) -> tokio::task::JoinHandle<()> {
    st.runs.open_idempotency(&st.home);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            st.runs.sweep(hermes_core::now());
        }
    })
}

/// `_request_owns_run` + `_durable_run_status`: the caller's status of `run_id`.
fn owned_status(st: &ApiState, run_id: &str) -> Option<Value> {
    let scope = st.idempotency_scope();
    match st.runs.owner_of(run_id) {
        Some(owner) if owner == scope => st.runs.status_of(run_id),
        Some(_) => None,
        None => st.runs.idem_status(&scope, run_id),
    }
}

fn accepted(run_id: &str, status: &str, key: Option<&str>, replayed: bool) -> Response {
    let mut headers = Vec::new();
    if replayed {
        headers.push(("Idempotency-Replayed", "true".to_string()));
    }
    if let Some(k) = key {
        headers.push(("X-Hermes-Session-Key", k.to_string()));
    }
    json_response(
        202,
        json!({"run_id": run_id, "status": status, "replayed": replayed}),
        &headers,
    )
}

fn replay_or_conflict(st: &ApiState, outcome: &str, record: &Value, key: Option<&str>) -> Response {
    if outcome == "conflict" {
        return json_error(
            "Idempotency-Key was already used with a different request payload",
            Some("idempotency_key_conflict"),
            409,
        );
    }
    let run_id = record["run_id"].as_str().unwrap_or("");
    let status = owned_status(st, run_id).unwrap_or_else(|| record["status"].clone());
    accepted(
        run_id,
        status["status"].as_str().unwrap_or("queued"),
        key,
        true,
    )
}

/// `(history, instructions, chained session id)`.
pub type History = (Vec<Value>, Option<Value>, Option<String>);

/// `_resolve_conversation_history` (`conversation_history` > chain > `input[:-1]`).
pub fn resolve_history(st: &ApiState, body: &Map<String, Value>) -> Result<History, Response> {
    let mut instructions = body.get("instructions").cloned();
    let mut history = Vec::new();
    if let Some(raw) = body
        .get("conversation_history")
        .filter(|v| hermes_core::config::truthy(v))
    {
        let Some(items) = raw.as_array() else {
            return Err(json_error(
                "'conversation_history' must be an array of message objects",
                None,
                400,
            ));
        };
        for (i, e) in items.iter().enumerate() {
            let (Some(role), Some(content)) = (e.get("role"), e.get("content")) else {
                return Err(json_error(
                    &format!("conversation_history[{i}] must have 'role' and 'content' fields"),
                    None,
                    400,
                ));
            };
            history.push(json!({"role": hermes_core::pyjson::py_str(role), "content": hermes_core::pyjson::py_str(content)}));
        }
    }
    let mut stored_session = None;
    if history.is_empty()
        && let Some(prev) = body
            .get("previous_response_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        && let Some(stored) = st.responses.get(prev)
    {
        history = stored["conversation_history"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        stored_session = stored["session_id"].as_str().map(str::to_string);
        if instructions.as_ref().is_none_or(Value::is_null) {
            instructions = stored.get("instructions").cloned();
        }
    }
    if history.is_empty()
        && let Some(items) = body.get("input").and_then(Value::as_array)
        && items.len() > 1
    {
        for m in &items[..items.len() - 1] {
            let (Some(role), Some(content)) = (m.get("role"), m.get("content")) else {
                continue;
            };
            if !hermes_core::config::truthy(role) {
                continue;
            }
            let content = match content {
                Value::Array(parts) => parts
                    .iter()
                    .filter(|p| p["type"] == "text")
                    .map(|p| p["text"].as_str().unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join(" "),
                Value::String(s) if s.is_empty() => continue,
                Value::Null => continue,
                other => hermes_core::pyjson::py_str(other),
            };
            history.push(json!({"role": role, "content": content}));
        }
    }
    Ok((history, instructions, stored_session))
}

/// POST /v1/runs.
pub async fn start(State(st): State<ApiState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    if let Some(r) = st.draining_response() {
        return r;
    }
    let key_header = ok_or_return!(st.session_key_header(&headers));
    let Some(Value::Object(body)) = super::parse_json(&body) else {
        return json_error("Invalid JSON", None, 400);
    };
    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string();
    if idem_key.len() > 255 || idem_key.bytes().any(|b| !(33..=126).contains(&b)) {
        return json_error(
            "Idempotency-Key must be 1-255 visible ASCII characters",
            Some("invalid_idempotency_key"),
            400,
        );
    }
    let scope = st.idempotency_scope();
    let fingerprint = if idem_key.is_empty() {
        String::new()
    } else {
        let canon =
            json!({"body": body, "gateway_session_key": key_header.clone().unwrap_or_default()});
        hermes_core::sha256_hex(compact_sorted(&canon).as_bytes())
    };
    let raw_input = body.get("input").cloned().unwrap_or(Value::Null);
    if !hermes_core::config::truthy(&raw_input) {
        return json_error("Missing 'input' field", None, 400);
    }
    let user_message = match &raw_input {
        Value::String(s) => Value::String(s.clone()),
        Value::Array(a) => a
            .last()
            .and_then(|m| m.get("content"))
            .cloned()
            .unwrap_or(json!("")),
        _ => json!(""),
    };
    let empty = match &user_message {
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Null => true,
        _ => false,
    };
    if empty {
        return json_error("No user message found in input", None, 400);
    }
    let (history, instructions, stored_session) = ok_or_return!(resolve_history(&st, &body));
    let selection =
        match super::routing::select(&st.cfg.model_routes, &st.cfg.model_name, &body, true) {
            Ok(s) => s,
            Err(e) => return json_error(&e, None, 400),
        };
    let previous_response_id = body.get("previous_response_id").cloned();
    if !idem_key.is_empty()
        && let Some((outcome, record)) = st.runs.idem_lookup(&scope, &idem_key, &fingerprint)
    {
        return replay_or_conflict(&st, outcome, &record, key_header.as_deref());
    }
    let slot = ok_or_return!(st.reserve());
    let run_id = format!("run_{}", util::hex_uuid());
    let explicit = body
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(stored_session);
    let selected = explicit.map(|sid| {
        st.authority
            .store
            .as_ref()
            .and_then(|s| s.get_compression_tip(&sid).ok())
            .filter(|t| !t.is_empty())
            .unwrap_or(sid)
    });
    let session_id = selected.clone().unwrap_or_else(|| run_id.clone());
    let model = body
        .get("model")
        .cloned()
        .unwrap_or(json!(st.cfg.model_name));
    let created = hermes_core::now();
    st.runs.register(
        &run_id,
        &scope,
        vec![
            ("created_at", json!(created)),
            ("session_id", json!(session_id)),
            ("model", model),
        ],
        true,
    );
    if !idem_key.is_empty() {
        let initial = st.runs.status_of(&run_id).unwrap_or(json!({}));
        if let Err((outcome, record)) =
            st.runs
                .idem_reserve(&scope, &idem_key, &fingerprint, &run_id, &initial)
        {
            st.runs.with(|m| m.remove(&run_id));
            return replay_or_conflict(&st, outcome, &record, key_header.as_deref());
        }
    }
    // A caller-supplied history or chain is the turn's context; a selected session reloads its own.
    let seed = if previous_response_id.is_some() || selected.is_none() {
        history
    } else {
        Vec::new()
    };
    let (text, content) = split_content(&user_message);
    let spec = TurnSpec {
        session_id: session_id.clone(),
        text,
        content,
        request_id: run_id.clone(),
        selection,
        ephemeral_system_prompt: instructions
            .as_ref()
            .and_then(Value::as_str)
            .map(str::to_string),
        seed_history: seed,
        source: turn::SOURCE.into(),
    };
    let turn = match turn::start(&st.authority, spec) {
        Ok(t) => t,
        Err(e) => {
            st.runs.with(|m| m.remove(&run_id));
            if !idem_key.is_empty() {
                st.runs.idem_forget(&scope, &idem_key);
            }
            return store_error(&e);
        }
    };
    st.runs.bind(&run_id, turn.live.clone(), &turn.admission_id);
    let st2 = st.clone();
    let rid = run_id.clone();
    let task = tokio::spawn(async move {
        let _slot = slot;
        execute_run(&st2, &rid, turn).await;
    });
    st.runs.set_task(&run_id, task.abort_handle());
    accepted(&run_id, "started", key_header.as_deref(), false)
}

/// `(text, content)` for an admission from normalized user content.
pub fn split_content(content: &Value) -> (String, Option<Value>) {
    match content {
        Value::String(s) => (s.clone(), None),
        Value::Array(_) => (util::content_text(content), Some(content.clone())),
        other => (hermes_core::pyjson::py_str(other), None),
    }
}

/// `json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=False)`.
pub fn compact_sorted(v: &Value) -> String {
    fn go(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k).unwrap_or_default());
                    out.push(':');
                    go(&m[k], out);
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    go(x, out);
                }
                out.push(']');
            }
            // Python `repr(float)` (`1e+16`, `1.0`), not serde's shortest form.
            Value::Number(n) if n.is_f64() => {
                out.push_str(&hermes_core::pyjson::py_float(n.as_f64().unwrap_or(0.0)))
            }
            other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
        }
    }
    let mut out = String::new();
    go(v, &mut out);
    out
}

/// The served runtime of a run (`_sanitize_runtime_metadata`).
pub fn served_runtime(st: &ApiState, live: &LiveSession, sel: &super::routing::Selection) -> Value {
    let row = st
        .authority
        .store
        .as_ref()
        .and_then(|s| s.get_session(&live.id).ok().flatten())
        .unwrap_or_default();
    let provider = sel
        .provider
        .as_deref()
        .or_else(|| st.authority.config.get_str("model.provider"))
        .unwrap_or("")
        .to_string();
    let model = sel
        .model
        .as_deref()
        .or_else(|| row.get("model").and_then(Value::as_str))
        .or_else(|| st.authority.config.get_str("model.default"))
        .unwrap_or("")
        .to_string();
    let mut rt = json!({"provider": provider, "model": model, "route_source": sel.route_source});
    if let Some(r) = sel.requested() {
        rt["requested"] = r;
    }
    rt
}

async fn execute_run(st: &ApiState, run_id: &str, mut t: turn::Turn) {
    st.runs.set_status(run_id, "running", vec![]);
    while let Some(ev) = t.events.recv().await {
        if let Some(e) = run_event_for(run_id, &ev) {
            if e["event"] == "approval.request" {
                st.runs.set_status(
                    run_id,
                    "waiting_for_approval",
                    vec![
                        ("last_event", json!("approval.request")),
                        ("approval", e.clone()),
                    ],
                );
            } else if matches!(
                e["event"].as_str(),
                Some("approval.settled" | "clarify.settled")
            ) {
                st.runs.set_status(run_id, "running", vec![]);
            }
            st.runs.push(run_id, Some(e));
        }
    }
    let live = t.live.clone();
    let t_selection = t.selection.clone();
    let r = t.finish().await;
    let result = r.as_result();
    let (mut status, fields) = terminal_run_status(&result);
    let cancelled_by_stop = st.runs.stopping(run_id);
    if cancelled_by_stop && status != "completed" {
        status = "cancelled".into();
    }
    let ev_fields: Vec<(&str, Value)> = if status == "cancelled" {
        fields
    } else if r.status == "error" && !r.partial {
        let mut f = vec![(
            "error",
            json!(util::redact(
                r.error.as_deref().unwrap_or("agent run failed")
            )),
        )];
        f.extend(fields);
        f
    } else {
        let mut f = vec![
            ("output", json!(r.final_response)),
            ("usage", r.usage.clone()),
            ("runtime", served_runtime(st, &live, &t_selection)),
        ];
        f.extend(fields);
        f
    };
    let name = format!("run.{status}");
    let mut sf = ev_fields.clone();
    sf.push(("last_event", json!(name)));
    sf.push(("session_id", json!(r.session_id)));
    st.runs.set_status(run_id, &status, sf);
    st.runs
        .push(run_id, Some(run_event(run_id, &name, ev_fields)));
    st.runs.push(run_id, None);
    st.runs.retire(run_id);
}

/// The public run-stream event of one turn observation.
pub fn run_event_for(run_id: &str, ev: &TurnEvent) -> Option<Value> {
    Some(match ev {
        TurnEvent::Delta(d) => run_event(run_id, "message.delta", vec![("delta", json!(d))]),
        TurnEvent::Interim {
            text,
            already_streamed,
        } => {
            if text.trim().is_empty() {
                return None;
            }
            run_event(
                run_id,
                "message.interim",
                vec![
                    ("text", json!(text)),
                    ("already_streamed", json!(already_streamed)),
                ],
            )
        }
        TurnEvent::ToolStart {
            id, name, preview, ..
        } => {
            if name.starts_with('_') {
                return None;
            }
            let mut f = vec![
                ("tool", json!(name)),
                ("preview", json!(preview.clone().unwrap_or_default())),
            ];
            if !id.is_empty() {
                f.push(("tool_call_id", json!(id)));
            }
            run_event(run_id, "tool.started", f)
        }
        TurnEvent::ToolComplete {
            id,
            name,
            result,
            duration,
            ..
        } => {
            if name.starts_with('_') {
                return None;
            }
            let is_error = result
                .as_str()
                .is_some_and(|s| s.starts_with("Error") || s.contains("\"error\""));
            let mut f = vec![
                ("tool", json!(name)),
                ("duration", json!((duration * 1000.0).round() / 1000.0)),
                ("error", json!(is_error)),
            ];
            if !id.is_empty() {
                f.push(("tool_call_id", json!(id)));
            }
            f.push(("preview", json!(tool_completed_preview(result))));
            run_event(run_id, "tool.completed", f)
        }
        TurnEvent::Prompt(p) => {
            let kind = p["kind"].as_str().unwrap_or("approval");
            let mut m = run_event(run_id, &format!("{kind}.request"), vec![]);
            if let (Some(o), Some(src)) = (m.as_object_mut(), p.as_object()) {
                for (k, v) in src {
                    let v = if (k == "command" || k == "description") && v.is_string() {
                        json!(util::redact(v.as_str().unwrap_or("")))
                    } else {
                        v.clone()
                    };
                    o.insert(k.clone(), v);
                }
            }
            m
        }
        TurnEvent::PromptSettled { kind, prompt_id } => run_event(
            run_id,
            &format!("{kind}.settled"),
            vec![("prompt_id", json!(prompt_id))],
        ),
        TurnEvent::Reasoning(_) | TurnEvent::Status { .. } => return None,
    })
}

/// GET /v1/runs/{run_id}.
pub async fn status(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    match owned_status(&st, &run_id) {
        Some(mut s) => {
            if let Some((live, aid, active)) = st.runs.live_of(&run_id) {
                let prompts = if active {
                    st.authority.pending_prompts(&live)
                } else {
                    vec![]
                };
                s["pending_controls"] = json!(prompts);
                s["admission_id"] = json!(aid);
                s["execution_generation"] = json!(st.authority.generation(&live));
            }
            json_response(200, s, &[])
        }
        None => run_not_found(&run_id),
    }
}

/// GET /v1/runs/{run_id}/events.
pub async fn events(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    if st
        .runs
        .owner_of(&run_id)
        .is_none_or(|o| o != st.idempotency_scope())
    {
        return run_not_found(&run_id);
    }
    let raw_last = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| q.get("last_seq").cloned());
    let last_seq = raw_last
        .as_deref()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map_or(-1, |n| n.max(-1));
    let attached = st.runs.with(|m| {
        m.get_mut(&run_id).and_then(|e| e.stream.as_mut()).map(|s| {
            let (rx, replay) = s.attach(last_seq);
            (rx, replay, s.terminal)
        })
    });
    let Some((mut rx, replay, terminal)) = attached else {
        return run_not_found(&run_id);
    };
    let headers_out = st.sse_headers(&headers, &[]);
    let rid = run_id.clone();
    let (tx, out) = mpsc::channel::<String>(64);
    tokio::spawn(async move {
        let send = |s: String| {
            let tx = tx.clone();
            async move { tx.send(s).await.is_ok() }
        };
        if !send(": open\n\n".into()).await {
            return;
        }
        if let Some((first, _)) = replay.first()
            && (*first as i64) > last_seq + 1
        {
            let mut t = run_event(
                &rid,
                "replay.truncated",
                vec![("oldest_retained_seq", json!(first))],
            );
            if raw_last.is_some() {
                t["requested_seq"] = json!(last_seq);
            }
            if !send(util::sse_frame(&t, None, None, true)).await {
                return;
            }
        }
        for (seq, ev) in &replay {
            match ev {
                None => {
                    let _ = send(": stream closed\n\n".into()).await;
                    return;
                }
                Some(e) => {
                    let mut p = e.clone();
                    p["seq"] = json!(seq);
                    if !send(util::sse_frame(&p, None, Some(*seq), true)).await {
                        return;
                    }
                }
            }
        }
        if terminal && rx.is_empty() {
            let _ = send(": stream closed\n\n".into()).await;
            return;
        }
        loop {
            match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
                Err(_) => {
                    if !send(": keepalive\n\n".into()).await {
                        return;
                    }
                }
                Ok(None) | Ok(Some(None)) => return,
                Ok(Some(Some((_, None)))) => {
                    let _ = send(": stream closed\n\n".into()).await;
                    return;
                }
                Ok(Some(Some((seq, Some(e))))) => {
                    let mut p = e;
                    p["seq"] = json!(seq);
                    if !send(util::sse_frame(&p, None, Some(seq), true)).await {
                        return;
                    }
                }
            }
        }
    });
    sse_response(headers_out, receiver_stream(out))
}

/// A stream over an mpsc receiver.
pub fn receiver_stream<T: Send + 'static>(
    rx: mpsc::Receiver<T>,
) -> impl futures::Stream<Item = T> + Send {
    futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) })
}

fn load_owned(st: &ApiState, headers: &HeaderMap, run_id: &str) -> Result<Value, Response> {
    if let Some(r) = st.check_auth(headers) {
        return Err(r);
    }
    owned_status(st, run_id).ok_or_else(|| run_not_found(run_id))
}

/// POST /v1/runs/{run_id}/approval.
pub async fn approval(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    body: Bytes,
) -> Response {
    respond(st, headers, run_id, body, "approval").await
}

/// POST /v1/runs/{run_id}/clarify.
pub async fn clarify(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    body: Bytes,
) -> Response {
    respond(st, headers, run_id, body, "clarify").await
}

async fn respond(
    st: ApiState,
    headers: HeaderMap,
    run_id: String,
    body: Bytes,
    kind: &str,
) -> Response {
    if let Err(r) = load_owned(&st, &headers, &run_id) {
        return r;
    }
    let body = if kind == "approval" {
        match super::parse_json(&body) {
            Some(Value::Object(m)) => m,
            _ => return json_error("Invalid JSON", None, 400),
        }
    } else {
        ok_or_return!(super::read_json_object(&body))
    };
    match respond_run(&st, &run_id, &body, kind) {
        Ok(v) => {
            let mut out = Map::new();
            out.insert("run_id".into(), json!(run_id));
            if let Value::Object(m) = v {
                out.extend(m);
            }
            json_response(200, Value::Object(out), &[])
        }
        Err(e) => store_error(&e),
    }
}

/// `respond_run`: `{request_id, execution_generation, choice|answer}` exactly.
pub fn respond_run(
    st: &ApiState,
    run_id: &str,
    body: &Map<String, Value>,
    kind: &str,
) -> Result<Value, RpcError> {
    let Some((live, _aid, active)) = st.runs.live_of(run_id) else {
        return Err(RpcError::refusal("not_found"));
    };
    let field = if kind == "approval" {
        "choice"
    } else {
        "answer"
    };
    let mut keys: Vec<&str> = body.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut want = vec!["execution_generation", field, "request_id"];
    want.sort_unstable();
    if keys != want {
        return Err(RpcError::refusal("invalid_params"));
    }
    let generation = body["execution_generation"].as_i64();
    if !active
        || !body["execution_generation"].is_i64()
        || generation != Some(st.authority.generation(&live))
    {
        return Err(RpcError::refusal("stale_generation"));
    }
    let prompt_id = body["request_id"].as_str().unwrap_or("");
    if !st
        .authority
        .pending_prompts(&live)
        .iter()
        .any(|p| p["prompt_id"] == prompt_id && p["kind"] == kind)
    {
        return Err(RpcError::refusal("approval_not_pending"));
    }
    let answer = match &body[field] {
        Value::String(s) => s.clone(),
        other => hermes_core::pyjson::py_str(other),
    };
    st.authority.respond(&live, prompt_id, kind, &answer)
}

/// POST /v1/runs/{run_id}/steer.
pub async fn steer(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    body: Bytes,
) -> Response {
    let status = ok_or_return!(load_owned(&st, &headers, &run_id));
    let refused = || {
        json_error(
            &format!("Run is not currently accepting steer input: {run_id}"),
            Some("run_not_accepting_steer"),
            409,
        )
    };
    let live = st.runs.live_of(&run_id).filter(|(_, _, a)| *a);
    if status["status"] != "running" || live.is_none() || st.runs.stopping(&run_id) {
        return refused();
    }
    let body = ok_or_return!(super::read_json_object(&body));
    let raw = ["input", "message", "text"]
        .iter()
        .find_map(|k| body.get(*k).filter(|v| hermes_core::config::truthy(v)))
        .cloned()
        .unwrap_or(json!(""));
    let text = util::normalize_chat_content(&raw).trim().to_string();
    if text.is_empty() {
        return json_error(
            "Missing non-empty steer text; expected 'input', 'message', or 'text'.",
            Some("invalid_steer_input"),
            400,
        );
    }
    let (live, _, _) = live.expect("checked");
    let generation = st.authority.generation(&live);
    match st.authority.correct(&live, generation, &text, false) {
        Ok(ack) if ack["status"] == "queued" => {
            st.runs.set_status(
                &run_id,
                "running",
                vec![("last_event", json!("run.steered"))],
            );
            st.runs.push(
                &run_id,
                Some(run_event(
                    &run_id,
                    "run.steered",
                    vec![("accepted", json!(true))],
                )),
            );
            json_response(
                200,
                json!({"object": "hermes.run.steer", "run_id": run_id, "accepted": true}),
                &[],
            )
        }
        Ok(_) => json_error(
            &format!("Run did not accept steer text: {run_id}"),
            Some("steer_not_accepted"),
            409,
        ),
        Err(_) => refused(),
    }
}

/// POST /v1/runs/{run_id}/stop.
pub async fn stop(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Response {
    let status = ok_or_return!(load_owned(&st, &headers, &run_id));
    let s = status["status"].as_str().unwrap_or("");
    if TERMINAL_STATUSES.contains(&s) {
        return json_response(200, status, &[]);
    }
    let Some((live, aid, _)) = st.runs.live_of(&run_id) else {
        return json_error(
            &format!("Run is not active in this gateway process: {run_id}"),
            Some("run_not_active"),
            409,
        );
    };
    st.runs.with(|m| {
        if let Some(e) = m.get_mut(&run_id) {
            e.stopping = true;
        }
    });
    st.runs.set_status(
        &run_id,
        "stopping",
        vec![("last_event", json!("run.stopping"))],
    );
    if s == "queued" {
        let (viewer, _rx) = turn::api_viewer();
        let _ = st.authority.attach(&viewer, &live, true);
        let p: Map<String, Value> = [
            ("session_id".to_string(), json!(live.id)),
            ("admission_id".to_string(), json!(aid)),
        ]
        .into_iter()
        .collect();
        let _ = st.authority.dispatch(&viewer, "prompt.cancel", &p).await;
    }
    turn::interrupt(&st.authority, &live, "Stop requested via API");
    json_response(
        200,
        json!({"run_id": run_id, "status": "stopping", "admission_id": aid}),
        &[],
    )
}

/// POST /v1/runs/{run_id}/resolve-unknown.
pub async fn resolve_unknown(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = load_owned(&st, &headers, &run_id) {
        return r;
    }
    let body = super::parse_json(&body);
    let Some((live, aid, _)) = st.runs.live_of(&run_id) else {
        return store_error(&RpcError::refusal("not_found"));
    };
    let Some(Value::Object(b)) = body else {
        return store_error(&RpcError::refusal("invalid_params"));
    };
    let mut keys: Vec<&str> = b.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["admission_id", "execution_generation"] {
        return store_error(&RpcError::refusal("invalid_params"));
    }
    if b["admission_id"] != json!(aid) {
        return store_error(&RpcError::refusal("not_found"));
    }
    let (viewer, _rx) = turn::api_viewer();
    let mut p = b.clone();
    p.insert("session_id".into(), json!(live.id));
    match st
        .authority
        .dispatch(&viewer, "prompt.resolve_unknown", &p)
        .await
    {
        Ok(v) => {
            let mut out = Map::new();
            out.insert("run_id".into(), json!(run_id));
            if let Value::Object(m) = v {
                out.extend(m);
            }
            json_response(200, Value::Object(out), &[])
        }
        Err(e) => store_error(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_status_mapping() {
        let (s, f) = terminal_run_status(&json!({"completed": true}));
        assert_eq!(s, "completed");
        assert_eq!(f[0], ("completed", json!(true)));
        let (s, _) = terminal_run_status(&json!({"interrupted": true}));
        assert_eq!(s, "cancelled");
        let (s, f) = terminal_run_status(
            &json!({"completed": false, "turn_exit_reason": "budget_exhausted"}),
        );
        assert_eq!(s, "failed");
        assert!(f.iter().any(|(k, _)| *k == "turn_exit_reason"));
        let (s, f) = terminal_run_status(&json!({"partial": true, "pending_steer": "x"}));
        assert_eq!(s, "failed");
        assert_eq!(f.last().unwrap(), &("pending_steer", json!("x")));
    }

    #[test]
    fn run_event_key_order() {
        let e = run_event("run_1", "message.delta", vec![("delta", json!("x"))]);
        let keys: Vec<&String> = e.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["event", "run_id", "timestamp", "delta"]);
    }

    /// Go `TestToolPreview`.
    #[test]
    fn tool_preview() {
        assert_eq!(tool_completed_preview(&Value::Null), "");
        assert_eq!(tool_completed_preview(&json!({"a": "ü"})), "{\"a\": \"ü\"}");
        let long = "x".repeat(600);
        let p = tool_completed_preview(&json!(long));
        assert_eq!(p.chars().count(), 500);
        assert!(p.ends_with("..."));
    }

    #[test]
    fn stream_replay_and_truncation() {
        let mut s = RunStream::default();
        for i in 0..(BACKLOG_LIMIT + 5) {
            s.put(Some(json!({"i": i})));
        }
        let (_rx, replay) = s.attach(-1);
        assert_eq!(replay.len(), BACKLOG_LIMIT);
        assert_eq!(replay[0].0, 5);
        let (_rx, replay) = s.attach(1000);
        assert_eq!(replay.len(), 4);
        s.put(None);
        assert!(s.terminal);
        s.put(Some(json!({})));
        assert_eq!(s.next_seq as usize, BACKLOG_LIMIT + 6);
    }

    #[test]
    fn idempotency_store_reserve_lookup_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let reg = RunRegistry::default();
        reg.open_idempotency(dir.path());
        assert!(
            reg.idem_reserve("s", "k", "fp", "run_1", &json!({"status": "queued"}))
                .is_ok()
        );
        let (o, rec) = reg
            .idem_reserve("s", "k", "fp", "run_2", &json!({}))
            .unwrap_err();
        assert_eq!((o, rec["run_id"].as_str()), ("reused", Some("run_1")));
        let (o, _) = reg.idem_lookup("s", "k", "other").unwrap();
        assert_eq!(o, "conflict");
        // Durable across a reopen.
        let reg2 = RunRegistry::default();
        reg2.open_idempotency(dir.path());
        assert_eq!(reg2.idem_lookup("s", "k", "fp").unwrap().0, "reused");
        assert!(reg2.idem_lookup("other-scope", "k", "fp").is_none());
    }

    #[test]
    fn compact_sorted_is_python_compatible() {
        assert_eq!(
            compact_sorted(&json!({"b": 1, "a": {"d": 2, "c": "ü"}})),
            "{\"a\":{\"c\":\"ü\",\"d\":2},\"b\":1}"
        );
        assert_eq!(
            compact_sorted(&json!({"x": [1e16, 0.1, 1.0, 2]})),
            "{\"x\":[1e+16,0.1,1.0,2]}"
        );
    }
}
