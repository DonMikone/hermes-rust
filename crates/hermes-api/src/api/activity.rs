//! hermes-rs extensions on the API server (not in upstream): `/api/activity*` (live session
//! activity + pause state), `/api/approvals*` (open prompts across sessions) and `/api/pairing*`
//! (the dashboard's pairing actions for headless orchestrators).

use super::runs::receiver_stream;
use super::{ApiState, read_json_object, sse_response};
use crate::util::{self, err_code, json_response};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

const KEEPALIVE: Duration = Duration::from_secs(10);

/// GET /api/activity.
pub async fn snapshot(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    json_response(200, st.authority.activity_snapshot(), &[])
}

/// GET /api/activity/stream: `snapshot` first, then one frame per activity event (`event:` =
/// its type); a lagged consumer gets a fresh `snapshot` instead of the dropped events.
pub async fn stream(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let headers_out = st.sse_headers(&headers, &[]);
    // Subscribe before the snapshot so no event between the two is lost.
    let receivers = st.authority.subscribe_activity();
    let (ev_tx, mut ev_rx) = mpsc::channel::<Option<Value>>(256);
    for mut rx in receivers {
        let tx = ev_tx.clone();
        tokio::spawn(async move {
            loop {
                let item = match rx.recv().await {
                    Ok(v) => Some(v),
                    Err(RecvError::Lagged(_)) => None,
                    Err(RecvError::Closed) => return,
                };
                if tx.send(item).await.is_err() {
                    return;
                }
            }
        });
    }
    drop(ev_tx);
    let authority = st.authority.clone();
    let (tx, out) = mpsc::channel::<String>(64);
    tokio::spawn(async move {
        let snap = |a: &hermes_gateway::authority::Authority| {
            util::sse_frame(&a.activity_snapshot(), Some("snapshot"), None, true)
        };
        if tx.send(snap(&authority)).await.is_err() {
            return;
        }
        loop {
            let frame = match tokio::time::timeout(KEEPALIVE, ev_rx.recv()).await {
                Err(_) => ": keepalive\n\n".to_string(),
                Ok(None) => return,
                Ok(Some(None)) => snap(&authority),
                Ok(Some(Some(v))) => {
                    let ty = v["type"].as_str().unwrap_or("activity").to_string();
                    util::sse_frame(&v, Some(&ty), None, true)
                }
            };
            if tx.send(frame).await.is_err() {
                return;
            }
        }
    });
    sse_response(headers_out, receiver_stream(out))
}

/// POST /api/activity/interrupt `{"session_id"?: str}` → `{"interrupted": [ids]}`.
pub async fn interrupt(State(st): State<ApiState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let b = if body.is_empty() {
        serde_json::Map::new()
    } else {
        match read_json_object(&body) {
            Ok(b) => b,
            Err(r) => return r,
        }
    };
    let sid = match b.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return err_code("session_id must be a string", 400, "invalid_params"),
    };
    let ids = st.authority.interrupt_running(sid);
    json_response(200, json!({"interrupted": ids}), &[])
}

/// GET /api/approvals.
pub async fn approvals(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    json_response(
        200,
        json!({"object": "list", "data": st.authority.open_prompts()}),
        &[],
    )
}

/// POST /api/approvals/{prompt_id} `{"session_id", "choice"? | "answer"?}`.
pub async fn respond(
    State(st): State<ApiState>,
    headers: HeaderMap,
    Path(prompt_id): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    let b = match read_json_object(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let field = |k: &str| b.get(k).and_then(Value::as_str);
    let (Some(sid), Some(answer)) = (
        field("session_id"),
        field("choice").or_else(|| field("answer")),
    ) else {
        return err_code(
            "session_id and choice or answer are required",
            400,
            "invalid_params",
        );
    };
    match st.authority.respond_by_id(sid, &prompt_id, answer) {
        Ok(v) => json_response(200, v, &[]),
        Err(e) if e.message == "prompt_not_found" => {
            err_code("Prompt not found", 404, "prompt_not_found")
        }
        Err(e) => err_code(&e.message, 400, "invalid_params"),
    }
}

fn pairing_reply(r: Result<Value, hermes_gateway::pairing::HandlerError>) -> Response {
    match r {
        Ok(v) => json_response(200, v, &[]),
        Err((status, msg)) => {
            let code = match status {
                400 => "invalid_params",
                404 => "not_found",
                429 => "locked_out",
                _ => "server_error",
            };
            err_code(&msg, status, code)
        }
    }
}

/// GET /api/pairing.
pub async fn pairing(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    pairing_reply(hermes_gateway::pairing::list_json(&st.home))
}

/// POST /api/pairing/approve `{platform, code | request_id}`.
pub async fn pairing_approve(
    State(st): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    match read_json_object(&body) {
        Ok(b) => pairing_reply(hermes_gateway::pairing::approve(&st.home, &b)),
        Err(r) => r,
    }
}

/// POST /api/pairing/revoke `{platform, user_id}`.
pub async fn pairing_revoke(
    State(st): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    match read_json_object(&body) {
        Ok(b) => pairing_reply(hermes_gateway::pairing::revoke(&st.home, &b)),
        Err(r) => r,
    }
}

/// POST /api/pairing/clear-pending.
pub async fn pairing_clear(State(st): State<ApiState>, headers: HeaderMap) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    pairing_reply(hermes_gateway::pairing::clear_pending(&st.home))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{Harness, KEY, harness, sse_frames};
    use axum::body::Body;
    use axum::http::Request;
    use futures::StreamExt;
    use serde_json::{Value, json};
    use std::time::Duration;
    use tower::ServiceExt;

    async fn poll(h: &Harness, path: &str, ok: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..300 {
            let (_, v) = h.json("GET", path, None).await;
            if ok(&v) {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{path} never matched");
    }

    async fn run_status(h: &Harness, run_id: &str) -> Value {
        poll(h, &format!("/v1/runs/{run_id}"), |v| {
            ["completed", "failed", "cancelled", "interrupted"]
                .contains(&v["status"].as_str().unwrap_or(""))
        })
        .await
    }

    async fn start_run(h: &Harness, input: &str) -> String {
        let (s, v) = h
            .json("POST", "/v1/runs", Some(json!({"input": input})))
            .await;
        assert_eq!(s, 202);
        v["run_id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn snapshot_shows_current_tool_and_interrupt_ends_turn() {
        let h = harness().await;
        let run_id = start_run(&h, "toolwait").await;
        let snap = poll(&h, "/api/activity", |v| {
            v["sessions"][0]["current_tool"]["name"] == "terminal"
        })
        .await;
        assert_eq!(snap["object"], "hermes.activity");
        assert_eq!(snap["paused"]["engaged"], false);
        let row = &snap["sessions"][0];
        assert_eq!(row["running"], true);
        assert_eq!(row["execution_state"], "running");
        assert_eq!(row["current_tool"]["preview"], "sleep 60");
        assert!(row["current_tool"]["started_at"].as_f64().unwrap() > 0.0);
        assert!(row["last_event_at"].as_f64().unwrap() > 0.0);
        let sid = row["session_id"].as_str().unwrap().to_string();

        // An unknown session interrupts nothing; the running one is interrupted.
        let (s, v) = h
            .json(
                "POST",
                "/api/activity/interrupt",
                Some(json!({"session_id": "nope"})),
            )
            .await;
        assert_eq!((s, v), (200, json!({"interrupted": []})));
        let (s, v) = h
            .json("POST", "/api/activity/interrupt", Some(json!({})))
            .await;
        assert_eq!((s, v), (200, json!({"interrupted": [sid]})));
        assert_ne!(run_status(&h, &run_id).await["status"], "completed");
        let (_, snap) = h.json("GET", "/api/activity", None).await;
        assert_eq!(snap["sessions"][0]["running"], false);
        assert_eq!(snap["sessions"][0]["current_tool"], Value::Null);
    }

    #[tokio::test]
    async fn snapshot_reports_pause_sentinel() {
        let h = harness().await;
        hermes_core::estop::engage(h._dir.path(), Some("maintenance")).unwrap();
        let (_, v) = h.json("GET", "/api/activity", None).await;
        assert_eq!(v["paused"]["engaged"], true);
        assert_eq!(v["paused"]["reason"], "maintenance");
        assert!(v["paused"]["engaged_at"].is_string());
    }

    #[tokio::test]
    async fn activity_routes_require_auth() {
        let h = harness().await;
        for (m, p) in [
            ("GET", "/api/activity"),
            ("GET", "/api/activity/stream"),
            ("POST", "/api/activity/interrupt"),
            ("GET", "/api/approvals"),
            ("GET", "/api/pairing"),
        ] {
            let (s, _, _) = h
                .call(m, p, None, &[("authorization", "Bearer wrong-key-0000000")])
                .await;
            assert_eq!(s, 401, "{m} {p}");
        }
    }

    #[tokio::test]
    async fn stream_sends_snapshot_then_tool_start() {
        let h = harness().await;
        let req = Request::builder()
            .uri("/api/activity/stream")
            .header("authorization", format!("Bearer {KEY}"))
            .body(Body::empty())
            .unwrap();
        let resp = super::super::router(h.state.clone())
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let mut body = resp.into_body().into_data_stream();
        let mut seen: Vec<(Option<String>, Value)> = Vec::new();
        let first = body.next().await.unwrap().unwrap();
        seen.extend(sse_frames(&first));
        assert_eq!(seen[0].0.as_deref(), Some("snapshot"));
        assert_eq!(seen[0].1["sessions"], json!([]));
        start_run(&h, "tool").await;
        let found = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(chunk)) = body.next().await {
                for (ev, data) in sse_frames(&chunk) {
                    if ev.as_deref() == Some("tool.start") {
                        return data;
                    }
                }
            }
            panic!("stream ended");
        })
        .await
        .expect("tool.start frame");
        assert_eq!(found["type"], "tool.start");
        assert_eq!(found["payload"]["name"], "terminal");
        assert!(found["session_id"].is_string() && found["ts"].is_number());
    }

    #[tokio::test]
    async fn approvals_list_and_resolve() {
        let h = harness().await;
        let run_id = start_run(&h, "approve:rm -rf /tmp/x").await;
        let v = poll(&h, "/api/approvals", |v| {
            v["data"].as_array().is_some_and(|d| !d.is_empty())
        })
        .await;
        assert_eq!(v["object"], "list");
        let p = &v["data"][0];
        assert_eq!(p["kind"], "approval");
        assert_eq!(p["command"], "rm -rf /tmp/x");
        assert!(p["created_at"].as_f64().unwrap() > 0.0);
        assert!(p["platform"].is_string() && p["source"].is_string());
        let (pid, sid) = (
            p["prompt_id"].as_str().unwrap().to_string(),
            p["session_id"].as_str().unwrap().to_string(),
        );
        let path = format!("/api/approvals/{pid}");

        let (s, v) = h
            .json(
                "POST",
                &path,
                Some(json!({"session_id": sid, "choice": "maybe"})),
            )
            .await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (400, Some("invalid_params"))
        );
        let (s, v) = h.json("POST", &path, Some(json!({"choice": "once"}))).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (400, Some("invalid_params"))
        );
        let (s, v) = h
            .json(
                "POST",
                &path,
                Some(json!({"session_id": "nope", "choice": "once"})),
            )
            .await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (404, Some("prompt_not_found"))
        );
        let (s, v) = h
            .json(
                "POST",
                "/api/approvals/unknown",
                Some(json!({"session_id": sid, "choice": "once"})),
            )
            .await;
        assert_eq!(
            (s, v),
            (
                200,
                json!({"status": "already_resolved", "prompt_id": "unknown"})
            )
        );

        let (s, v) = h
            .json(
                "POST",
                &path,
                Some(json!({"session_id": sid, "choice": "once"})),
            )
            .await;
        assert_eq!(
            (s, v),
            (200, json!({"status": "resolved", "prompt_id": pid}))
        );
        // Answering the same prompt again is not an error.
        let (s, v) = h
            .json(
                "POST",
                &path,
                Some(json!({"session_id": sid, "choice": "deny"})),
            )
            .await;
        assert_eq!(
            (s, v),
            (200, json!({"status": "already_resolved", "prompt_id": pid}))
        );
        let st = run_status(&h, &run_id).await;
        assert_eq!(st["status"], "completed");
        // The first answer won; the late `deny` changed nothing.
        assert!(st.to_string().contains("approval:once"), "{st}");
        let (_, v) = h.json("GET", "/api/approvals", None).await;
        assert_eq!(v["data"], json!([]));
    }

    #[tokio::test]
    async fn pairing_approve_by_code() {
        let h = harness().await;
        let store = hermes_gateway::pairing::PairingStore::open(h._dir.path()).unwrap();
        let code = store
            .generate_code("telegram", "42", "alice")
            .unwrap()
            .unwrap();
        let (_, v) = h.json("GET", "/api/pairing", None).await;
        assert_eq!(v["pending"][0]["user_id"], "42");
        let body = json!({"platform": "Telegram", "code": code.to_lowercase()});
        let (s, v) = h
            .json("POST", "/api/pairing/approve", Some(body.clone()))
            .await;
        assert_eq!((s, v["ok"].as_bool()), (200, Some(true)));
        assert_eq!(v["user"]["user_id"], "42");
        let (_, v) = h.json("GET", "/api/pairing", None).await;
        assert_eq!(v["pending"], json!([]));
        assert_eq!(v["approved"].as_array().unwrap().len(), 1);
        // A used code is gone.
        let (s, v) = h.json("POST", "/api/pairing/approve", Some(body)).await;
        assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")));
        let (s, _) = h
            .json(
                "POST",
                "/api/pairing/approve",
                Some(json!({"platform": "telegram"})),
            )
            .await;
        assert_eq!(s, 400);
        let (s, v) = h
            .json(
                "POST",
                "/api/pairing/revoke",
                Some(json!({"platform": "telegram", "user_id": "42"})),
            )
            .await;
        assert_eq!((s, v), (200, json!({"ok": true})));
    }
}
