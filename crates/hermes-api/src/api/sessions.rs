//! `/api/sessions*` client resource API (upstream `api_server.py` session handlers and
//! `api_server_store.py`): list/create/get/patch/delete, messages, fork, chat, chat/stream and the
//! Browser model lock. Reads and writes go to the owner's `state.db`; turns run through the
//! session authority.

use super::routing;
use super::runs::{split_content, terminal_run_status};
use super::turn::{self, TurnEvent, TurnSpec};
use super::{ApiState, read_json_object, sse_response};
use crate::util::ok_or_return;
use crate::util::{self, err_code, error_response, json_response};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use hermes_state::Store;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

const SESSION_KEYS: [&str; 25] = [
    "id",
    "source",
    "user_id",
    "model",
    "title",
    "started_at",
    "ended_at",
    "end_reason",
    "message_count",
    "tool_call_count",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "estimated_cost_usd",
    "actual_cost_usd",
    "api_call_count",
    "parent_session_id",
    "last_active",
    "preview",
    "_lineage_root_id",
    "pinned",
    "archived",
    "hidden",
];

const MESSAGE_KEYS: [&str; 16] = [
    "id",
    "session_id",
    "role",
    "content",
    "tool_call_id",
    "tool_calls",
    "tool_name",
    "timestamp",
    "token_count",
    "finish_reason",
    "reasoning",
    "reasoning_content",
    "display_kind",
    "content_truncated",
    "content_bytes",
    "content_chars",
];

/// `_session_response`.
pub fn session_response(row: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for k in SESSION_KEYS.iter() {
        if let Some(v) = row.get(*k) {
            let v = if matches!(*k, "pinned" | "archived" | "hidden") {
                json!(util::coerce_bool(Some(v), false))
            } else {
                v.clone()
            };
            out.insert(k.to_string(), v);
        }
    }
    let present = |k: &str| row.get(k).is_some_and(hermes_core::config::truthy);
    out.insert(
        "has_system_prompt".into(),
        json!(present("system_prompt") || present("system_prompt_hash")),
    );
    out.insert("has_model_config".into(), json!(present("model_config")));
    let mc = match row.get("model_config") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    out.insert(
        "is_internal_child".into(),
        json!(mc.get("_delegate_from").is_some_and(|v| !v.is_null())),
    );
    Value::Object(out)
}

/// `_message_response`.
pub fn message_response(row: &Map<String, Value>) -> Value {
    let diagnostic_hidden = row.get("display_kind").and_then(Value::as_str) == Some("hidden")
        && row
            .get("display_metadata")
            .and_then(|m| match m {
                Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                v => Some(v.clone()),
            })
            .is_some_and(|m| m["notification_category"] == "diagnostic");
    let mut out = Map::new();
    for k in MESSAGE_KEYS {
        if let Some(v) = row.get(k) {
            out.insert(k.into(), v.clone());
        }
    }
    if diagnostic_hidden {
        out.retain(|k, _| {
            matches!(
                k.as_str(),
                "id" | "session_id" | "role" | "timestamp" | "display_kind"
            )
        });
        out.insert("content".into(), json!(""));
    }
    Value::Object(out)
}

fn db_unavailable() -> Response {
    err_code(
        "Session database unavailable",
        503,
        "session_db_unavailable",
    )
}

fn store(st: &ApiState) -> Result<Arc<Store>, Response> {
    st.authority.store.clone().ok_or_else(db_unavailable)
}

fn existing(st: &ApiState, id: &str) -> Result<(Arc<Store>, Map<String, Value>), Response> {
    let s = store(st)?;
    match s.get_session(id) {
        Ok(Some(row)) => Ok((s, row)),
        Ok(None) => Err(err_code(
            &format!("Session not found: {id}"),
            404,
            "session_not_found",
        )),
        Err(_) => Err(db_unavailable()),
    }
}

fn nonneg(v: Option<&String>, default: i64, max: i64) -> i64 {
    match v.and_then(|s| s.trim().parse::<i64>().ok()) {
        Some(n) if n >= 0 => n.min(max),
        _ => default,
    }
}

/// GET /api/sessions.
pub async fn list(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let s = ok_or_return!(store(&st));
    let limit = nonneg(q.get("limit"), 50, 200);
    let offset = nonneg(q.get("offset"), 0, 1_000_000);
    let title = q
        .get("title")
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let opts = hermes_state::ListOptions {
        source: q.get("source").filter(|s| !s.is_empty()).cloned(),
        include_children: util::coerce_query_bool(
            q.get("include_children").map(String::as_str),
            false,
        ),
        order_by_last_active: true,
        include_pinned: true,
        include_preview: true,
        search_query: title.clone(),
        include_hidden: title.is_some()
            && util::coerce_query_bool(q.get("include_hidden").map(String::as_str), false),
        limit,
        offset,
        ..Default::default()
    };
    let mut rows = match s.list_sessions_rich(&opts) {
        Ok(r) => r,
        Err(_) => return db_unavailable(),
    };
    if let Some(t) = &title {
        rows.retain(|r| r.get("title").and_then(Value::as_str).unwrap_or("").trim() == t);
    }
    let windowed = rows
        .iter()
        .filter(|r| !util::coerce_bool(r.get("pinned"), false))
        .count() as i64;
    let data: Vec<Value> = rows.iter().map(session_response).collect();
    json_response(
        200,
        json!({"object": "list", "data": data, "limit": limit, "offset": offset, "has_more": windowed >= limit}),
        &[],
    )
}

/// `_normalize_session_source`.
pub fn normalize_source(v: Option<&Value>) -> String {
    let t = v
        .map(hermes_core::pyjson::py_str)
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    match t.as_str() {
        "browser" => "hermes_browser".into(),
        "api_server" | "hermes_browser" | "cli" | "telegram" | "discord" | "slack" | "desktop"
        | "dashboard" => t,
        _ => "api_server".into(),
    }
}

/// `_session_runtime_request_from_body` / `_runtime_request_from_persisted_session_lock`.
#[derive(Clone, Debug, Default)]
struct RuntimeRequest {
    /// Normalized requested ids (prefix split, virtual alias nulled).
    model: Option<String>,
    provider: Option<String>,
    route: Option<routing::Route>,
    /// The alias that selected `route` (a `model_routes` route only).
    alias: Option<String>,
    route_source: &'static str,
    require_lock: bool,
    persisted_lock: bool,
    model_options: Value,
}

impl RuntimeRequest {
    fn from_body(cfg: &super::ApiServerConfig, body: &Map<String, Value>) -> Self {
        let pick = |a: &str, b: &str| {
            body.get(a)
                .filter(|v| hermes_core::config::truthy(v))
                .or_else(|| body.get(b))
        };
        let raw_model = routing::clean_runtime_id(pick("model", "model_id"), 200);
        let raw_provider = routing::clean_runtime_id(pick("provider", "provider_id"), 80);
        let (prefixed, split) = routing::split_provider_prefixed(&raw_model);
        let provider = Some(if raw_provider.is_empty() {
            prefixed
        } else {
            raw_provider
        })
        .filter(|s| !s.is_empty());
        let model = if split.is_empty() {
            raw_model.clone()
        } else {
            split
        };
        let (alias, route) = [&raw_model, &model]
            .into_iter()
            .find_map(|a| {
                routing::resolve(&cfg.model_routes, Some(&json!(a))).map(|r| (a.clone(), r.clone()))
            })
            .unzip();
        let model = Some(model).filter(|m| !m.is_empty() && *m != cfg.model_name);
        let (route, route_source) = match (route, &model) {
            (Some(r), _) => (Some(r), "model_routes"),
            (None, Some(m)) => (
                Some(routing::Route {
                    model: m.clone(),
                    provider: provider.clone(),
                    ..Default::default()
                }),
                "raw_request",
            ),
            (None, None) => (None, "global"),
        };
        Self {
            model,
            provider,
            route,
            alias,
            route_source,
            require_lock: util::coerce_bool(body.get("require_model_lock"), false),
            persisted_lock: false,
            model_options: body
                .get("model_options")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or(json!({})),
        }
    }

    fn from_persisted_lock(
        cfg: &super::ApiServerConfig,
        row: &Map<String, Value>,
        body: &Map<String, Value>,
    ) -> Option<Self> {
        let mc = hermes_state::sessions::parse_model_config(
            row.get("model_config").and_then(Value::as_str),
        );
        let lock = mc.get("browser_model_lock")?.as_object()?;
        if !util::coerce_bool(lock.get("confirmed"), false) {
            return None;
        }
        let model =
            Some(routing::clean_runtime_id(lock.get("model"), 200)).filter(|s| !s.is_empty());
        let provider =
            Some(routing::clean_runtime_id(lock.get("provider"), 80)).filter(|s| !s.is_empty());
        if model.is_none() && provider.is_none() {
            return None;
        }
        let via_routes = routing::clean_runtime_id(lock.get("route_source"), 64).to_lowercase()
            == "model_routes";
        let (route, alias) = if via_routes {
            let r = model
                .as_ref()
                .and_then(|m| routing::resolve(&cfg.model_routes, Some(&json!(m))).cloned());
            (r, model.clone())
        } else {
            let r = model.as_ref().map(|m| routing::Route {
                model: m.clone(),
                provider: provider.clone(),
                ..Default::default()
            });
            (r, None)
        };
        let model_options = body
            .get("model_options")
            .filter(|v| v.is_object())
            .or_else(|| lock.get("model_options").filter(|v| v.is_object()))
            .cloned()
            .unwrap_or(json!({}));
        Some(Self {
            alias: alias.filter(|_| route.is_some()),
            model,
            provider,
            route,
            route_source: "session_model_lock",
            require_lock: true,
            persisted_lock: true,
            model_options,
        })
    }

    /// `_effective_session_runtime_request`: body ids win, else a confirmed persisted lock.
    fn effective(
        cfg: &super::ApiServerConfig,
        row: &Map<String, Value>,
        body: &Map<String, Value>,
    ) -> Self {
        let rr = Self::from_body(cfg, body);
        if rr.model.is_some() || rr.provider.is_some() {
            return rr;
        }
        Self::from_persisted_lock(cfg, row, body).unwrap_or(rr)
    }

    /// `_runtime_lock_error`.
    fn lock_error(&self) -> Option<Response> {
        if !self.require_lock {
            return None;
        }
        if self.model.is_none() && self.provider.is_none() {
            return Some(err_code(
                "require_model_lock was set but no model/provider was provided",
                400,
                "missing_model",
            ));
        }
        if self.route.is_none() || self.route_source == "global" {
            return Some(error_response(
                "Requested Browser model lock cannot be routed; refusing silent global fallback",
                409,
                "invalid_request_error",
                None,
                Some("model_lock_unavailable"),
            ));
        }
        None
    }

    /// The persisted `browser_model_lock` record.
    fn lock_record(&self) -> Value {
        json!({"provider": self.provider.clone().unwrap_or_default(), "model": self.model.clone().unwrap_or_default(),
            "model_options": self.model_options, "route_source": self.route_source,
            "confirmed": self.require_lock, "updated_at": hermes_core::now()})
    }

    /// `requested` block (always present: upstream passes a non-empty dict).
    fn requested(&self) -> Value {
        json!({"provider": self.provider.clone().unwrap_or_default(), "model": self.model.clone().unwrap_or_default()})
    }

    /// The turn's runtime under a lock: the route's model, the requested or route provider.
    fn locked_selection(&self) -> routing::Selection {
        let mut sel = match (&self.route, &self.alias) {
            (Some(r), Some(a)) => routing::Selection::routed(a, r, self.provider.clone()),
            (Some(r), None) => routing::Selection::raw(
                Some(r.model.clone()),
                self.provider.clone().or_else(|| r.provider.clone()),
            ),
            (None, _) => routing::Selection::raw(self.model.clone(), self.provider.clone()),
        };
        sel.route_source = self.route_source;
        sel
    }
}

/// POST /api/sessions.
pub async fn create(State(st): State<ApiState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let body = ok_or_return!(read_json_object(&body));
    let s = ok_or_return!(store(&st));
    let raw_id = body
        .get("id")
        .filter(|v| hermes_core::config::truthy(v))
        .or_else(|| {
            body.get("session_id")
                .filter(|v| hermes_core::config::truthy(v))
        });
    let session_id = match raw_id {
        Some(v) => hermes_core::pyjson::py_str(v).trim().to_string(),
        None => format!("api_{}_{}", util::now_secs(), &util::hex_uuid()[..8]),
    };
    if session_id.is_empty() || util::has_control(&session_id) || util::is_path_unsafe(&session_id)
    {
        return err_code("Invalid session ID", 400, "invalid_session_id");
    }
    if session_id.len() > util::MAX_SESSION_HEADER_LEN {
        return err_code("Session ID too long", 400, "invalid_session_id");
    }
    let system_prompt = match body.get("system_prompt") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return err_code(
                "system_prompt must be a string",
                400,
                "invalid_system_prompt",
            );
        }
    };
    let source = normalize_source(
        body.get("source")
            .filter(|v| !v.is_null())
            .or(Some(&json!("api_server"))),
    );
    let rr = RuntimeRequest::from_body(&st.cfg, &body);
    if let Some(r) = rr.lock_error() {
        return r;
    }
    let model = rr.model.clone();
    let model_config = (rr.model.is_some() || rr.provider.is_some()).then(|| {
        let mut m = Map::new();
        m.insert("browser_model_lock".into(), rr.lock_record());
        m
    });
    match s.get_session(&session_id) {
        Ok(Some(_)) => {
            return err_code(
                &format!("Session already exists: {session_id}"),
                409,
                "session_exists",
            );
        }
        Err(_) => return db_unavailable(),
        Ok(None) => {}
    }
    let title = body
        .get("title")
        .filter(|v| !v.is_null())
        .map(hermes_core::pyjson::py_str);
    let ns = hermes_state::NewSession {
        id: session_id.clone(),
        source,
        model,
        model_config,
        system_prompt,
        ..Default::default()
    };
    match s.create_session_with_title(&ns, title.as_deref()) {
        Ok(()) => {}
        Err(hermes_state::Error::Invalid(m)) => return err_code(&m, 400, "invalid_title"),
        Err(_) => return db_unavailable(),
    }
    let row = s
        .get_session(&session_id)
        .ok()
        .flatten()
        .unwrap_or_default();
    json_response(
        201,
        json!({"object": "hermes.session", "session": session_response(&row)}),
        &[],
    )
}

/// GET /api/sessions/{id}.
pub async fn get_one(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    match existing(&st, &id) {
        Ok((_, row)) => json_response(
            200,
            json!({"object": "hermes.session", "session": session_response(&row)}),
            &[],
        ),
        Err(r) => r,
    }
}

/// PATCH /api/sessions/{id}.
pub async fn patch(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let (s, row) = ok_or_return!(existing(&st, &id));
    let body = ok_or_return!(read_json_object(&body));
    let mut unknown: Vec<&str> = body
        .keys()
        .map(String::as_str)
        .filter(|k| {
            ![
                "title",
                "end_reason",
                "pinned",
                "archived",
                "hidden",
                "unread",
            ]
            .contains(k)
        })
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return err_code(
            &format!("Unsupported session fields: {}", unknown.join(", ")),
            400,
            "unsupported_session_field",
        );
    }
    for f in ["pinned", "archived", "hidden", "unread"] {
        if body.get(f).is_some_and(|v| !v.is_boolean()) {
            return err_code(
                &format!("'{f}' must be a boolean"),
                400,
                "invalid_session_field",
            );
        }
    }
    if let Some(t) = body.get("title") {
        let t = if t.is_null() {
            String::new()
        } else {
            hermes_core::pyjson::py_str(t)
        };
        if let Err(e) = s.set_session_title(&id, Some(&t)) {
            return err_code(&e.to_string(), 400, "invalid_title");
        }
    }
    let b = |k: &str| body.get(k).and_then(Value::as_bool);
    if let Some(v) = b("archived") {
        let _ = s.set_session_archived(&id, v);
    }
    if let Some(v) = b("hidden") {
        let _ = s.set_session_hidden(&id, v);
    }
    if let Some(v) = b("pinned") {
        let _ = s.set_session_pinned(&id, v);
    }
    if let Some(v) = b("unread") {
        let _ = s.set_session_read(&id, !v);
    }
    if let Some(r) = body
        .get("end_reason")
        .filter(|v| hermes_core::config::truthy(v))
    {
        let _ = s.end_session(&id, &hermes_core::pyjson::py_str(r));
    }
    let row = s.get_session(&id).ok().flatten().unwrap_or(row);
    json_response(
        200,
        json!({"object": "hermes.session", "session": session_response(&row)}),
        &[],
    )
}

/// DELETE /api/sessions/{id}.
pub async fn delete(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let (s, _) = ok_or_return!(existing(&st, &id));
    if st
        .authority
        .session(&id)
        .is_some_and(|l| st.authority.handle_running(&l))
    {
        return err_code(
            &format!("Session '{id}' has an active turn"),
            409,
            "session_active_turn",
        );
    }
    st.authority.close_session(&id);
    let deleted = match s.delete_session(&id, false) {
        Ok(ids) => !ids.is_empty(),
        Err(hermes_state::Error::TurnLease(m)) => return err_code(&m, 409, "session_active_turn"),
        Err(_) => return db_unavailable(),
    };
    json_response(
        200,
        json!({"object": "hermes.session.deleted", "id": id, "deleted": deleted}),
        &[],
    )
}

/// GET /api/sessions/{id}/messages.
pub async fn messages(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let (s, _) = ok_or_return!(existing(&st, &id));
    let resolved = s
        .resolve_resume_session_id(&id)
        .ok()
        .filter(|r| !r.is_empty())
        .unwrap_or(id.clone());
    let order = q.get("order").map(String::as_str);
    if !matches!(order, None | Some("oldest") | Some("latest")) {
        return err_code(
            "order must be one of: oldest, latest",
            400,
            "invalid_pagination",
        );
    }
    let offset = q
        .get("offset")
        .map_or(Some(0), |v| v.trim().parse::<i64>().ok());
    let requested = match q.get("limit") {
        None => Some(None),
        Some(v) => v.trim().parse::<i64>().ok().map(Some),
    };
    let (Some(offset), Some(requested)) = (offset, requested) else {
        return err_code(
            "limit and offset must be non-negative integers",
            400,
            "invalid_pagination",
        );
    };
    if offset < 0 || requested.is_some_and(|l| l < 0) {
        return err_code(
            "limit and offset must be non-negative integers",
            400,
            "invalid_pagination",
        );
    }
    let latest = order == Some("latest") || (order.is_none() && requested.is_none());
    let limit = requested.map_or(500, |l| l.min(500));
    let include_compacted =
        util::coerce_query_bool(q.get("include_compacted").map(String::as_str), false);
    let rows = match s.get_messages(
        &resolved,
        &hermes_state::GetMessages {
            limit: Some(limit),
            offset,
            latest,
            include_compacted,
            include_ancestors: true,
            ..Default::default()
        },
    ) {
        Ok(r) => r,
        Err(e) => return err_code(&e.to_string(), 400, "invalid_pagination"),
    };
    let mut pagination = json!({"limit": limit, "offset": offset,
        "order": order.unwrap_or(if latest { "latest" } else { "oldest" }), "returned": rows.len()});
    if latest {
        let total = s.message_count(Some(&resolved)).unwrap_or(0);
        pagination["has_more"] = json!(total > offset + rows.len() as i64);
        // ponytail: no opaque before_cursor paging; clients page with offset.
        pagination["next_cursor"] = Value::Null;
    }
    let data: Vec<Value> = rows.iter().map(message_response).collect();
    json_response(
        200,
        json!({"object": "list", "session_id": resolved, "data": data, "pagination": pagination}),
        &[],
    )
}

/// GET /api/sessions/{id}/messages/{message_id}.
pub async fn message(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path((id, mid)): Path<(String, String)>,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let (s, _) = ok_or_return!(existing(&st, &id));
    let Ok(mid_n) = mid.parse::<i64>() else {
        return err_code(
            &format!("Message not found: {mid}"),
            404,
            "message_not_found",
        );
    };
    let rows = s
        .get_messages(
            &id,
            &hermes_state::GetMessages {
                include_ancestors: true,
                include_inactive: true,
                ..Default::default()
            },
        )
        .unwrap_or_default();
    match rows
        .iter()
        .find(|r| r.get("id").and_then(Value::as_i64) == Some(mid_n))
    {
        Some(r) => json_response(
            200,
            json!({"object": "hermes.session.message", "message": message_response(r)}),
            &[],
        ),
        None => err_code(
            &format!("Message not found: {mid}"),
            404,
            "message_not_found",
        ),
    }
}

/// POST /api/sessions/{id}/fork.
pub async fn fork(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let (s, src) = ok_or_return!(existing(&st, &id));
    let body = ok_or_return!(read_json_object(&body));
    let fork_id = body
        .get("id")
        .or_else(|| body.get("session_id"))
        .filter(|v| hermes_core::config::truthy(v))
        .map(hermes_core::pyjson::py_str)
        .unwrap_or_else(|| format!("api_{}_{}", util::now_secs(), &util::hex_uuid()[..8]))
        .trim()
        .to_string();
    if fork_id.is_empty() || util::has_control(&fork_id) {
        return err_code("Invalid session ID", 400, "invalid_session_id");
    }
    match s.fork_session(&id, &fork_id) {
        Ok(()) => {}
        Err(hermes_state::Error::Refused("session_exists")) => {
            return err_code(
                &format!("Session already exists: {fork_id}"),
                409,
                "session_exists",
            );
        }
        Err(_) => return db_unavailable(),
    }
    let title = match body.get("title").filter(|v| !v.is_null()) {
        Some(t) => hermes_core::pyjson::py_str(t),
        None => {
            let base = src
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .unwrap_or("fork");
            s.get_next_title_in_lineage(base)
                .unwrap_or_else(|_| format!("{base} fork"))
        }
    };
    if let Err(e) = s.set_session_title(&fork_id, Some(&title)) {
        return err_code(&e.to_string(), 400, "invalid_title");
    }
    let row = s.get_session(&fork_id).ok().flatten().unwrap_or_else(|| {
        Map::from_iter([
            ("id".into(), json!(fork_id)),
            ("parent_session_id".into(), json!(id)),
        ])
    });
    json_response(
        201,
        json!({"object": "hermes.session", "session": session_response(&row)}),
        &[],
    )
}

struct Prepared {
    session_id: String,
    key: Option<String>,
    user: Value,
    rr: RuntimeRequest,
    selection: routing::Selection,
    system_prompt: Option<String>,
    model_field: Value,
}

fn prepare(
    st: &ApiState,
    headers: &HeaderMap,
    id: &str,
    body: &Bytes,
) -> Result<Prepared, Response> {
    let key = st.session_key_header(headers)?;
    let (s, row) = existing(st, id)?;
    let body = read_json_object(body)?;
    let raw = body
        .get("message")
        .filter(|v| util::content_has_visible_payload(v))
        .or_else(|| body.get("input"))
        .cloned()
        .unwrap_or(Value::Null);
    if !util::content_has_visible_payload(&raw) {
        return Err(err_code("Missing 'message' field", 400, "missing_message"));
    }
    let user = util::normalize_multimodal_content(&raw)
        .map_err(|e| util::multimodal_error(e, "message"))?;
    if body
        .get("author")
        .is_some_and(|a| !a.is_null() && !a.is_object())
    {
        return Err(err_code("author must be an object", 400, "invalid_author"));
    }
    // `body.get("system_message") or body.get("instructions")`.
    let system_prompt = match body
        .get("system_message")
        .filter(|v| hermes_core::config::truthy(v))
        .or_else(|| body.get("instructions"))
    {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) => Some(t.clone()),
        Some(_) => {
            return Err(err_code(
                "system_message must be a string",
                400,
                "invalid_system_message",
            ));
        }
    };
    let rr = RuntimeRequest::effective(&st.cfg, &row, &body);
    if let Some(r) = rr.lock_error() {
        return Err(r);
    }
    if rr.require_lock && !rr.persisted_lock {
        let mut patch = Map::new();
        patch.insert("browser_model_lock".into(), rr.lock_record());
        if s.patch_session_model_config(id, &patch).is_err() {
            return Err(err_code(
                "Could not persist the requested session model lock",
                500,
                "model_lock_persistence_failed",
            ));
        }
    }
    let selection = if rr.require_lock {
        rr.locked_selection()
    } else {
        // A stored alias re-routes; a stored raw model is the session's standing selection.
        let stored = row
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty() && *m != st.cfg.model_name);
        let stored_route =
            stored.and_then(|m| routing::resolve(&st.cfg.model_routes, Some(&json!(m))));
        let mut sel = match (stored, stored_route) {
            (Some(m), Some(r)) => {
                let provider = routing::clean(body.get("provider"));
                if let Some(e) = routing::conflict(Some(m), provider.as_deref(), r) {
                    return Err(util::err(&e, 400));
                }
                routing::Selection::routed(m, r, provider)
            }
            (Some(m), None) => routing::Selection::raw(Some(m.to_string()), None),
            (None, _) => routing::select(&st.cfg.model_routes, &st.cfg.model_name, &body, true)
                .map_err(|e| util::err(&e, 400))?,
        };
        sel.route_source = rr.route_source;
        sel
    };
    Ok(Prepared {
        session_id: id.to_string(),
        key,
        user,
        rr,
        selection,
        system_prompt,
        model_field: body
            .get("model")
            .cloned()
            .unwrap_or(json!(st.cfg.model_name)),
    })
}

/// `_sanitize_runtime_metadata` for session chat: `served` adds the effective ids and turns an
/// accepted lock into `confirmed` (a runtime was observed).
fn runtime_meta(p: &Prepared, st: &ApiState, served: bool) -> Value {
    let (provider, model) = if served {
        (
            p.selection
                .provider
                .clone()
                .or_else(|| {
                    st.authority
                        .config
                        .get_str("model.provider")
                        .map(str::to_string)
                })
                .unwrap_or_default(),
            p.selection
                .model
                .clone()
                .or_else(|| {
                    st.authority
                        .config
                        .get_str("model.default")
                        .map(str::to_string)
                })
                .unwrap_or_default(),
        )
    } else {
        (String::new(), String::new())
    };
    let mut rt = json!({"provider": provider, "model": model, "route_source": p.rr.route_source,
        "requested": p.rr.requested()});
    if p.rr.require_lock {
        rt["model_lock"] = json!(if served { "confirmed" } else { "accepted" });
    }
    rt
}

fn spec(p: &Prepared, request_id: String) -> TurnSpec {
    let (text, content) = split_content(&p.user);
    TurnSpec {
        session_id: p.session_id.clone(),
        text,
        content,
        request_id,
        selection: p.selection.clone(),
        ephemeral_system_prompt: p.system_prompt.clone(),
        seed_history: Vec::new(),
        source: turn::SOURCE.into(),
    }
}

fn session_headers(sid: &str, key: &Option<String>) -> Vec<(&'static str, String)> {
    let mut h = vec![("X-Hermes-Session-Id", sid.to_string())];
    if let Some(k) = key {
        h.push(("X-Hermes-Session-Key", k.clone()));
    }
    h
}

/// POST /api/sessions/{id}/chat.
pub async fn chat(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    if let Some(r) = st.draining_response() {
        return r;
    }
    let _slot = ok_or_return!(st.reserve());
    let p = ok_or_return!(prepare(&st, &headers, &id, &body));
    let t = match turn::start(&st.authority, spec(&p, util::hex_uuid())) {
        Ok(t) => t,
        Err(e) => return super::runs::store_error(&e),
    };
    let r = t.finish_quiet().await;
    let result = r.as_result();
    json_response(
        200,
        json!({"object": "hermes.session.chat.completion", "status": super::responses::response_status(&result),
            "session_id": r.session_id, "message": {"role": "assistant", "content": r.final_response},
            "usage": r.usage, "runtime": runtime_meta(&p, &st, true)}),
        &session_headers(&r.session_id, &p.key),
    )
}

/// POST /api/sessions/{id}/chat/stream.
pub async fn chat_stream(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    if let Some(r) = st.draining_response() {
        return r;
    }
    let slot = ok_or_return!(st.reserve());
    let p = ok_or_return!(prepare(&st, &headers, &id, &body));
    let message_id = format!("msg_{}", util::hex_uuid());
    let run_id = format!("run_{}", util::hex_uuid());
    st.runs.register(
        &run_id,
        &st.idempotency_scope(),
        vec![
            ("session_id", json!(p.session_id)),
            ("model", p.model_field.clone()),
        ],
        false,
    );
    let t = match turn::start(&st.authority, spec(&p, run_id.clone())) {
        Ok(t) => t,
        Err(e) => return super::runs::store_error(&e),
    };
    st.runs.bind(&run_id, t.live.clone(), &t.admission_id);
    let hdrs = st.sse_headers(&headers, &session_headers(&p.session_id, &p.key));
    let (tx, rx) = mpsc::channel::<String>(256);
    let st2 = st.clone();
    tokio::spawn(async move {
        let _slot = slot;
        run_stream(st2, p, t, tx, message_id, run_id).await;
    });
    sse_response(hdrs, super::runs::receiver_stream(rx))
}

async fn run_stream(
    st: ApiState,
    p: Prepared,
    mut t: turn::Turn,
    tx: mpsc::Sender<String>,
    message_id: String,
    run_id: String,
) {
    let mut seq = 0u64;
    let mut alive = true;
    let mut emit = async |name: &str, payload: Value, alive: &mut bool| {
        seq += 1;
        let mut m = payload.as_object().cloned().unwrap_or_default();
        m.entry("session_id").or_insert_with(|| json!(p.session_id));
        m.entry("run_id").or_insert_with(|| json!(run_id));
        m.entry("seq").or_insert_with(|| json!(seq));
        m.entry("ts").or_insert_with(|| json!(hermes_core::now()));
        if *alive
            && tx
                .send(util::sse_frame(&Value::Object(m), Some(name), None, false))
                .await
                .is_err()
        {
            *alive = false;
        }
    };
    emit("run.started", json!({"user_message": {"role": "user", "content": p.user}, "runtime": runtime_meta(&p, &st, false)}), &mut alive).await;
    st.runs.set_status(
        &run_id,
        "running",
        vec![("last_event", json!("run.started"))],
    );
    emit(
        "message.started",
        json!({"message": {"id": message_id, "role": "assistant"}}),
        &mut alive,
    )
    .await;
    loop {
        let ev =
            match tokio::time::timeout(std::time::Duration::from_secs(10), t.events.recv()).await {
                Err(_) => {
                    if alive && tx.send(": keepalive\n\n".into()).await.is_err() {
                        alive = false;
                    }
                    continue;
                }
                Ok(None) => break,
                Ok(Some(e)) => e,
            };
        match ev {
            TurnEvent::Delta(d) if !d.is_empty() => {
                emit("assistant.delta", json!({"message_id": message_id, "delta": d}), &mut alive).await
            }
            TurnEvent::Reasoning(d) => {
                emit("tool.progress", json!({"message_id": message_id, "tool_name": "_thinking", "delta": d}), &mut alive).await
            }
            TurnEvent::ToolStart { name, preview, args, .. } => {
                emit("tool.started", json!({"message_id": message_id, "tool_name": name, "preview": preview, "args": args}), &mut alive).await
            }
            TurnEvent::ToolComplete { name, args, result, .. } => {
                let failed = result.as_str().is_some_and(|s| s.starts_with("Error"));
                let ev = if failed { "tool.failed" } else { "tool.completed" };
                emit(ev, json!({"message_id": message_id, "tool_name": name, "preview": null, "args": args}), &mut alive).await
            }
            TurnEvent::Interim { text, already_streamed } if !text.trim().is_empty() => {
                emit("assistant.commentary", json!({"message_id": message_id, "text": text, "already_streamed": already_streamed}), &mut alive).await
            }
            TurnEvent::Prompt(pr) if pr["kind"] == "approval" => {
                let mut ev = super::runs::run_event_for(&run_id, &TurnEvent::Prompt(pr)).unwrap_or(json!({}));
                ev["message_id"] = json!(message_id);
                st.runs.set_status(&run_id, "waiting_for_approval", vec![("last_event", json!("approval.request")), ("approval", ev.clone())]);
                emit("approval.request", ev, &mut alive).await
            }
            TurnEvent::PromptSettled { .. } => {
                st.runs.set_status(&run_id, "running", vec![]);
            }
            _ => {}
        }
        if !alive {
            turn::interrupt(&st.authority, &t.live, "SSE client disconnected");
        }
    }
    let r = t.finish().await;
    let result = r.as_result();
    let (status, fields) = terminal_run_status(&result);
    let runtime = runtime_meta(&p, &st, true);
    let mut completed = Map::new();
    completed.insert("session_id".into(), json!(r.session_id));
    completed.insert("message_id".into(), json!(message_id));
    completed.insert("content".into(), json!(r.final_response));
    for (k, v) in &fields {
        completed.insert((*k).into(), v.clone());
    }
    completed.insert("runtime".into(), runtime.clone());
    emit("assistant.completed", Value::Object(completed), &mut alive).await;
    let mut run = Map::new();
    run.insert("session_id".into(), json!(r.session_id));
    run.insert("message_id".into(), json!(message_id));
    for (k, v) in &fields {
        run.insert((*k).into(), v.clone());
    }
    let msgs: Vec<Value> = r
        .messages
        .iter()
        .filter_map(Value::as_object)
        .filter(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("assistant" | "tool")
            )
        })
        .map(message_response)
        .collect();
    run.insert("messages".into(), json!(msgs));
    run.insert("usage".into(), r.usage.clone());
    run.insert("runtime".into(), runtime.clone());
    emit(&format!("run.{status}"), Value::Object(run), &mut alive).await;
    let mut sf: Vec<(&str, Value)> = vec![
        ("session_id", json!(r.session_id)),
        ("output", json!(r.final_response)),
        ("usage", r.usage.clone()),
        ("last_event", json!(format!("run.{status}"))),
    ];
    sf.extend(fields);
    st.runs.set_status(&run_id, &status, sf);
    st.runs.retire(&run_id);
    emit("done", json!({}), &mut alive).await;
}

/// POST /api/sessions/{id}/model.
pub async fn model_lock(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let (s, _) = ok_or_return!(existing(&st, &id));
    let body = ok_or_return!(read_json_object(&body));
    let mut rr = RuntimeRequest::from_body(&st.cfg, &body);
    rr.require_lock = true;
    if let Some(r) = rr.lock_error() {
        return r;
    }
    let mut patch = Map::new();
    patch.insert("browser_model_lock".into(), rr.lock_record());
    if s.patch_session_model_config(&id, &patch).is_err() {
        return err_code(
            "Could not persist the requested session model lock",
            500,
            "model_lock_persistence_failed",
        );
    }
    let route = rr.route.clone().unwrap_or_default();
    let provider = route
        .provider
        .or_else(|| rr.provider.clone())
        .unwrap_or_default();
    let model = Some(route.model)
        .filter(|m| !m.is_empty())
        .or_else(|| rr.model.clone())
        .unwrap_or_default();
    json_response(
        200,
        json!({"object": "hermes.session.model_lock", "session_id": id,
            "runtime": {"provider": provider, "model": model, "route_source": rr.route_source,
                "requested": rr.requested(), "model_lock": "accepted"}}),
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_response_projects_safe_keys() {
        let row: Map<String, Value> = serde_json::from_value(json!({
            "id": "s", "source": "cli", "pinned": 1, "archived": 0, "system_prompt": "secret",
            "model_config": "{\"_delegate_from\": \"p\"}", "cwd": "/x"
        }))
        .unwrap();
        let v = session_response(&row);
        assert_eq!(v["pinned"], true);
        assert_eq!(v["archived"], false);
        assert_eq!(v["has_system_prompt"], true);
        assert_eq!(v["has_model_config"], true);
        assert_eq!(v["is_internal_child"], true);
        assert!(v.get("system_prompt").is_none() && v.get("cwd").is_none());
    }

    #[test]
    fn source_normalization() {
        assert_eq!(normalize_source(Some(&json!("Browser"))), "hermes_browser");
        assert_eq!(normalize_source(Some(&json!("weird"))), "api_server");
        assert_eq!(normalize_source(Some(&json!("cli"))), "cli");
    }

    #[test]
    fn hidden_diagnostic_rows_are_emptied() {
        let row: Map<String, Value> = serde_json::from_value(json!({
            "id": 1, "role": "assistant", "content": "x", "reasoning": "r", "display_kind": "hidden",
            "display_metadata": "{\"notification_category\": \"diagnostic\"}"
        }))
        .unwrap();
        let v = message_response(&row);
        assert_eq!(v["content"], "");
        assert!(v.get("reasoning").is_none());
    }
}
