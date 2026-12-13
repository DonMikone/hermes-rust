//! Discord adapter against a fake Gateway v10 (tokio-tungstenite server) and a fake REST v10
//! (axum): Go `internal/discord/{adapter,gateway}_test.go` translated, plus upstream contract
//! cases (auto-thread, slash dispatch, approval buttons, safe command sync, edits).

mod common;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use common::{expect_none, gateway, recording_sleep, recv};
use futures::{SinkExt, StreamExt};
use hermes_gateway::platform::{
    ExecApprovalPrompt, Inbound, Interaction, InteractionReply, MessageType, Metadata,
    PlatformAdapter,
};
use hermes_platforms::discord::{DiscordAdapter, DiscordOptions, INTENTS};
use serde_json::{Value, json};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::frame::{Frame, FrameHeader};

const T: Duration = Duration::from_secs(5);

// ---- fake REST ---------------------------------------------------------------------------------

#[derive(Default)]
struct Rest {
    calls: Mutex<Vec<(Method, String, Value, String)>>,
    existing_commands: Mutex<Vec<Value>>,
    next: Mutex<u64>,
}

impl Rest {
    fn calls(&self, method: Method, prefix: &str) -> Vec<(String, Value)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == method && c.1.starts_with(prefix))
            .map(|c| (c.1.clone(), c.2.clone()))
            .collect()
    }
}

async fn serve_rest(rest: Arc<Rest>) -> String {
    let r = rest.clone();
    let app = axum::Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
        let rest = r.clone();
        async move {
            let path = uri.path().to_string();
            let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            let ct = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            rest.calls.lock().unwrap().push((method.clone(), path.clone(), json!({"body": body, "content_type": ct}), auth));
            let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
            let mut n = rest.next.lock().unwrap();
            *n += 1;
            let reply = match (method.as_str(), seg.as_slice()) {
                ("GET", ["channels", id]) if id.starts_with("dm") => json!({"id": id, "type": 1}),
                ("GET", ["channels", id]) => json!({"id": id, "type": 0, "name": format!("name-{id}"), "guild_id": "guild-1"}),
                ("POST", ["channels", _, "messages"]) => json!({"id": format!("m-{n}")}),
                ("POST", ["channels", c, "messages", _, "threads"]) => json!({"id": "thread-1", "type": 11, "name": body["name"], "parent_id": c, "guild_id": "guild-1"}),
                ("GET", ["applications", _, "commands"]) => Value::Array(rest.existing_commands.lock().unwrap().clone()),
                ("POST", ["applications", _, "commands"]) => json!({"id": format!("cmd-{n}")}),
                _ => json!({}),
            };
            (StatusCode::OK, axum::Json(reply))
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

// ---- fake gateway --------------------------------------------------------------------------------

struct Conn {
    ws: WebSocketStream<TcpStream>,
    path: String,
    auth: String,
}

impl Conn {
    async fn send(&mut self, v: Value) {
        self.ws.send(Message::text(v.to_string())).await.unwrap();
    }
    async fn hello(&mut self, ms: u64) {
        self.send(json!({"op": 10, "d": {"heartbeat_interval": ms}}))
            .await;
    }
    async fn dispatch(&mut self, t: &str, s: i64, d: Value) {
        self.send(json!({"op": 0, "t": t, "s": s, "d": d})).await;
    }
    /// The next JSON frame from the client.
    async fn next_json(&mut self) -> Value {
        loop {
            let m = tokio::time::timeout(T, self.ws.next())
                .await
                .expect("gateway read timed out")
                .expect("closed")
                .unwrap();
            if let Message::Text(t) = m {
                return serde_json::from_str(&t).unwrap();
            }
        }
    }
    /// The next frame with `op`. Heartbeats skipped on the way are acked, like a real gateway (an
    /// unacked beat makes the client drop the connection as a zombie).
    async fn expect_op(&mut self, op: u64) -> Value {
        loop {
            let v = self.next_json().await;
            if v["op"] == op {
                return v;
            }
            if v["op"] == 1 {
                self.send(json!({"op": 11})).await;
            }
        }
    }
    async fn ready(&mut self, s: i64) {
        self.dispatch("READY", s, json!({"user": {"id": "bot-1", "username": "hermes"}, "session_id": "sess", "application": {"id": "app-1"}})).await;
    }
    /// Keep the socket open (answering heartbeats) until the client goes away.
    async fn hold(mut self) {
        while let Some(Ok(m)) = self.ws.next().await {
            if let Message::Text(t) = m
                && serde_json::from_str::<Value>(&t).is_ok_and(|v| v["op"] == 1)
            {
                let _ = self
                    .ws
                    .send(Message::text(json!({"op": 11}).to_string()))
                    .await;
            }
        }
    }
}

type Script = Arc<dyn Fn(usize, Conn) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

async fn serve_gateway(script: Script) -> (String, Arc<Mutex<usize>>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let count = Arc::new(Mutex::new(0usize));
    let c = count.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = l.accept().await.unwrap();
            let seen = Arc::new(Mutex::new((String::new(), String::new())));
            let s2 = seen.clone();
            let ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    *s2.lock().unwrap() = (req.uri().to_string(), auth);
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            let idx = {
                let mut n = c.lock().unwrap();
                *n += 1;
                *n - 1
            };
            let (path, auth) = seen.lock().unwrap().clone();
            tokio::spawn(script(idx, Conn { ws, path, auth }));
        }
    });
    (format!("ws://{addr}/?encoding=json&v=10"), count)
}

fn message(id: &str, channel: &str, guild: Option<&str>, content: &str, author: &str) -> Value {
    let mut m = json!({"id": id, "channel_id": channel, "content": content, "type": 0,
        "author": {"id": author, "username": "alice"}, "mentions": [], "attachments": []});
    if let Some(g) = guild {
        m["guild_id"] = g.into();
    }
    m
}

struct H {
    adapter: DiscordAdapter,
    rx: tokio::sync::mpsc::UnboundedReceiver<Inbound>,
    rest: Arc<Rest>,
    _home: tempfile::TempDir,
}

async fn harness(
    script: Script,
    extra: Value,
    env: &[(&str, &str)],
    token: &str,
) -> (H, Arc<Mutex<usize>>) {
    let home = tempfile::tempdir().unwrap();
    let rest = Arc::new(Rest::default());
    let api = serve_rest(rest.clone()).await;
    let (gw_url, count) = serve_gateway(script).await;
    let mut env = env.to_vec();
    env.push(("DISCORD_ALLOW_ALL_USERS", "true"));
    let gw = gateway(home.path(), "discord", Some(token), extra, &env);
    let (sleep, _) = recording_sleep();
    let opts = DiscordOptions {
        api_base: api,
        gateway_url: gw_url,
        sleep,
        backoff_min: Duration::from_millis(5),
        backoff_max: Duration::from_millis(20),
        sync_interval: Duration::from_millis(10),
    };
    let adapter = DiscordAdapter::new(home.path(), "en", gw, opts).unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    adapter.connect(tx, false).await.unwrap();
    (
        H {
            adapter,
            rx,
            rest,
            _home: home,
        },
        count,
    )
}

async fn msg(h: &mut H) -> hermes_gateway::platform::MessageEvent {
    match recv(&mut h.rx).await {
        Inbound::Message(m) => m,
        other => panic!("{other:?}"),
    }
}

macro_rules! script {
    ([$($cap:ident),*] |$i:ident, $c:ident| $body:block) => {
        Arc::new(move |$i: usize, #[allow(unused_mut)] mut $c: Conn| {
            $(let $cap = $cap.clone();)*
            Box::pin(async move $body) as Pin<Box<dyn Future<Output = ()> + Send>>
        })
    };
    (|$i:ident, $c:ident| $body:block) => {
        script!([] |$i, $c| $body)
    };
}

#[test]
fn test_new_defaults_and_validation() {
    let home = tempfile::tempdir().unwrap();
    let gw = gateway(home.path(), "discord", None, json!({}), &[]);
    assert!(
        DiscordAdapter::new(home.path(), "en", gw, DiscordOptions::default()).is_none(),
        "token-less adapter accepted"
    );
    let gw = gateway(home.path(), "discord", Some("  tok  "), json!({}), &[]);
    let a = DiscordAdapter::new(home.path(), "en", gw, DiscordOptions::default()).unwrap();
    assert_eq!(a.name(), "discord");
    assert_eq!(a.max_message_length(), 2000);
    let d = DiscordOptions::default();
    assert_eq!(
        d.gateway_url,
        "wss://gateway.discord.gg/?encoding=json&v=10"
    );
    assert_eq!(d.api_base, "https://discord.com/api/v10");
}

#[tokio::test]
async fn test_handshake_and_identify() {
    let checked = Arc::new(Mutex::new(false));
    let ck = checked.clone();
    let (h, _) = harness(
        script!(
            [ck] | idx,
            c | {
                if idx != 0 {
                    return;
                }
                assert!(c.path.starts_with("/?"), "upgrade path {}", c.path);
                assert!(c.path.contains("v=10") && c.path.contains("encoding=json"));
                assert_eq!(c.auth, "Bot test-token");
                c.hello(45000).await;
                let identify = c.expect_op(2).await;
                assert_eq!(identify["d"]["token"], "test-token");
                let intents = identify["d"]["intents"].as_u64().unwrap();
                for bit in [1u64, 512, 4096, 32768] {
                    assert_ne!(intents & bit, 0, "intents {intents} missing bit {bit}");
                }
                assert_eq!(intents, INTENTS);
                for k in ["os", "browser", "device"] {
                    assert!(!identify["d"]["properties"][k].as_str().unwrap().is_empty());
                }
                c.ws.send(Message::Ping(Bytes::from_static(b"probe")))
                    .await
                    .unwrap();
                loop {
                    match c.ws.next().await.unwrap().unwrap() {
                        Message::Pong(p) => {
                            assert_eq!(&p[..], b"probe");
                            break;
                        }
                        _ => continue,
                    }
                }
                c.ready(1).await;
                *ck.lock().unwrap() = true;
                c.hold().await;
            }
        ),
        json!({}),
        &[],
        "test-token",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(*checked.lock().unwrap(), "handshake not observed");
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_heartbeat_sequence() {
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (h, _) = harness(
        script!(
            [tx] | idx,
            c | {
                if idx != 0 {
                    return;
                }
                // Wide enough that a busy runner acks each beat before the next one is due.
                c.hello(500).await;
                c.expect_op(2).await;
                c.ready(1).await;
                // A heartbeat after the first event carries its sequence number.
                loop {
                    let hb = c.expect_op(1).await;
                    c.send(json!({"op": 11})).await;
                    if hb["d"] == 1 {
                        let _ = tx.send(());
                        break;
                    }
                    assert!(hb["d"].is_null() || hb["d"] == 1, "{hb}");
                }
                c.hold().await;
            }
        ),
        json!({}),
        &[],
        "tok-hb",
    )
    .await;
    recv(&mut seen).await;
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn first_heartbeat_before_any_event_is_null() {
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let (h, _) = harness(
        script!(
            [tx] | idx,
            c | {
                if idx != 0 {
                    return;
                }
                c.hello(500).await;
                // The first beat waits a random jitter of the interval, so it may precede
                // IDENTIFY; ack every beat at once (an unacked beat makes the client reconnect).
                let (mut hb, mut identified) = (None, false);
                while hb.is_none() || !identified {
                    let v = c.next_json().await;
                    if v["op"] == 2 {
                        identified = true;
                    } else if v["op"] == 1 {
                        c.send(json!({"op": 11})).await;
                        hb.get_or_insert(v);
                    }
                }
                let _ = tx.send(hb.unwrap());
                c.ready(1).await;
                c.hold().await;
            }
        ),
        json!({}),
        &[],
        "tok-hb0",
    )
    .await;
    assert!(recv(&mut seen).await["d"].is_null());
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_message_create_becomes_inbound() {
    let (mut h, _) = harness(
        script!(|idx, c| {
            if idx != 0 {
                return;
            }
            c.hello(45000).await;
            c.expect_op(2).await;
            c.ready(1).await;
            let mut m = message(
                "m1",
                "chan-1",
                Some("guild-1"),
                "<@bot-1> hello there",
                "user-1",
            );
            m["author"]["global_name"] = "Alice".into();
            m["member"] = json!({"nick": "AliceNick", "roles": []});
            m["mentions"] = json!([{"id": "bot-1", "username": "hermes", "bot": true}]);
            c.dispatch("MESSAGE_CREATE", 2, m).await;
            c.hold().await;
        }),
        // upstream drift: auto_thread defaults on (adapter.py:5966); the Go port replied inline.
        json!({"auto_thread": false}),
        &[],
        "test-token-2",
    )
    .await;
    let ev = msg(&mut h).await;
    assert_eq!(ev.source.platform, "discord");
    assert_eq!(ev.source.chat_id, "chan-1");
    assert_eq!(ev.source.user_id.as_deref(), Some("user-1"));
    assert_eq!(
        ev.source.user_name.as_deref(),
        Some("AliceNick"),
        "member nickname wins"
    );
    assert_eq!(ev.source.scope_id.as_deref(), Some("guild-1"));
    assert_eq!(ev.text, "hello there");
    let r = h
        .adapter
        .send("chan-1", "pong", None, &Metadata::new())
        .await;
    assert!(r.success);
    let posts = h.rest.calls(Method::POST, "/channels/chan-1/messages");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1["body"]["content"], "pong");
    assert_eq!(posts[0].1["content_type"], "application/json");
    let auth = h
        .rest
        .calls
        .lock()
        .unwrap()
        .iter()
        .find(|c| c.1 == "/channels/chan-1/messages")
        .unwrap()
        .3
        .clone();
    assert_eq!(auth, "Bot test-token-2");
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_display_name_fallbacks() {
    let (mut h, _) = harness(
        script!(|idx, c| {
            if idx != 0 {
                return;
            }
            c.hello(45000).await;
            c.expect_op(2).await;
            c.ready(1).await;
            let mut a = message("1", "dm-1", None, "hi", "u1");
            a["author"]["global_name"] = "Alice".into();
            c.dispatch("MESSAGE_CREATE", 2, a).await;
            c.dispatch("MESSAGE_CREATE", 3, message("2", "dm-1", None, "hi", "u1"))
                .await;
            c.hold().await;
        }),
        json!({}),
        &[],
        "tok-names",
    )
    .await;
    assert_eq!(
        msg(&mut h).await.source.user_name.as_deref(),
        Some("Alice"),
        "display name without a nickname"
    );
    assert_eq!(
        msg(&mut h).await.source.user_name.as_deref(),
        Some("alice"),
        "username is the last resort"
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_ingress_rules() {
    let (mut h, _) = harness(
        script!(|idx, c| {
            if idx != 0 {
                return;
            }
            c.hello(45000).await;
            c.expect_op(2).await;
            c.ready(1).await;
            let mut own = message(
                "m-bot",
                "chan-ok",
                Some("guild-1"),
                "<@bot-1> from a bot",
                "bot-1",
            );
            own["author"]["bot"] = true.into();
            c.dispatch("MESSAGE_CREATE", 2, own).await;
            c.dispatch(
                "MESSAGE_CREATE",
                3,
                message(
                    "m-nomention",
                    "chan-ok",
                    Some("guild-1"),
                    "no mention here",
                    "user-1",
                ),
            )
            .await;
            let bot_mention = json!([{"id": "bot-1", "username": "hermes", "bot": true}]);
            let mut other = message(
                "m-other",
                "chan-other",
                Some("guild-1"),
                "<@bot-1> wrong channel",
                "user-1",
            );
            other["mentions"] = bot_mention.clone();
            c.dispatch("MESSAGE_CREATE", 4, other).await;
            let mut ok = message(
                "m-ok",
                "chan-ok",
                Some("guild-1"),
                "<@!bot-1> guild ok",
                "user-1",
            );
            ok["mentions"] = bot_mention;
            c.dispatch("MESSAGE_CREATE", 5, ok).await;
            c.dispatch(
                "MESSAGE_CREATE",
                6,
                message("m-dm", "dm-1", None, "dm ok", "user-1"),
            )
            .await;
            let mut sys = message("m-system", "dm-1", None, "pins added", "user-2");
            sys["type"] = 6.into();
            c.dispatch("MESSAGE_CREATE", 7, sys).await;
            let mut other_bot = message("m-otherbot", "dm-1", None, "hi from bot", "bot-9");
            other_bot["author"]["bot"] = true.into();
            c.dispatch("MESSAGE_CREATE", 8, other_bot).await;
            c.hold().await;
        }),
        json!({"auto_thread": false, "allowed_channels": "chan-ok"}),
        &[],
        "tok-ingress",
    )
    .await;
    // Channels are independent lanes: compare as a set.
    let mut got = Vec::new();
    for _ in 0..2 {
        let ev = msg(&mut h).await;
        got.push((ev.source.chat_id, ev.text, ev.source.chat_type));
    }
    got.sort();
    let want = |c: &str, t: &str, k: &str| (c.to_string(), t.to_string(), k.to_string());
    assert_eq!(
        got,
        vec![
            want("chan-ok", "guild ok", "group"),
            want("dm-1", "dm ok", "dm")
        ]
    );
    expect_none(&mut h.rx).await;
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_reconnect_after_close_frame() {
    let (mut h, count) = harness(
        script!(|idx, c| {
            match idx {
                0 => {
                    c.hello(45000).await;
                    c.expect_op(2).await;
                    c.ready(1).await;
                    c.ws.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                        code: 1000.into(),
                        reason: "bye".into(),
                    }))
                    .await
                    .unwrap();
                    c.hold().await;
                }
                1 => {
                    c.hello(45000).await;
                    // A 1000 close ends the session: the client identifies afresh.
                    c.expect_op(2).await;
                    c.ready(2).await;
                    c.dispatch(
                        "MESSAGE_CREATE",
                        3,
                        message("m2", "dm-1", None, "second session", "user-1"),
                    )
                    .await;
                    c.hold().await;
                }
                _ => {}
            }
        }),
        json!({}),
        &[],
        "tok-reconnect",
    )
    .await;
    assert_eq!(msg(&mut h).await.text, "second session");
    assert!(*count.lock().unwrap() >= 2);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_reconnect_on_op7_resumes_the_session() {
    let (mut h, _) = harness(
        script!(|idx, c| {
            match idx {
                0 => {
                    c.hello(45000).await;
                    c.expect_op(2).await;
                    c.ready(1).await;
                    c.send(json!({"op": 7})).await;
                    c.hold().await;
                }
                1 => {
                    c.hello(45000).await;
                    // upstream drift: with a session, OP 7 resumes (discord.py) instead of re-identifying.
                    let resume = c.expect_op(6).await;
                    assert_eq!(resume["d"]["session_id"], "sess");
                    assert_eq!(resume["d"]["seq"], 1);
                    c.dispatch("RESUMED", 2, json!({})).await;
                    c.dispatch(
                        "MESSAGE_CREATE",
                        3,
                        message("m2", "dm-1", None, "after op7", "user-1"),
                    )
                    .await;
                    c.hold().await;
                }
                _ => {}
            }
        }),
        json!({}),
        &[],
        "tok-op7",
    )
    .await;
    assert_eq!(msg(&mut h).await.text, "after op7");
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_fragmented_message_create() {
    let (mut h, _) = harness(
        script!(|idx, c| {
            if idx != 0 {
                return;
            }
            c.hello(45000).await;
            c.expect_op(2).await;
            c.ready(1).await;
            let env = json!({"op": 0, "t": "MESSAGE_CREATE", "s": 2, "d": message("m-frag", "dm-1", None, "fragmented", "user-1")}).to_string().into_bytes();
            let half = env.len() / 2;
            let first = FrameHeader { is_final: false, opcode: OpCode::Data(Data::Text), ..Default::default() };
            let rest = FrameHeader { opcode: OpCode::Data(Data::Continue), ..Default::default() };
            c.ws.send(Message::Frame(Frame::from_payload(first, env[..half].to_vec().into()))).await.unwrap();
            c.ws.send(Message::Frame(Frame::from_payload(rest, env[half..].to_vec().into()))).await.unwrap();
            c.hold().await;
        }),
        json!({}),
        &[],
        "tok-frag",
    )
    .await;
    assert_eq!(msg(&mut h).await.text, "fragmented");
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn fatal_close_code_fails_connect() {
    let home = tempfile::tempdir().unwrap();
    let rest = Arc::new(Rest::default());
    let api = serve_rest(rest).await;
    let (gw_url, _) = serve_gateway(script!(|_idx, c| {
        c.hello(45000).await;
        c.expect_op(2).await;
        c.ws.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: 4004.into(),
            reason: "Authentication failed.".into(),
        }))
        .await
        .unwrap();
    }))
    .await;
    let gw = gateway(home.path(), "discord", Some("bad"), json!({}), &[]);
    let a = DiscordAdapter::new(
        home.path(),
        "en",
        gw,
        DiscordOptions {
            api_base: api,
            gateway_url: gw_url,
            ..Default::default()
        },
    )
    .unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let e = a.connect(tx, false).await.unwrap_err().to_string();
    assert!(e.contains("4004"), "{e}");
}

fn basic_script() -> Script {
    script!(|idx, c| {
        if idx != 0 {
            return;
        }
        c.hello(45000).await;
        c.expect_op(2).await;
        c.ready(1).await;
        c.hold().await;
    })
}

#[tokio::test]
async fn mention_in_a_channel_auto_creates_a_thread() {
    let (mut h, _) = harness(
        script!(|idx, c| {
            if idx != 0 {
                return;
            }
            c.hello(45000).await;
            c.expect_op(2).await;
            c.ready(1).await;
            let mut m = message(
                "m1",
                "chan-1",
                Some("guild-1"),
                "<@111> plan the <#5> launch",
                "user-1",
            );
            m["mentions"] = json!([{"id": "bot-1", "username": "hermes", "bot": true}]);
            c.dispatch("MESSAGE_CREATE", 2, m).await;
            c.hold().await;
        }),
        json!({}),
        &[],
        "tok-thread",
    )
    .await;
    let ev = msg(&mut h).await;
    assert_eq!(ev.source.chat_id, "thread-1");
    assert_eq!(ev.source.thread_id.as_deref(), Some("thread-1"));
    assert_eq!(ev.source.chat_type, "thread");
    assert_eq!(ev.source.parent_chat_id.as_deref(), Some("chan-1"));
    assert!(ev.source.auto_thread_created);
    let created = h
        .rest
        .calls(Method::POST, "/channels/chan-1/messages/m1/threads");
    assert_eq!(created[0].1["body"]["name"], "plan the launch");
    assert_eq!(created[0].1["body"]["auto_archive_duration"], 1440);
    let tracked: Vec<String> = serde_json::from_str(
        &std::fs::read_to_string(h._home.path().join("discord_threads.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(tracked, vec!["thread-1"]);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn long_reply_is_split_at_2000_and_anchors_first_chunk() {
    let (h, _) = harness(basic_script(), json!({}), &[], "tok-split").await;
    let r = h
        .adapter
        .send("chan-9", &"y".repeat(4500), Some("123"), &Metadata::new())
        .await;
    assert!(r.success);
    let posts = h.rest.calls(Method::POST, "/channels/chan-9/messages");
    assert_eq!(posts.len(), 3);
    for p in &posts {
        assert!(p.1["body"]["content"].as_str().unwrap().chars().count() <= 2000);
    }
    assert_eq!(posts[0].1["body"]["message_reference"]["message_id"], "123");
    assert!(posts[1].1["body"].get("message_reference").is_none());
    assert_eq!(
        posts[0].1["body"]["allowed_mentions"]["parse"],
        json!(["users"]),
        "@everyone/roles denied by default"
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn slash_command_dispatches_text_and_follows_up() {
    let (mut h, _) = harness(
        script!(|idx, c| {
            if idx != 0 {
                return;
            }
            c.hello(45000).await;
            c.expect_op(2).await;
            c.ready(1).await;
            c.dispatch("INTERACTION_CREATE", 2, json!({"id": "i1", "token": "tk", "type": 2, "channel_id": "dm-1",
                "user": {"id": "user-1", "username": "alice"},
                "data": {"name": "steer", "options": [{"name": "prompt", "type": 3, "value": "go left"}]}})).await;
            c.dispatch("INTERACTION_CREATE", 3, json!({"id": "i2", "token": "tk2", "type": 2, "channel_id": "dm-1",
                "user": {"id": "user-1", "username": "alice"}, "data": {"name": "new"}})).await;
            c.hold().await;
        }),
        json!({}),
        &[],
        "tok-slash",
    )
    .await;
    let ev = msg(&mut h).await;
    assert_eq!(ev.text, "/steer go left");
    assert_eq!(ev.message_type, MessageType::Command);
    assert_eq!(ev.source.chat_type, "dm");
    assert_eq!(msg(&mut h).await.text, "/reset");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let defer = h.rest.calls(Method::POST, "/interactions/i1/tk/callback");
    assert_eq!(
        defer[0].1["body"],
        json!({"type": 5, "data": {"flags": 64}})
    );
    assert_eq!(
        h.rest
            .calls(Method::DELETE, "/webhooks/app-1/tk/messages/@original")
            .len(),
        1,
        "no follow-up → delete the thinking indicator"
    );
    let fu = h
        .rest
        .calls(Method::PATCH, "/webhooks/app-1/tk2/messages/@original");
    assert_eq!(fu[0].1["body"]["content"], "New conversation started~");
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn approval_card_renders_markdown_and_choice_buttons() {
    let (h, _) = harness(basic_script(), json!({}), &[], "tok-approve").await;
    let prompt = ExecApprovalPrompt {
        chat_id: "chan-5".into(),
        session_key: "sk".into(),
        command: "git push --force".into(),
        description: "force push".into(),
        actions: vec![
            ("x".into(), "once".into(), "primary".into()),
            ("y".into(), "session".into(), String::new()),
            ("z".into(), "deny".into(), "danger".into()),
        ],
        request_id: Some("r1".into()),
        timeout_secs: 300,
        ..Default::default()
    };
    assert!(h.adapter.send_exec_approval_prompt(&prompt).await.success);
    let card = h
        .rest
        .calls(Method::POST, "/channels/chan-5/messages")
        .pop()
        .unwrap()
        .1["body"]
        .clone();
    let content = card["content"].as_str().unwrap();
    assert!(
        content.starts_with("⚠️ **Hermes wants to run a command that needs your OK**"),
        "{content}"
    );
    assert!(
        content.contains("```bash\ngit push --force\n```"),
        "{content}"
    );
    assert!(
        content.contains("**Why it was flagged:** force push"),
        "{content}"
    );
    assert!(
        content.ends_with("If you don't answer within 5 minutes it will NOT run."),
        "{content}"
    );
    let buttons = card["components"][0]["components"].as_array().unwrap();
    let labels: Vec<&str> = buttons
        .iter()
        .map(|b| b["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, vec!["Allow Once", "Allow Session", "Deny"]);
    assert!(
        buttons[0]["custom_id"]
            .as_str()
            .unwrap()
            .starts_with("ea:once:")
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn component_click_reaches_the_gateway() {
    // Card first, then the gateway delivers the click for its custom id.
    let custom = Arc::new(Mutex::new(String::new()));
    let cid = custom.clone();
    let (mut h, _) = harness(
        script!([cid] |idx, c| {
            if idx != 0 {
                return;
            }
            c.hello(45000).await;
            c.expect_op(2).await;
            c.ready(1).await;
            loop {
                let id = cid.lock().unwrap().clone();
                if !id.is_empty() {
                    c.dispatch("INTERACTION_CREATE", 2, json!({"id": "i9", "token": "tok9", "type": 3, "channel_id": "dm-7",
                        "user": {"id": "user-1", "username": "alice", "global_name": "Alice"},
                        "message": {"id": "m-1", "content": "card body"}, "data": {"custom_id": id}})).await;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            c.hold().await;
        }),
        json!({}),
        &[],
        "tok-click",
    )
    .await;
    h.adapter
        .send_slash_confirm(
            "dm-7",
            "Reload MCP?",
            "This restarts servers.",
            "sk",
            "c-1",
            &Metadata::new(),
        )
        .await;
    let card = h
        .rest
        .calls(Method::POST, "/channels/dm-7/messages")
        .pop()
        .unwrap()
        .1["body"]
        .clone();
    let id = card["components"][0]["components"][1]["custom_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(id, "sc:always:c-1");
    *custom.lock().unwrap() = id;
    match recv(&mut h.rx).await {
        Inbound::Interaction(
            Interaction::SlashConfirm {
                confirm_id,
                choice,
                actor_id,
                ..
            },
            tx,
        ) => {
            assert_eq!(
                (confirm_id.as_str(), choice.as_str(), actor_id.as_str()),
                ("c-1", "always", "user-1")
            );
            tx.send(InteractionReply {
                resolved: 1,
                text: Some("MCP reloaded".into()),
                ..Default::default()
            })
            .unwrap();
        }
        other => panic!("{other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let cb = h
        .rest
        .calls(Method::POST, "/interactions/i9/tok9/callback")
        .pop()
        .unwrap()
        .1["body"]
        .clone();
    assert_eq!(cb["type"], 7);
    assert_eq!(cb["data"]["components"], json!([]));
    assert!(
        cb["data"]["content"]
            .as_str()
            .unwrap()
            .ends_with("Always approved by Alice")
    );
    assert!(
        h.rest
            .calls(Method::POST, "/channels/dm-7/messages")
            .iter()
            .any(|c| c.1["body"]["content"] == "MCP reloaded")
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn safe_sync_only_mutates_what_changed_and_records_the_fingerprint() {
    let (h, _) = harness(
        basic_script(),
        json!({}),
        &[("DISCORD_COMMAND_SYNC_POLICY", "safe")],
        "tok-sync",
    )
    .await;
    // Registry: one obsolete command on Discord, everything else missing.
    h.rest
        .existing_commands
        .lock()
        .unwrap()
        .push(json!({"id": "old-1", "type": 1, "name": "obsolete", "description": "gone"}));
    let cmds = vec![(
        "debug".to_string(),
        "Debug info".to_string(),
        "<topic>".to_string(),
    )];
    let start = std::time::Instant::now();
    let sync = tokio::spawn({
        let a = Arc::new(h.adapter);
        let a2 = a.clone();
        async move {
            a2.sync_commands(&cmds).await.unwrap();
            a
        }
    });
    let adapter = tokio::time::timeout(Duration::from_secs(300), sync)
        .await
        .unwrap()
        .unwrap();
    let mutations = h
        .rest
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.1.starts_with("/applications/") && c.0 != Method::GET)
        .count();
    assert!(
        start.elapsed() >= Duration::from_millis(10) * (mutations as u32 - 1),
        "mutations are paced"
    );
    assert_eq!(
        h.rest
            .calls(Method::DELETE, "/applications/app-1/commands/old-1")
            .len(),
        1
    );
    let created = h.rest.calls(Method::POST, "/applications/app-1/commands");
    let names: Vec<&str> = created
        .iter()
        .map(|c| c.1["body"]["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"new") && names.contains(&"debug") && names.contains(&"thread"));
    assert!(!names.contains(&"voice"), "voice channels are out of scope");
    let debug = created
        .iter()
        .find(|c| c.1["body"]["name"] == "debug")
        .unwrap();
    assert_eq!(debug.1["body"]["options"][0]["name"], "args");
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(
            h._home
                .path()
                .join("gateway/discord_command_sync_state.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        state["app-1"]["last_success_at"].as_f64().unwrap()
            >= state["app-1"]["last_attempt_at"].as_f64().unwrap()
    );
    adapter.disconnect().await;
}

#[tokio::test]
async fn oversized_final_edit_splits_into_continuations() {
    let (h, _) = harness(basic_script(), json!({}), &[], "tok-edit").await;
    let r = h
        .adapter
        .edit_message("chan-3", "m-7", &"q ".repeat(1500), true)
        .await;
    assert!(r.success);
    assert_eq!(r.continuation_message_ids.len(), 1);
    assert_eq!(
        h.rest
            .calls(Method::PATCH, "/channels/chan-3/messages/m-7")
            .len(),
        1
    );
    let cont = h
        .rest
        .calls(Method::POST, "/channels/chan-3/messages")
        .pop()
        .unwrap();
    assert_eq!(cont.1["body"]["message_reference"]["message_id"], "m-7");
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_allowed_chats() {
    // (allowed_channels, channel, admitted)
    let cases = [
        (json!(null), "123", true),
        (json!([" 100 ", 200]), "200", true),
        (json!(["100"]), "200", false),
        (json!("*"), "999", true),
    ];
    for (allowed, chat, want) in cases {
        let chat_owned = chat.to_string();
        let (mut h, _) = harness(
            script!(
                [chat_owned] | idx,
                c | {
                    if idx != 0 {
                        return;
                    }
                    c.hello(45000).await;
                    c.expect_op(2).await;
                    c.ready(1).await;
                    let mut m = message("m1", &chat_owned, Some("guild-1"), "hi", "user-1");
                    m["mentions"] = json!([{"id": "bot-1", "username": "hermes", "bot": true}]);
                    c.dispatch("MESSAGE_CREATE", 2, m).await;
                    c.hold().await;
                }
            ),
            json!({"auto_thread": false, "allowed_channels": allowed}),
            &[],
            &format!("tok-allowed-{chat}-{want}"),
        )
        .await;
        if want {
            assert_eq!(msg(&mut h).await.source.chat_id, chat, "{allowed}");
        } else {
            expect_none(&mut h.rx).await;
        }
        h.adapter.disconnect().await;
    }
}
