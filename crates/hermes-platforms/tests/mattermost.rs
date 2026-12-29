//! Mattermost adapter against a fake REST v4 + WebSocket server (one axum app, as the real server
//! serves both from the same base URL). Cases mirror upstream `tests/gateway/test_mattermost*.py`.

mod common;

use axum::body::Bytes;
use axum::extract::ws::{Message as AxMsg, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use common::{expect_none, gateway, recording_sleep, recv};
use hermes_gateway::platform::{
    ExecApprovalPrompt, Inbound, Interaction, InteractionReply, MessageEvent, MessageType,
    Metadata, PlatformAdapter, ProcessingOutcome, SessionSource,
};
use hermes_platforms::mattermost::{MattermostAdapter, MattermostOptions};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// file id → (name, mime, bytes)
type Files = HashMap<String, (String, String, Vec<u8>)>;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

#[derive(Default)]
struct Fake {
    /// (method, path, JSON body or Null, authorization)
    calls: Mutex<Vec<(String, String, Value, String)>>,
    files: Mutex<Files>,
    /// Status for WebSocket handshakes; 0 = upgrade.
    ws_status: AtomicU64,
    ws_attempts: AtomicUsize,
    /// A POST `posts` carrying `root_id` gets 404 "root_id not found".
    root_404: std::sync::atomic::AtomicBool,
    next: AtomicU64,
    ws_tx: Mutex<Option<mpsc::UnboundedSender<WebSocket>>>,
}

impl Fake {
    fn calls(&self, method: &str, prefix: &str) -> Vec<(String, Value)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == method && c.1.starts_with(prefix))
            .map(|c| (c.1.clone(), c.2.clone()))
            .collect()
    }
}

async fn rest(
    fake: Arc<Fake>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().trim_start_matches("/api/v4/").to_string();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let jbody: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    fake.calls
        .lock()
        .unwrap()
        .push((method.to_string(), path.clone(), jbody.clone(), auth));
    let n = fake.next.fetch_add(1, Ordering::SeqCst);
    let seg: Vec<&str> = path.split('/').collect();
    let reply = match (method.as_str(), seg.as_slice()) {
        ("GET", ["users", "me"]) => json!({"id": "bot1", "username": "hermes"}),
        ("GET", ["users", id]) => json!({"id": id, "is_bot": true}),
        ("GET", ["posts", "reply-1"]) => json!({"id": "reply-1", "root_id": "root-1"}),
        ("GET", ["posts", id, "thread"]) => {
            let author = if id.starts_with("bot-") {
                "bot1"
            } else {
                "carol"
            };
            json!({"order": [id, "x"], "posts": {
                *id: {"id": id, "user_id": "alice"},
                "x": {"id": "x", "user_id": author, "props": {"hermes_guest": *id == "bot-guest"}}}})
        }
        ("GET", ["posts", id]) => json!({"id": id, "root_id": ""}),
        ("GET", ["files", id, "info"]) => match fake.files.lock().unwrap().get(*id) {
            Some((name, mime, _)) => json!({"name": name, "mime_type": mime}),
            None => return StatusCode::NOT_FOUND.into_response(),
        },
        ("GET", ["files", id]) => {
            return match fake.files.lock().unwrap().get(*id) {
                Some((_, _, b)) => b.clone().into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            };
        }
        ("POST", ["posts"])
            if jbody.get("root_id").is_some() && fake.root_404.load(Ordering::SeqCst) =>
        {
            return (
                StatusCode::NOT_FOUND,
                axum::Json(json!({"message": "root_id post not found"})),
            )
                .into_response();
        }
        ("POST", ["posts"]) => json!({"id": format!("p-{n}")}),
        ("PUT", ["posts", id, "patch"]) => json!({"id": id}),
        ("POST", ["files"]) => json!({"file_infos": [{"id": "up-1"}]}),
        _ => json!({}),
    };
    axum::Json(reply).into_response()
}

async fn serve(fake: Arc<Fake>) -> (String, mpsc::UnboundedReceiver<WebSocket>) {
    let (tx, rx) = mpsc::unbounded_channel();
    *fake.ws_tx.lock().unwrap() = Some(tx);
    let (f1, f2) = (fake.clone(), fake.clone());
    let app = axum::Router::new()
        .route(
            "/api/v4/websocket",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let fake = f1.clone();
                async move {
                    fake.ws_attempts.fetch_add(1, Ordering::SeqCst);
                    let status = fake.ws_status.load(Ordering::SeqCst) as u16;
                    if status != 0 {
                        return StatusCode::from_u16(status).unwrap().into_response();
                    }
                    let tx = fake.ws_tx.lock().unwrap().clone().unwrap();
                    ws.on_upgrade(move |s| async move {
                        let _ = tx.send(s);
                    })
                }
            }),
        )
        .fallback(move |m: Method, u: Uri, h: HeaderMap, b: Bytes| rest(f2.clone(), m, u, h, b));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), rx)
}

struct H {
    _home: tempfile::TempDir,
    fake: Arc<Fake>,
    adapter: MattermostAdapter,
    events: mpsc::UnboundedReceiver<Inbound>,
    ws: Option<WebSocket>,
    sleeps: Arc<Mutex<Vec<Duration>>>,
}

async fn setup_with(
    extra: Value,
    env: &[(&str, &str)],
    fake: Arc<Fake>,
    backoff_max: Duration,
) -> (H, anyhow::Result<()>) {
    let home = tempfile::tempdir().unwrap();
    let (url, mut ws_rx) = serve(fake.clone()).await;
    let mut extra = extra;
    extra["url"] = json!(url);
    let mut env = env.to_vec();
    if !env.iter().any(|(k, _)| *k == "MATTERMOST_ALLOWED_USERS") {
        env.push(("MATTERMOST_ALLOWED_USERS", "alice"));
    }
    let gw = gateway(home.path(), "mattermost", Some("tok"), extra, &env);
    let (sleep, sleeps) = recording_sleep();
    let adapter = MattermostAdapter::new(
        home.path(),
        "en",
        gw,
        MattermostOptions {
            sleep,
            backoff_min: Duration::from_secs(2),
            backoff_max,
        },
    )
    .expect("adapter");
    let (tx, events) = mpsc::unbounded_channel();
    let res = adapter.connect(tx, false).await;
    let ws = if res.is_ok() && fake.ws_status.load(Ordering::SeqCst) == 0 {
        tokio::time::timeout(Duration::from_secs(5), ws_rx.recv())
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    let h = H {
        _home: home,
        fake,
        adapter,
        events,
        ws,
        sleeps,
    };
    (h, res)
}

async fn setup(extra: Value, env: &[(&str, &str)]) -> H {
    let (mut h, res) = setup_with(
        extra,
        env,
        Arc::new(Fake::default()),
        Duration::from_secs(60),
    )
    .await;
    res.unwrap();
    // Consume the authentication challenge.
    first_frame(&mut h).await;
    h
}

async fn first_frame(h: &mut H) -> Value {
    let ws = h.ws.as_mut().expect("ws");
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let AxMsg::Text(t) = m {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

async fn post(h: &mut H, channel_type: &str, post: Value) {
    let ev = json!({"event": "posted", "data": {
        "channel_type": channel_type, "sender_name": "@alice", "post": post.to_string()}});
    h.ws.as_mut()
        .unwrap()
        .send(AxMsg::Text(ev.to_string().into()))
        .await
        .unwrap();
}

async fn message(h: &mut H) -> MessageEvent {
    match recv(&mut h.events).await {
        Inbound::Message(m) => m,
        other => panic!("unexpected {other:?}"),
    }
}

fn p(id: &str, channel: &str, user: &str, msg: &str) -> Value {
    json!({"id": id, "channel_id": channel, "user_id": user, "message": msg, "type": ""})
}

#[tokio::test]
async fn connect_sends_authentication_challenge_first() {
    let (mut h, res) = setup_with(
        json!({}),
        &[],
        Arc::new(Fake::default()),
        Duration::from_secs(60),
    )
    .await;
    res.unwrap();
    assert_eq!(
        first_frame(&mut h).await,
        json!({"seq": 1, "action": "authentication_challenge", "data": {"token": "tok"}})
    );
    assert_eq!(h.fake.calls("GET", "users/me")[0].0, "users/me");
    let auth = h.fake.calls.lock().unwrap()[0].3.clone();
    assert_eq!(auth, "Bearer tok");
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn dm_post_becomes_one_message_event() {
    let mut h = setup(json!({}), &[]).await;
    post(&mut h, "D", p("p1", "dm1", "alice", "@hermes hello")).await;
    let m = message(&mut h).await;
    assert_eq!(m.text, "@hermes hello");
    assert_eq!(m.source.chat_type, "dm");
    assert_eq!(m.source.user_name.as_deref(), Some("alice"));
    assert_eq!(m.message_type, MessageType::Text);
    expect_none(&mut h.events).await;
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn channel_gating_mentions_free_and_allowed_channels() {
    let mut h = setup(json!({"free_response_channels": "free"}), &[]).await;
    post(&mut h, "O", p("a", "c1", "alice", "hi there")).await;
    expect_none(&mut h.events).await;
    post(&mut h, "O", p("b", "c1", "alice", "@HERMES hi")).await;
    assert_eq!(message(&mut h).await.text, "hi");
    post(&mut h, "O", p("c", "free", "alice", "no mention")).await;
    let m = message(&mut h).await;
    assert_eq!(
        (m.text.as_str(), m.source.chat_type.as_str()),
        ("no mention", "channel")
    );
    h.adapter.disconnect().await;

    let mut h = setup(json!({"allowed_channels": ["other"]}), &[]).await;
    post(&mut h, "O", p("d", "c1", "alice", "@hermes hi")).await;
    expect_none(&mut h.events).await;
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn dm_answers_in_the_thread_of_the_message() {
    let mut h = setup(json!({"reply_mode": "thread"}), &[]).await;
    post(&mut h, "D", p("p1", "dm1", "alice", "hello")).await;
    let first = message(&mut h).await;
    let mut second = p("p2", "dm1", "alice", "and more");
    second["root_id"] = json!("p1");
    post(&mut h, "D", second).await;
    let second = message(&mut h).await;
    for m in [&first, &second] {
        assert_eq!(m.source.thread_id.as_deref(), Some("p1"));
        assert_eq!(m.source.conversation_thread(), None);
    }

    // A message in another thread ends the mark of the turn it interrupts.
    h.adapter.on_processing_start(&first).await;
    let mut other = first.clone();
    other.message_id = Some("p9".into());
    other.source.thread_id = Some("p9".into());
    h.adapter
        .on_processing_complete(&other, ProcessingOutcome::Cancelled)
        .await;
    assert_eq!(
        h.fake.calls("DELETE", "users/bot1/posts/")[0].0,
        "users/bot1/posts/p1/reactions/eyes"
    );
    h.adapter.disconnect().await;
}

fn reply(id: &str, root: &str, msg: &str) -> Value {
    let mut v = p(id, "c1", "alice", msg);
    v["root_id"] = json!(root);
    v
}

#[tokio::test]
async fn threads_with_the_bot_need_no_mention() {
    let mut h = setup(json!({"reply_mode": "thread"}), &[]).await;
    post(&mut h, "O", reply("a", "bot-1", "1 2 1 1")).await;
    let m = message(&mut h).await;
    assert_eq!(
        (m.text.as_str(), m.source.thread_id.as_deref()),
        ("1 2 1 1", Some("bot-1"))
    );
    post(&mut h, "O", reply("b", "bot-1", "more")).await;
    assert_eq!(message(&mut h).await.text, "more");
    assert_eq!(h.fake.calls("GET", "posts/bot-1/thread").len(), 1);
    // Somebody else is addressed, or the bot is not part of the thread.
    post(&mut h, "O", reply("c", "bot-1", "@carol was meinst du?")).await;
    post(&mut h, "O", reply("d", "other", "hi")).await;
    post(&mut h, "O", reply("e", "other", "hi again")).await;
    // Only another program wrote there in its name.
    post(&mut h, "O", reply("e2", "bot-guest", "hi")).await;
    expect_none(&mut h.events).await;
    assert_eq!(h.fake.calls("GET", "posts/other/thread").len(), 1);
    // Once the bot has written there, it is.
    let meta: Metadata = [("thread_id".to_string(), json!("other"))]
        .into_iter()
        .collect();
    assert!(h.adapter.send("c1", "hello", None, &meta).await.success);
    post(&mut h, "O", reply("f", "other", "thanks")).await;
    assert_eq!(message(&mut h).await.text, "thanks");
    h.adapter.disconnect().await;

    let mut h = setup(json!({"thread_require_mention": true}), &[]).await;
    post(&mut h, "O", reply("g", "bot-1", "hi")).await;
    expect_none(&mut h.events).await;
    h.adapter.disconnect().await;
}

async fn tap(h: &mut H, user: &str, post_id: &str, emoji: &str) {
    let r = json!({"user_id": user, "post_id": post_id, "emoji_name": emoji});
    let ev = json!({"event": "reaction_added", "data": {"reaction": r.to_string()},
        "broadcast": {"channel_id": "c1"}});
    h.ws.as_mut()
        .unwrap()
        .send(AxMsg::Text(ev.to_string().into()))
        .await
        .unwrap();
}

/// The next tap that reached the gateway, answered with `reply`.
async fn interaction(h: &mut H, reply: InteractionReply) -> Interaction {
    match recv(&mut h.events).await {
        Inbound::Interaction(i, tx) => {
            tx.send(reply).unwrap();
            i
        }
        other => panic!("unexpected {other:?}"),
    }
}

/// The text of the `n`th change of a post.
async fn patched(h: &H, n: usize) -> String {
    for _ in 0..200 {
        let c = h.fake.calls("PUT", "posts/");
        if c.len() > n {
            return c[n].1["message"].as_str().unwrap().to_string();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no change of a post");
}

fn accepted() -> InteractionReply {
    InteractionReply {
        resolved: 1,
        ..Default::default()
    }
}

fn emojis(h: &H) -> Vec<String> {
    h.fake
        .calls("POST", "reactions")
        .iter()
        .map(|c| {
            assert_eq!(c.1["user_id"], "bot1");
            c.1["emoji_name"].as_str().unwrap().to_string()
        })
        .collect()
}

#[tokio::test]
async fn clarify_is_answered_by_a_tap() {
    let mut h = setup(json!({"reply_mode": "thread"}), &[]).await;
    let choices = ["Leads".to_string(), "Recruiting".to_string()];
    let meta = Metadata::default();
    let sent = h
        .adapter
        .send_clarify("c1", "Ziel?", &choices, "cl-1", "sk", &meta)
        .await;
    assert!(sent.success && h.adapter.clarify_takes_text());
    let id = sent.message_id.unwrap();
    assert_eq!(
        h.fake.calls("POST", "posts")[0].1["message"],
        "❓ Ziel?\n1. Leads\n2. Recruiting"
    );
    assert_eq!(emojis(&h), ["one", "two"]);

    // The bot's own emojis, strangers, other emojis, options and posts do nothing.
    for (user, post_id, emoji) in [
        ("bot1", id.as_str(), "one"),
        ("mallory", &id, "one"),
        ("alice", &id, "three"),
        ("alice", &id, "tada"),
        ("alice", "p-unknown", "one"),
    ] {
        tap(&mut h, user, post_id, emoji).await;
    }
    expect_none(&mut h.events).await;

    tap(&mut h, "alice", &id, "two").await;
    match interaction(&mut h, accepted()).await {
        Interaction::Clarify {
            clarify_id,
            response,
            actor_id,
            ..
        } => assert_eq!(
            (clarify_id.as_str(), response.as_deref(), actor_id.as_str()),
            ("cl-1", Some("Recruiting"), "alice")
        ),
        other => panic!("unexpected {other:?}"),
    }
    let text = patched(&h, 0).await;
    assert!(text.starts_with("❓ Ziel?") && text.ends_with("✅ answered: Recruiting"));
    // Answered once.
    tap(&mut h, "alice", &id, "one").await;
    expect_none(&mut h.events).await;
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn approval_is_answered_by_a_tap() {
    let mut h = setup(json!({}), &[]).await;
    let action = |c: &str| (c.to_string(), c.to_string(), String::new());
    let prompt = ExecApprovalPrompt {
        chat_id: "c1".into(),
        session_key: "agent:main:mattermost:channel:c1".into(),
        text: "rm -rf x".into(),
        actions: vec![action("once"), action("session"), action("deny")],
        command: "rm -rf x".into(),
        description: String::new(),
        smart_denied: false,
        request_id: Some("r1".into()),
        timeout_secs: 300,
        metadata: Metadata::default(),
    };
    let sent = h.adapter.send_exec_approval_prompt(&prompt).await;
    let id = sent.message_id.unwrap();
    assert_eq!(emojis(&h), ["white_check_mark", "x"]);

    // A refused tap says why and leaves the prompt open for somebody else.
    tap(&mut h, "alice", &id, "white_check_mark").await;
    let refused = InteractionReply {
        refusal: Some("not you".into()),
        ..Default::default()
    };
    interaction(&mut h, refused).await;
    assert!(patched(&h, 0).await.ends_with("not you"));

    tap(&mut h, "alice", &id, "x").await;
    match interaction(&mut h, accepted()).await {
        Interaction::Approval {
            request_id,
            session_key,
            choice,
            actor_id,
            ..
        } => assert_eq!(
            (
                request_id.as_deref(),
                session_key,
                choice.as_str(),
                actor_id.as_str()
            ),
            (Some("r1"), prompt.session_key.clone(), "deny", "alice")
        ),
        other => panic!("unexpected {other:?}"),
    }
    let text = patched(&h, 1).await;
    assert!(text.starts_with("rm -rf x") && !text.contains("not you"));
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn a_running_turn_is_visible() {
    let h = setup(json!({"reply_mode": "thread"}), &[]).await;
    let mut source = SessionSource::new("mattermost", "c1", "channel");
    source.thread_id = Some("root-1".into());
    let mut ev = MessageEvent {
        source,
        message_id: Some("m1".into()),
        ..Default::default()
    };
    let typing = |h: &H| h.fake.calls("POST", "users/bot1/typing");
    let removed = |h: &H| -> Vec<String> {
        let calls = h.fake.calls("DELETE", "users/bot1/posts/");
        calls.into_iter().map(|c| c.0).collect()
    };
    let pause = || tokio::time::sleep(Duration::from_millis(100));

    // Nothing runs yet.
    h.adapter.on_working(&ev, true).await;
    pause().await;
    assert!(typing(&h).is_empty());

    h.adapter.on_processing_start(&ev).await;
    h.adapter.on_processing_start(&ev).await; // reported twice
    pause().await;
    assert_eq!(emojis(&h), ["eyes"]);
    assert_eq!(
        typing(&h)[0].1,
        json!({"channel_id": "c1", "parent_id": "root-1"})
    );
    // Waits for an answer, then goes on.
    h.adapter.on_working(&ev, false).await;
    let n = typing(&h).len();
    pause().await;
    assert_eq!(typing(&h).len(), n);
    h.adapter.on_working(&ev, true).await;
    pause().await;
    assert_eq!(typing(&h).len(), n + 1);

    // A later message became the latest one: the mark goes from the message that has it.
    ev.message_id = Some("m2".into());
    h.adapter
        .on_processing_complete(&ev, ProcessingOutcome::Success)
        .await;
    assert_eq!(removed(&h), ["users/bot1/posts/m1/reactions/eyes"]);
    h.adapter.on_working(&ev, true).await;
    pause().await;
    assert_eq!(typing(&h).len(), n + 1);

    // No mark stays behind when the gateway stops during a turn.
    h.adapter.on_processing_start(&ev).await;
    h.adapter.disconnect().await;
    assert_eq!(
        removed(&h).last().unwrap(),
        "users/bot1/posts/m2/reactions/eyes"
    );
}

#[tokio::test]
async fn own_system_and_duplicate_posts_are_dropped() {
    let mut h = setup(json!({}), &[]).await;
    post(&mut h, "D", p("o1", "dm1", "bot1", "mine")).await;
    let mut sys = p("s1", "dm1", "alice", "joined");
    sys["type"] = json!("system_join_channel");
    post(&mut h, "D", sys).await;
    post(&mut h, "D", p("d1", "dm1", "alice", "once")).await;
    post(&mut h, "D", p("d1", "dm1", "alice", "once")).await;
    assert_eq!(message(&mut h).await.text, "once");
    expect_none(&mut h.events).await;
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn thread_mode_resolves_root_and_falls_back_flat_for_notify() {
    let h = setup(json!({}), &[("MATTERMOST_REPLY_MODE", "thread")]).await;
    let r = h
        .adapter
        .send("c1", "hello", Some("reply-1"), &Metadata::new())
        .await;
    assert!(r.success);
    let posts = h.fake.calls("POST", "posts");
    assert_eq!(posts[0].1["root_id"], "root-1");

    h.fake.root_404.store(true, Ordering::SeqCst);
    let mut meta = Metadata::new();
    meta.insert("notify".into(), json!(true));
    let r = h.adapter.send("c1", "final", Some("reply-1"), &meta).await;
    assert!(r.success, "{r:?}");
    let posts = h.fake.calls("POST", "posts");
    let (first, second) = (&posts[1].1, &posts[2].1);
    assert_eq!(first["root_id"], "root-1");
    assert!(second.get("root_id").is_none());
    assert!(
        second["message"]
            .as_str()
            .unwrap()
            .starts_with("⚠️ Mattermost thread delivery failed")
    );
    assert!(second["message"].as_str().unwrap().ends_with("final"));
    // Without notify there is no flat retry.
    let r = h
        .adapter
        .send("c1", "x", Some("reply-1"), &Metadata::new())
        .await;
    assert!(!r.success);
    assert_eq!(h.fake.calls("POST", "posts").len(), 4);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn long_send_is_chunked_with_mentions_disabled() {
    let h = setup(json!({}), &[]).await;
    let text = "word ".repeat(1800);
    let r = h.adapter.send("c1", &text, None, &Metadata::new()).await;
    assert!(r.success);
    let posts = h.fake.calls("POST", "posts");
    assert_eq!(posts.len(), 3);
    for (_, b) in &posts {
        assert_eq!(b["props"]["disable_mentions"], true);
        assert!(b.get("root_id").is_none());
        assert!(b["message"].as_str().unwrap().chars().count() <= 4000);
    }
    assert!(
        h.adapter
            .send("c1", "", None, &Metadata::new())
            .await
            .success
    );
    assert_eq!(h.fake.calls("POST", "posts").len(), 3);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn inbound_image_cached_only_for_authorized_sender() {
    let mut h = setup(json!({}), &[]).await;
    h.fake.files.lock().unwrap().insert(
        "f1".into(),
        ("pic.png".into(), "image/png".into(), PNG.to_vec()),
    );
    let mut pp = p("i1", "dm1", "alice", "look");
    pp["file_ids"] = json!(["f1"]);
    post(&mut h, "D", pp).await;
    let m = message(&mut h).await;
    assert_eq!(m.message_type, MessageType::Photo);
    assert_eq!(m.media_types, vec!["image/png"]);
    assert!(std::path::Path::new(&m.media_urls[0]).exists());
    assert!(m.media_urls[0].ends_with(".png"));

    let before = h.fake.calls("GET", "files/").len();
    let mut pp = p("i2", "dm1", "mallory", "look");
    pp["file_ids"] = json!(["f1"]);
    post(&mut h, "D", pp).await;
    let m = message(&mut h).await;
    assert!(m.media_urls.is_empty());
    assert_eq!(m.message_type, MessageType::Text);
    assert_eq!(h.fake.calls("GET", "files/").len(), before);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn inbound_pdf_is_a_document() {
    let mut h = setup(json!({}), &[]).await;
    h.fake.files.lock().unwrap().insert(
        "f2".into(),
        (
            "report.pdf".into(),
            "application/pdf".into(),
            b"%PDF-1.4 x".to_vec(),
        ),
    );
    let mut pp = p("d1", "dm1", "alice", "summarize");
    pp["file_ids"] = json!(["f2"]);
    post(&mut h, "D", pp).await;
    let m = message(&mut h).await;
    assert_eq!(m.message_type, MessageType::Document);
    assert!(
        m.media_urls[0].ends_with("report.pdf"),
        "{}",
        m.media_urls[0]
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn ws_handshake_401_is_fatal_without_reconnect() {
    let fake = Arc::new(Fake::default());
    fake.ws_status.store(401, Ordering::SeqCst);
    let (h, res) = setup_with(json!({}), &[], fake, Duration::from_secs(60)).await;
    let err = res.unwrap_err().to_string();
    assert!(
        err.starts_with(
            "mattermost_auth_error: Mattermost WebSocket authentication rejected (HTTP 401)"
        ),
        "{err}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.fake.ws_attempts.load(Ordering::SeqCst), 1);
    assert!(h.sleeps.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reconnect_backoff_grows_and_caps_with_jitter() {
    let fake = Arc::new(Fake::default());
    fake.ws_status.store(500, Ordering::SeqCst);
    let (h, res) = setup_with(json!({}), &[], fake, Duration::from_secs(8)).await;
    res.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while h.sleeps.lock().unwrap().len() < 6 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.adapter.disconnect().await;
    let sleeps = h.sleeps.lock().unwrap().clone();
    let bases = [2.0, 4.0, 8.0, 8.0, 8.0, 8.0];
    for (got, base) in sleeps.iter().zip(bases) {
        let s = got.as_secs_f64();
        assert!(s >= base && s <= base * 1.2, "{s} vs {base}");
    }
    assert!(sleeps.len() >= 6);
}

#[tokio::test]
async fn from_bot_hint_triggers_account_lookup() {
    let mut h = setup(json!({}), &[("MATTERMOST_ALLOW_BOTS", "none")]).await;
    let mut pp = p("b1", "dm1", "alice", "beep");
    pp["props"] = json!({"from_bot": "true"});
    post(&mut h, "D", pp).await;
    let m = message(&mut h).await;
    assert!(m.source.is_bot);
    assert_eq!(h.fake.calls("GET", "users/alice").len(), 1);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn edit_patches_post_with_mentions_disabled() {
    let h = setup(json!({}), &[]).await;
    let r = h
        .adapter
        .edit_message("c1", "p9", "new ![a](http://x/y.png)", true)
        .await;
    assert_eq!(r.message_id.as_deref(), Some("p9"));
    let puts = h.fake.calls("PUT", "posts/p9/patch");
    assert_eq!(
        puts[0].1,
        json!({"message": "new http://x/y.png", "props": {"disable_mentions": true}})
    );
    h.adapter.disconnect().await;
}
