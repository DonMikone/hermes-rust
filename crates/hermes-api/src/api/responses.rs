//! `/v1/responses` (upstream `api_server_openai_routes.py` Responses half and
//! `api_server_response_store.py`): stored responses in `<home>/response_store.db` (LRU of 100),
//! `previous_response_id` chains, named conversations, streaming, `Idempotency-Key` replay.

use super::runs::{compact_sorted, split_content};
use super::turn::{self, TurnEvent, TurnResult, TurnSpec};
use super::{ApiState, sse_response};
use crate::util::ok_or_return;
use crate::util::{self, err, json_response, openai_error};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::sync::mpsc;

/// `MAX_STORED_RESPONSES`.
pub const MAX_STORED_RESPONSES: i64 = 100;
/// `RESPONSES_AUTO_TRUNCATION_HISTORY_LIMIT`.
pub const AUTO_TRUNCATION_LIMIT: usize = 100;

/// SQLite-backed LRU store (same tables as upstream `ResponseStore`).
pub struct ResponseStore {
    conn: Mutex<Connection>,
}

impl ResponseStore {
    /// Open `<home>/response_store.db` (in-memory fallback).
    pub fn open(home: &std::path::Path) -> Self {
        let conn = Connection::open(home.join("response_store.db"))
            .or_else(|_| Connection::open_in_memory())
            .expect("sqlite in-memory");
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS responses (response_id TEXT PRIMARY KEY, data TEXT NOT NULL, accessed_at REAL NOT NULL);
             CREATE TABLE IF NOT EXISTS conversations (name TEXT PRIMARY KEY, response_id TEXT NOT NULL);",
        );
        Self {
            conn: Mutex::new(conn),
        }
    }

    fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `get` (touches the LRU clock; corrupt rows are evicted).
    pub fn get(&self, id: &str) -> Option<Value> {
        let c = self.c();
        let raw: String = c
            .query_row(
                "SELECT data FROM responses WHERE response_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()?;
        let _ = c.execute(
            "UPDATE responses SET accessed_at = ?1 WHERE response_id = ?2",
            params![hermes_core::now(), id],
        );
        match serde_json::from_str(&raw) {
            Ok(v) => Some(v),
            Err(_) => {
                let _ = c.execute("DELETE FROM responses WHERE response_id = ?1", [id]);
                None
            }
        }
    }

    /// `put` (`idem:` records are insert-once), then evict beyond the cap.
    pub fn put(&self, id: &str, data: &Value) {
        let c = self.c();
        let verb = if id.starts_with("idem:") {
            "INSERT OR IGNORE"
        } else {
            "INSERT OR REPLACE"
        };
        let _ = c.execute(
            &format!("{verb} INTO responses (response_id, data, accessed_at) VALUES (?1, ?2, ?3)"),
            params![
                id,
                hermes_core::pyjson::dumps(data, hermes_core::pyjson::Style::DEFAULT),
                hermes_core::now()
            ],
        );
        let _ = c.execute(
            "DELETE FROM responses WHERE response_id IN (SELECT response_id FROM responses WHERE response_id NOT LIKE 'idem:%' ORDER BY accessed_at DESC LIMIT -1 OFFSET ?1)",
            [MAX_STORED_RESPONSES],
        );
        let _ = c.execute(
            "DELETE FROM conversations WHERE response_id NOT IN (SELECT response_id FROM responses)",
            [],
        );
    }

    /// `delete`.
    pub fn delete(&self, id: &str) -> bool {
        let c = self.c();
        let _ = c.execute("DELETE FROM conversations WHERE response_id = ?1", [id]);
        c.execute("DELETE FROM responses WHERE response_id = ?1", [id])
            .unwrap_or(0)
            > 0
    }

    /// `get_conversation`.
    pub fn get_conversation(&self, name: &str) -> Option<String> {
        self.c()
            .query_row(
                "SELECT response_id FROM conversations WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// `set_conversation`.
    pub fn set_conversation(&self, name: &str, id: &str) {
        let _ = self.c().execute(
            "INSERT OR REPLACE INTO conversations (name, response_id) VALUES (?1, ?2)",
            params![name, id],
        );
    }

    /// Stored (non-replay) responses.
    pub fn len(&self) -> i64 {
        self.c()
            .query_row(
                "SELECT COUNT(*) FROM responses WHERE response_id NOT LIKE 'idem:%'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    /// No stored responses.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `_message_item`.
pub fn message_item(text: &str) -> Value {
    json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]})
}

/// `_response_status`.
pub fn response_status(result: &Value) -> &'static str {
    let b = |k: &str| util::coerce_bool(result.get(k), false);
    if b("interrupted") {
        "cancelled"
    } else if b("failed")
        || result
            .get("error")
            .is_some_and(|e| !e.is_null() && e.as_str() != Some(""))
    {
        "failed"
    } else if result.get("completed") == Some(&json!(false)) {
        "incomplete"
    } else {
        "completed"
    }
}

/// `next_item_id` (`api_server_response_identity.py`).
pub fn next_item_id(
    response_id: &str,
    counters: &mut HashMap<(String, Option<String>, bool), u64>,
    kind: &str,
    call_id: Option<&str>,
    commentary: bool,
) -> String {
    let key = (kind.to_string(), call_id.map(str::to_string), commentary);
    let occ = counters.entry(key).or_insert(0);
    let n = *occ;
    *occ += 1;
    let raw = serde_json::to_string(&json!([response_id, kind, call_id, commentary, n]))
        .unwrap_or_default();
    let prefix = match kind {
        "function_call" => "fc",
        "function_call_output" => "fco",
        "reasoning" => "rs",
        _ => "msg",
    };
    format!(
        "{prefix}_{}",
        &hermes_core::sha256_hex(raw.as_bytes())[..24]
    )
}

/// `durable_response_id`.
pub fn durable_response_id(request_key: &str) -> String {
    format!(
        "resp_{}",
        &hermes_core::sha256_hex(request_key.as_bytes())[..28]
    )
}

/// `_extract_output_items` over this turn's stored rows.
pub fn extract_output_items(r: &TurnResult) -> Vec<Value> {
    let mut items = Vec::new();
    let rid = || util::hex_uuid()[..24].to_string();
    for m in &r.messages {
        let role = m["role"].as_str().unwrap_or("");
        if role == "assistant"
            && let Some(reasoning) = m["reasoning"].as_str().filter(|s| !s.trim().is_empty())
        {
            items.push(
                json!({"id": format!("rs_{}", rid()), "type": "reasoning", "status": "completed",
                "summary": [{"type": "summary_text", "text": reasoning}]}),
            );
        }
        if role == "assistant" && m["tool_calls"].as_array().is_some_and(|a| !a.is_empty()) {
            for tc in m["tool_calls"].as_array().into_iter().flatten() {
                items.push(json!({"id": format!("fc_{}", rid()), "type": "function_call", "status": "completed",
                    "name": tc["function"]["name"].as_str().unwrap_or(""),
                    "arguments": tc["function"]["arguments"].clone(),
                    "call_id": tc["id"].as_str().unwrap_or("")}));
            }
        } else if role == "tool" {
            items.push(json!({"id": format!("fco_{}", rid()), "type": "function_call_output", "status": "completed",
                "call_id": m["tool_call_id"].as_str().unwrap_or(""), "output": m["content"].clone()}));
        }
    }
    let final_text = if r.final_response.is_empty() {
        util::redact(r.error.as_deref().unwrap_or("(No response generated)"))
    } else {
        r.final_response.clone()
    };
    items.push(message_item(&final_text));
    items
}

/// Stored transcript after the turn (`_build_response_conversation_history`).
fn turn_history(history: &[Value], user: &Value, r: &TurnResult, final_text: &str) -> Vec<Value> {
    let mut out: Vec<Value> = history.to_vec();
    out.push(json!({"role": "user", "content": user}));
    if r.messages.is_empty() {
        out.push(json!({"role": "assistant", "content": final_text}));
    } else {
        out.extend(r.messages.iter().map(|m| {
            Value::Object(util::pick(
                m,
                &["role", "content", "tool_calls", "tool_call_id", "reasoning"],
            ))
        }));
    }
    out
}

fn is_reasoning_item(v: &Value) -> bool {
    v.get("type").and_then(Value::as_str) == Some("reasoning")
}

/// `_parse_responses_input`.
fn parse_input(raw: &Value) -> Result<Vec<Value>, Response> {
    match raw {
        Value::String(s) => Ok(vec![json!({"role": "user", "content": s})]),
        Value::Array(items) => {
            let mut out = Vec::new();
            for (i, item) in items.iter().enumerate() {
                match item {
                    Value::String(s) => out.push(json!({"role": "user", "content": s})),
                    v if is_reasoning_item(v) => {}
                    Value::Object(o) => {
                        let content = util::normalize_multimodal_content(
                            o.get("content").unwrap_or(&json!("")),
                        )
                        .map_err(|e| util::multimodal_error(e, &format!("input[{i}].content")))?;
                        out.push(json!({"role": o.get("role").cloned().unwrap_or(json!("user")), "content": content}));
                    }
                    _ => {}
                }
            }
            Ok(out)
        }
        _ => Err(err("'input' must be a string or array", 400)),
    }
}

/// `_parse_conversation_history`.
fn parse_history(raw: &Value) -> Result<Vec<Value>, Response> {
    let Some(items) = raw.as_array() else {
        return Err(err(
            "'conversation_history' must be an array of message objects",
            400,
        ));
    };
    let mut out = Vec::new();
    for (i, e) in items.iter().enumerate() {
        if is_reasoning_item(e) {
            continue;
        }
        let (Some(role), Some(content)) = (e.get("role"), e.get("content")) else {
            return Err(err(
                &format!("conversation_history[{i}] must have 'role' and 'content' fields"),
                400,
            ));
        };
        let content = util::normalize_multimodal_content(content).map_err(|er| {
            util::multimodal_error(er, &format!("conversation_history[{i}].content"))
        })?;
        out.push(json!({"role": hermes_core::pyjson::py_str(role), "content": content}));
    }
    Ok(out)
}

const FINGERPRINT_KEYS: [&str; 9] = [
    "input",
    "instructions",
    "previous_response_id",
    "conversation",
    "conversation_history",
    "model",
    "provider",
    "model_options",
    "tools",
];

/// POST /v1/responses.
pub async fn create(State(st): State<ApiState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    if let Some(r) = st.draining_response() {
        return r;
    }
    let slot = ok_or_return!(st.reserve());
    let key_header = ok_or_return!(st.session_key_header(&headers));
    let Some(Value::Object(body)) = super::parse_json(&body) else {
        return util::invalid_request("Invalid JSON in request body");
    };
    let Some(raw_input) = body.get("input").filter(|v| !v.is_null()).cloned() else {
        return err("Missing 'input' field", 400);
    };
    let conversation = body
        .get("conversation")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let store = util::coerce_bool(body.get("store"), true);
    let previous_explicit = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if conversation.is_some() && previous_explicit.is_some() {
        return err(
            "Cannot use both 'conversation' and 'previous_response_id'",
            400,
        );
    }
    let stream = util::coerce_bool(body.get("stream"), false);
    // Durable Idempotency-Key replay (shared by streaming and non-streaming).
    let idem = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let durable_key = idem.as_ref().map(|k| {
        let mut subset = Map::new();
        let mut keys: Vec<&str> = FINGERPRINT_KEYS.to_vec();
        if body.get("truncation").is_some_and(|v| !v.is_null()) {
            keys.push("truncation");
        }
        for k in keys {
            subset.insert(k.into(), body.get(k).cloned().unwrap_or(Value::Null));
        }
        (
            format!("idem:{}:{k}", st.idempotency_scope()),
            hermes_core::sha256_hex(compact_sorted(&Value::Object(subset)).as_bytes()),
        )
    });
    if let Some((k, fp)) = &durable_key
        && let Some(replay) = st.responses.get(k)
    {
        if replay["fingerprint"].as_str() != Some(fp) {
            return json_response(
                409,
                openai_error(
                    "admission_conflict",
                    "invalid_request_error",
                    None,
                    Some("admission_conflict"),
                ),
                &[],
            );
        }
        if replay.get("response").is_none_or(Value::is_null) {
            return json_response(
                409,
                openai_error(
                    "unknown_execution",
                    "invalid_request_error",
                    None,
                    Some("unknown_execution"),
                ),
                &[],
            );
        }
        let hdrs: Vec<(&str, String)> = replay["headers"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.as_str(), v.as_str().unwrap_or("").to_string()))
                    .collect()
            })
            .unwrap_or_default();
        if stream {
            let env = &replay["response"];
            let mut created = json!({"id": env["id"], "object": env["object"], "created_at": env["created_at"], "model": env["model"]});
            created["status"] = json!("in_progress");
            created["output"] = json!([]);
            let status = env["status"].as_str().unwrap_or("completed");
            let frames = vec![
                util::sse_frame(
                    &json!({"type": "response.created", "response": created, "sequence_number": 0}),
                    Some("response.created"),
                    None,
                    true,
                ),
                util::sse_frame(
                    &json!({"type": format!("response.{status}"), "response": env, "sequence_number": 1}),
                    Some(&format!("response.{status}")),
                    None,
                    true,
                ),
            ];
            let sid: Vec<(&str, String)> = hdrs
                .iter()
                .filter(|(k, _)| k.starts_with("X-Hermes-"))
                .cloned()
                .collect();
            return sse_response(
                st.sse_headers(&headers, &sid),
                futures::stream::iter(frames),
            );
        }
        return json_response(200, replay["response"].clone(), &hdrs);
    }
    // prepare_context.
    let mut previous = previous_explicit.clone();
    if let Some(c) = &conversation {
        previous = st.responses.get_conversation(c);
    }
    let messages = ok_or_return!(parse_input(&raw_input));
    let mut history = Vec::new();
    if body
        .get("conversation_history")
        .is_some_and(hermes_core::config::truthy)
    {
        history = ok_or_return!(parse_history(&body["conversation_history"]));
    }
    let mut instructions = body.get("instructions").cloned().unwrap_or(Value::Null);
    let mut stored_session = None;
    if history.is_empty()
        && let Some(prev) = &previous
    {
        let Some(stored) = st.responses.get(prev) else {
            return err(&format!("Previous response not found: {prev}"), 404);
        };
        history = stored["conversation_history"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        stored_session = stored["session_id"].as_str().map(|s| {
            st.authority
                .store
                .as_ref()
                .and_then(|db| db.get_compression_tip(s).ok())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| s.to_string())
        });
        if instructions.is_null() {
            instructions = stored.get("instructions").cloned().unwrap_or(Value::Null);
        }
    }
    if messages.len() > 1 {
        history.extend(messages[..messages.len() - 1].iter().cloned());
    }
    let user_message = messages
        .last()
        .map(|m| m["content"].clone())
        .unwrap_or(json!(""));
    if !util::content_has_visible_payload(&user_message) {
        return err("No user message found in input", 400);
    }
    if body.get("truncation").and_then(Value::as_str) == Some("auto")
        && history.len() > AUTO_TRUNCATION_LIMIT
    {
        history = history.split_off(history.len() - AUTO_TRUNCATION_LIMIT);
    }
    let session_id =
        stored_session
            .clone()
            .unwrap_or_else(|| match (&durable_key, &key_header, &idem) {
                (Some(_), None, Some(k)) => format!(
                    "response-{}",
                    hermes_core::sha256_hex(format!("{}\0{k}", st.idempotency_scope()).as_bytes())
                ),
                _ => uuid::Uuid::new_v4().to_string(),
            });
    let (response_id, created_at) = match &durable_key {
        Some((k, _)) => (durable_response_id(k), util::now_secs()),
        None => (
            format!("resp_{}", &util::hex_uuid()[..28]),
            util::now_secs(),
        ),
    };
    let model = body
        .get("model")
        .cloned()
        .unwrap_or(json!(st.cfg.model_name));
    let (text, content) = split_content(&user_message);
    let selection =
        match super::routing::select(&st.cfg.model_routes, &st.cfg.model_name, &body, true) {
            Ok(s) => s,
            Err(e) => return err(&e, 400),
        };
    let request_id = match &idem {
        Some(k) => format!("responses:{}:{k}", st.idempotency_scope()),
        None => util::hex_uuid(),
    };
    let spec = TurnSpec {
        session_id: session_id.clone(),
        text,
        content,
        request_id,
        selection,
        ephemeral_system_prompt: instructions.as_str().map(str::to_string),
        seed_history: history.clone(),
        source: turn::SOURCE.into(),
    };
    let t = match turn::start(&st.authority, spec) {
        Ok(t) => t,
        Err(e) => return super::runs::store_error(&e),
    };
    let ctx = Ctx {
        st: st.clone(),
        response_id,
        created_at,
        model,
        history,
        user_message,
        instructions,
        conversation,
        store,
        durable_key,
        key_header,
    };
    if stream {
        let headers_out = {
            let mut extra = vec![("X-Hermes-Session-Id", session_id.clone())];
            if let Some(k) = &ctx.key_header {
                extra.push(("X-Hermes-Session-Key", k.clone()));
            }
            st.sse_headers(&headers, &extra)
        };
        let (tx, rx) = mpsc::channel::<String>(256);
        tokio::spawn(async move {
            let _slot = slot;
            stream_response(ctx, t, tx).await;
        });
        return sse_response(headers_out, super::runs::receiver_stream(rx));
    }
    let r = t.finish_quiet().await;
    drop(slot);
    let result = r.as_result();
    let final_text = if r.final_response.is_empty() {
        util::redact(r.error.as_deref().unwrap_or("(No response generated)"))
    } else {
        r.final_response.clone()
    };
    let mut output = extract_output_items(&r);
    if ctx.durable_key.is_some() {
        let mut counters = HashMap::new();
        for item in &mut output {
            let ty = item["type"].as_str().unwrap_or("message").to_string();
            let call = item["call_id"].as_str().map(str::to_string);
            item["id"] = json!(next_item_id(
                &ctx.response_id,
                &mut counters,
                &ty,
                call.as_deref(),
                false
            ));
        }
    }
    let status = response_status(&result);
    let mut data = json!({"id": ctx.response_id, "object": "response", "status": status,
        "created_at": ctx.created_at, "model": ctx.model, "output": output,
        "usage": util::responses_usage(&r.usage)});
    if status == "failed" {
        data["error"] = json!({"code": "agent_error", "message": util::redact(r.error.as_deref().unwrap_or("The admitted turn failed."))});
    }
    let mut hdrs = vec![("X-Hermes-Session-Id", r.session_id.clone())];
    if let Some(k) = &ctx.key_header {
        hdrs.push(("X-Hermes-Session-Key", k.clone()));
    }
    if ctx.store {
        let full = turn_history(&ctx.history, &ctx.user_message, &r, &final_text);
        st.responses.put(
            &ctx.response_id,
            &json!({"response": data, "conversation_history": full, "instructions": ctx.instructions, "session_id": r.session_id}),
        );
        if let Some(c) = &ctx.conversation {
            st.responses.set_conversation(c, &ctx.response_id);
        }
    }
    if let Some((k, fp)) = &ctx.durable_key {
        let h: Map<String, Value> = hdrs
            .iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect();
        st.responses.put(
            k,
            &json!({"fingerprint": fp, "response": data, "headers": h}),
        );
    }
    json_response(200, data, &hdrs)
}

struct Ctx {
    st: ApiState,
    response_id: String,
    created_at: i64,
    model: Value,
    history: Vec<Value>,
    user_message: Value,
    instructions: Value,
    conversation: Option<String>,
    store: bool,
    durable_key: Option<(String, String)>,
    key_header: Option<String>,
}

/// `_ResponsesStream`.
struct Writer {
    tx: mpsc::Sender<String>,
    seq: u64,
    alive: bool,
    counters: HashMap<(String, Option<String>, bool), u64>,
    response_id: String,
    output_index: u64,
    emitted: Vec<Value>,
    pending: Vec<Value>,
    message: Option<(String, u64)>,
    text: String,
    reasoning: Option<(Value, u64, String)>,
    call_counter: u64,
    recorded: Vec<(String, Value)>,
}

impl Writer {
    async fn write(&mut self, ty: &str, mut data: Value) {
        if data.get("sequence_number").is_none() {
            data["sequence_number"] = json!(self.seq);
        }
        self.seq += 1;
        self.recorded.push((ty.to_string(), data.clone()));
        if self.alive
            && self
                .tx
                .send(util::sse_frame(&data, Some(ty), None, true))
                .await
                .is_err()
        {
            self.alive = false;
        }
    }

    fn id(&mut self, kind: &str, call_id: Option<&str>, commentary: bool) -> String {
        next_item_id(
            &self.response_id,
            &mut self.counters,
            kind,
            call_id,
            commentary,
        )
    }

    fn index(&mut self) -> u64 {
        let i = self.output_index;
        self.output_index += 1;
        i
    }

    async fn close_reasoning(&mut self) {
        let Some((item, idx, text)) = self.reasoning.take() else {
            return;
        };
        let mut item = item;
        item["status"] = json!("completed");
        item["summary"] = json!([{"type": "summary_text", "text": text}]);
        let id = item["id"].clone();
        self.write(
            "response.reasoning_summary_text.done",
            json!({"type": "response.reasoning_summary_text.done",
            "item_id": id, "output_index": idx, "summary_index": 0, "text": text}),
        )
        .await;
        self.write("response.reasoning_summary_part.done", json!({"type": "response.reasoning_summary_part.done",
            "item_id": id, "output_index": idx, "summary_index": 0, "part": {"type": "summary_text", "text": text}})).await;
        self.emitted.push(item.clone());
        self.write(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": idx, "item": item}),
        )
        .await;
    }

    async fn text_delta(&mut self, d: &str) {
        self.close_reasoning().await;
        if self.message.is_none() {
            let id = self.id("message", None, false);
            let idx = self.index();
            self.message = Some((id.clone(), idx));
            self.write("response.output_item.added", json!({"type": "response.output_item.added", "output_index": idx,
                "item": {"id": id, "type": "message", "status": "in_progress", "role": "assistant", "content": []}})).await;
        }
        let (id, idx) = self.message.clone().expect("opened");
        self.text.push_str(d);
        self.write(
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "item_id": id,
            "output_index": idx, "content_index": 0, "delta": d, "logprobs": []}),
        )
        .await;
    }

    async fn reasoning_delta(&mut self, d: &str) {
        if self.reasoning.is_none() {
            let id = self.id("reasoning", None, false);
            let idx = self.index();
            let item =
                json!({"id": id, "type": "reasoning", "status": "in_progress", "summary": []});
            self.write(
                "response.output_item.added",
                json!({"type": "response.output_item.added", "output_index": idx, "item": item}),
            )
            .await;
            self.write("response.reasoning_summary_part.added", json!({"type": "response.reasoning_summary_part.added",
                "item_id": id, "output_index": idx, "summary_index": 0, "part": {"type": "summary_text", "text": ""}})).await;
            self.reasoning = Some((item, idx, String::new()));
        }
        let (item, idx, text) = self.reasoning.as_mut().expect("opened");
        text.push_str(d);
        let (id, idx) = (item["id"].clone(), *idx);
        self.write(
            "response.reasoning_summary_text.delta",
            json!({"type": "response.reasoning_summary_text.delta",
            "item_id": id, "output_index": idx, "summary_index": 0, "delta": d}),
        )
        .await;
    }

    async fn commentary(&mut self, text: &str) {
        self.close_reasoning().await;
        let id = self.id("message", None, true);
        let mut item = json!({"id": id, "status": "completed", "phase": "commentary"});
        if let (Some(o), Value::Object(m)) = (item.as_object_mut(), message_item(text)) {
            o.extend(m);
        }
        let idx = self.index();
        let mut e = json!({"phase": "commentary"});
        if let (Some(o), Value::Object(m)) = (e.as_object_mut(), message_item(text)) {
            o.extend(m);
        }
        self.emitted.push(e);
        for ev in ["response.output_item.added", "response.output_item.done"] {
            self.write(ev, json!({"type": ev, "output_index": idx, "item": item}))
                .await;
        }
    }

    async fn tool_started(&mut self, call: &str, name: &str, args: &Value) {
        self.close_reasoning().await;
        self.call_counter += 1;
        let call_id = if call.is_empty() {
            format!("call_{}_{}", &self.response_id[5..], self.call_counter)
        } else {
            call.to_string()
        };
        let arguments = match args {
            Value::Object(_) => {
                hermes_core::pyjson::dumps(args, hermes_core::pyjson::Style::DEFAULT)
            }
            Value::Null => "{}".into(),
            other => hermes_core::pyjson::py_str(other),
        };
        let id = self.id("function_call", Some(&call_id), false);
        let idx = self.index();
        self.pending.push(json!({"call_id": call_id, "name": name, "arguments": arguments, "item_id": id, "output_index": idx}));
        self.emitted.push(json!({"type": "function_call", "name": name, "arguments": arguments, "call_id": call_id}));
        self.write("response.output_item.added", json!({"type": "response.output_item.added", "output_index": idx,
            "item": {"id": id, "type": "function_call", "status": "in_progress", "name": name, "call_id": call_id, "arguments": arguments}})).await;
    }

    async fn tool_completed(&mut self, call: &str, result: &Value) {
        let Some(pos) = self
            .pending
            .iter()
            .position(|p| p["call_id"] == call)
            .filter(|_| !call.is_empty())
        else {
            return;
        };
        let p = self.pending.remove(pos);
        self.write("response.output_item.done", json!({"type": "response.output_item.done", "output_index": p["output_index"],
            "item": {"id": p["item_id"], "type": "function_call", "status": "completed", "name": p["name"],
                "call_id": p["call_id"], "arguments": p["arguments"]}})).await;
        let text = match result {
            Value::String(s) => s.clone(),
            other => hermes_core::pyjson::dumps(other, hermes_core::pyjson::Style::DEFAULT),
        };
        let parts = json!([{"type": "input_text", "text": text}]);
        let id = self.id("function_call_output", Some(call), false);
        let idx = self.index();
        let item = json!({"id": id, "type": "function_call_output", "call_id": p["call_id"], "output": parts, "status": "completed"});
        self.emitted.push(
            json!({"type": "function_call_output", "call_id": p["call_id"], "output": parts}),
        );
        for ev in ["response.output_item.added", "response.output_item.done"] {
            self.write(ev, json!({"type": ev, "output_index": idx, "item": item}))
                .await;
        }
    }
}

/// `_trim_tool_items`.
fn trim_tool_items(items: &mut [Value]) {
    for item in items {
        if item["type"] == "function_call" {
            if let Some(raw) = item["arguments"].as_str()
                && let Ok(Value::Object(mut args)) = serde_json::from_str::<Value>(raw)
            {
                for k in ["content", "query", "pattern", "old_string", "new_string"] {
                    if let Some(s) = args.get(k).and_then(Value::as_str)
                        && s.chars().count() > 500
                    {
                        let n = s.chars().count();
                        args.insert(
                            k.into(),
                            json!(format!("[{n} chars — truncated for response.completed]")),
                        );
                    }
                }
                item["arguments"] = json!(hermes_core::pyjson::dumps(
                    &Value::Object(args),
                    hermes_core::pyjson::Style::DEFAULT
                ));
            }
        } else if item["type"] == "function_call_output"
            && let Some(first) = item["output"].get(0).cloned()
            && first["type"] == "input_text"
            && let Some(text) = first["text"].as_str()
            && text.chars().count() > 1000
        {
            let n = text.chars().count();
            let head: String = text.chars().take(500).collect();
            item["output"] = json!([{"type": "input_text", "text": format!("{head}...[{} more chars]", n - 500)}]);
        }
    }
}

async fn stream_response(ctx: Ctx, mut t: turn::Turn, tx: mpsc::Sender<String>) {
    let mut w = Writer {
        tx,
        seq: 0,
        alive: true,
        counters: HashMap::new(),
        response_id: ctx.response_id.clone(),
        output_index: 0,
        emitted: Vec::new(),
        pending: Vec::new(),
        message: None,
        text: String::new(),
        reasoning: None,
        call_counter: 0,
        recorded: Vec::new(),
    };
    let envelope = |status: &str| json!({"id": ctx.response_id, "object": "response", "status": status, "created_at": ctx.created_at, "model": ctx.model});
    let mut history_with_user = ctx.history.clone();
    history_with_user.push(json!({"role": "user", "content": ctx.user_message}));
    let mut created = envelope("in_progress");
    created["output"] = json!([]);
    if ctx.store {
        ctx.st.responses.put(
            &ctx.response_id,
            &json!({"response": created, "conversation_history": history_with_user,
            "instructions": ctx.instructions, "session_id": t.session_id}),
        );
    }
    w.write(
        "response.created",
        json!({"type": "response.created", "response": created}),
    )
    .await;
    while let Some(ev) = t.events.recv().await {
        match ev {
            // ponytail: no 50 ms delta batching; one output_text.delta per agent delta.
            TurnEvent::Delta(d) => w.text_delta(&d).await,
            TurnEvent::Reasoning(d) => w.reasoning_delta(&d).await,
            TurnEvent::Interim {
                text,
                already_streamed,
            } if !already_streamed && !text.trim().is_empty() => w.commentary(&text).await,
            TurnEvent::ToolStart { id, name, args, .. } => w.tool_started(&id, &name, &args).await,
            TurnEvent::ToolComplete { id, result, .. } => w.tool_completed(&id, &result).await,
            TurnEvent::Status { kind, text } => {
                let text = util::redact(&text).trim().to_string();
                if !text.is_empty() && w.alive {
                    let _ =
                        w.tx.send(util::sse_frame(
                            &json!({"kind": kind, "text": text}),
                            Some("hermes.status"),
                            None,
                            true,
                        ))
                        .await;
                }
            }
            _ => {}
        }
        if !w.alive {
            // Client gone: interrupt the turn and persist an incomplete snapshot.
            turn::interrupt(&ctx.st.authority, &t.live, "SSE client disconnected");
        }
    }
    let r = t.finish().await;
    let result = r.as_result();
    if r.final_response.is_empty() || !w.text.is_empty() {
        // deltas carried the text
    } else {
        w.text_delta(&r.final_response.clone()).await;
    }
    let agent_error = (r.final_response.is_empty() && w.text.is_empty())
        .then(|| r.error.clone())
        .flatten()
        .map(|e| util::redact(&e));
    w.close_reasoning().await;
    let final_text = if w.text.is_empty() {
        r.final_response.clone()
    } else {
        w.text.clone()
    };
    if let Some((id, idx)) = w.message.clone() {
        w.write(
            "response.output_text.done",
            json!({"type": "response.output_text.done", "item_id": id,
            "output_index": idx, "content_index": 0, "text": final_text, "logprobs": []}),
        )
        .await;
        w.write(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": idx,
            "item": {"id": id, "type": "message", "status": "completed", "role": "assistant",
                "content": [{"type": "output_text", "text": final_text}]}}),
        )
        .await;
    }
    let mut items = w.emitted.clone();
    trim_tool_items(&mut items);
    items.push(message_item(if final_text.is_empty() {
        agent_error.as_deref().unwrap_or("")
    } else {
        &final_text
    }));
    let usage = util::responses_usage(&r.usage);
    if !w.alive && r.status != "complete" {
        if ctx.store {
            let mut env = envelope("incomplete");
            env["output"] = json!(items);
            env["usage"] = usage;
            let mut h = history_with_user.clone();
            if !final_text.is_empty() {
                h.push(json!({"role": "assistant", "content": final_text}));
            }
            ctx.st.responses.put(
                &ctx.response_id,
                &json!({"response": env, "conversation_history": h,
                "instructions": ctx.instructions, "session_id": r.session_id}),
            );
        }
        return;
    }
    let (status, env) = if let Some(e) = &agent_error {
        let mut env = envelope("failed");
        env["output"] = json!(items);
        env["error"] = json!({"message": e, "type": "server_error"});
        env["usage"] = usage;
        ("failed".to_string(), env)
    } else {
        let status = response_status(&result).to_string();
        let mut env = envelope(&status);
        env["output"] = json!(items);
        if status == "failed" {
            env["error"] = json!({"message": util::redact(r.error.as_deref().unwrap_or("The admitted turn failed.")), "type": "server_error"});
        }
        env["usage"] = usage;
        (status, env)
    };
    if ctx.store {
        let full = turn_history(
            &ctx.history,
            &ctx.user_message,
            &r,
            if final_text.is_empty() {
                agent_error.as_deref().unwrap_or("")
            } else {
                &final_text
            },
        );
        ctx.st.responses.put(
            &ctx.response_id,
            &json!({"response": env, "conversation_history": full,
            "instructions": ctx.instructions, "session_id": r.session_id}),
        );
        if let Some(c) = &ctx.conversation {
            ctx.st.responses.set_conversation(c, &ctx.response_id);
        }
    }
    let ty = format!("response.{status}");
    let terminal = json!({"type": ty, "response": env});
    if let Some((k, fp)) = &ctx.durable_key {
        let mut hdr = Map::new();
        hdr.insert("X-Hermes-Session-Id".into(), json!(r.session_id));
        if let Some(sk) = &ctx.key_header {
            hdr.insert("X-Hermes-Session-Key".into(), json!(sk));
        }
        let mut events: Vec<Value> = w.recorded.iter().map(|(t, d)| json!([t, d])).collect();
        let mut te = terminal.clone();
        te["sequence_number"] = json!(w.seq);
        events.push(json!([ty, te]));
        ctx.st.responses.put(
            k,
            &json!({"fingerprint": fp, "response": env, "headers": hdr, "events": events}),
        );
    }
    w.write(&ty, terminal).await;
}

/// GET /v1/responses/{id}.
pub async fn get_one(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    match st.responses.get(&id) {
        Some(s) if !id.starts_with("idem:") => json_response(200, s["response"].clone(), &[]),
        _ => err(&format!("Response not found: {id}"), 404),
    }
}

/// DELETE /v1/responses/{id}.
pub async fn delete(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    if id.starts_with("idem:") || !st.responses.delete(&id) {
        return err(&format!("Response not found: {id}"), 404);
    }
    json_response(
        200,
        json!({"id": id, "object": "response", "deleted": true}),
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go `TestResponseStoreLRU`.
    #[test]
    fn response_store_lru() {
        let dir = tempfile::tempdir().unwrap();
        let s = ResponseStore::open(dir.path());
        for i in 0..(MAX_STORED_RESPONSES + 5) {
            s.put(&format!("resp_{i}"), &json!({"response": {"id": i}}));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(s.len(), MAX_STORED_RESPONSES);
        assert!(s.get("resp_0").is_none());
        assert!(s.get("resp_104").is_some());
        s.set_conversation("c", "resp_104");
        assert_eq!(s.get_conversation("c").as_deref(), Some("resp_104"));
        assert!(s.delete("resp_104"));
        assert!(s.get_conversation("c").is_none());
        assert!(!s.delete("resp_104"));
        // Persists across reopen.
        let s2 = ResponseStore::open(dir.path());
        assert!(s2.get("resp_103").is_some());
    }

    /// Go `TestItemIDMatchesUpstream`: `next_item_id` is sha256 over the compact JSON key.
    #[test]
    fn item_id_matches_upstream() {
        let mut c = HashMap::new();
        let a = next_item_id("resp_x", &mut c, "message", None, false);
        let b = next_item_id("resp_x", &mut c, "message", None, false);
        assert_ne!(a, b);
        let raw = r#"["resp_x","message",null,false,0]"#;
        assert_eq!(
            a,
            format!("msg_{}", &hermes_core::sha256_hex(raw.as_bytes())[..24])
        );
        let f = next_item_id("resp_x", &mut c, "function_call", Some("call_1"), false);
        assert!(f.starts_with("fc_"));
    }

    #[test]
    fn status_mapping() {
        assert_eq!(response_status(&json!({"interrupted": true})), "cancelled");
        assert_eq!(response_status(&json!({"error": "x"})), "failed");
        assert_eq!(response_status(&json!({"completed": false})), "incomplete");
        assert_eq!(
            response_status(&json!({"completed": true, "error": null})),
            "completed"
        );
    }

    #[test]
    fn trims_large_tool_payloads() {
        let mut items = vec![
            json!({"type": "function_call", "arguments": hermes_core::pyjson::dumps(&json!({"content": "x".repeat(600)}), hermes_core::pyjson::Style::DEFAULT)}),
            json!({"type": "function_call_output", "output": [{"type": "input_text", "text": "y".repeat(1200)}]}),
        ];
        trim_tool_items(&mut items);
        assert!(
            items[0]["arguments"]
                .as_str()
                .unwrap()
                .contains("[600 chars \\u2014 truncated for response.completed]")
        );
        assert!(
            items[1]["output"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("...[700 more chars]")
        );
    }

    #[test]
    fn input_parsing() {
        assert!(parse_input(&json!(5)).is_err());
        let m = parse_input(&json!(["hi", {"type": "reasoning"}, {"role": "assistant", "content": [{"type": "output_text", "text": "a"}]}])).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[1], json!({"role": "assistant", "content": "a"}));
        assert!(parse_history(&json!([{"role": "user"}])).is_err());
    }
}
