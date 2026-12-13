//! Dashboard session routes (upstream `hermes_cli/web_routers/sessions.py`,
//! `web_server_sessions.py`). Reads use a read-only `state.db`; rename/delete are owner mutations.

use super::auth::detail;
use super::{DashState, Q, destructive, missing, obj, ro_store, scoped};
use crate::util::ok_or_return;
use crate::util::{self, json_response};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::{Map, Value, json};

/// `_ACTIVE_WINDOW_S`.
const ACTIVE_WINDOW_S: f64 = 300.0;
const NOT_FOUND: &str = "Session not found";

pub fn router() -> Router<DashState> {
    Router::new()
        .route("/api/sessions", get(list))
        .route("/api/sessions/search", get(search))
        .route("/api/sessions/stats", get(stats))
        .route("/api/sessions/empty/count", get(empty_count))
        .route("/api/sessions/empty", delete(delete_empty))
        .route("/api/sessions/bulk-delete", post(bulk_delete))
        .route("/api/sessions/prune", post(prune))
        .route("/api/sessions/import", post(import))
        .route(
            "/api/sessions/{id}",
            get(detail_route).patch(patch).delete(remove),
        )
        .route("/api/sessions/{id}/messages", get(messages))
        .route("/api/sessions/{id}/mutation-snapshot", get(snapshot))
        .route("/api/sessions/{id}/export", get(export))
}

fn profile_label(home: &std::path::Path) -> String {
    hermes_gateway::status::profile_label_for_home(home).unwrap_or_else(|| "default".into())
}

/// `_is_active`.
pub fn is_active(row: &Map<String, Value>, now: f64) -> bool {
    if row.get("ended_at").is_some_and(|v| !v.is_null()) {
        return false;
    }
    let last = row
        .get("last_active")
        .or_else(|| row.get("started_at"))
        .and_then(Value::as_f64);
    last.is_some_and(|l| now - l < ACTIVE_WINDOW_S)
}

/// A listing row as the UI's `SessionInfo`.
pub fn list_row(mut row: Map<String, Value>, profile: &str, now: f64) -> Value {
    let active = is_active(&row, now);
    row.insert("is_active".into(), json!(active));
    row.insert("profile".into(), json!(profile));
    row.insert("is_default_profile".into(), json!(profile == "default"));
    for f in ["archived", "pinned"] {
        let b = util::coerce_bool(row.get(f), false);
        row.insert(f.into(), json!(b));
    }
    for k in ["system_prompt", "model_config", "system_prompt_hash"] {
        row.remove(k);
    }
    Value::Object(row)
}

/// `_conditional_list_response`: content ETag + `If-None-Match` → 304.
fn conditional(headers: &HeaderMap, payload: &Value) -> Response {
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let etag = format!("\"{}\"", hermes_core::sha256_hex(&body));
    let hit = headers
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| {
            h.trim() == "*"
                || h.split(',')
                    .any(|t| t.trim().trim_start_matches("W/") == etag)
        });
    let hdrs = [
        ("ETag", etag.clone()),
        ("Cache-Control", "no-cache".to_string()),
    ];
    if hit {
        let mut r = axum::http::StatusCode::NOT_MODIFIED.into_response();
        util::add_headers(r.headers_mut(), &hdrs);
        return r;
    }
    let mut r = ([("content-type", "application/json")], body).into_response();
    util::add_headers(r.headers_mut(), &hdrs);
    r
}

async fn list(State(st): State<DashState>, headers: HeaderMap, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let num = |k: &str, d: i64| q.get(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(d);
    let (limit, offset) = (num("limit", 20), num("offset", 0));
    if !(0..=100).contains(&limit) || offset < 0 {
        return json_response(
            422,
            json!({"detail": [{"msg": "Input should be less than or equal to 100"}]}),
            &[],
        );
    }
    let order = q.get("order").map(String::as_str).unwrap_or("created");
    if order != "created" && order != "recent" {
        return detail(400, "order must be one of: created, recent");
    }
    let archived = q.get("archived").map(String::as_str).unwrap_or("exclude");
    if !matches!(archived, "exclude" | "only" | "include") {
        return detail(400, "archived must be one of: exclude, only, include");
    }
    let profile = profile_label(&home);
    let Some(store) = ro_store(&home) else {
        return conditional(
            &headers,
            &json!({"sessions": [], "total": 0, "limit": limit, "offset": offset, "storage": {}}),
        );
    };
    let opts = hermes_state::ListOptions {
        source: q.get("source").filter(|s| !s.is_empty()).cloned(),
        limit,
        offset,
        order_by_last_active: order == "recent",
        include_pinned: true,
        include_preview: true,
        include_archived: archived == "include",
        archived_only: archived == "only",
        min_message_count: num("min_messages", 0).max(0),
        ..Default::default()
    };
    let now = hermes_core::now();
    let rows = store.list_sessions_rich(&opts).unwrap_or_default();
    let total = store.session_count(&opts).unwrap_or(0);
    let sessions: Vec<Value> = rows
        .into_iter()
        .map(|r| list_row(r, &profile, now))
        .collect();
    conditional(
        &headers,
        &json!({"sessions": sessions, "total": total, "limit": limit, "offset": offset, "storage": {}}),
    )
}

async fn search(State(st): State<DashState>, Query(q): Q) -> Response {
    let query = q.get("q").map(|s| s.trim().to_string()).unwrap_or_default();
    if query.is_empty() {
        return json_response(200, json!({"results": []}), &[]);
    }
    let home = ok_or_return!(scoped(&st, &q, None));
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(20)
        .clamp(1, 100);
    let Some(store) = ro_store(&home) else {
        return json_response(200, json!({"results": []}), &[]);
    };
    let profile = profile_label(&home);
    let now = hermes_core::now();
    let mut seen: Vec<String> = Vec::new();
    let mut results = Vec::new();
    let mut add = |sid: &str, payload: Map<String, Value>, results: &mut Vec<Value>| {
        let root = store
            .get_conversation_root(sid)
            .unwrap_or_else(|_| sid.to_string());
        if seen.contains(&root) || results.len() as i64 >= limit {
            return;
        }
        seen.push(root.clone());
        let tip = store
            .get_compression_tip(sid)
            .ok()
            .filter(|t| !t.is_empty())
            .unwrap_or(sid.to_string());
        let mut p = payload;
        p.insert("session_id".into(), json!(tip));
        p.insert("lineage_root".into(), json!(root));
        if let Ok(Some(row)) = store.get_session(&tip) {
            let mut r = list_row(row, &profile, now);
            if let Some(o) = r.as_object_mut() {
                o.extend(p);
                o.insert("id".into(), json!(tip));
            }
            results.push(r);
        } else {
            p.insert("id".into(), json!(tip));
            p.insert("profile".into(), json!(profile));
            results.push(Value::Object(p));
        }
    };
    // Id matches first.
    if let Ok(rows) = store.search_sessions_by_id(&query, limit, false) {
        for r in rows {
            let sid = r
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let p: Map<String, Value> = serde_json::from_value(json!({"snippet": "", "role": null,
                "source": r.get("source"), "model": r.get("model"), "session_started": r.get("started_at")}))
                .unwrap_or_default();
            add(&sid, p, &mut results);
        }
    }
    let sq = hermes_state::SearchQuery {
        query: query.clone(),
        limit: limit * 3,
        ..Default::default()
    };
    if let Ok(hits) = store.search_messages(&sq) {
        for h in hits {
            let sid = h
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let p: Map<String, Value> = serde_json::from_value(
                json!({"snippet": h.get("snippet").cloned().unwrap_or(json!("")),
                "role": h.get("role"), "source": h.get("source"), "model": h.get("model"),
                "session_started": h.get("session_started")}),
            )
            .unwrap_or_default();
            add(&sid, p, &mut results);
        }
    }
    json_response(200, json!({"results": results}), &[])
}

async fn stats(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let Some(store) = ro_store(&home) else {
        return json_response(
            200,
            json!({"total": 0, "active_store": 0, "archived": 0, "messages": 0, "by_source": {}}),
            &[],
        );
    };
    let count = |o: hermes_state::ListOptions| store.session_count(&o).unwrap_or(0);
    let total = count(hermes_state::ListOptions {
        include_archived: true,
        ..Default::default()
    });
    let active = count(hermes_state::ListOptions::default());
    let archived = count(hermes_state::ListOptions {
        archived_only: true,
        ..Default::default()
    });
    let by_source: Map<String, Value> = store
        .read(|c| {
            let mut s =
                c.prepare("SELECT COALESCE(source,''), COUNT(*) FROM sessions GROUP BY source")?;
            let rows = s
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .filter_map(Result::ok)
                .map(|(k, v)| (k, json!(v)))
                .collect();
            Ok(rows)
        })
        .unwrap_or_default();
    json_response(
        200,
        json!({"total": total, "active_store": active, "archived": archived,
            "messages": store.message_count(None).unwrap_or(0), "by_source": by_source}),
        &[],
    )
}

const EMPTY_SQL: &str = "FROM sessions s WHERE s.ended_at IS NOT NULL AND COALESCE(s.archived,0)=0 \
    AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id)";

async fn empty_count(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let count = ro_store(&home)
        .and_then(|s| {
            s.read(|c| {
                Ok(
                    c.query_row(&format!("SELECT COUNT(*) {EMPTY_SQL}"), [], |r| {
                        r.get::<_, i64>(0)
                    })?,
                )
            })
            .ok()
        })
        .unwrap_or(0);
    json_response(200, json!({"count": count}), &[])
}

async fn delete_empty(State(st): State<DashState>, Query(q): Q) -> Response {
    let home = ok_or_return!(destructive(&st, &q, None, "sessions empty delete"));
    match st
        .owner_rpc(&home, "sessions.delete_empty", json!({}))
        .await
    {
        Ok(v) => json_response(200, json!({"ok": true, "deleted": v["deleted"]}), &[]),
        Err(r) => r,
    }
}

async fn bulk_delete(State(st): State<DashState>, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let Some(ids) = b.get("ids").and_then(Value::as_array) else {
        return missing();
    };
    if ids.len() > 500 {
        return json_response(
            422,
            json!({"detail": [{"msg": "List should have at most 500 items"}]}),
            &[],
        );
    }
    let home = ok_or_return!(st.destructive_home(
        b.get("profile").and_then(Value::as_str),
        "sessions bulk delete"
    ));
    let ids: Vec<String> = ids
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    match st
        .owner_rpc(&home, "sessions.bulk_delete", json!({"ids": ids}))
        .await
    {
        Ok(v) => json_response(
            200,
            json!({"ok": true, "deleted": v["deleted"], "skipped_active": v["skipped_active"]}),
            &[],
        ),
        Err(r) => r,
    }
}

async fn prune(State(st): State<DashState>, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let Some(days) = b.get("older_than_days").and_then(Value::as_f64) else {
        return missing();
    };
    if days < 1.0 {
        return json_response(
            422,
            json!({"detail": [{"msg": "Input should be greater than or equal to 1"}]}),
            &[],
        );
    }
    let home = ok_or_return!(
        st.destructive_home(b.get("profile").and_then(Value::as_str), "sessions prune")
    );
    match st
        .owner_rpc(&home, "sessions.prune", json!({"older_than_days": days}))
        .await
    {
        Ok(v) => json_response(
            200,
            json!({"ok": true, "removed": v["removed"], "skipped_open": v["skipped_open"]}),
            &[],
        ),
        Err(r) => r,
    }
}

async fn detail_route(
    State(st): State<DashState>,
    Path(id): Path<String>,
    Query(q): Q,
) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let Some(store) = ro_store(&home) else {
        return detail(404, NOT_FOUND);
    };
    let sid = store.resolve_session_id(&id).ok().flatten().unwrap_or(id);
    match store.get_session(&sid) {
        Ok(Some(row)) => json_response(
            200,
            list_row(row, &profile_label(&home), hermes_core::now()),
            &[],
        ),
        _ => detail(404, NOT_FOUND),
    }
}

/// One stored row as the UI's `SessionMessage`.
pub fn message_row(r: &Map<String, Value>) -> Value {
    let mut m = Map::new();
    for k in [
        "id",
        "role",
        "content",
        "tool_calls",
        "tool_name",
        "tool_call_id",
        "timestamp",
        "reasoning",
    ] {
        if let Some(v) = r.get(k).filter(|v| !v.is_null() || k == "content") {
            m.insert(k.into(), v.clone());
        }
    }
    Value::Object(m)
}

async fn messages(State(st): State<DashState>, Path(id): Path<String>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let Some(store) = ro_store(&home) else {
        return detail(404, NOT_FOUND);
    };
    if !matches!(store.get_session(&id), Ok(Some(_))) {
        return detail(404, NOT_FOUND);
    }
    let resolved = store
        .resolve_resume_session_id(&id)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or(id);
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(500)
        .clamp(1, 500);
    let latest = q.get("order").map(String::as_str) != Some("oldest");
    let rows = store
        .get_messages(
            &resolved,
            &hermes_state::GetMessages {
                limit: Some(limit),
                latest,
                include_ancestors: true,
                ..Default::default()
            },
        )
        .unwrap_or_default();
    let msgs: Vec<Value> = rows.iter().map(message_row).collect();
    json_response(200, json!({"session_id": resolved, "messages": msgs}), &[])
}

async fn snapshot(State(st): State<DashState>, Path(id): Path<String>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let exists = ro_store(&home).is_some_and(|s| matches!(s.get_session(&id), Ok(Some(_))));
    let mut revision = 0;
    let mut generation = Value::Null;
    if exists
        && matches!(
            hermes_gateway::client::discover(&home),
            hermes_gateway::client::Discovery::Ready(_)
        )
        && let Ok(snap) = st
            .owner_rpc(
                &home,
                "session.resume",
                json!({"session_id": id, "omit_messages": true}),
            )
            .await
    {
        revision = snap["revision"].as_i64().unwrap_or(0);
        generation = snap["execution_generation"].clone();
    }
    json_response(
        200,
        json!({"session_id": id, "exists": exists, "runtime_revision": revision, "runtime_generation": generation, "project_id": null}),
        &[],
    )
}

async fn mutate(
    st: &DashState,
    home: &std::path::Path,
    id: &str,
    ident: &Map<String, Value>,
    op: &str,
    payload: Value,
) -> Response {
    let rid = ident.get("request_id").filter(|v| !v.is_null());
    let rev = ident.get("expected_revision").filter(|v| !v.is_null());
    let gen_ = ident.get("expected_generation").filter(|v| !v.is_null());
    if rid.is_none() && rev.is_none() && gen_.is_none() {
        return detail(409, "client_upgrade_required");
    }
    let (Some(rid), Some(rev)) = (rid, rev) else {
        return detail(409, "mutation_identity_required");
    };
    // Query-string ids arrive as strings; numeric ones go to the owner as ints.
    let num = |v: &Value| match v {
        Value::String(s) => s.parse::<i64>().map_or_else(|_| v.clone(), |n| json!(n)),
        v => v.clone(),
    };
    let mut params = json!({"session_id": id, "request_id": rid, "expected_revision": num(rev), "operation": op, "payload": payload});
    if let Some(g) = gen_ {
        params["expected_generation"] = num(g);
    }
    match st.owner_rpc(home, "session.mutate", params).await {
        Ok(Value::Object(m)) => {
            let mut out = Map::new();
            out.insert("ok".into(), json!(true));
            out.extend(m);
            json_response(200, Value::Object(out), &[])
        }
        Ok(_) => json_response(200, json!({"ok": true}), &[]),
        Err(r) => r,
    }
}

async fn patch(
    State(st): State<DashState>,
    Path(id): Path<String>,
    Query(q): Q,
    body: Bytes,
) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(scoped(&st, &q, Some(&b)));
    let Some(title) = b.get("title") else {
        return missing();
    };
    mutate(&st, &home, &id, &b, "rename", json!({"title": title})).await
}

async fn remove(State(st): State<DashState>, Path(id): Path<String>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let exists = ro_store(&home).is_some_and(|s| matches!(s.get_session(&id), Ok(Some(_))));
    if !exists {
        return json_response(200, json!({"ok": true, "already_absent": true}), &[]);
    }
    let ident: Map<String, Value> = q
        .iter()
        .filter(|(k, _)| {
            matches!(
                k.as_str(),
                "request_id" | "expected_revision" | "expected_generation"
            )
        })
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    mutate(&st, &home, &id, &ident, "delete", json!({})).await
}

async fn import(State(st): State<DashState>, body: Bytes) -> Response {
    let b = ok_or_return!(obj(&body));
    let home = ok_or_return!(st.scoped_home(b.get("profile").and_then(Value::as_str)));
    if b.get("request_id").is_none_or(Value::is_null)
        || b.get("expected_revision").is_none_or(Value::is_null)
    {
        return detail(409, "mutation_identity_required");
    }
    let Some(sessions) = b.get("sessions").and_then(Value::as_array) else {
        return missing();
    };
    // Shape each entry here; the owner performs every write.
    let (mut items, mut errors) = (Vec::new(), Vec::new());
    for (i, s) in sessions.iter().enumerate() {
        let Some(id) = s
            .get("id")
            .and_then(Value::as_str)
            .filter(|i| !i.is_empty() && !util::is_path_unsafe(i))
        else {
            errors.push(json!({"index": i, "error": "session id is required"}));
            continue;
        };
        let messages: Vec<Value> = s
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|m| {
                Value::Object(util::pick(
                    m,
                    &[
                        "role",
                        "content",
                        "tool_calls",
                        "tool_call_id",
                        "tool_name",
                        "reasoning",
                        "timestamp",
                    ],
                ))
            })
            .collect();
        let mut item = json!({"id": id, "source": s.get("source").and_then(Value::as_str).unwrap_or("import"),
            "model": s.get("model").and_then(Value::as_str), "title": s.get("title").and_then(Value::as_str),
            "messages": messages});
        if s.get("ended_at")
            .and_then(Value::as_f64)
            .is_some_and(|e| e > 0.0)
        {
            item["ended_at"] = s["ended_at"].clone();
            item["end_reason"] = json!(
                s.get("end_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("imported")
            );
        }
        items.push(item);
    }
    let mut v = ok_or_return!(
        st.owner_rpc(&home, "sessions.import", json!({"sessions": items}))
            .await
    );
    if let Some(e) = v["errors"].as_array() {
        errors.extend(e.iter().cloned());
    }
    v["ok"] = json!(errors.is_empty());
    v["errors"] = Value::Array(errors);
    json_response(200, v, &[])
}

async fn export(State(st): State<DashState>, Path(id): Path<String>, Query(q): Q) -> Response {
    let home = ok_or_return!(scoped(&st, &q, None));
    let Some(store) = ro_store(&home) else {
        return detail(404, NOT_FOUND);
    };
    let Ok(Some(mut row)) = store.get_session(&id) else {
        return detail(404, NOT_FOUND);
    };
    let msgs = store
        .get_messages(&id, &hermes_state::GetMessages::default())
        .unwrap_or_default();
    row.insert(
        "messages".into(),
        Value::Array(msgs.into_iter().map(Value::Object).collect()),
    );
    let body = serde_json::to_vec_pretty(&Value::Object(row)).unwrap_or_default();
    let safe: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    (
        [
            ("content-type", "application/json".to_string()),
            (
                "content-disposition",
                format!("attachment; filename=\"session-{safe}.json\""),
            ),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_window() {
        let now = 1000.0;
        let row = |v: Value| serde_json::from_value::<Map<String, Value>>(v).unwrap();
        assert!(is_active(&row(json!({"started_at": 900.0})), now));
        assert!(!is_active(&row(json!({"started_at": 600.0})), now));
        assert!(!is_active(
            &row(json!({"last_active": 999.0, "ended_at": 999.0})),
            now
        ));
        assert!(is_active(
            &row(json!({"started_at": 1.0, "last_active": 990.0})),
            now
        ));
    }
}
