//! Translated upstream `tests/agent/test_outbound_webhooks.py`: target parsing, matcher, payload
//! shape, HMAC signing and delivery/retry semantics against a local HTTP server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use hermes_agent::hooks::{
    Hooks, HooksOptions, hmac_sha256_hex, iter_configured_targets, parse_single_target,
};
use hermes_core::Config;
use serde_json::{Map, Value, json};

fn target(v: Value) -> Option<hermes_agent::hooks::WebhookTarget> {
    parse_single_target(0, &v)
}

#[test]
fn target_parsing() {
    assert!(iter_configured_targets(&json!({})).is_empty());
    assert!(iter_configured_targets(&json!({"hooks": {"outbound": {"url": "x"}}})).is_empty());
    let t = target(json!({"url": " https://x/h ", "events": ["post_tool_call", "bogus"], "name": " n ", "timeout": 999})).unwrap();
    assert_eq!(
        (t.url.as_str(), t.events.clone(), t.label(), t.timeout),
        ("https://x/h", vec!["post_tool_call".to_owned()], "n", 60)
    );
    assert_eq!(
        target(json!({"url": "https://x", "events": ["on_session_end"], "timeout": 0}))
            .unwrap()
            .timeout,
        1
    );
    assert_eq!(
        target(json!({"url": "https://x", "events": ["on_session_end"], "timeout": "x"}))
            .unwrap()
            .timeout,
        10
    );
    assert!(target(json!({"events": ["on_session_end"]})).is_none());
    assert!(target(json!({"url": "ftp://x", "events": ["on_session_end"]})).is_none());
    assert!(target(json!({"url": "https://x", "events": ["nope"]})).is_none());
    assert!(target(json!({"url": "https://x", "events": []})).is_none());
    assert!(target(json!("https://x")).is_none());
    let t =
        target(json!({"url": "https://x", "events": ["on_session_end"], "matcher": "terminal"}))
            .unwrap();
    assert_eq!(
        t.matcher.matcher, None,
        "matcher dropped for non-tool events"
    );
    let t = target(json!({"url": "https://x", "events": ["post_tool_call"], "matcher": "term.*"}))
        .unwrap();
    assert!(t.matcher.matches_tool(Some("terminal")) && !t.matcher.matches_tool(Some("read_file")));
    let t =
        target(json!({"url": "https://x", "events": ["post_tool_call"], "matcher": "("})).unwrap();
    assert!(t.matcher.matches_tool(Some("(")) && !t.matcher.matches_tool(Some("x")));
    let t =
        target(json!({"url": "https://x", "events": ["post_tool_call"], "secret": "s"})).unwrap();
    assert_eq!(t.secret.as_deref(), Some("s"));
    let t = target(json!({"url": "https://x", "events": ["post_tool_call"], "secret_env": "HERMES_RS_TEST_UNSET_SECRET_ENV", "secret": "s"})).unwrap();
    assert_eq!(t.secret, None, "secret_env wins; unset means unsigned");
}

#[test]
fn hmac_matches_rfc4231() {
    // RFC 4231 test case 2.
    assert_eq!(
        hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // Key longer than the block size is hashed first (test case 6).
    assert_eq!(
        hmac_sha256_hex(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        ),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

#[derive(Clone, Default)]
struct Rec {
    hits: Arc<Mutex<Vec<(HeaderMap, Bytes)>>>,
    status: Arc<Mutex<Vec<u16>>>,
}

async fn handler(State(r): State<Rec>, headers: HeaderMap, body: Bytes) -> (StatusCode, HeaderMap) {
    r.hits.lock().unwrap().push((headers, body));
    let code = r.status.lock().unwrap().pop().unwrap_or(200);
    let mut h = HeaderMap::new();
    if (300..400).contains(&code) {
        h.insert("Location", "http://elsewhere/".parse().unwrap());
    }
    (StatusCode::from_u16(code).unwrap(), h)
}

async fn server(statuses: Vec<u16>) -> (String, Rec) {
    let rec = Rec {
        status: Arc::new(Mutex::new(statuses.into_iter().rev().collect())),
        ..Rec::default()
    };
    let app = Router::new()
        .route("/hook", post(handler))
        .with_state(rec.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, rec)
}

fn hooks(home: &std::path::Path, outbound: Value) -> Hooks {
    Hooks::from_config(
        &Config {
            tree: json!({"hooks": {"outbound": outbound}}),
        },
        home,
        HooksOptions::default(),
    )
}

fn kw(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

#[tokio::test]
async fn signed_delivery_shape_and_headers() {
    let dir = tempfile::tempdir().unwrap();
    let (url, rec) = server(vec![]).await;
    let h = hooks(
        dir.path(),
        json!([{"url": url, "events": ["post_tool_call"], "secret": "sekrit", "matcher": "terminal"}]),
    );
    let out = h.fire("post_tool_call", kw(json!({"tool_name": "terminal", "args": {"command": "ls"}, "session_id": "s", "result": "ok"}))).await;
    assert!(out.is_empty(), "webhooks never return directives");
    h.fire("post_tool_call", kw(json!({"tool_name": "read_file"})))
        .await;
    assert!(h.flush_outbound(Duration::from_secs(5)).await);
    let hits = rec.hits.lock().unwrap();
    assert_eq!(hits.len(), 1, "matcher filters tool events");
    let (headers, body) = &hits[0];
    let v: Value = serde_json::from_slice(body).unwrap();
    let keys: Vec<_> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "hook_event_name",
            "profile",
            "tool_name",
            "tool_input",
            "session_id",
            "cwd",
            "extra",
            "delivery_id",
            "timestamp"
        ]
    );
    assert_eq!(v["tool_input"], json!({"command": "ls"}));
    assert_eq!(v["extra"]["result"], "ok");
    assert!(v["timestamp"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        headers["X-Hermes-Delivery"],
        v["delivery_id"].as_str().unwrap()
    );
    assert_eq!(headers["X-Hermes-Event"], "post_tool_call");
    assert_eq!(headers["User-Agent"], "Hermes-Agent-Outbound-Webhook");
    assert_eq!(headers["Content-Type"], "application/json");
    assert_eq!(
        headers["X-Hermes-Signature-256"],
        format!("sha256={}", hmac_sha256_hex(b"sekrit", body))
    );
}

#[tokio::test]
async fn unsigned_delivery_has_no_signature() {
    let dir = tempfile::tempdir().unwrap();
    let (url, rec) = server(vec![]).await;
    let h = hooks(
        dir.path(),
        json!([{"url": url, "events": ["on_session_end"]}]),
    );
    h.fire("on_session_end", kw(json!({"session_id": "s"})))
        .await;
    assert!(h.flush_outbound(Duration::from_secs(5)).await);
    assert!(
        !rec.hits.lock().unwrap()[0]
            .0
            .contains_key("X-Hermes-Signature-256")
    );
}

#[tokio::test]
async fn retry_semantics() {
    for (statuses, want_hits) in [
        (vec![404], 1),
        (vec![500, 200], 2),
        (vec![503, 503], 2),
        (vec![302], 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (url, rec) = server(statuses.clone()).await;
        let h = hooks(
            dir.path(),
            json!([{"url": url, "events": ["on_session_end"]}]),
        );
        h.fire("on_session_end", Map::new()).await;
        assert!(h.flush_outbound(Duration::from_secs(10)).await);
        assert_eq!(rec.hits.lock().unwrap().len(), want_hits, "{statuses:?}");
    }
}

#[tokio::test]
async fn connection_error_does_not_raise() {
    let dir = tempfile::tempdir().unwrap();
    let h = hooks(
        dir.path(),
        json!([{"url": "http://127.0.0.1:9/hook", "events": ["on_session_end"], "timeout": 1}]),
    );
    h.fire("on_session_end", Map::new()).await;
    assert!(h.flush_outbound(Duration::from_secs(10)).await);
}
