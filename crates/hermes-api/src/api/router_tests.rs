//! Router-level tests: translated Go `internal/apiserver` tests and upstream
//! `tests/gateway/test_api_server*.py` contract cases, against a real session authority.

use super::testing::{KEY, cfg, harness, harness_no_store, harness_with, sse_frames};
use serde_json::{Value, json};
use std::time::Duration;

async fn wait_run(h: &super::testing::Harness, run_id: &str) -> Value {
    for _ in 0..300 {
        let (_, s) = h.json("GET", &format!("/v1/runs/{run_id}"), None).await;
        if ["completed", "failed", "cancelled", "interrupted"]
            .contains(&s["status"].as_str().unwrap_or(""))
        {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("run {run_id} never settled");
}

async fn wait_status(h: &super::testing::Harness, run_id: &str, want: &str) -> Value {
    for _ in 0..300 {
        let (_, s) = h.json("GET", &format!("/v1/runs/{run_id}"), None).await;
        if s["status"] == want {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("run {run_id} never reached {want}");
}

// ── discovery ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn health_is_public_and_shaped() {
    let h = harness().await;
    let (s, hd, b) = h
        .call("GET", "/health", None, &[("authorization", "Bearer wrong")])
        .await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["status"], "ok");
    assert_eq!(v["platform"], "hermes-agent");
    assert_eq!(hd["x-frame-options"], "DENY");
    assert_eq!(
        hd["content-security-policy"],
        "default-src 'none'; frame-ancestors 'none'"
    );
}

#[tokio::test]
async fn bad_key_is_401_with_upstream_envelope() {
    let h = harness().await;
    let (s, _, b) = h
        .call(
            "GET",
            "/v1/models",
            None,
            &[("authorization", "Bearer nope")],
        )
        .await;
    assert_eq!(s, 401);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(
        v,
        json!({"error": {"message": "Invalid gateway API key (API_SERVER_KEY)", "type": "gateway_auth_error", "code": "gateway_auth_failed"}})
    );
}

#[tokio::test]
async fn models_and_capabilities_shapes() {
    let h = harness().await;
    let (_, m) = h.json("GET", "/v1/models", None).await;
    assert_eq!(m["object"], "list");
    let keys: Vec<&String> = m["data"][0].as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "id",
            "object",
            "created",
            "owned_by",
            "permission",
            "root",
            "parent"
        ]
    );
    let (_, c) = h.json("GET", "/v1/capabilities", None).await;
    assert_eq!(c["object"], "hermes.api_server.capabilities");
    assert_eq!(c["auth"], json!({"type": "bearer", "required": true}));
    assert_eq!(
        c["features"]["session_continuity_header"],
        "X-Hermes-Session-Id"
    );
    assert_eq!(
        c["endpoints"]["run_unknown_resolution"]["path"],
        "/v1/runs/{run_id}/resolve-unknown"
    );
    assert_eq!(
        c["endpoints"].as_object().unwrap().len(),
        super::info::CAPABILITY_ENDPOINTS.len()
    );
    let first: Vec<&String> = c["features"].as_object().unwrap().keys().take(6).collect();
    assert_eq!(
        first,
        [
            "chat_completions",
            "chat_completions_streaming",
            "responses_api",
            "responses_streaming",
            "run_submission",
            "runs_idempotency"
        ]
    );
}

#[tokio::test]
async fn toolsets_and_skills_lists() {
    let h = harness().await;
    let (s, t) = h.json("GET", "/v1/toolsets", None).await;
    assert_eq!(s, 200);
    assert_eq!(t["platform"], "api_server");
    let row = t["data"].as_array().unwrap().first().unwrap();
    let keys: Vec<&String> = row.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "name",
            "label",
            "description",
            "enabled",
            "configured",
            "tools"
        ]
    );
    let (s, sk) = h.json("GET", "/v1/skills", None).await;
    assert_eq!(s, 200);
    assert_eq!(sk["object"], "list");
}

#[tokio::test]
async fn model_options_shape() {
    let h = harness().await;
    let (s, v) = h.json("GET", "/api/model/options", None).await;
    assert_eq!(s, 200);
    assert!(v["providers"].is_array());
    assert!(v.get("model").is_some() && v.get("provider").is_some());
    let row = &v["providers"][0];
    for k in ["slug", "name", "is_current", "is_user_defined", "models"] {
        assert!(row.get(k).is_some(), "{k}");
    }
}

#[tokio::test]
async fn profile_prefix_mirrors_and_rejects() {
    let h = harness().await;
    let (s, _) = h.json("GET", "/p/default/v1/models", None).await;
    assert_eq!(s, 200);
    let (s, v) = h.json("GET", "/p/other/v1/models", None).await;
    assert_eq!(s, 404);
    assert_eq!(
        v,
        json!({"error": "Unknown or unconfigured profile", "code": "profile_unknown"})
    );
}

#[tokio::test]
async fn cors_rejects_unknown_origin_and_preflights_allowed() {
    let mut c = cfg();
    c.cors_origins = vec!["https://ok.example".into()];
    let h = harness_with(c).await;
    let (s, _, _) = h
        .call(
            "GET",
            "/health",
            None,
            &[("origin", "https://evil.example")],
        )
        .await;
    assert_eq!(s, 403);
    let (s, hd, _) = h
        .call(
            "OPTIONS",
            "/v1/models",
            None,
            &[("origin", "https://ok.example")],
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(hd["access-control-allow-origin"], "https://ok.example");
    assert_eq!(hd["vary"], "Origin");
}

#[tokio::test]
async fn oversized_body_is_413() {
    let h = harness().await;
    let (s, _, b) = h
        .call(
            "POST",
            "/v1/chat/completions",
            None,
            &[("content-length", "10000001")],
        )
        .await;
    assert_eq!(s, 413);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["error"]["code"], "body_too_large");
}

// ── chat completions ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn chat_completion_nonstream_shape_and_fingerprint_session() {
    let h = harness().await;
    let body = json!({"model": "hermes-agent", "messages": [{"role": "system", "content": "s"}, {"role": "user", "content": "hi"}]});
    let (s, hd, b) = h
        .call("POST", "/v1/chat/completions", Some(body.clone()), &[])
        .await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert!(v["id"].as_str().unwrap().starts_with("chatcmpl-"));
    assert_eq!(v["id"].as_str().unwrap().len(), "chatcmpl-".len() + 29);
    assert_eq!(v["object"], "chat.completion");
    assert_eq!(
        v["choices"][0]["message"],
        json!({"role": "assistant", "content": "Echo: hi"})
    );
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(
        v["usage"],
        json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5})
    );
    let sid = hd["x-hermes-session-id"].to_str().unwrap().to_string();
    assert_eq!(sid, crate::util::derive_chat_session_id(Some("s"), "hi"));
    // A follow-up with the same opening keys the same session (Open WebUI shape).
    let body2 = json!({"messages": [{"role": "system", "content": "s"}, {"role": "user", "content": "hi"},
        {"role": "assistant", "content": "Echo: hi"}, {"role": "user", "content": "again"}]});
    let (_, hd2, _) = h
        .call("POST", "/v1/chat/completions", Some(body2), &[])
        .await;
    assert_eq!(hd2["x-hermes-session-id"].to_str().unwrap(), sid);
    let store = h.authority.store.as_ref().unwrap();
    assert_eq!(store.message_count(Some(&sid)).unwrap(), 4);
}

#[tokio::test]
async fn chat_completion_seeds_body_history_once() {
    let h = harness().await;
    let body = json!({"messages": [{"role": "user", "content": "first"}, {"role": "assistant", "content": "prior"}, {"role": "user", "content": "now"}]});
    let (_, hd, _) = h
        .call("POST", "/v1/chat/completions", Some(body), &[])
        .await;
    let sid = hd["x-hermes-session-id"].to_str().unwrap().to_string();
    let store = h.authority.store.as_ref().unwrap();
    // 2 seeded + user + assistant.
    assert_eq!(store.message_count(Some(&sid)).unwrap(), 4);
}

#[tokio::test]
async fn chat_completion_validation() {
    let h = harness().await;
    let (s, _, b) = h.call("POST", "/v1/chat/completions", None, &[]).await;
    assert_eq!(s, 400);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["error"]["message"], "Invalid JSON in request body");
    let (s, v) = h
        .json(
            "POST",
            "/v1/chat/completions",
            Some(json!({"messages": []})),
        )
        .await;
    assert_eq!(
        (s, v),
        (
            400,
            json!({"error": {"message": "Missing or invalid 'messages' field", "type": "invalid_request_error"}})
        )
    );
    let (s, v) = h
        .json(
            "POST",
            "/v1/chat/completions",
            Some(json!({"messages": [{"role": "user", "content": "  "}]})),
        )
        .await;
    assert_eq!(s, 400);
    assert_eq!(v["error"]["message"], "No user message found in messages");
    let (s, v) = h
        .json("POST", "/v1/chat/completions", Some(json!({"messages": [{"role": "user", "content": [{"type": "input_file", "file_id": "x"}]}]})))
        .await;
    assert_eq!(s, 400);
    assert_eq!(v["error"]["param"], "messages[0].content");
    assert_eq!(v["error"]["code"], "unsupported_content_type");
    let (s, _, b) = h
        .call(
            "POST",
            "/v1/chat/completions",
            Some(json!({"messages": [{"role": "user", "content": "x"}]})),
            &[("x-hermes-session-id", "../etc")],
        )
        .await;
    assert_eq!(s, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["error"]["message"],
        "Invalid session ID"
    );
}

#[tokio::test]
async fn chat_completion_session_header_continues() {
    let h = harness().await;
    let (_, hd, _) = h
        .call(
            "POST",
            "/v1/chat/completions",
            Some(json!({"messages": [{"role": "user", "content": "a"}]})),
            &[("x-hermes-session-id", "my-session")],
        )
        .await;
    assert_eq!(hd["x-hermes-session-id"], "my-session");
    let store = h.authority.store.as_ref().unwrap();
    assert_eq!(store.message_count(Some("my-session")).unwrap(), 2);
}

#[tokio::test]
async fn chat_completion_failure_is_502() {
    let h = harness().await;
    let (s, v) = h
        .json(
            "POST",
            "/v1/chat/completions",
            Some(json!({"messages": [{"role": "user", "content": "fail"}]})),
        )
        .await;
    assert_eq!(s, 502);
    assert_eq!(v["error"]["code"], "agent_incomplete");
    assert_eq!(v["error"]["message"], "boom");
    assert_eq!(
        v["error"]["hermes"],
        json!({"completed": false, "partial": false, "failed": true})
    );
}

#[tokio::test]
async fn chat_completion_stream_frames() {
    let h = harness().await;
    let (s, hd, b) = h
        .call(
            "POST",
            "/v1/chat/completions",
            Some(json!({"stream": "true", "messages": [{"role": "user", "content": "tool"}]})),
            &[],
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(hd["content-type"], "text/event-stream");
    let raw = String::from_utf8_lossy(&b).to_string();
    assert!(raw.ends_with("data: [DONE]\n\n"));
    let frames = sse_frames(&b);
    assert_eq!(
        frames[0].1["choices"][0]["delta"],
        json!({"role": "assistant"})
    );
    let progress: Vec<&Value> = frames
        .iter()
        .filter(|(e, _)| e.as_deref() == Some("hermes.tool.progress"))
        .map(|(_, d)| d)
        .collect();
    assert_eq!(progress[0]["status"], "running");
    assert_eq!(progress[0]["toolCallId"], "call_1");
    assert_eq!(
        progress[1],
        &json!({"tool": "terminal", "toolCallId": "call_1", "status": "completed"})
    );
    let fin = &frames[frames.len() - 2].1;
    assert_eq!(fin["choices"][0]["finish_reason"], "stop");
    assert_eq!(fin["usage"]["total_tokens"], 5);
}

#[tokio::test]
async fn chat_completion_stream_reasoning_content() {
    let h = harness().await;
    let (_, _, b) = h
        .call(
            "POST",
            "/v1/chat/completions",
            Some(json!({"stream": true, "messages": [{"role": "user", "content": "reason"}]})),
            &[],
        )
        .await;
    let frames = sse_frames(&b);
    assert!(
        frames
            .iter()
            .any(|(_, d)| d["choices"][0]["delta"]["reasoning_content"] == "thinking")
    );
}

#[tokio::test]
async fn concurrency_cap_is_429() {
    let mut c = cfg();
    c.max_concurrent_runs = 1;
    let h = harness_with(c).await;
    let _slot = h.state.reserve().ok().unwrap();
    let (s, hd, b) = h
        .call(
            "POST",
            "/v1/chat/completions",
            Some(json!({"messages": [{"role": "user", "content": "x"}]})),
            &[],
        )
        .await;
    assert_eq!(s, 429);
    assert_eq!(hd["retry-after"], "1");
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["error"]["message"], "Too many concurrent runs (max 1)");
    assert_eq!(v["error"]["type"], "rate_limit_error");
}

// ── responses ────────────────────────────────────────────────────────────────────────────

/// Go `TestResponsesCreateGetDelete`.
#[tokio::test]
async fn responses_create_get_delete() {
    let h = harness().await;
    let (s, v) = h
        .json("POST", "/v1/responses", Some(json!({"input": "hi"})))
        .await;
    assert_eq!(s, 200);
    let id = v["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("resp_") && id.len() == 33);
    assert_eq!(v["object"], "response");
    assert_eq!(v["status"], "completed");
    assert_eq!(
        v["output"].as_array().unwrap().last().unwrap(),
        &super::responses::message_item("Echo: hi")
    );
    assert_eq!(
        v["usage"],
        json!({"input_tokens": 3, "output_tokens": 2, "total_tokens": 5})
    );
    let (s, got) = h.json("GET", &format!("/v1/responses/{id}"), None).await;
    assert_eq!((s, &got), (200, &v));
    let (s, d) = h.json("DELETE", &format!("/v1/responses/{id}"), None).await;
    assert_eq!(
        (s, d),
        (
            200,
            json!({"id": id, "object": "response", "deleted": true})
        )
    );
    let (s, nf) = h.json("GET", &format!("/v1/responses/{id}"), None).await;
    assert_eq!(s, 404);
    assert_eq!(nf["error"]["message"], format!("Response not found: {id}"));
}

/// Go `TestResponsesToolOutputItems`.
#[tokio::test]
async fn responses_tool_output_items() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/responses", Some(json!({"input": "tool"})))
        .await;
    let types: Vec<&str> = v["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["function_call", "function_call_output", "message"]);
    assert_eq!(v["output"][0]["call_id"], "call_1");
    assert_eq!(v["output"][1]["output"], "file.txt");
}

/// Go `TestResponsesValidation`.
#[tokio::test]
async fn responses_validation() {
    let h = harness().await;
    let (s, v) = h.json("POST", "/v1/responses", Some(json!({}))).await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (400, Some("Missing 'input' field"))
    );
    let (s, v) = h
        .json("POST", "/v1/responses", Some(json!({"input": 5})))
        .await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (400, Some("'input' must be a string or array"))
    );
    let (s, v) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"input": "x", "conversation": "c", "previous_response_id": "r"})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (
            400,
            Some("Cannot use both 'conversation' and 'previous_response_id'")
        )
    );
    let (s, v) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"input": "x", "previous_response_id": "resp_missing"})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (404, Some("Previous response not found: resp_missing"))
    );
    let (s, v) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"input": [{"type": "reasoning"}]})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (400, Some("No user message found in input"))
    );
}

/// Go `TestResponsesChaining` + `TestResponsesConversationName`.
#[tokio::test]
async fn responses_chaining_and_conversations() {
    let h = harness().await;
    let (_, a) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"input": "one", "instructions": "be brief"})),
        )
        .await;
    let (_, b) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"input": "two", "previous_response_id": a["id"]})),
        )
        .await;
    let stored = h.state.responses.get(b["id"].as_str().unwrap()).unwrap();
    let hist: Vec<&str> = stored["conversation_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(hist, ["one", "Echo: one", "two", "Echo: two"]);
    assert_eq!(stored["instructions"], "be brief");
    let sa = h.state.responses.get(a["id"].as_str().unwrap()).unwrap()["session_id"].clone();
    assert_eq!(stored["session_id"], sa, "a chain continues its session");
    let (_, c1) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"input": "x", "conversation": "conv"})),
        )
        .await;
    assert_eq!(
        h.state.responses.get_conversation("conv").as_deref(),
        c1["id"].as_str()
    );
    let (_, c2) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"input": "y", "conversation": "conv"})),
        )
        .await;
    assert_eq!(
        h.state.responses.get_conversation("conv").as_deref(),
        c2["id"].as_str()
    );
    let st2 = h.state.responses.get(c2["id"].as_str().unwrap()).unwrap();
    assert_eq!(st2["conversation_history"].as_array().unwrap().len(), 4);
}

/// Go `TestResponsesStoreFalseAndTruncation`.
#[tokio::test]
async fn responses_store_false() {
    let h = harness().await;
    let (_, v) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"input": "x", "store": "false"})),
        )
        .await;
    let (s, _) = h
        .json(
            "GET",
            &format!("/v1/responses/{}", v["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(s, 404);
}

/// Go `TestResponsesFailedAndIncomplete`.
#[tokio::test]
async fn responses_failed() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/responses", Some(json!({"input": "fail"})))
        .await;
    assert_eq!(v["status"], "failed");
    assert_eq!(
        v["error"],
        json!({"code": "agent_error", "message": "boom"})
    );
    assert_eq!(v["output"][0], super::responses::message_item("boom"));
}

/// Go `TestResponsesStream`.
#[tokio::test]
async fn responses_stream_events() {
    let h = harness().await;
    let (_, _, b) = h
        .call(
            "POST",
            "/v1/responses",
            Some(json!({"input": "tool", "stream": true})),
            &[],
        )
        .await;
    let frames = sse_frames(&b);
    let names: Vec<&str> = frames
        .iter()
        .map(|(e, _)| e.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(names[0], "response.created");
    assert_eq!(*names.last().unwrap(), "response.completed");
    assert!(names.contains(&"response.output_text.delta"));
    let seqs: Vec<u64> = frames
        .iter()
        .map(|(_, d)| d["sequence_number"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, (0..frames.len() as u64).collect::<Vec<_>>());
    let done = &frames.last().unwrap().1["response"];
    let types: Vec<&str> = done["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["function_call", "function_call_output", "message"]);
    let id = done["id"].as_str().unwrap();
    let (s, got) = h.json("GET", &format!("/v1/responses/{id}"), None).await;
    assert_eq!(s, 200);
    assert_eq!(got["status"], "completed");
}

/// Go `TestResponsesStreamFailure`.
#[tokio::test]
async fn responses_stream_failure() {
    let h = harness().await;
    let (_, _, b) = h
        .call(
            "POST",
            "/v1/responses",
            Some(json!({"input": "fail", "stream": true})),
            &[],
        )
        .await;
    let frames = sse_frames(&b);
    let (ev, d) = frames.last().unwrap();
    assert_eq!(ev.as_deref(), Some("response.failed"));
    assert_eq!(
        d["response"]["error"],
        json!({"message": "boom", "type": "server_error"})
    );
}

#[tokio::test]
async fn responses_idempotency_replay_and_conflict() {
    let h = harness().await;
    let (s1, _, b1) = h
        .call(
            "POST",
            "/v1/responses",
            Some(json!({"input": "x"})),
            &[("idempotency-key", "k1")],
        )
        .await;
    let (s2, _, b2) = h
        .call(
            "POST",
            "/v1/responses",
            Some(json!({"input": "x"})),
            &[("idempotency-key", "k1")],
        )
        .await;
    assert_eq!((s1, s2), (200, 200));
    assert_eq!(b1, b2);
    let v: Value = serde_json::from_slice(&b1).unwrap();
    assert_eq!(
        v["id"],
        super::responses::durable_response_id(&format!("idem:{}:k1", h.state.idempotency_scope()))
    );
    let (s3, _, b3) = h
        .call(
            "POST",
            "/v1/responses",
            Some(json!({"input": "other"})),
            &[("idempotency-key", "k1")],
        )
        .await;
    assert_eq!(s3, 409);
    assert_eq!(
        serde_json::from_slice::<Value>(&b3).unwrap()["error"]["code"],
        "admission_conflict"
    );
    // Streaming replay of the settled record: created + terminal.
    let (_, _, b4) = h
        .call(
            "POST",
            "/v1/responses",
            Some(json!({"input": "x", "stream": true})),
            &[("idempotency-key", "k1")],
        )
        .await;
    let names: Vec<String> = sse_frames(&b4)
        .into_iter()
        .map(|(e, _)| e.unwrap())
        .collect();
    assert_eq!(names, ["response.created", "response.completed"]);
}

// ── runs ─────────────────────────────────────────────────────────────────────────────────

/// Go `TestRunsLifecycle`.
#[tokio::test]
async fn runs_lifecycle() {
    let h = harness().await;
    let (s, v) = h
        .json("POST", "/v1/runs", Some(json!({"input": "hello"})))
        .await;
    assert_eq!(s, 202);
    assert_eq!(v["status"], "started");
    assert_eq!(v["replayed"], false);
    let run_id = v["run_id"].as_str().unwrap().to_string();
    let st = wait_run(&h, &run_id).await;
    assert_eq!(st["object"], "hermes.run");
    assert_eq!(st["status"], "completed");
    assert_eq!(st["output"], "Echo: hello");
    assert_eq!(st["session_id"], run_id);
    let (_, _, b) = h
        .call("GET", &format!("/v1/runs/{run_id}/events"), None, &[])
        .await;
    let raw = String::from_utf8_lossy(&b).to_string();
    assert!(raw.starts_with(": open\n\n"));
    assert!(raw.ends_with(": stream closed\n\n"));
    let frames = sse_frames(&b);
    let names: Vec<&str> = frames
        .iter()
        .map(|(_, d)| d["event"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["message.delta", "message.delta", "run.completed"]);
    assert_eq!(frames[0].1["seq"], 0);
    let done = &frames[2].1;
    assert_eq!(done["output"], "Echo: hello");
    assert_eq!(done["completed"], true);
    let keys: Vec<&String> = done.as_object().unwrap().keys().take(3).collect();
    assert_eq!(keys, ["event", "run_id", "timestamp"]);
}

/// Go `TestRunsReplayAndTruncation`.
#[tokio::test]
async fn runs_replay_from_last_seq() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/runs", Some(json!({"input": "hello"})))
        .await;
    let run_id = v["run_id"].as_str().unwrap().to_string();
    wait_run(&h, &run_id).await;
    let (_, _, b) = h
        .call(
            "GET",
            &format!("/v1/runs/{run_id}/events?last_seq=1"),
            None,
            &[],
        )
        .await;
    let frames = sse_frames(&b);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].1["event"], "run.completed");
    let (_, _, b) = h
        .call(
            "GET",
            &format!("/v1/runs/{run_id}/events"),
            None,
            &[("last-event-id", "0")],
        )
        .await;
    assert_eq!(sse_frames(&b).len(), 2);
}

/// Go `TestRunsValidation`.
#[tokio::test]
async fn runs_validation() {
    let h = harness().await;
    let (s, v) = h.json("POST", "/v1/runs", Some(json!({}))).await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (400, Some("Missing 'input' field"))
    );
    let (s, v) = h
        .json(
            "POST",
            "/v1/runs",
            Some(json!({"input": [{"role": "user"}]})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (400, Some("No user message found in input"))
    );
    let (s, _, b) = h.call("POST", "/v1/runs", None, &[]).await;
    assert_eq!(s, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["error"]["message"],
        "Invalid JSON"
    );
    let (s, v) = h.json("GET", "/v1/runs/run_missing", None).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (404, Some("run_not_found"))
    );
    let (s, _, b) = h
        .call(
            "POST",
            "/v1/runs",
            Some(json!({"input": "x"})),
            &[("idempotency-key", "bad key")],
        )
        .await;
    assert_eq!(s, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["error"]["code"],
        "invalid_idempotency_key"
    );
}

/// Go `TestRunsHistorySources`: `conversation_history` seeds a fresh run session.
#[tokio::test]
async fn runs_history_sources() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/runs", Some(json!({"input": "now", "conversation_history": [{"role": "user", "content": "before"}, {"role": "assistant", "content": "ok"}]})))
        .await;
    let run_id = v["run_id"].as_str().unwrap().to_string();
    wait_run(&h, &run_id).await;
    let store = h.authority.store.as_ref().unwrap();
    assert_eq!(store.message_count(Some(&run_id)).unwrap(), 4);
    let (s, v) = h
        .json(
            "POST",
            "/v1/runs",
            Some(json!({"input": "x", "conversation_history": "nope"})),
        )
        .await;
    assert_eq!(s, 400);
    assert_eq!(
        v["error"]["message"],
        "'conversation_history' must be an array of message objects"
    );
}

/// Go `TestRunsStop`.
#[tokio::test]
async fn runs_stop() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/runs", Some(json!({"input": "slow"})))
        .await;
    let run_id = v["run_id"].as_str().unwrap().to_string();
    wait_status(&h, &run_id, "running").await;
    let (s, stop) = h
        .json("POST", &format!("/v1/runs/{run_id}/stop"), None)
        .await;
    assert_eq!(s, 200);
    assert_eq!(stop["status"], "stopping");
    let st = wait_run(&h, &run_id).await;
    assert_eq!(st["status"], "cancelled");
    assert_eq!(st["interrupted"], true);
    // A second stop on a terminal run returns its status.
    let (s, again) = h
        .json("POST", &format!("/v1/runs/{run_id}/stop"), None)
        .await;
    assert_eq!((s, again["status"].as_str()), (200, Some("cancelled")));
}

/// Go `TestRunsFailures`.
#[tokio::test]
async fn runs_failures() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/runs", Some(json!({"input": "fail"})))
        .await;
    let st = wait_run(&h, v["run_id"].as_str().unwrap()).await;
    assert_eq!(st["status"], "failed");
    assert_eq!(st["error"], "boom");
}

#[tokio::test]
async fn runs_approval_round_trip() {
    let h = harness().await;
    let (_, v) = h
        .json(
            "POST",
            "/v1/runs",
            Some(json!({"input": "approve:rm -rf /tmp/x"})),
        )
        .await;
    let run_id = v["run_id"].as_str().unwrap().to_string();
    let st = wait_status(&h, &run_id, "waiting_for_approval").await;
    let approval = &st["approval"];
    assert_eq!(approval["event"], "approval.request");
    assert_eq!(approval["kind"], "approval");
    assert_eq!(
        approval["choices"],
        json!(["once", "deny", "session", "always"])
    );
    let prompt_id = st["pending_controls"][0]["prompt_id"]
        .as_str()
        .unwrap()
        .to_string();
    let generation = st["execution_generation"].as_i64().unwrap();
    // Wrong key set → invalid_params 400.
    let (s, v) = h
        .json(
            "POST",
            &format!("/v1/runs/{run_id}/approval"),
            Some(json!({"choice": "once"})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_params"))
    );
    // Stale generation → 409.
    let (s, v) = h
        .json("POST", &format!("/v1/runs/{run_id}/approval"), Some(json!({"request_id": prompt_id, "execution_generation": generation + 5, "choice": "once"})))
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("stale_generation"))
    );
    let (s, v) = h
        .json("POST", &format!("/v1/runs/{run_id}/approval"), Some(json!({"request_id": prompt_id, "execution_generation": generation, "choice": "once"})))
        .await;
    assert_eq!(s, 200);
    assert_eq!(
        v,
        json!({"run_id": run_id, "status": "resolved", "prompt_id": prompt_id})
    );
    let st = wait_run(&h, &run_id).await;
    assert_eq!(st["output"], "approval:once");
}

#[tokio::test]
async fn runs_idempotency_replay_and_conflict() {
    let h = harness().await;
    let (s, _, b) = h
        .call(
            "POST",
            "/v1/runs",
            Some(json!({"input": "x"})),
            &[("idempotency-key", "abc")],
        )
        .await;
    assert_eq!(s, 202);
    let first: Value = serde_json::from_slice(&b).unwrap();
    let (s, hd, b) = h
        .call(
            "POST",
            "/v1/runs",
            Some(json!({"input": "x"})),
            &[("idempotency-key", "abc")],
        )
        .await;
    assert_eq!(s, 202);
    assert_eq!(hd["idempotency-replayed"], "true");
    let again: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(again["run_id"], first["run_id"]);
    assert_eq!(again["replayed"], true);
    let (s, v) = {
        let (s, _, b) = h
            .call(
                "POST",
                "/v1/runs",
                Some(json!({"input": "y"})),
                &[("idempotency-key", "abc")],
            )
            .await;
        (s, serde_json::from_slice::<Value>(&b).unwrap())
    };
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("idempotency_key_conflict"))
    );
}

#[tokio::test]
async fn runs_steer_refused_when_not_running() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/runs", Some(json!({"input": "x"})))
        .await;
    let run_id = v["run_id"].as_str().unwrap().to_string();
    wait_run(&h, &run_id).await;
    let (s, v) = h
        .json(
            "POST",
            &format!("/v1/runs/{run_id}/steer"),
            Some(json!({"text": "go"})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("run_not_accepting_steer"))
    );
}

#[tokio::test]
async fn runs_steer_accepted_while_running() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/runs", Some(json!({"input": "slow"})))
        .await;
    let run_id = v["run_id"].as_str().unwrap().to_string();
    wait_status(&h, &run_id, "running").await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let (s, v) = h
        .json("POST", &format!("/v1/runs/{run_id}/steer"), Some(json!({})))
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_steer_input"))
    );
    let (s, v) = h
        .json(
            "POST",
            &format!("/v1/runs/{run_id}/steer"),
            Some(json!({"input": "go left"})),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(
        v,
        json!({"object": "hermes.run.steer", "run_id": run_id, "accepted": true})
    );
    h.json("POST", &format!("/v1/runs/{run_id}/stop"), None)
        .await;
    wait_run(&h, &run_id).await;
}

#[tokio::test]
async fn runs_resolve_unknown_validates_body() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/runs", Some(json!({"input": "x"})))
        .await;
    let run_id = v["run_id"].as_str().unwrap().to_string();
    wait_run(&h, &run_id).await;
    let (s, v) = h
        .json(
            "POST",
            &format!("/v1/runs/{run_id}/resolve-unknown"),
            Some(json!({"x": 1})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_params"))
    );
    let (s, v) = h
        .json(
            "POST",
            &format!("/v1/runs/{run_id}/resolve-unknown"),
            Some(json!({"admission_id": "nope", "execution_generation": 1})),
        )
        .await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("not_found")));
}

// ── sessions ─────────────────────────────────────────────────────────────────────────────

/// Go `TestSessionsCreateAndGet`.
#[tokio::test]
async fn sessions_create_and_get() {
    let h = harness().await;
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions",
            Some(json!({"id": "s1", "title": "Hello", "source": "browser"})),
        )
        .await;
    assert_eq!(s, 201);
    assert_eq!(v["object"], "hermes.session");
    assert_eq!(v["session"]["id"], "s1");
    assert_eq!(v["session"]["source"], "hermes_browser");
    assert_eq!(v["session"]["title"], "Hello");
    let (s, v) = h
        .json("POST", "/api/sessions", Some(json!({"id": "s1"})))
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("session_exists"))
    );
    let (s, v) = h.json("GET", "/api/sessions/s1", None).await;
    assert_eq!(s, 200);
    assert_eq!(v["session"]["has_system_prompt"], false);
    let (s, v) = h.json("GET", "/api/sessions/nope", None).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (404, Some("session_not_found"))
    );
    let (s, v) = h
        .json("POST", "/api/sessions", Some(json!({"id": "a/b"})))
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_session_id"))
    );
    let (s, v) = h
        .json("POST", "/api/sessions", Some(json!({"system_prompt": 5})))
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_system_prompt"))
    );
}

/// Go `TestSessionsPatch`.
#[tokio::test]
async fn sessions_patch() {
    let h = harness().await;
    h.json("POST", "/api/sessions", Some(json!({"id": "s1"})))
        .await;
    let (s, v) = h
        .json(
            "PATCH",
            "/api/sessions/s1",
            Some(json!({"title": "New", "pinned": true})),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(v["session"]["title"], "New");
    assert_eq!(v["session"]["pinned"], true);
    let (s, v) = h
        .json(
            "PATCH",
            "/api/sessions/s1",
            Some(json!({"bogus": 1, "alpha": 2})),
        )
        .await;
    assert_eq!(s, 400);
    assert_eq!(
        v["error"]["message"],
        "Unsupported session fields: alpha, bogus"
    );
    let (s, v) = h
        .json("PATCH", "/api/sessions/s1", Some(json!({"pinned": "yes"})))
        .await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (400, Some("'pinned' must be a boolean"))
    );
}

/// Go `TestSessionsListAndDelete`.
#[tokio::test]
async fn sessions_list_and_delete() {
    let h = harness().await;
    for id in ["a", "b", "c"] {
        h.json("POST", "/api/sessions", Some(json!({"id": id})))
            .await;
    }
    let (s, v) = h.json("GET", "/api/sessions?limit=2", None).await;
    assert_eq!(s, 200);
    assert_eq!(v["object"], "list");
    assert_eq!(v["limit"], 2);
    assert_eq!(v["has_more"], true);
    let (s, v) = h.json("DELETE", "/api/sessions/b", None).await;
    assert_eq!(s, 200);
    assert_eq!(
        v,
        json!({"object": "hermes.session.deleted", "id": "b", "deleted": true})
    );
    let (s, _) = h.json("GET", "/api/sessions/b", None).await;
    assert_eq!(s, 404);
}

/// Go `TestSessionsDeleteRefusesActiveTurn`.
#[tokio::test]
async fn sessions_delete_refuses_active_turn() {
    let h = harness().await;
    h.json("POST", "/api/sessions", Some(json!({"id": "busy"})))
        .await;
    let h2 = h.state.clone();
    let chat = tokio::spawn(async move {
        let t = super::turn::start(
            &h2.authority,
            super::turn::TurnSpec {
                session_id: "busy".into(),
                text: "slow".into(),
                request_id: "r".into(),
                ..Default::default()
            },
        )
        .unwrap();
        (t.live.clone(), t)
    });
    let (live, t) = chat.await.unwrap();
    for _ in 0..100 {
        if h.authority.handle_running(&live) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (s, v) = h.json("DELETE", "/api/sessions/busy", None).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("session_active_turn"))
    );
    super::turn::interrupt(&h.authority, &live, "x");
    t.finish_quiet().await;
}

/// Go `TestSessionsMessages`.
#[tokio::test]
async fn sessions_messages() {
    let h = harness().await;
    h.json("POST", "/api/sessions", Some(json!({"id": "m"})))
        .await;
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions/m/chat",
            Some(json!({"message": "hello"})),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(v["object"], "hermes.session.chat.completion");
    assert_eq!(v["status"], "completed");
    assert_eq!(
        v["message"],
        json!({"role": "assistant", "content": "Echo: hello"})
    );
    let (s, v) = h.json("GET", "/api/sessions/m/messages", None).await;
    assert_eq!(s, 200);
    assert_eq!(v["session_id"], "m");
    let roles: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant"]);
    assert_eq!(v["pagination"]["order"], "latest");
    assert_eq!(v["pagination"]["has_more"], false);
    let (s, v) = h
        .json("GET", "/api/sessions/m/messages?order=sideways", None)
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_pagination"))
    );
    let (s, v) = h
        .json("GET", "/api/sessions/m/messages?limit=1&order=oldest", None)
        .await;
    assert_eq!(s, 200);
    assert_eq!(v["data"][0]["role"], "user");
    assert!(v["pagination"].get("has_more").is_none());
}

/// Go `TestSessionsFork`.
#[tokio::test]
async fn sessions_fork() {
    let h = harness().await;
    h.json(
        "POST",
        "/api/sessions",
        Some(json!({"id": "src", "title": "Base"})),
    )
    .await;
    h.json(
        "POST",
        "/api/sessions/src/chat",
        Some(json!({"message": "x"})),
    )
    .await;
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions/src/fork",
            Some(json!({"id": "child"})),
        )
        .await;
    assert_eq!(s, 201);
    assert_eq!(v["session"]["id"], "child");
    assert_eq!(v["session"]["parent_session_id"], "src");
    assert_eq!(v["session"]["title"], "Base #2");
    let store = h.authority.store.as_ref().unwrap();
    assert_eq!(store.message_count(Some("child")).unwrap(), 2);
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions/src/fork",
            Some(json!({"id": "child"})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("session_exists"))
    );
}

/// Go `TestSessionChatValidation`.
#[tokio::test]
async fn session_chat_validation() {
    let h = harness().await;
    h.json("POST", "/api/sessions", Some(json!({"id": "v"})))
        .await;
    let (s, v) = h
        .json("POST", "/api/sessions/v/chat", Some(json!({})))
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("missing_message"))
    );
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions/v/chat",
            Some(json!({"message": "x", "system_message": 3})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_system_message"))
    );
    let (s, _) = h
        .json(
            "POST",
            "/api/sessions/zz/chat",
            Some(json!({"message": "x"})),
        )
        .await;
    assert_eq!(s, 404);
}

/// Go `TestSessionChatStream`.
#[tokio::test]
async fn session_chat_stream() {
    let h = harness().await;
    h.json("POST", "/api/sessions", Some(json!({"id": "st"})))
        .await;
    let (s, _, b) = h
        .call(
            "POST",
            "/api/sessions/st/chat/stream",
            Some(json!({"message": "tool"})),
            &[],
        )
        .await;
    assert_eq!(s, 200);
    let frames = sse_frames(&b);
    let names: Vec<&str> = frames.iter().map(|(e, _)| e.as_deref().unwrap()).collect();
    assert_eq!(
        names,
        [
            "run.started",
            "message.started",
            "tool.started",
            "tool.completed",
            "assistant.delta",
            "assistant.completed",
            "run.completed",
            "done"
        ]
    );
    let seqs: Vec<u64> = frames
        .iter()
        .map(|(_, d)| d["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, (1..=8).collect::<Vec<_>>());
    assert_eq!(frames[5].1["content"], "done");
    let run = &frames[6].1;
    let roles: Vec<&str> = run["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["assistant", "tool", "assistant"]);
    let run_id = run["run_id"].as_str().unwrap();
    let (s, st) = h.json("GET", &format!("/v1/runs/{run_id}"), None).await;
    assert_eq!((s, st["status"].as_str()), (200, Some("completed")));
    assert_eq!(st["output"], "done");
}

/// Go `TestSessionChatModelLock`.
#[tokio::test]
async fn session_model_lock() {
    let h = harness().await;
    h.json("POST", "/api/sessions", Some(json!({"id": "ml"})))
        .await;
    let (s, v) = h
        .json("POST", "/api/sessions/ml/model", Some(json!({})))
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("missing_model"))
    );
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions/ml/model",
            Some(json!({"provider": "anthropic", "model": "claude-x"})),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(v["object"], "hermes.session.model_lock");
    assert_eq!(v["runtime"]["model_lock"], "accepted");
    let (_, v) = h
        .json(
            "POST",
            "/api/sessions/ml/chat",
            Some(json!({"message": "x"})),
        )
        .await;
    // A runtime was observed under the lock (`_model_lock_state`).
    assert_eq!(v["runtime"]["model_lock"], "confirmed");
    assert_eq!(v["runtime"]["route_source"], "session_model_lock");
    assert_eq!(
        v["runtime"]["requested"],
        json!({"provider": "anthropic", "model": "claude-x"})
    );
}

// ── jobs ─────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn jobs_crud() {
    let h = harness().await;
    let (s, v) = h
        .json("POST", "/api/jobs", Some(json!({"schedule": "every 1h"})))
        .await;
    assert_eq!((s, v), (400, json!({"error": "Name is required"})));
    let (s, v) = h
        .json("POST", "/api/jobs", Some(json!({"name": "n"})))
        .await;
    assert_eq!((s, v), (400, json!({"error": "Schedule is required"})));
    let (s, v) = h
        .json(
            "POST",
            "/api/jobs",
            Some(json!({"name": "n", "schedule": "every 1h", "repeat": 0})),
        )
        .await;
    assert_eq!(
        (s, v),
        (400, json!({"error": "Repeat must be a positive integer"}))
    );
    let (s, v) = h
        .json(
            "POST",
            "/api/jobs",
            Some(json!({"name": "n", "schedule": "every 1h", "prompt": "say hi"})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let id = v["job"]["id"].as_str().unwrap().to_string();
    let (s, v) = h.json("GET", "/api/jobs", None).await;
    assert_eq!(s, 200);
    assert_eq!(v["jobs"].as_array().unwrap().len(), 1);
    let (s, v) = h.json("POST", &format!("/api/jobs/{id}/pause"), None).await;
    assert_eq!(s, 200);
    assert_eq!(v["job"]["enabled"], false);
    let (s, _) = h
        .json("POST", &format!("/api/jobs/{id}/resume"), None)
        .await;
    assert_eq!(s, 200);
    let (s, v) = h
        .json(
            "PATCH",
            &format!("/api/jobs/{id}"),
            Some(json!({"bogus": 1})),
        )
        .await;
    assert_eq!((s, v), (400, json!({"error": "No valid fields to update"})));
    let (s, v) = h
        .json(
            "PATCH",
            &format!("/api/jobs/{id}"),
            Some(json!({"name": 5})),
        )
        .await;
    assert_eq!((s, v), (400, json!({"error": "Name must be a string"})));
    let (s, v) = h
        .json(
            "PATCH",
            &format!("/api/jobs/{id}"),
            Some(json!({"name": "renamed"})),
        )
        .await;
    assert_eq!((s, v["job"]["name"].as_str()), (200, Some("renamed")));
    let (s, v) = h.json("GET", "/api/jobs/XYZ", None).await;
    assert_eq!((s, v), (400, json!({"error": "Invalid job ID format"})));
    let (s, v) = h.json("GET", "/api/jobs/aaaaaaaaaaaa", None).await;
    assert_eq!((s, v), (404, json!({"error": "Job not found"})));
    let (s, v) = h.json("DELETE", &format!("/api/jobs/{id}"), None).await;
    assert_eq!((s, v), (200, json!({"ok": true})));
}

#[tokio::test]
async fn unauthenticated_routes_need_the_key() {
    let h = harness().await;
    for (m, p) in [
        ("GET", "/api/sessions"),
        ("GET", "/api/jobs"),
        ("POST", "/v1/runs"),
        ("GET", "/v1/toolsets"),
    ] {
        let (s, _, _) = h
            .call(
                m,
                p,
                None,
                &[("authorization", format!("Bearer x{KEY}").as_str())],
            )
            .await;
        assert_eq!(s, 401, "{m} {p}");
    }
}

/// Go `TestSessionsUnavailableWithoutStore`.
#[tokio::test]
async fn sessions_unavailable_without_store() {
    let h = harness_no_store().await;
    let (s, v) = h.json("GET", "/api/sessions", None).await;
    assert_eq!(s, 503);
    assert_eq!(v["error"]["code"], "session_db_unavailable");
    assert_eq!(v["error"]["message"], "Session database unavailable");
}

/// Go `TestResponsesInputArrayAndHistory`.
#[tokio::test]
async fn responses_input_array_and_history() {
    let h = harness().await;
    let (_, v) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"input": [{"role": "user", "content": "first"}, {"role": "assistant", "content": "prior"}, "now"]})),
        )
        .await;
    assert_eq!(
        v["output"].as_array().unwrap().last().unwrap(),
        &super::responses::message_item("Echo: now")
    );
    let stored = h.state.responses.get(v["id"].as_str().unwrap()).unwrap();
    let hist: Vec<&str> = stored["conversation_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(hist, ["first", "prior", "now", "Echo: now"]);
    let sid = stored["session_id"].as_str().unwrap();
    assert_eq!(
        h.authority
            .store
            .as_ref()
            .unwrap()
            .message_count(Some(sid))
            .unwrap(),
        4,
        "history seeded once"
    );
}

/// Go `TestResponsesConcurrencyCap` / `TestRunsConcurrencyCapAndShutdown`.
#[tokio::test]
async fn responses_and_runs_concurrency_cap() {
    let mut c = cfg();
    c.max_concurrent_runs = 1;
    let h = harness_with(c).await;
    let slot = h.state.reserve().ok().unwrap();
    let (s, _) = h
        .json("POST", "/v1/responses", Some(json!({"input": "x"})))
        .await;
    assert_eq!(s, 429);
    let (s, _) = h
        .json("POST", "/v1/runs", Some(json!({"input": "x"})))
        .await;
    assert_eq!(s, 429);
    drop(slot);
    let (s, _) = h
        .json("POST", "/v1/runs", Some(json!({"input": "x"})))
        .await;
    assert_eq!(s, 202);
    // Draining refuses new work with the retryable 503.
    h.state
        .draining
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (s, hd, b) = h
        .call("POST", "/v1/runs", Some(json!({"input": "x"})), &[])
        .await;
    assert_eq!(s, 503);
    assert_eq!(hd["retry-after"], "1");
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["error"]["code"],
        "gateway_draining"
    );
}

/// Go `TestRunsSweep`.
#[tokio::test]
async fn runs_sweep_drops_old_terminal_runs() {
    let h = harness().await;
    let (_, v) = h
        .json("POST", "/v1/runs", Some(json!({"input": "x"})))
        .await;
    let run_id = v["run_id"].as_str().unwrap().to_string();
    wait_run(&h, &run_id).await;
    h.state.runs.sweep(hermes_core::now() + 10.0);
    let (s, _) = h.json("GET", &format!("/v1/runs/{run_id}"), None).await;
    assert_eq!(s, 200, "fresh runs survive");
    h.state.runs.sweep(hermes_core::now() + 7200.0);
    let (s, st) = h.json("GET", &format!("/v1/runs/{run_id}"), None).await;
    // The durable idempotency record is per key; an unkeyed run is gone after the TTL.
    assert_eq!(
        (s, st["error"]["code"].as_str()),
        (404, Some("run_not_found"))
    );
}

/// Go `TestSessionChatUnfinished`.
#[tokio::test]
async fn session_chat_unfinished() {
    let h = harness().await;
    h.json("POST", "/api/sessions", Some(json!({"id": "u"})))
        .await;
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions/u/chat",
            Some(json!({"message": "fail"})),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(v["status"], "failed");
    assert_eq!(v["message"]["content"], "");
}

/// Go `TestSessionChatConcurrency`: two turns on one session run in FIFO order.
#[tokio::test]
async fn session_chat_concurrency_is_fifo() {
    let h = harness().await;
    h.json("POST", "/api/sessions", Some(json!({"id": "c"})))
        .await;
    let (a, b) = tokio::join!(
        h.json(
            "POST",
            "/api/sessions/c/chat",
            Some(json!({"message": "one"}))
        ),
        h.json(
            "POST",
            "/api/sessions/c/chat",
            Some(json!({"message": "two"}))
        )
    );
    assert_eq!((a.0, b.0), (200, 200));
    let mut got = vec![
        a.1["message"]["content"].as_str().unwrap().to_string(),
        b.1["message"]["content"].as_str().unwrap().to_string(),
    ];
    got.sort();
    assert_eq!(got, ["Echo: one", "Echo: two"]);
    assert_eq!(
        h.authority
            .store
            .as_ref()
            .unwrap()
            .message_count(Some("c"))
            .unwrap(),
        4
    );
}

fn routed_cfg() -> super::ApiServerConfig {
    let mut c = cfg();
    c.model_routes = super::routing::parse_model_routes(Some(&json!({
        "fast": {"model": "gpt-4o-mini", "provider": "openai-api"},
        "local": {"model": "llama3", "base_url": "http://127.0.0.1:11434/v1", "api_key": "sk-route"},
    })));
    c
}

fn spec_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// `model_routes`: aliases are listed and route per request (model, provider, transport).
#[tokio::test]
async fn model_routes_alias_listing_and_routing() {
    let h = harness_with(routed_cfg()).await;
    let (_, v) = h.json("GET", "/v1/models", None).await;
    let ids: Vec<(&str, &str)> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["id"].as_str().unwrap(), m["root"].as_str().unwrap()))
        .collect();
    assert_eq!(
        ids,
        [
            ("hermes-agent", "hermes-agent"),
            ("fast", "gpt-4o-mini"),
            ("local", "llama3")
        ]
    );
    assert_eq!(v["data"][1]["parent"], "hermes-agent");
    assert!(
        !v.to_string().contains("sk-route"),
        "credentials never listed"
    );

    let (s, v) = h
        .json(
            "POST",
            "/v1/chat/completions",
            Some(json!({"model": "local", "messages": [
            {"role": "system", "content": "Be terse."}, {"role": "user", "content": "spec"}]})),
        )
        .await;
    assert_eq!(s, 200);
    let built = spec_of(v["choices"][0]["message"]["content"].as_str().unwrap());
    assert_eq!(
        built,
        json!({"model": "llama3", "provider": null, "base_url": "http://127.0.0.1:11434/v1",
        "api_key": "sk-route", "ephemeral_system_prompt": "Be terse."})
    );

    let (_, v) = h
        .json(
            "POST",
            "/v1/runs",
            Some(json!({"model": "fast", "input": "spec", "instructions": "Use bullets."})),
        )
        .await;
    let run_id = v["run_id"].as_str().unwrap().to_string();
    let st = wait_run(&h, &run_id).await;
    let built = spec_of(st["output"].as_str().unwrap());
    assert_eq!(
        (built["model"].as_str(), built["provider"].as_str()),
        (Some("gpt-4o-mini"), Some("openai-api"))
    );
    assert_eq!(built["ephemeral_system_prompt"], "Use bullets.");
    assert_eq!(st["runtime"]["route_source"], "model_routes");
    assert_eq!(
        st["runtime"]["requested"],
        json!({"provider": "", "model": "fast"})
    );

    let (_, v) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"model": "fast", "input": "spec", "instructions": "Formal."})),
        )
        .await;
    let text = v["output"].as_array().unwrap().last().unwrap()["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    let built = spec_of(&text);
    assert_eq!(
        (
            built["model"].as_str(),
            built["ephemeral_system_prompt"].as_str()
        ),
        (Some("gpt-4o-mini"), Some("Formal."))
    );
}

/// `_request_route_conflict_error` → 400 on every model-selecting endpoint.
#[tokio::test]
async fn model_routes_provider_conflicts_are_400() {
    let h = harness_with(routed_cfg()).await;
    let msg = "Model route 'fast' is pinned to provider 'openai-api'. Remove 'provider' or use 'openai-api'.";
    let (s, v) = h
        .json("POST", "/v1/chat/completions", Some(json!({"model": "fast", "provider": "anthropic", "messages": [{"role": "user", "content": "x"}]})))
        .await;
    assert_eq!((s, v["error"]["message"].as_str()), (400, Some(msg)));
    let (s, v) = h
        .json(
            "POST",
            "/v1/runs",
            Some(json!({"model": "fast", "provider": "anthropic", "input": "x"})),
        )
        .await;
    assert_eq!((s, v["error"]["message"].as_str()), (400, Some(msg)));
    let (s, v) = h
        .json(
            "POST",
            "/v1/responses",
            Some(json!({"model": "local", "provider": "openai-api", "input": "x"})),
        )
        .await;
    assert_eq!(s, 400);
    assert_eq!(
        v["error"]["message"],
        "Model route 'local' pins route credentials/base_url. Do not combine it with an explicit 'provider'."
    );
}

/// Session chat: `system_message` is layered per turn; a stored alias keeps routing; a
/// browser lock on an alias records `model_routes`.
#[tokio::test]
async fn session_chat_system_message_and_alias_lock() {
    let h = harness_with(routed_cfg()).await;
    h.json("POST", "/api/sessions", Some(json!({"id": "r1"})))
        .await;
    let (_, v) = h
        .json(
            "POST",
            "/api/sessions/r1/chat",
            Some(json!({"message": "spec", "model": "local", "system_message": "Pirate voice."})),
        )
        .await;
    let built = spec_of(v["message"]["content"].as_str().unwrap());
    assert_eq!(
        (built["model"].as_str(), built["base_url"].as_str()),
        (Some("llama3"), Some("http://127.0.0.1:11434/v1"))
    );
    assert_eq!(built["ephemeral_system_prompt"], "Pirate voice.");
    // The prompt is per turn only.
    let (_, v) = h
        .json(
            "POST",
            "/api/sessions/r1/chat",
            Some(json!({"message": "spec", "model": "local"})),
        )
        .await;
    assert_eq!(
        spec_of(v["message"]["content"].as_str().unwrap())["ephemeral_system_prompt"],
        Value::Null
    );
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions/r1/chat",
            Some(json!({"message": "x", "system_message": 5})),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_system_message"))
    );

    h.json("POST", "/api/sessions", Some(json!({"id": "r2"})))
        .await;
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions/r2/model",
            Some(json!({"model": "fast"})),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(
        v["runtime"],
        json!({"provider": "openai-api", "model": "gpt-4o-mini", "route_source": "model_routes",
        "requested": {"provider": "", "model": "fast"}, "model_lock": "accepted"})
    );
    let (_, v) = h
        .json(
            "POST",
            "/api/sessions/r2/chat",
            Some(json!({"message": "spec"})),
        )
        .await;
    let built = spec_of(v["message"]["content"].as_str().unwrap());
    assert_eq!(
        (built["model"].as_str(), built["provider"].as_str()),
        (Some("gpt-4o-mini"), Some("openai-api"))
    );
    assert_eq!(v["runtime"]["route_source"], "session_model_lock");
}
