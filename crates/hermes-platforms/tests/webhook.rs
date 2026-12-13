//! Webhook platform: upstream contract tests (`test_webhook_signature_pin.py`,
//! `test_webhook_filter_interpreter.py`, `test_webhook_coalescing.py`, `test_webhook_adapter.py`,
//! `test_webhook_deliver_only.py`, `test_webhook_mcp_events.py`) translated.

mod common;

use axum::http::{HeaderMap, HeaderValue};
use base64::Engine;
use common::{expect_none, gateway, recv};
use hermes_gateway::platform::{
    BoxFut, Inbound, InboundSink, MediaKind, Metadata, PlatformAdapter, SendResult,
};
use hermes_platforms::util::hmac_sha256;
use hermes_platforms::webhook::{
    WebhookAdapter, render_prompt, route_filters_match, route_from_chat_id, session_chat_id,
    validate_signature,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    h
}

fn github_sig(secret: &str, body: &[u8]) -> String {
    format!(
        "sha256={}",
        hermes_core::hex(&hmac_sha256(secret.as_bytes(), body))
    )
}

// ---- signatures ---------------------------------------------------------------------------------

#[test]
fn github_signature_accepts_valid_and_rejects_tampered() {
    let body = br#"{"action":"opened"}"#;
    assert!(validate_signature(
        &headers(&[("X-Hub-Signature-256", &github_sig("s", body))]),
        body,
        "s",
        None
    ));
    assert!(!validate_signature(
        &headers(&[("X-Hub-Signature-256", &github_sig("s", body))]),
        b"{}",
        "s",
        None
    ));
    assert!(!validate_signature(
        &headers(&[("X-Hub-Signature-256", &github_sig("other", body))]),
        body,
        "s",
        None
    ));
}

#[test]
fn gitlab_token_compares_the_secret() {
    assert!(validate_signature(
        &headers(&[("X-Gitlab-Token", "tok")]),
        b"x",
        "tok",
        None
    ));
    assert!(!validate_signature(
        &headers(&[("X-Gitlab-Token", "nope")]),
        b"x",
        "tok",
        None
    ));
}

#[test]
fn v2_signature_needs_a_fresh_timestamp() {
    let body = b"{}";
    let sign = |ts: &str| hermes_core::hex(&hmac_sha256(b"k", format!("{ts}.{{}}").as_bytes()));
    let now = (hermes_core::now() as i64).to_string();
    assert!(validate_signature(
        &headers(&[
            ("X-Webhook-Signature-V2", &sign(&now)),
            ("X-Webhook-Timestamp", &now)
        ]),
        body,
        "k",
        None
    ));
    let stale = (hermes_core::now() as i64 - 301).to_string();
    assert!(!validate_signature(
        &headers(&[
            ("X-Webhook-Signature-V2", &sign(&stale)),
            ("X-Webhook-Timestamp", &stale)
        ]),
        body,
        "k",
        None
    ));
    assert!(
        !validate_signature(
            &headers(&[("X-Webhook-Signature-V2", &sign(&now))]),
            body,
            "k",
            None
        ),
        "missing timestamp"
    );
}

#[test]
fn legacy_v1_body_only_signature_is_rejected() {
    let body = b"{}";
    assert!(!validate_signature(
        &headers(&[(
            "X-Webhook-Signature",
            &hermes_core::hex(&hmac_sha256(b"k", body))
        )]),
        body,
        "k",
        None
    ));
}

#[test]
fn svix_whsec_secret_is_base64_decoded() {
    let key = b"0123456789abcdef";
    let secret = format!(
        "whsec_{}",
        base64::engine::general_purpose::STANDARD.encode(key)
    );
    let ts = (hermes_core::now() as i64).to_string();
    let body = br#"{"type":"x"}"#;
    let mut signed = format!("msg_1.{ts}.").into_bytes();
    signed.extend_from_slice(body);
    let sig = base64::engine::general_purpose::STANDARD.encode(hmac_sha256(key, &signed));
    let h = headers(&[
        ("svix-id", "msg_1"),
        ("svix-timestamp", &ts),
        ("svix-signature", &format!("v1a,bogus v1,{sig}")),
    ]);
    assert!(validate_signature(&h, body, &secret, None));
    // Standard Webhooks headers carry the same scheme.
    let h = headers(&[
        ("webhook-id", "msg_1"),
        ("webhook-timestamp", &ts),
        ("webhook-signature", &format!("v1,{sig}")),
    ]);
    assert!(validate_signature(&h, body, &secret, Some("generic")));
    // An all-whitespace decoded key is refused.
    let blank = format!(
        "whsec_{}",
        base64::engine::general_purpose::STANDARD.encode(b"   ")
    );
    assert!(!validate_signature(&h, body, &blank, None));
}

#[test]
fn signature_pin_rejects_other_families() {
    let body = b"{}";
    let gl = headers(&[("X-Gitlab-Token", "k")]);
    assert!(validate_signature(&gl, body, "k", Some("gitlab")));
    assert!(
        !validate_signature(&gl, body, "k", Some("github")),
        "github pin refuses a gitlab token"
    );
    let lin = headers(&[(
        "linear-signature",
        &hermes_core::hex(&hmac_sha256(b"k", body)),
    )]);
    assert!(validate_signature(&lin, body, "k", Some("linear")));
    assert!(!validate_signature(&lin, body, "k", Some("generic")));
}

// ---- ids and templates ----------------------------------------------------------------------------

#[test]
fn session_chat_id_matches_upstream_bytes() {
    // Values from `_WebhookDeliveryIdentity.from_parts(...).session_chat_id` @ pin.
    assert_eq!(
        session_chat_id(None, "gh", "abc-1"),
        "webhook:v2:WyJkZWZhdWx0IiwiZ2giLCJhYmMtMSJd"
    );
    assert_eq!(
        session_chat_id(Some("work"), "r/ü", "x:y"),
        "webhook:v2:WyJ3b3JrIiwici_DvCIsIng6eSJd"
    );
    assert_eq!(
        route_from_chat_id("webhook:v2:WyJ3b3JrIiwici_DvCIsIng6eSJd").as_deref(),
        Some("r/ü")
    );
    assert_eq!(
        route_from_chat_id("webhook:legacy:del-1").as_deref(),
        Some("legacy")
    );
}

#[test]
fn render_prompt_walks_dotted_keys_and_keeps_unknowns() {
    let p = json!({"pull_request": {"number": 7, "title": "Fix", "labels": ["a"]}, "ok": true});
    assert_eq!(
        render_prompt(
            "PR #{pull_request.number}: {pull_request.title} {missing.key} {ok}",
            &p,
            "push",
            "gh"
        ),
        "PR #7: Fix {missing.key} True"
    );
    assert_eq!(
        render_prompt("{pull_request.labels}", &p, "", ""),
        "[\n  \"a\"\n]"
    );
    assert_eq!(render_prompt("{event_type}", &p, "push", ""), "push");
    assert!(
        render_prompt("", &json!({"a": 1}), "push", "gh")
            .starts_with("Webhook event 'push' on route 'gh':\n\n```json\n{\n  \"a\": 1\n}")
    );
}

// ---- filters ------------------------------------------------------------------------------------

fn matches(filters: Value, payload: Value, event: &str) -> bool {
    let home = tempfile::tempdir().unwrap();
    route_filters_match(
        home.path(),
        &json!({"filters": filters}),
        &payload,
        event,
        &HeaderMap::new(),
    )
}

#[test]
fn filter_operators() {
    let p = json!({"action": "opened", "pr": {"number": 7, "labels": ["bug", "p1"], "draft": false}, "n": 1.0});
    assert!(matches(
        json!([{"field": "action", "equals": "opened"}]),
        p.clone(),
        "x"
    ));
    assert!(
        matches(json!({"field": "n", "equals": 1}), p.clone(), "x"),
        "int and float compare numerically"
    );
    assert!(matches(
        json!({"field": "pr.labels", "contains": "bug"}),
        p.clone(),
        "x"
    ));
    assert!(
        matches(
            json!({"field": "pr.labels.1", "equals": "p1"}),
            p.clone(),
            "x"
        ),
        "list index segment"
    );
    assert!(matches(
        json!({"field": "pr.number", "in": [5, 7]}),
        p.clone(),
        "x"
    ));
    assert!(matches(
        json!({"field": "action", "regex": "^open"}),
        p.clone(),
        "x"
    ));
    assert!(matches(
        json!({"field": "pr.merged", "missing": true}),
        p.clone(),
        "x"
    ));
    assert!(matches(
        json!({"field": "pr.draft", "exists": true}),
        p.clone(),
        "x"
    ));
    assert!(matches(
        json!({"field": "event", "equals": "pull_request"}),
        p.clone(),
        "pull_request"
    ));
    assert!(matches(
        json!({"any": [{"field": "action", "equals": "closed"}, {"not": {"field": "pr.draft", "equals": true}}]}),
        p.clone(),
        "x"
    ));
    assert!(!matches(
        json!({"all": [{"field": "action", "equals": "opened"}, {"field": "pr.number", "not_equals": 7}]}),
        p.clone(),
        "x"
    ));
    assert!(
        !matches(json!([{"field": "action"}]), p.clone(), "x"),
        "no operator never matches"
    );
    assert!(
        !matches(json!({"field": "action", "regex": "("}), p.clone(), "x"),
        "invalid regex never matches"
    );
    assert!(
        !matches(json!("action"), p.clone(), "x"),
        "filters must be a list or object"
    );
    assert!(matches(json!([]), p, "x"));
}

#[test]
fn in_file_reads_lists_relative_to_the_home() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("allow.json"), r#"["alice", "bob"]"#).unwrap();
    std::fs::write(home.path().join("allow.txt"), "carol\n\n dave \n").unwrap();
    let route = |f: &str| json!({"filters": {"field": "sender.login", "in_file": f}});
    let payload = |who: &str| json!({"sender": {"login": who}});
    assert!(route_filters_match(
        home.path(),
        &route("~/.hermes/allow.json"),
        &payload("bob"),
        "",
        &HeaderMap::new()
    ));
    assert!(route_filters_match(
        home.path(),
        &route("allow.txt"),
        &payload("dave"),
        "",
        &HeaderMap::new()
    ));
    assert!(!route_filters_match(
        home.path(),
        &route("allow.txt"),
        &payload("eve"),
        "",
        &HeaderMap::new()
    ));
    assert!(!route_filters_match(
        home.path(),
        &route("absent.json"),
        &payload("bob"),
        "",
        &HeaderMap::new()
    ));
}

// ---- HTTP surface --------------------------------------------------------------------------------

#[derive(Default)]
struct Sibling {
    sent: Mutex<Vec<(String, String, Metadata)>>,
}

impl PlatformAdapter for Sibling {
    fn name(&self) -> &'static str {
        "telegram"
    }
    fn max_message_length(&self) -> usize {
        4096
    }
    fn connect(&self, _sink: InboundSink, _r: bool) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn disconnect(&self) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
    fn send<'a>(
        &'a self,
        chat_id: &'a str,
        content: &'a str,
        _r: Option<&'a str>,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        self.sent
            .lock()
            .unwrap()
            .push((chat_id.into(), content.into(), meta.clone()));
        Box::pin(async { SendResult::ok(Some("1".into())) })
    }
    fn send_media<'a>(
        &'a self,
        _c: &'a str,
        _k: MediaKind,
        _p: &'a str,
        _cap: Option<&'a str>,
        _m: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async { SendResult::ok(None) })
    }
}

struct Server {
    adapter: WebhookAdapter,
    rx: tokio::sync::mpsc::UnboundedReceiver<Inbound>,
    base: String,
    sibling: Arc<Sibling>,
    _sibling_dyn: Arc<dyn PlatformAdapter>,
    home: tempfile::TempDir,
}

async fn server(routes: Value, extra: Value) -> Server {
    let home = tempfile::tempdir().unwrap();
    let mut cfg = json!({"host": "127.0.0.1", "port": 0, "routes": routes});
    for (k, v) in extra.as_object().unwrap() {
        cfg[k] = v.clone();
    }
    let gw = gateway(home.path(), "webhook", None, cfg, &[]);
    let adapter = WebhookAdapter::new(home.path(), gw).unwrap();
    let sibling = Arc::new(Sibling::default());
    let dyn_sibling: Arc<dyn PlatformAdapter> = sibling.clone();
    adapter.set_siblings(std::slice::from_ref(&dyn_sibling));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let port = adapter.connect_on(tx).await.unwrap();
    Server {
        adapter,
        rx,
        base: format!("http://127.0.0.1:{port}"),
        sibling,
        _sibling_dyn: dyn_sibling,
        home,
    }
}

async fn post(s: &Server, path: &str, body: &str, hdrs: &[(&str, &str)]) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{}{path}", s.base))
        .body(body.to_string())
        .header("content-type", "application/json");
    for (k, v) in hdrs {
        req = req.header(*k, *v);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn github_post(
    s: &Server,
    route: &str,
    body: &str,
    delivery: &str,
    event: &str,
) -> (u16, Value) {
    let sig = github_sig("gh-secret", body.as_bytes());
    post(
        s,
        &format!("/webhooks/{route}"),
        body,
        &[
            ("X-Hub-Signature-256", &sig),
            ("X-GitHub-Delivery", delivery),
            ("X-GitHub-Event", event),
        ],
    )
    .await
}

#[tokio::test]
async fn signed_event_is_admitted_once_with_route_metadata() {
    let mut s = server(json!({"gh": {"secret": "gh-secret", "events": ["pull_request"], "prompt": "PR {pull_request.number}", "toolsets": [" web ", ""], "skills": ["review"]}}), json!({})).await;
    let body = r#"{"pull_request": {"number": 42}}"#;
    let (st, r) = github_post(&s, "gh", body, "d-1", "pull_request").await;
    assert_eq!(st, 202);
    assert_eq!(
        r,
        json!({"status": "accepted", "route": "gh", "event": "pull_request", "delivery_id": "d-1"})
    );
    let Inbound::Message(ev) = recv(&mut s.rx).await else {
        panic!()
    };
    assert_eq!(ev.text, "PR 42");
    assert_eq!(ev.source.platform, "webhook");
    assert_eq!(ev.source.chat_id, session_chat_id(None, "gh", "d-1"));
    assert_eq!(ev.source.user_id.as_deref(), Some("webhook:gh"));
    assert_eq!(ev.metadata["allow_gateway_control"], false);
    assert_eq!(ev.metadata["toolsets"], json!(["web"]));
    assert_eq!(ev.metadata["skills"], json!(["review"]));

    let (st, r) = github_post(&s, "gh", body, "d-1", "pull_request").await;
    assert_eq!((st, r["status"].as_str()), (200, Some("duplicate")));
    let (st, r) = github_post(&s, "gh", body, "d-2", "push").await;
    assert_eq!(
        (st, r),
        (200, json!({"status": "ignored", "event": "push"}))
    );
    expect_none(&mut s.rx).await;
    s.adapter.disconnect().await;
}

#[tokio::test]
async fn bad_signature_and_unknown_route_look_alike() {
    let s = server(json!({"gh": {"secret": "gh-secret"}}), json!({})).await;
    let (st, r) = post(
        &s,
        "/webhooks/gh",
        "{}",
        &[("X-Hub-Signature-256", "sha256=00")],
    )
    .await;
    assert_eq!((st, r), (404, json!({"error": "Unknown route: gh"})));
    let (st, r) = post(&s, "/webhooks/nope", "{}", &[]).await;
    assert_eq!((st, r), (404, json!({"error": "Unknown route: nope"})));
    let (st, _) = post(&s, "/p/other/webhooks/gh", "{}", &[]).await;
    assert_eq!(st, 404, "foreign profile prefix");
    s.adapter.disconnect().await;
}

#[tokio::test]
async fn rate_limit_rejects_past_the_window_budget() {
    let s = server(
        json!({"open": {"secret": "INSECURE_NO_AUTH"}}),
        json!({"rate_limit": 2}),
    )
    .await;
    for i in 0..2 {
        assert_eq!(
            post(
                &s,
                "/webhooks/open",
                "{}",
                &[("X-Request-ID", &format!("r{i}"))]
            )
            .await
            .0,
            202
        );
    }
    let (st, r) = post(&s, "/webhooks/open", "{}", &[("X-Request-ID", "r9")]).await;
    assert_eq!((st, r), (429, json!({"error": "Rate limit exceeded"})));
    s.adapter.disconnect().await;
}

#[tokio::test]
async fn insecure_no_auth_refuses_non_loopback_bind() {
    let home = tempfile::tempdir().unwrap();
    let gw = gateway(
        home.path(),
        "webhook",
        None,
        json!({"host": "0.0.0.0", "port": 0, "routes": {"t": {"secret": "INSECURE_NO_AUTH"}}}),
        &[],
    );
    let a = WebhookAdapter::new(home.path(), gw).unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let e = a.connect_on(tx).await.unwrap_err().to_string();
    assert_eq!(
        e,
        "[webhook] Route 't' uses INSECURE_NO_AUTH secret but is bound to non-loopback host '0.0.0.0'. INSECURE_NO_AUTH is for local testing only. Refusing to start to prevent accidental exposure."
    );
}

#[tokio::test]
async fn route_validation_errors_match_upstream() {
    let home = tempfile::tempdir().unwrap();
    let cases = [
        (
            json!({"r": {}}),
            "[webhook] Route 'r' HMAC secret is missing, blank, or not a string. Set 'secret' on the route or globally. For testing without auth, set secret to 'INSECURE_NO_AUTH'.",
        ),
        (
            json!({"r": {"secret": "s", "signature": "svix"}}),
            "[webhook] Route 'r' has signature 'svix'; expected one of generic, github, gitlab, linear (or omit it to accept every supported scheme).",
        ),
        (
            json!({"r": {"secret": "s", "deliver_only": true}}),
            "[webhook] Route 'r' has deliver_only=true but deliver is 'log'. Direct delivery requires a real target (telegram, discord, slack, github_comment, etc.).",
        ),
        (
            json!({"r": {"secret": "s", "coalesce": {"key": " "}}}),
            "[webhook] Route 'r' has a coalesce block without a non-empty string 'key'. Set coalesce.key to a payload field (e.g. 'pull_request.number') or a template (e.g. '{repository.full_name}#{number}').",
        ),
        (
            json!({"r": {"secret": "s", "coalesce": {"key": "n", "window_seconds": 0}}}),
            "[webhook] Route 'r' coalesce.window_seconds must be a positive number, got 0.",
        ),
    ];
    for (routes, want) in cases {
        let gw = gateway(
            home.path(),
            "webhook",
            None,
            json!({"host": "127.0.0.1", "port": 0, "routes": routes}),
            &[],
        );
        let a = WebhookAdapter::new(home.path(), gw).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(a.connect_on(tx).await.unwrap_err().to_string(), want);
    }
}

#[tokio::test]
async fn deliver_only_pushes_the_rendered_template_to_a_sibling() {
    let mut s = server(
        json!({"alert": {"secret": "INSECURE_NO_AUTH", "deliver_only": true, "deliver": "telegram", "prompt": "Alert: {msg}", "deliver_extra": {"chat_id": "{chat}", "thread_id": 9}}}),
        json!({}),
    )
    .await;
    let (st, r) = post(
        &s,
        "/webhooks/alert",
        r#"{"msg": "disk full", "chat": "-100"}"#,
        &[("X-Request-ID", "a1")],
    )
    .await;
    assert_eq!(
        (st, r["status"].as_str(), r["target"].as_str()),
        (200, Some("delivered"), Some("telegram"))
    );
    let sent = s.sibling.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (sent[0].0.as_str(), sent[0].1.as_str()),
        ("-100", "Alert: disk full")
    );
    assert_eq!(sent[0].2["thread_id"], 9);
    expect_none(&mut s.rx).await;
    s.adapter.disconnect().await;
}

#[tokio::test]
async fn agent_reply_goes_to_the_recorded_destination_and_silence_is_dropped() {
    let mut s = server(json!({"r": {"secret": "INSECURE_NO_AUTH", "deliver": "telegram", "deliver_extra": {"chat_id": "55"}}}), json!({})).await;
    post(&s, "/webhooks/r", r#"{"x": 1}"#, &[("X-Request-ID", "q1")]).await;
    let Inbound::Message(ev) = recv(&mut s.rx).await else {
        panic!()
    };
    assert!(
        s.adapter
            .send(&ev.source.chat_id, "[SILENT]", None, &Metadata::new())
            .await
            .success
    );
    assert!(
        s.sibling.sent.lock().unwrap().is_empty(),
        "silence marker is not delivered"
    );
    assert!(
        s.adapter
            .send(&ev.source.chat_id, "done", None, &Metadata::new())
            .await
            .success
    );
    assert_eq!(s.sibling.sent.lock().unwrap()[0].1, "done");
    let miss = s
        .adapter
        .send("webhook:v2:unknown", "x", None, &Metadata::new())
        .await;
    assert_eq!(
        miss.error.as_deref(),
        Some("Webhook destination unavailable or unauthorized")
    );
    s.adapter.disconnect().await;
}

#[tokio::test]
async fn coalescing_keeps_the_latest_event_and_notes_the_count() {
    let mut s = server(
        json!({"pr": {"secret": "INSECURE_NO_AUTH", "prompt": "rev {rev}", "coalesce": {"key": "pull_request.number", "window_seconds": 0.2}}}),
        json!({}),
    )
    .await;
    let (st, r) = post(
        &s,
        "/webhooks/pr",
        r#"{"pull_request": {"number": 1}, "rev": "a"}"#,
        &[("X-Request-ID", "c1")],
    )
    .await;
    assert_eq!((st, r["status"].as_str()), (202, Some("coalesced")));
    post(
        &s,
        "/webhooks/pr",
        r#"{"pull_request": {"number": 1}, "rev": "b"}"#,
        &[("X-Request-ID", "c2")],
    )
    .await;
    // An unresolved key dispatches at once.
    let (_, r) = post(
        &s,
        "/webhooks/pr",
        r#"{"rev": "z"}"#,
        &[("X-Request-ID", "c3")],
    )
    .await;
    assert_eq!(r["status"], "accepted");
    let Inbound::Message(now) = recv(&mut s.rx).await else {
        panic!()
    };
    assert_eq!(now.text, "rev z");
    let Inbound::Message(ev) = recv(&mut s.rx).await else {
        panic!()
    };
    assert_eq!(
        ev.text,
        "rev b\n\n(Note: 2 webhook events for this item arrived in quick succession and were coalesced — this is the most recent one; earlier events are superseded.)"
    );
    assert_eq!(ev.message_id.as_deref(), Some("c2"));
    expect_none(&mut s.rx).await;
    s.adapter.disconnect().await;
}

#[tokio::test]
async fn mcp_event_route_answers_control_envelopes() {
    let mut s = server(json!({"ev": {"secret": "INSECURE_NO_AUTH", "mcp_event": {"server": "srv", "name": "issues"}, "prompt": "Event: {data}"}}), json!({})).await;
    let (st, r) = post(
        &s,
        "/webhooks/ev",
        r#"{"type": "verification", "challenge": "abc"}"#,
        &[],
    )
    .await;
    assert_eq!((st, r), (200, json!({"challenge": "abc"})));
    let (st, _) = post(
        &s,
        "/webhooks/ev",
        &format!(
            r#"{{"type": "verification", "challenge": "{}"}}"#,
            "x".repeat(513)
        ),
        &[],
    )
    .await;
    assert_eq!(st, 400);
    let (st, r) = post(
        &s,
        "/webhooks/ev",
        r#"{"type": "gap", "cursor": "c-9"}"#,
        &[],
    )
    .await;
    assert_eq!((st, r), (200, json!({"status": "gap"})));
    let (st, r) = post(&s, "/webhooks/ev", r#"{"type": "weird"}"#, &[]).await;
    assert_eq!(
        (st, r),
        (200, json!({"status": "ignored", "type": "weird"}))
    );
    let (st, r) = post(
        &s,
        "/webhooks/ev",
        r#"{"eventId": "e1", "cursor": "c-10", "data": {"id": 3}}"#,
        &[],
    )
    .await;
    assert_eq!((st, r["delivery_id"].as_str()), (202, Some("mcp-event:e1")));
    let Inbound::Message(ev) = recv(&mut s.rx).await else {
        panic!()
    };
    assert_eq!(ev.text, "Event: {\n  \"id\": 3\n}");
    s.adapter.disconnect().await;
}

#[cfg(unix)]
#[tokio::test]
async fn route_script_can_drop_or_transform_the_payload() {
    let mut s = server(
        json!({"sc": {"secret": "INSECURE_NO_AUTH", "script": "gate.sh", "prompt": "got {who}"}}),
        json!({}),
    )
    .await;
    std::fs::create_dir_all(s.home.path().join("scripts")).unwrap();
    std::fs::write(
        s.home.path().join("scripts/gate.sh"),
        "read body\ncase \"$body\" in *drop*) echo '{\"__hermes_ignore__\": true}';; *) echo '{\"who\": \"script\"}';; esac\n",
    )
    .unwrap();
    let (st, r) = post(
        &s,
        "/webhooks/sc",
        r#"{"k": "drop"}"#,
        &[("X-Request-ID", "s1")],
    )
    .await;
    assert_eq!(
        (st, r),
        (
            200,
            json!({"status": "ignored", "reason": "script", "route": "sc"})
        )
    );
    let (st, _) = post(
        &s,
        "/webhooks/sc",
        r#"{"k": "keep"}"#,
        &[("X-Request-ID", "s2")],
    )
    .await;
    assert_eq!(st, 202);
    let Inbound::Message(ev) = recv(&mut s.rx).await else {
        panic!()
    };
    assert_eq!(ev.text, "got script");
    s.adapter.disconnect().await;
}

#[tokio::test]
async fn dynamic_routes_hot_reload_from_subscriptions_file() {
    let mut s = server(json!({}), json!({})).await;
    assert_eq!(post(&s, "/webhooks/dyn", "{}", &[]).await.0, 404);
    std::fs::write(
        s.home.path().join("webhook_subscriptions.json"),
        r#"{"dyn": {"secret": "INSECURE_NO_AUTH", "prompt": "dynamic {a}"}, "bad": {"secret": "INSECURE_NO_AUTH", "deliver": "fax"}}"#,
    )
    .unwrap();
    assert_eq!(post(&s, "/webhooks/dyn", r#"{"a": 1}"#, &[]).await.0, 202);
    let Inbound::Message(ev) = recv(&mut s.rx).await else {
        panic!()
    };
    assert_eq!(ev.text, "dynamic 1");
    assert_eq!(
        post(&s, "/webhooks/bad", "{}", &[]).await.0,
        404,
        "undispatchable target is skipped"
    );
    s.adapter.disconnect().await;
}
