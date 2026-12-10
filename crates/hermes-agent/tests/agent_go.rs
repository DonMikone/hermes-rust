//! Go `internal/agent` tests translated onto the mock provider. Expectations follow upstream @ pin
//! where the Go port drifted.

mod common;

use common::{Reply, agent, config, roles, start};
use serde_json::json;
use std::time::{Duration, Instant};

// TestParallelToolsKeepOrderAndErrors: an unknown tool answers in place, in call order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_tools_keep_order_and_errors() {
    let home = tempfile::tempdir().unwrap();
    let f = home.path().join("x.txt");
    std::fs::write(&f, "xx").unwrap();
    let mock = start(vec![
        Reply::Tools(vec![
            ("no_such_tool".into(), json!({})),
            ("read_file".into(), json!({"path": f.display().to_string()})),
        ]),
        Reply::Text("done".into()),
    ])
    .await;
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("go".to_string().into(), tx).await;
    assert_eq!(r.final_response.as_deref(), Some("done"));
    let req = mock.request(1);
    let msgs = req["messages"].as_array().unwrap();
    assert_eq!(roles(&req)[3..], ["tool", "tool"]);
    assert_eq!(msgs[3]["tool_call_id"], "call_0_0");
    assert!(
        msgs[3]["content"]
            .as_str()
            .unwrap()
            .contains("no_such_tool"),
        "{}",
        msgs[3]["content"]
    );
    assert!(msgs[4]["content"].as_str().unwrap().contains("xx"));
}

// TestHistoryIsAppendOnly + TestHistorySeedsPriorConversation: turn 2 replays turn 1 verbatim, and
// a resumed agent seeds the same transcript from state.db.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_is_append_only_and_resumes() {
    let mock = start(vec![
        Reply::Text("first".into()),
        Reply::Text("second".into()),
        Reply::Text("third".into()),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    a.run_turn("one".to_string().into(), tx.clone()).await;
    a.run_turn("two".to_string().into(), tx.clone()).await;
    let r1 = mock.request(0);
    let r2 = mock.request(1);
    let m1 = r1["messages"].as_array().unwrap();
    let m2 = r2["messages"].as_array().unwrap();
    assert_eq!(
        &m2[..m1.len()],
        &m1[..],
        "earlier request is a strict prefix"
    );
    assert_eq!(roles(&r2), ["system", "user", "assistant", "user"]);

    let sid = a.session_id().to_string();
    drop(a);
    let mut o = hermes_agent::AgentOptions::new(
        home.path(),
        std::sync::Arc::new(config(&mock.url, json!({}))),
        "cli",
        home.path(),
    );
    o.session_id = Some(sid);
    o.retry_wait_scale = 0.0;
    o.enabled_toolsets = Some(vec!["file".into()]);
    let mut b = hermes_agent::Agent::new(o).await.unwrap();
    assert_eq!(b.messages().len(), 4);
    b.run_turn("three".to_string().into(), tx).await;
    let r3 = mock.request(2);
    assert_eq!(
        roles(&r3),
        ["system", "user", "assistant", "user", "assistant", "user"]
    );
    assert_eq!(
        r3["messages"][0], m2[0],
        "stored system prompt is reused byte-for-byte"
    );
}

// TestRetryAfterHonored: a 429 without fallbacks retries the same provider (no fallback chain).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_after_without_fallback_retries_primary() {
    let mock = start(vec![
        Reply::RetryAfter(429, 1),
        Reply::Text("recovered".into()),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("hi".to_string().into(), tx).await;
    assert_eq!(r.final_response.as_deref(), Some("recovered"), "{r:?}");
    assert_eq!(mock.count(), 2);
}

// TestBadRequestDoesNotFallBack.
// upstream drift: agent/turn_api_error.py:383 — a classified non-retryable 400 still activates the
// fallback chain (`should_fallback`); the primary is not retried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_request_falls_back_without_retrying_primary() {
    let fb = start(vec![Reply::Text("fallback".into())]).await;
    let main = start(vec![Reply::Error(
        400,
        r#"{"error": {"message": "bad field", "type": "invalid_request_error"}}"#.into(),
    )])
    .await;
    let home = tempfile::tempdir().unwrap();
    let cfg = config(
        &main.url,
        json!({"fallback_providers": [{"provider": "custom", "model": "fb", "base_url": fb.url}]}),
    );
    let mut a = agent(home.path(), cfg).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("hi".to_string().into(), tx).await;
    assert_eq!(r.final_response.as_deref(), Some("fallback"), "{r:?}");
    assert_eq!(main.count(), 1, "a 400 is never retried on the same route");
}

// Without a fallback chain a 400 ends the turn as an error after one call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_request_without_fallback_fails_once() {
    let main = start(vec![Reply::Error(
        400,
        r#"{"error": {"message": "bad field", "type": "invalid_request_error"}}"#.into(),
    )])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut a = agent(home.path(), config(&main.url, json!({}))).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("hi".to_string().into(), tx).await;
    assert!(r.failed, "{r:?}");
    assert_eq!(r.status(), "error");
    assert_eq!(main.count(), 1);
}

// TestServerErrorsFallBackAfterRetriesWithoutCooldown: 5xx retries the primary, then falls back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_errors_fall_back_after_retries() {
    let fb = start(vec![Reply::Text("fallback answer".into())]).await;
    let err = r#"{"error": {"message": "upstream exploded", "type": "server_error"}}"#;
    let main = start((0..20).map(|_| Reply::Error(500, err.into())).collect()).await;
    let home = tempfile::tempdir().unwrap();
    let cfg = config(
        &main.url,
        json!({"fallback_providers": [{"provider": "custom", "model": "fb", "base_url": fb.url}]}),
    );
    let mut a = agent(home.path(), cfg).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("hi".to_string().into(), tx).await;
    assert_eq!(
        r.final_response.as_deref(),
        Some("fallback answer"),
        "{r:?}"
    );
    assert!(
        main.count() >= 2,
        "primary retried before switching ({} calls)",
        main.count()
    );
}

// TestCancelDuringBackoff: an interrupt cuts a retry wait short.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_backoff() {
    let main = start(
        (0..20)
            .map(|_| Reply::Error(503, r#"{"error": {"message": "overloaded"}}"#.into()))
            .collect(),
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut o = hermes_agent::AgentOptions::new(
        home.path(),
        std::sync::Arc::new(config(&main.url, json!({}))),
        "cli",
        home.path(),
    );
    o.enabled_toolsets = Some(vec![]);
    let mut a = hermes_agent::Agent::new(o).await.unwrap();
    let control = a.control();
    main.on_request(move |n| {
        if n == 1 {
            control.interrupt(None, false, None);
        }
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let started = Instant::now();
    let r = a.run_turn("hi".to_string().into(), tx).await;
    assert!(r.interrupted, "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(main.count() <= 3);
}

// TestInvalidToolArgumentsAreNotExecuted.
// upstream drift: agent/turn_tool_validation.py:216 — streamed arguments that do not parse are a
// truncated call (hermes-llm stream.rs reports them as `length`, no JSON repair): the call is
// refused and retried with a larger output cap, never executed, never written to the transcript.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_tool_arguments_are_not_executed() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("must-not-exist.txt");
    let raw = format!(
        "{{\"path\": \"{}\", \"content\": \"x\",}}",
        target.display()
    );
    let bad = || Reply::RawTool("write_file".into(), raw.clone());
    let mock = start(vec![bad(), bad(), Reply::Text("ok".into())]).await;
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("write".to_string().into(), tx).await;
    assert!(!target.exists());
    assert_eq!(mock.count(), 3);
    for i in 1..3 {
        assert_eq!(
            roles(&mock.request(i)),
            ["system", "user"],
            "refused call stays out of the transcript"
        );
    }
    assert_eq!(r.final_response.as_deref(), Some("ok"));
}

// TestLengthContinuation: a `length` cut asks the model to continue and joins the parts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn length_continuation_joins_parts() {
    let mock = start(vec![
        Reply::Length("The first half".into()),
        Reply::Text(" and the rest.".into()),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("write".to_string().into(), tx).await;
    assert_eq!(mock.count(), 2);
    let fin = r.final_response.unwrap_or_default();
    assert!(
        fin.starts_with("The first half") && fin.ends_with("and the rest."),
        "{fin}"
    );
    let cont = mock.request(1);
    assert_eq!(
        roles(&cont).last().unwrap(),
        "user",
        "continuation nudge is the last row"
    );
}
