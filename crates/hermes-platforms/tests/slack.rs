//! Slack adapter against a fake Web API (axum, form-encoded methods + file CDN + upload URL) and a
//! fake Socket Mode server (tokio-tungstenite): connect/ack, reconnect on `disconnect`, fatal
//! auth, message gating and dedup, thread sessions and hydration, uploads, downloads, reactions,
//! slash commands with ephemeral replies, approval and clarify buttons.

mod common;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use common::{expect_none, gateway, recording_sleep, recv};
use futures::{SinkExt, StreamExt};
use hermes_gateway::platform::{
    ExecApprovalPrompt, Inbound, Interaction, InteractionReply, MediaKind, MessageEvent,
    MessageType, Metadata, PlatformAdapter, ProcessingOutcome,
};
use hermes_platforms::slack::{SlackAdapter, SlackOptions};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

type Ws = WebSocketStream<TcpStream>;
/// `(method or "upload" or "GET <path>", form params, Authorization)`.
type Call = (String, Map<String, Value>, String);

// ---- fake Web API --------------------------------------------------------------------------------

#[derive(Default)]
struct FakeApi {
    /// In arrival order.
    calls: Mutex<Vec<Call>>,
    overrides: Mutex<HashMap<String, Value>>,
    ws_url: Mutex<String>,
    base: Mutex<String>,
    /// CDN path → (content type, body).
    files: Mutex<HashMap<String, (String, Vec<u8>)>>,
}

impl FakeApi {
    fn calls(&self, name: &str) -> Vec<(Map<String, Value>, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == name)
            .map(|c| (c.1.clone(), c.2.clone()))
            .collect()
    }
    fn names(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.0.clone())
            .collect()
    }
    fn set(&self, method: &str, reply: Value) {
        self.overrides.lock().unwrap().insert(method.into(), reply);
    }
}

async fn serve_api(api: Arc<FakeApi>) -> String {
    let a = api.clone();
    let app = axum::Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let api = a.clone();
            async move {
                let path = uri.path().to_string();
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                if method == Method::GET {
                    api.calls
                        .lock()
                        .unwrap()
                        .push((format!("GET {path}"), Map::new(), auth));
                    let (ct, data) = api
                        .files
                        .lock()
                        .unwrap()
                        .get(&path)
                        .cloned()
                        .unwrap_or_default();
                    return (StatusCode::OK, [("content-type", ct)], data);
                }
                if path.starts_with("/upload/") {
                    api.calls
                        .lock()
                        .unwrap()
                        .push(("upload".into(), Map::new(), auth));
                    return (
                        StatusCode::OK,
                        [("content-type", "text/plain".into())],
                        b"OK".to_vec(),
                    );
                }
                // Slash response_url: JSON body; `/response/fail…` answers 500.
                if path.starts_with("/response/") {
                    let json: Map<String, Value> =
                        serde_json::from_slice(&body).unwrap_or_default();
                    api.calls
                        .lock()
                        .unwrap()
                        .push(("response".into(), json, path.clone()));
                    let status = if path.contains("fail") {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::OK
                    };
                    return (
                        status,
                        [("content-type", "text/plain".into())],
                        b"ok".to_vec(),
                    );
                }
                let name = path.trim_start_matches("/api/").to_string();
                let form: Map<String, Value> = form_urlencoded::parse(&body)
                    .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
                    .collect();
                api.calls.lock().unwrap().push((name.clone(), form, auth));
                let base = api.base.lock().unwrap().clone();
                let reply = api
                    .overrides
                    .lock()
                    .unwrap()
                    .get(&name)
                    .cloned()
                    .unwrap_or_else(|| match name.as_str() {
                        "auth.test" => json!({"ok": true, "user_id": "UBOT", "user": "hermes",
                            "team_id": "T1", "team": "Acme", "bot_id": "B1"}),
                        "apps.connections.open" => {
                            json!({"ok": true, "url": api.ws_url.lock().unwrap().clone()})
                        }
                        "users.info" => json!({"ok": true, "user": {"name": "alice",
                            "profile": {"display_name": "Alice"}}}),
                        "conversations.info" => json!({"ok": true, "channel": {"name": "general"}}),
                        "chat.postMessage" => json!({"ok": true, "ts": "900.000001"}),
                        "files.getUploadURLExternal" => json!({"ok": true,
                            "upload_url": format!("{base}/upload/F9"), "file_id": "F9"}),
                        _ => json!({"ok": true}),
                    });
                (
                    StatusCode::OK,
                    [("content-type", "application/json".into())],
                    reply.to_string().into_bytes(),
                )
            }
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let base = format!("http://{addr}");
    *api.base.lock().unwrap() = base.clone();
    base
}

/// Socket Mode server: sends `hello` on every connection and hands the socket to the test.
async fn serve_socket() -> (String, tokio::sync::mpsc::UnboundedReceiver<Ws>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = l.accept().await {
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::text(json!({"type": "hello"}).to_string()))
                .await
                .unwrap();
            let _ = tx.send(ws);
        }
    });
    (format!("ws://{addr}/link"), rx)
}

async fn next_json(ws: &mut Ws) -> Value {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("socket read timed out")
            .expect("closed")
            .unwrap();
        if let Message::Text(t) = m {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

/// Send one envelope and return the client's ack.
async fn envelope(ws: &mut Ws, id: &str, kind: &str, payload: Value) -> Value {
    ws.send(Message::text(
        json!({"envelope_id": id, "type": kind, "payload": payload}).to_string(),
    ))
    .await
    .unwrap();
    next_json(ws).await
}

async fn event(ws: &mut Ws, id: &str, ev: Value) {
    let ack = envelope(ws, id, "events_api", json!({"team_id": "T1", "event": ev})).await;
    assert_eq!(ack, json!({"envelope_id": id}));
}

fn dm(ts: &str, text: &str) -> Value {
    json!({"type": "message", "channel": "D1", "channel_type": "im", "user": "U1", "text": text,
        "ts": ts, "client_msg_id": format!("c-{ts}"), "team": "T1"})
}

fn chan(ts: &str, text: &str) -> Value {
    json!({"type": "message", "channel": "C1", "channel_type": "channel", "user": "U1",
        "text": text, "ts": ts, "client_msg_id": format!("c-{ts}"), "team": "T1"})
}

fn test_file_url(u: &str) -> bool {
    u.starts_with("http://127.0.0.1:") && u.contains("/files-pri/")
}

struct Fixture {
    adapter: SlackAdapter,
    rx: tokio::sync::mpsc::UnboundedReceiver<Inbound>,
    tx: tokio::sync::mpsc::UnboundedSender<Inbound>,
    api: Arc<FakeApi>,
    conns: tokio::sync::mpsc::UnboundedReceiver<Ws>,
    home: tempfile::TempDir,
}

static APP_TOKENS: AtomicUsize = AtomicUsize::new(0);

async fn fixture(extra: Value, env: &[(&str, &str)], token: &str) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "security:\n  allow_private_urls: true\n",
    )
    .unwrap();
    let api = Arc::new(FakeApi::default());
    let base = serve_api(api.clone()).await;
    let (ws_url, conns) = serve_socket().await;
    *api.ws_url.lock().unwrap() = ws_url;
    // Each test holds its own app-token lock.
    let app = format!("xapp-test-{}", APP_TOKENS.fetch_add(1, Ordering::SeqCst));
    let mut all: Vec<(&str, &str)> = vec![("SLACK_APP_TOKEN", &app), ("SLACK_ALLOWED_USERS", "U1")];
    all.extend_from_slice(env);
    let gw = gateway(home.path(), "slack", Some(token), extra, &all);
    let (sleep, _) = recording_sleep();
    let opts = SlackOptions {
        api_base: format!("{base}/api"),
        sleep,
        backoff_min: Duration::from_millis(5),
        backoff_max: Duration::from_millis(20),
        file_url_ok: test_file_url,
    };
    let adapter = SlackAdapter::new(home.path(), "en", gw, opts).unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    Fixture {
        adapter,
        rx,
        tx,
        api,
        conns,
        home,
    }
}

struct H {
    f: Fixture,
    ws: Ws,
}

async fn harness(extra: Value, env: &[(&str, &str)]) -> H {
    let mut f = fixture(extra, env, "xoxb-test").await;
    f.adapter.connect(f.tx.clone(), false).await.unwrap();
    let ws = f.conns.recv().await.unwrap();
    H { f, ws }
}

async fn msg(h: &mut H) -> MessageEvent {
    match recv(&mut h.f.rx).await {
        Inbound::Message(m) => m,
        other => panic!("{other:?}"),
    }
}

#[test]
fn new_needs_bot_and_app_tokens() {
    let home = tempfile::tempdir().unwrap();
    let gw = gateway(home.path(), "slack", Some("xoxb-1"), json!({}), &[]);
    assert!(SlackAdapter::new(home.path(), "en", gw, SlackOptions::default()).is_none());
    let gw = gateway(
        home.path(),
        "slack",
        None,
        json!({}),
        &[("SLACK_APP_TOKEN", "xapp-1")],
    );
    assert!(SlackAdapter::new(home.path(), "en", gw, SlackOptions::default()).is_none());
    let gw = gateway(
        home.path(),
        "slack",
        Some("xoxb-1"),
        json!({}),
        &[("SLACK_APP_TOKEN", "xapp-1")],
    );
    let a = SlackAdapter::new(home.path(), "en", gw, SlackOptions::default()).unwrap();
    assert_eq!(a.name(), "slack");
    assert_eq!(a.max_message_length(), 39000);
}

#[tokio::test]
async fn connect_authenticates_opens_socket_and_acks_envelopes() {
    let mut h = harness(json!({}), &[]).await;
    let auth = h.f.api.calls("auth.test");
    assert_eq!(auth.len(), 1);
    assert_eq!(auth[0].1, "Bearer xoxb-test");
    let open = h.f.api.calls("apps.connections.open");
    assert_eq!(open.len(), 1);
    assert!(open[0].1.starts_with("Bearer xapp-test-"), "{}", open[0].1);
    // An unhandled event type is acked with the same envelope id and nothing else.
    event(
        &mut h.ws,
        "env-1",
        json!({"type": "user_change", "user": {"id": "U1"}}),
    )
    .await;
    expect_none(&mut h.f.rx).await;
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn dm_is_delivered_once_even_with_app_mention_twin() {
    let mut h = harness(json!({}), &[]).await;
    event(&mut h.ws, "e1", dm("100.000001", "hello there")).await;
    let m = msg(&mut h).await;
    assert_eq!(m.text, "hello there");
    assert_eq!(m.source.chat_type, "dm");
    assert_eq!(m.source.chat_id, "D1");
    assert_eq!(m.source.user_name.as_deref(), Some("Alice"));
    assert_eq!(m.source.scope_id.as_deref(), Some("T1"));
    // DM top-level threads are their own session.
    assert_eq!(m.source.thread_id.as_deref(), Some("100.000001"));
    assert_eq!(m.reply_expected, Some(true));

    let mut twin = chan("200.000001", "<@UBOT> ping");
    event(&mut h.ws, "e2", twin.clone()).await;
    twin["type"] = json!("app_mention");
    event(&mut h.ws, "e3", twin).await;
    assert_eq!(msg(&mut h).await.text, "ping");
    expect_none(&mut h.f.rx).await;
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn channel_gating_and_session_threads() {
    let mut h = harness(json!({}), &[]).await;
    event(&mut h.ws, "e1", chan("300.000001", "just chatting")).await;
    expect_none(&mut h.f.rx).await;

    event(&mut h.ws, "e2", chan("300.000002", "<@UBOT> hi")).await;
    let m = msg(&mut h).await;
    assert_eq!(m.text, "hi");
    assert_eq!(m.source.chat_type, "group");
    // A top-level mention starts its own thread session.
    assert_eq!(m.source.thread_id.as_deref(), Some("300.000002"));
    h.f.adapter.disconnect().await;

    let mut h = harness(json!({"reply_in_thread": false}), &[]).await;
    event(&mut h.ws, "e3", chan("301.000001", "<@UBOT> flat")).await;
    let m = msg(&mut h).await;
    assert_eq!(m.text, "flat");
    assert_eq!(m.source.thread_id, None);
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn unauthorized_channel_sender_is_dropped_before_lookups() {
    let mut h = harness(json!({}), &[]).await;
    let mut ev = chan("310.000001", "<@UBOT> let me in");
    ev["user"] = json!("U666");
    event(&mut h.ws, "e1", ev).await;
    expect_none(&mut h.f.rx).await;
    assert!(h.f.api.calls("users.info").is_empty());
    assert!(h.f.api.calls("conversations.info").is_empty());
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn disconnect_envelope_reconnects_with_a_fresh_url() {
    let mut h = harness(json!({}), &[]).await;
    h.ws.send(Message::text(
        json!({"type": "disconnect", "reason": "refresh_requested"}).to_string(),
    ))
    .await
    .unwrap();
    let mut ws2 = tokio::time::timeout(Duration::from_secs(5), h.f.conns.recv())
        .await
        .expect("no reconnect")
        .unwrap();
    assert_eq!(h.f.api.calls("apps.connections.open").len(), 2);
    event(&mut ws2, "after", dm("400.000001", "still here")).await;
    assert_eq!(msg(&mut h).await.text, "still here");
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn invalid_app_token_is_fatal_without_retry() {
    let mut f = fixture(json!({}), &[], "xoxb-test").await;
    f.api.set(
        "apps.connections.open",
        json!({"ok": false, "error": "invalid_auth"}),
    );
    let err = f.adapter.connect(f.tx.clone(), false).await.unwrap_err();
    assert!(err.to_string().contains("invalid_auth"), "{err}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.api.calls("apps.connections.open").len(), 1);
    assert!(
        f.conns.try_recv().is_err(),
        "socket opened despite fatal auth"
    );
}

#[tokio::test]
async fn upload_uses_external_upload_flow_in_thread() {
    let h = harness(json!({}), &[]).await;
    let path = h.f.home.path().join("report.pdf");
    std::fs::write(&path, b"%PDF-1.4 fake").unwrap();
    let meta = Metadata::from_iter([("thread_id".to_string(), json!("500.000001"))]);
    let r =
        h.f.adapter
            .send_media(
                "C1",
                MediaKind::Document,
                path.to_str().unwrap(),
                Some("the report"),
                &meta,
            )
            .await;
    assert!(r.success, "{r:?}");
    let names: Vec<String> =
        h.f.api
            .names()
            .into_iter()
            .filter(|n| n.starts_with("files.") || n == "upload")
            .collect();
    assert_eq!(
        names,
        [
            "files.getUploadURLExternal",
            "upload",
            "files.completeUploadExternal"
        ]
    );
    let get = &h.f.api.calls("files.getUploadURLExternal")[0].0;
    assert_eq!(get["filename"], "report.pdf");
    assert_eq!(get["length"], "13");
    let done = &h.f.api.calls("files.completeUploadExternal")[0].0;
    assert_eq!(done["channel_id"], "C1");
    assert_eq!(done["thread_ts"], "500.000001");
    assert_eq!(done["initial_comment"], "the report");
    let files: Value = serde_json::from_str(done["files"].as_str().unwrap()).unwrap();
    assert_eq!(files, json!([{"id": "F9", "title": "report.pdf"}]));
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn downloads_are_cdn_gated_and_html_becomes_a_notice() {
    let mut h = harness(json!({}), &[]).await;
    let base = h.f.api.base.lock().unwrap().clone();
    let port = base.rsplit(':').next().unwrap().to_string();
    h.f.api.files.lock().unwrap().insert(
        "/files-pri/T1-F1/a.pdf".into(),
        ("application/pdf".into(), b"%PDF-1.4 body".to_vec()),
    );
    h.f.api.files.lock().unwrap().insert(
        "/files-pri/T1-F2/b.png".into(),
        (
            "text/html; charset=utf-8".into(),
            b"<html>login</html>".to_vec(),
        ),
    );
    let mut ev = dm("600.000001", "see files");
    ev["subtype"] = json!("file_share");
    ev["files"] = json!([
        {"id": "F0", "name": "x.pdf", "mimetype": "application/pdf", "size": 5,
            "url_private_download": format!("http://localhost:{port}/files-pri/T1-F0/x.pdf")},
        {"id": "F1", "name": "a.pdf", "mimetype": "application/pdf", "size": 13,
            "url_private_download": format!("{base}/files-pri/T1-F1/a.pdf")},
        {"id": "F2", "name": "b.png", "mimetype": "image/png", "size": 18,
            "url_private_download": format!("{base}/files-pri/T1-F2/b.png")},
    ]);
    event(&mut h.ws, "e1", ev).await;
    let m = msg(&mut h).await;
    // The non-CDN host never saw a request (token exfiltration guard).
    assert!(h.f.api.calls("GET /files-pri/T1-F0/x.pdf").is_empty());
    let got = h.f.api.calls("GET /files-pri/T1-F1/a.pdf");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].1, "Bearer xoxb-test");
    assert_eq!(m.media_types, ["application/pdf"]);
    assert_eq!(m.message_type, MessageType::Document);
    assert!(std::path::Path::new(&m.media_urls[0]).exists());
    assert!(
        m.text.starts_with("[Slack attachment notice]\n- Slack attachment access failed for b.png: Slack returned an HTML/login or non-media response."),
        "{}",
        m.text
    );
    assert!(m.text.ends_with("\n\nsee files"));
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn first_thread_reply_hydrates_once_and_persists_watermark() {
    let mut h = harness(json!({}), &[]).await;
    h.f.api.set(
        "conversations.replies",
        json!({"ok": true, "messages": [
            {"ts": "700.000001", "user": "U1", "text": "root question", "client_msg_id": "r"},
            {"ts": "700.000002", "user": "U1", "text": "follow-up", "client_msg_id": "f"}
        ]}),
    );
    let mut first = dm("700.000002", "follow-up");
    first["thread_ts"] = json!("700.000001");
    event(&mut h.ws, "e1", first).await;
    let m = msg(&mut h).await;
    assert_eq!(h.f.api.calls("conversations.replies").len(), 1);
    assert_eq!(m.source.thread_id.as_deref(), Some("700.000001"));
    assert!(
        m.text.starts_with(
            "[Thread context — prior messages in this thread (not yet in conversation history):]\n[thread parent] Alice: root question\n[End of thread context]\n\n\n\n[New message]\nfollow-up"
        ),
        "{}",
        m.text
    );
    let mut second = dm("700.000003", "and more");
    second["thread_ts"] = json!("700.000001");
    event(&mut h.ws, "e2", second).await;
    assert_eq!(msg(&mut h).await.text, "and more");
    assert_eq!(h.f.api.calls("conversations.replies").len(), 1);
    // Persisted off the runtime: wait for the newest snapshot.
    let path = h.f.home.path().join("gateway/slack_threads.json");
    let mut watermark = Value::Null;
    for _ in 0..100 {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let file: Value = serde_json::from_str(&raw).unwrap();
            watermark = file["threads"]["D1:700.000001"]["watermark"].clone();
            if watermark == "700.000003" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(watermark, "700.000003");
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn lifecycle_reactions_on_addressed_messages() {
    let mut h = harness(json!({}), &[]).await;
    event(&mut h.ws, "e1", dm("800.000001", "react please")).await;
    let m = msg(&mut h).await;
    h.f.adapter.on_processing_start(&m).await;
    h.f.adapter
        .on_processing_complete(&m, ProcessingOutcome::Success)
        .await;
    let seen: Vec<(String, Value)> =
        h.f.api
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0.starts_with("reactions."))
            .map(|c| (c.0.clone(), c.1["name"].clone()))
            .collect();
    assert_eq!(
        seen,
        [
            ("reactions.add".to_string(), json!("eyes")),
            ("reactions.remove".to_string(), json!("eyes")),
            ("reactions.add".to_string(), json!("white_check_mark")),
        ]
    );
    let add = &h.f.api.calls("reactions.add")[0].0;
    assert_eq!(add["channel"], "D1");
    assert_eq!(add["timestamp"], "800.000001");
    h.f.adapter.disconnect().await;

    let mut h = harness(json!({}), &[("SLACK_REACTIONS", "false")]).await;
    event(&mut h.ws, "e2", dm("801.000001", "no reactions")).await;
    let m = msg(&mut h).await;
    h.f.adapter.on_processing_start(&m).await;
    h.f.adapter
        .on_processing_complete(&m, ProcessingOutcome::Failure)
        .await;
    assert!(h.f.api.names().iter().all(|n| !n.starts_with("reactions.")));
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn multiple_bot_tokens_use_only_the_first() {
    let f = fixture(json!({}), &[], "xoxb-a, xoxb-b").await;
    f.adapter.connect(f.tx.clone(), false).await.unwrap();
    let auth: Vec<String> = f.api.calls("auth.test").into_iter().map(|c| c.1).collect();
    assert_eq!(auth, ["Bearer xoxb-a"]);
    f.adapter.disconnect().await;
}

// ---- slash commands and button cards (cases 6-8) -------------------------------------------------

/// Poll until the fake API saw `name` (the click handlers run after the ack).
async fn wait_call(api: &FakeApi, name: &str) -> Map<String, Value> {
    for _ in 0..100 {
        if let Some(c) = api.calls(name).pop() {
            return c.0;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no {name} call; saw {:?}", api.names());
}

fn slash(command: &str, text: &str, channel: &str, response_url: &str) -> Value {
    json!({"command": command, "text": text, "user_id": "U1", "user_name": "alice",
        "channel_id": channel, "team_id": "T1", "response_url": response_url})
}

/// A Block Kit click as Socket Mode delivers it.
fn click(user: &str, channel: &str, ts: &str, action_id: &str, value: &str) -> Value {
    json!({"type": "block_actions", "team": {"id": "T1"},
        "user": {"id": user, "name": if user == "U1" { "alice" } else { "mallory" }},
        "channel": {"id": channel},
        "message": {"ts": ts, "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "card"}}]},
        "actions": [{"action_id": action_id, "value": value}]})
}

fn posted_blocks(api: &FakeApi) -> Vec<Value> {
    let p = api.calls("chat.postMessage").pop().unwrap().0;
    serde_json::from_str(p["blocks"].as_str().unwrap()).unwrap()
}

fn action_ids(blocks: &[Value]) -> Vec<String> {
    blocks
        .iter()
        .filter(|b| b["type"] == "actions")
        .flat_map(|b| b["elements"].as_array().unwrap().iter())
        .map(|e| e["action_id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn slash_commands_map_to_gateway_commands_and_reply_ephemerally() {
    let mut h = harness(json!({}), &[]).await;
    let cmds: Vec<(String, String, String)> = hermes_gateway::runner::GATEWAY_COMMANDS
        .iter()
        .map(|(n, d, a)| (n.to_string(), d.to_string(), a.to_string()))
        .collect();
    h.f.adapter.sync_commands(&cmds).await.unwrap();
    let base = h.f.api.base.lock().unwrap().clone();

    let ack = envelope(
        &mut h.ws,
        "s1",
        "slash_commands",
        slash("/hermes", "new", "C1", &format!("{base}/response/1")),
    )
    .await;
    assert_eq!(
        ack,
        json!({"envelope_id": "s1", "payload": {"response_type": "ephemeral", "text": "Running `/hermes`…"}})
    );
    let m = msg(&mut h).await;
    assert_eq!(m.text, "/new");
    assert_eq!(m.message_type, MessageType::Command);
    assert_eq!(m.source.chat_id, "C1");
    assert_eq!(m.source.user_id.as_deref(), Some("U1"));
    // The command's reply replaces the ack privately; nothing is posted to the channel.
    let r =
        h.f.adapter
            .send("C1", "Session reset.", None, &Metadata::new())
            .await;
    assert!(r.success, "{r:?}");
    let resp = h.f.api.calls("response");
    assert_eq!(resp.len(), 1);
    assert_eq!(resp[0].0["response_type"], "ephemeral");
    assert_eq!(resp[0].0["replace_original"], true);
    assert_eq!(resp[0].0["text"], "Session reset.");
    assert!(h.f.api.calls("chat.postMessage").is_empty());
    // The context is consumed: the next reply posts normally.
    h.f.adapter
        .send("C1", "later", None, &Metadata::new())
        .await;
    assert_eq!(h.f.api.calls("chat.postMessage").len(), 1);

    envelope(
        &mut h.ws,
        "s2",
        "slash_commands",
        slash("/hermes", "  ", "D1", ""),
    )
    .await;
    assert_eq!(msg(&mut h).await.text, "/help");
    envelope(
        &mut h.ws,
        "s3",
        "slash_commands",
        slash("/hermes", "what is up", "D1", ""),
    )
    .await;
    let q = msg(&mut h).await;
    assert_eq!(q.text, "what is up");
    assert_eq!(q.message_type, MessageType::Text);

    // A failed response_url falls back to chat.postEphemeral, never a public post.
    envelope(
        &mut h.ws,
        "s4",
        "slash_commands",
        slash("/status", "", "C1", &format!("{base}/response/fail")),
    )
    .await;
    assert_eq!(msg(&mut h).await.text, "/status");
    let r =
        h.f.adapter
            .send("C1", "all good", None, &Metadata::new())
            .await;
    assert!(r.success, "{r:?}");
    let eph = h.f.api.calls("chat.postEphemeral");
    assert_eq!(eph.len(), 1);
    assert_eq!(eph[0].0["user"], "U1");
    assert_eq!(eph[0].0["text"], "all good");
    assert_eq!(h.f.api.calls("chat.postMessage").len(), 1);

    // A typed `!cmd` of a known command in a thread is that command.
    let mut bang = dm("990.000002", "!new");
    bang["thread_ts"] = json!("990.000001");
    event(&mut h.ws, "e1", bang).await;
    let m = msg(&mut h).await;
    assert_eq!(m.text, "/new");
    assert_eq!(m.message_type, MessageType::Command);
    assert_eq!(m.source.thread_id.as_deref(), Some("990.000001"));
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn approval_card_buttons_resolve_for_authorized_clickers_only() {
    let mut h = harness(json!({}), &[]).await;
    let action = |l: &str, c: &str, s: &str| (l.to_string(), c.to_string(), s.to_string());
    let prompt = ExecApprovalPrompt {
        chat_id: "C1".into(),
        session_key: "sk-1".into(),
        actions: vec![
            action("Allow once", "once", "primary"),
            action("Allow session", "session", "primary"),
            action("Always", "always", "primary"),
            action("Deny", "deny", "danger"),
        ],
        command: "rm -rf /tmp/scratch".into(),
        description: "recursive delete".into(),
        request_id: Some("req-1".into()),
        timeout_secs: 300,
        metadata: Metadata::from_iter([("thread_id".to_string(), json!("950.000001"))]),
        ..Default::default()
    };
    let r = h.f.adapter.send_exec_approval_prompt(&prompt).await;
    assert!(r.success, "{r:?}");
    assert_eq!(r.message_id.as_deref(), Some("900.000001"));
    let post = h.f.api.calls("chat.postMessage").pop().unwrap().0;
    assert_eq!(post["thread_ts"], "950.000001");
    assert_eq!(
        post["text"],
        "⚠️ Command approval required: rm -rf /tmp/scratch"
    );
    let blocks = posted_blocks(&h.f.api);
    assert_eq!(
        action_ids(&blocks),
        [
            "hermes_approve_once",
            "hermes_approve_session",
            "hermes_approve_always",
            "hermes_deny"
        ]
    );
    assert!(
        blocks[0]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("rm -rf /tmp/scratch")
    );
    assert_eq!(blocks[1]["elements"][0]["value"], "sk-1");

    // A clicker outside SLACK_ALLOWED_USERS is ignored.
    let ack = envelope(
        &mut h.ws,
        "i1",
        "interactive",
        click("U666", "C1", "900.000001", "hermes_approve_once", "sk-1"),
    )
    .await;
    assert_eq!(ack, json!({"envelope_id": "i1"}));
    expect_none(&mut h.f.rx).await;
    assert!(h.f.api.calls("chat.update").is_empty());

    envelope(
        &mut h.ws,
        "i2",
        "interactive",
        click("U1", "C1", "900.000001", "hermes_approve_once", "sk-1"),
    )
    .await;
    match recv(&mut h.f.rx).await {
        Inbound::Interaction(
            Interaction::Approval {
                request_id,
                session_key,
                choice,
                actor_id,
                ..
            },
            reply,
        ) => {
            assert_eq!(request_id.as_deref(), Some("req-1"));
            assert_eq!(session_key, "sk-1");
            assert_eq!(choice, "once");
            assert_eq!(actor_id, "U1");
            reply
                .send(InteractionReply {
                    resolved: 1,
                    ..Default::default()
                })
                .unwrap();
        }
        other => panic!("{other:?}"),
    }
    let upd = wait_call(&h.f.api, "chat.update").await;
    assert_eq!(upd["channel"], "C1");
    assert_eq!(upd["ts"], "900.000001");
    assert_eq!(upd["text"], "✅ Approved once by alice");
    let blocks: Vec<Value> = serde_json::from_str(upd["blocks"].as_str().unwrap()).unwrap();
    assert!(action_ids(&blocks).is_empty(), "buttons dropped");

    // A second click on the resolved card does nothing.
    envelope(
        &mut h.ws,
        "i3",
        "interactive",
        click("U1", "C1", "900.000001", "hermes_deny", "sk-1"),
    )
    .await;
    expect_none(&mut h.f.rx).await;
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn clarify_other_awaits_the_users_next_message() {
    let mut h = harness(json!({}), &[]).await;
    let meta = Metadata::from_iter([("thread_id".to_string(), json!("960.000001"))]);
    let choices = vec!["staging".to_string(), "prod".to_string()];
    let r =
        h.f.adapter
            .send_clarify("D1", "Which env?", &choices, "cl-1", "sk-1", &meta)
            .await;
    assert!(r.success, "{r:?}");
    let blocks = posted_blocks(&h.f.api);
    assert_eq!(
        action_ids(&blocks),
        [
            "hermes_clarify_choice_0",
            "hermes_clarify_choice_1",
            "hermes_clarify_other"
        ]
    );
    assert_eq!(blocks[0]["text"]["text"], "❓ Which env?");

    envelope(
        &mut h.ws,
        "i1",
        "interactive",
        click(
            "U1",
            "D1",
            "900.000001",
            "hermes_clarify_other",
            "cl-1|other",
        ),
    )
    .await;
    match recv(&mut h.f.rx).await {
        Inbound::Interaction(
            Interaction::Clarify {
                clarify_id,
                response,
                index,
                actor_id,
                ..
            },
            reply,
        ) => {
            assert_eq!(clarify_id, "cl-1");
            assert_eq!((response, index), (None, None), "Other awaits typed text");
            assert_eq!(actor_id, "U1");
            reply
                .send(InteractionReply {
                    resolved: 1,
                    ..Default::default()
                })
                .unwrap();
        }
        other => panic!("{other:?}"),
    }
    let upd = wait_call(&h.f.api, "chat.update").await;
    assert_eq!(upd["text"], "✏️ Awaiting typed answer from alice…");

    // The user's next message in the prompt's thread reaches the same session as plain text,
    // where the gateway's awaiting-clarify intercept takes it as the answer.
    let mut answer = dm("960.000005", "use canary");
    answer["thread_ts"] = json!("960.000001");
    event(&mut h.ws, "e1", answer).await;
    let m = msg(&mut h).await;
    assert_eq!(m.text, "use canary");
    assert_eq!(m.message_type, MessageType::Text);
    assert_eq!(m.source.user_id.as_deref(), Some("U1"));
    assert_eq!(m.source.chat_id, "D1");
    assert_eq!(m.source.thread_id.as_deref(), Some("960.000001"));
    h.f.adapter.disconnect().await;
}

#[tokio::test]
async fn pairing_dm_reaches_the_gateway_without_lookups_or_downloads() {
    // No allowlist: an unknown DM sender gets the gateway's pairing reply, nothing more.
    let mut h = harness(json!({}), &[("SLACK_ALLOWED_USERS", "")]).await;
    let base = h.f.api.base.lock().unwrap().clone();
    let mut ev = dm("990.000002", "pair me");
    ev["user"] = json!("U77");
    ev["thread_ts"] = json!("990.000001");
    ev["subtype"] = json!("file_share");
    ev["files"] = json!([{"id": "F1", "name": "a.pdf", "mimetype": "application/pdf", "size": 3,
        "url_private_download": format!("{base}/files-pri/T1-F1/a.pdf")},
        {"id": "F2", "file_access": "check_file_info"}]);
    event(&mut h.ws, "e1", ev).await;
    let m = msg(&mut h).await;
    assert_eq!(m.text, "pair me");
    assert_eq!(m.source.user_id.as_deref(), Some("U77"));
    assert_eq!(m.source.chat_type, "dm");
    assert!(m.media_urls.is_empty());
    expect_none(&mut h.f.rx).await;
    let touched: Vec<String> =
        h.f.api
            .names()
            .into_iter()
            .filter(|n| {
                n.starts_with("files.")
                    || n.starts_with("GET ")
                    || n.starts_with("conversations.")
                    || n == "users.info"
            })
            .collect();
    assert!(touched.is_empty(), "{touched:?}");
    h.f.adapter.disconnect().await;
}
