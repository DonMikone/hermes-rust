//! Telegram adapter against a fake Bot API (axum): Go `internal/telegram/telegram_test.go`
//! translated, plus upstream contract cases (webhook secret, callbacks, receipts, gating,
//! MarkdownV2 fallback, flood cap, media download).

mod common;

use axum::body::Bytes;
use axum::http::{StatusCode, Uri};
use common::{expect_none, gateway, recording_sleep, recv};
use hermes_gateway::platform::{
    ExecApprovalPrompt, Inbound, Interaction, InteractionReply, MessageType, Metadata,
    PlatformAdapter,
};
use hermes_platforms::telegram::{TelegramAdapter, TelegramOptions};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, String, Value)>>,
    pages: Mutex<VecDeque<Vec<Value>>>,
    /// `(method, http status, body)` answered once instead of success.
    failures: Mutex<VecDeque<(String, u16, Value)>>,
    next_id: Mutex<i64>,
}

impl Fake {
    fn calls(&self, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.1 == method)
            .map(|c| c.2.clone())
            .collect()
    }
    fn paths(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.0.clone())
            .collect()
    }
    fn fail(&self, method: &str, status: u16, body: Value) {
        self.failures
            .lock()
            .unwrap()
            .push_back((method.into(), status, body));
    }
}

fn ok(result: Value) -> (StatusCode, Vec<u8>) {
    (
        StatusCode::OK,
        json!({"ok": true, "result": result})
            .to_string()
            .into_bytes(),
    )
}

async fn serve(fake: Arc<Fake>) -> String {
    let f = fake.clone();
    let app = axum::Router::new().fallback(
        move |uri: Uri, headers: axum::http::HeaderMap, body: Bytes| {
            let fake = f.clone();
            async move {
                let path = uri.path().to_string();
                if path.contains("/file/bot") {
                    // A JPEG SOI marker passes the cache's image sniffing.
                    return (StatusCode::OK, b"\xFF\xD8\xFF\xE0fakejpeg".to_vec());
                }
                let method = path.rsplit('/').next().unwrap_or_default().to_string();
                let ct = headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let parsed = if ct.starts_with("application/json") {
                    serde_json::from_slice(&body).unwrap_or(Value::Null)
                } else {
                    Value::String(String::from_utf8_lossy(&body).into_owned())
                };
                fake.calls
                    .lock()
                    .unwrap()
                    .push((path, method.clone(), parsed));
                let failure = {
                    let mut fl = fake.failures.lock().unwrap();
                    fl.iter()
                        .position(|f| f.0 == method)
                        .and_then(|i| fl.remove(i))
                };
                if let Some((_, status, body)) = failure {
                    return (
                        StatusCode::from_u16(status).unwrap(),
                        body.to_string().into_bytes(),
                    );
                }
                match method.as_str() {
                    "getMe" => ok(json!({"id": 999, "is_bot": true, "username": "Hermes_Bot"})),
                    "getUpdates" => {
                        let page = fake.pages.lock().unwrap().pop_front();
                        if page.is_none() {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        ok(Value::Array(page.unwrap_or_default()))
                    }
                    "getFile" => ok(
                        json!({"file_id": "f", "file_path": "photos/file_1.jpg", "file_size": 10}),
                    ),
                    "sendMessage" | "sendPhoto" | "sendDocument" | "sendVoice" | "sendAudio"
                    | "sendVideo" => {
                        let mut n = fake.next_id.lock().unwrap();
                        *n += 1;
                        ok(json!({"message_id": 100 + *n, "chat": {"id": 7}}))
                    }
                    _ => ok(Value::Bool(true)),
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn text_update(id: i64, chat: i64, user: i64, text: &str) -> Value {
    json!({"update_id": id, "message": {"message_id": id, "date": 0, "text": text,
        "from": {"id": user, "is_bot": false, "first_name": "Ada", "last_name": "Lovelace"},
        "chat": {"id": chat, "type": "private", "first_name": "Ada"}}})
}

struct Harness {
    fake: Arc<Fake>,
    adapter: TelegramAdapter,
    rx: tokio::sync::mpsc::UnboundedReceiver<Inbound>,
    delays: Arc<Mutex<Vec<Duration>>>,
    _home: tempfile::TempDir,
}

async fn harness(
    pages: Vec<Vec<Value>>,
    extra: Value,
    env: &[(&str, &str)],
    token: &str,
) -> Harness {
    let home = tempfile::tempdir().unwrap();
    let fake = Arc::new(Fake::default());
    fake.pages.lock().unwrap().extend(pages);
    let url = serve(fake.clone()).await;
    let mut env = env.to_vec();
    env.push(("TELEGRAM_ALLOW_ALL_USERS", "true"));
    let gw = gateway(home.path(), "telegram", Some(token), extra, &env);
    let (sleep, delays) = recording_sleep();
    let adapter = TelegramAdapter::new(
        home.path(),
        "en",
        gw,
        TelegramOptions {
            sleep,
            base_url: Some(url),
        },
    )
    .unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    adapter.connect(tx, false).await.unwrap();
    Harness {
        fake,
        adapter,
        rx,
        delays,
        _home: home,
    }
}

async fn next_message(h: &mut Harness) -> hermes_gateway::platform::MessageEvent {
    match recv(&mut h.rx).await {
        Inbound::Message(m) => m,
        other => panic!("expected a message, got {other:?}"),
    }
}

#[tokio::test]
async fn test_new_validation_and_defaults() {
    let home = tempfile::tempdir().unwrap();
    let gw = gateway(home.path(), "telegram", None, json!({}), &[]);
    assert!(
        TelegramAdapter::new(home.path(), "en", gw, TelegramOptions::default()).is_none(),
        "a token-less adapter was accepted"
    );
    let gw = gateway(home.path(), "telegram", Some(" T "), json!({}), &[]);
    let a = TelegramAdapter::new(home.path(), "en", gw, TelegramOptions::default()).unwrap();
    assert_eq!(a.name(), "telegram");
    assert_eq!(a.max_message_length(), 4096);
    // Telegram limits count UTF-16 code units: an astral emoji costs two.
    assert_eq!((a.len_fn())("😀"), 2);
}

#[tokio::test]
async fn test_run_delivers_text_and_replies() {
    let mut h = harness(
        vec![vec![text_update(11, 7, 42, "hi")], vec![]],
        json!({}),
        &[],
        "TOK-deliver",
    )
    .await;
    let ev = next_message(&mut h).await;
    assert_eq!(ev.source.platform, "telegram");
    assert_eq!(ev.source.chat_id, "7");
    assert_eq!(ev.source.chat_type, "dm");
    assert_eq!(ev.source.user_id.as_deref(), Some("42"));
    assert_eq!(ev.source.user_name.as_deref(), Some("Ada Lovelace"));
    assert_eq!(ev.text, "hi");
    assert_eq!(ev.platform_update_id, Some(11));

    let r = h.adapter.send("7", "pong", None, &Metadata::new()).await;
    assert!(r.success, "{r:?}");
    let sends = h.fake.calls("sendMessage");
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0]["chat_id"], json!(7));
    assert_eq!(sends[0]["text"], "pong");
    assert_eq!(sends[0]["parse_mode"], "MarkdownV2");
    // upstream drift: link previews stay on unless `extra.disable_link_previews` (adapter.py:1153).
    assert!(sends[0].get("link_preview_options").is_none());

    tokio::time::sleep(Duration::from_millis(300)).await;
    let polls = h.fake.calls("getUpdates");
    assert!(polls.len() >= 2, "only {} polls", polls.len());
    assert_eq!(polls[0]["offset"], 0);
    assert_eq!(polls[1]["offset"], 12, "second offset = update_id + 1");
    // upstream drift: allowed_updates = Update.ALL_TYPES (adapter.py:2890), not just "message".
    let allowed = polls[0]["allowed_updates"].as_array().unwrap();
    assert!(allowed.contains(&json!("message")) && allowed.contains(&json!("callback_query")));
    // The token goes in the URL path, as the Bot API requires.
    assert!(h.fake.paths()[0].starts_with("/botTOK-deliver/"));
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_run_ignores_non_text_and_bots() {
    let mut bot = text_update(1, 7, 99, "beep");
    bot["message"]["from"]["is_bot"] = json!(true);
    let no_text = json!({"update_id": 2, "message": {"message_id": 2, "date": 0, "from": {"id": 5, "first_name": "X"}, "chat": {"id": 7, "type": "private"}}});
    let mut h = harness(
        vec![vec![bot, no_text], vec![text_update(3, 7, 42, "real")]],
        json!({}),
        &[],
        "TOK-ignore",
    )
    .await;
    assert_eq!(next_message(&mut h).await.text, "real");
    expect_none(&mut h.rx).await;
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_send_retries_on_429_with_retry_after() {
    let h = harness(vec![], json!({}), &[], "TOK-429").await;
    h.fake.fail("sendMessage", 429, json!({"ok": false, "error_code": 429, "description": "Too Many Requests: retry after 2", "parameters": {"retry_after": 2}}));
    let r = h.adapter.send("7", "hello", None, &Metadata::new()).await;
    assert!(r.success, "{r:?}");
    assert_eq!(h.fake.calls("sendMessage").len(), 2, "one 429, one success");
    assert_eq!(
        *h.delays.lock().unwrap(),
        vec![Duration::from_secs(2)],
        "retry delay from retry_after"
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn long_flood_penalty_fails_closed_and_arms_the_chat_window() {
    let h = harness(vec![], json!({}), &[], "TOK-flood").await;
    h.fake.fail("sendMessage", 429, json!({"ok": false, "error_code": 429, "description": "Too Many Requests: retry after 97", "parameters": {"retry_after": 97}}));
    let r = h.adapter.send("7", "hello", None, &Metadata::new()).await;
    assert!(!r.success);
    assert_eq!(r.error.as_deref(), Some("flood_control:97.0"));
    assert_eq!(r.retry_after, Some(97.0));
    assert!(
        h.delays.lock().unwrap().is_empty(),
        "a long penalty is never slept inline"
    );
    // The window refuses locally: no further API call.
    let again = h.adapter.send("7", "again", None, &Metadata::new()).await;
    assert!(again.error.unwrap().starts_with("flood_control:"));
    assert_eq!(h.fake.calls("sendMessage").len(), 1);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn test_send_splits_long_text() {
    let h = harness(vec![], json!({}), &[], "TOK-split").await;
    let long = "a".repeat(4096 + 10);
    let r = h.adapter.send("7", &long, None, &Metadata::new()).await;
    assert!(r.success);
    let sends = h.fake.calls("sendMessage");
    assert_eq!(sends.len(), 2);
    for s in &sends {
        assert!(s["text"].as_str().unwrap().encode_utf16().count() <= 4096);
        assert_eq!(s["chat_id"], json!(7));
    }
    // upstream drift: truncate_message appends MarkdownV2-escaped `(i/N)` markers.
    assert!(sends[0]["text"].as_str().unwrap().ends_with(" \\(1/2\\)"));
    assert!(sends[1]["text"].as_str().unwrap().ends_with(" \\(2/2\\)"));
    assert_eq!(r.continuation_message_ids.len(), 1);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn reply_past_eight_messages_goes_out_as_one_document() {
    let h = harness(vec![], json!({}), &[], "TOK-file").await;
    let huge = "word ".repeat(9 * 4096 / 5 + 200);
    assert!(
        h.adapter
            .send("7", &huge, None, &Metadata::new())
            .await
            .success
    );
    assert!(h.fake.calls("sendMessage").is_empty());
    assert_eq!(h.fake.calls("sendDocument").len(), 1);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn markdown_parse_refusal_resends_plain_text() {
    let h = harness(vec![], json!({}), &[], "TOK-parse").await;
    h.fake.fail("sendMessage", 400, json!({"ok": false, "error_code": 400, "description": "Bad Request: can't parse entities: Can't find end of the entity"}));
    let r = h
        .adapter
        .send("7", "**bold** x.y", None, &Metadata::new())
        .await;
    assert!(r.success);
    let sends = h.fake.calls("sendMessage");
    assert_eq!(sends.len(), 2);
    assert!(sends[1].get("parse_mode").is_none());
    assert_eq!(sends[1]["text"], "bold x.y");
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn thread_not_found_retries_once_then_without_thread() {
    let h = harness(vec![], json!({}), &[], "TOK-thread").await;
    for _ in 0..2 {
        h.fake.fail("sendMessage", 400, json!({"ok": false, "error_code": 400, "description": "Bad Request: message thread not found"}));
    }
    let mut meta = Metadata::new();
    meta.insert("thread_id".into(), json!("55"));
    assert!(h.adapter.send("-1001", "hi", None, &meta).await.success);
    let sends = h.fake.calls("sendMessage");
    assert_eq!(sends.len(), 3);
    assert_eq!(sends[0]["message_thread_id"], 55);
    assert_eq!(sends[1]["message_thread_id"], 55);
    assert!(sends[2].get("message_thread_id").is_none());
    // General topic ("1") never carries message_thread_id.
    meta.insert("thread_id".into(), json!("1"));
    h.adapter.send("-1001", "general", None, &meta).await;
    assert!(
        h.fake
            .calls("sendMessage")
            .last()
            .unwrap()
            .get("message_thread_id")
            .is_none()
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn reply_to_mode_first_anchors_only_the_first_chunk() {
    let h = harness(vec![], json!({}), &[], "TOK-reply").await;
    h.adapter
        .send("7", &"b".repeat(5000), Some("33"), &Metadata::new())
        .await;
    let sends = h.fake.calls("sendMessage");
    assert_eq!(sends[0]["reply_to_message_id"], 33);
    assert!(sends[1].get("reply_to_message_id").is_none());
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn group_messages_need_a_mention_when_required() {
    let group = |id: i64, text: &str, entities: Value| {
        json!({"update_id": id, "message": {"message_id": id, "date": 0, "text": text, "entities": entities,
            "from": {"id": 42, "first_name": "Ada"}, "chat": {"id": -100, "type": "supergroup", "title": "Team"}}})
    };
    let pages = vec![vec![
        group(1, "chatter", json!([])),
        group(
            2,
            "@hermes_bot do it",
            json!([{"type": "mention", "offset": 0, "length": 11}]),
        ),
        group(
            3,
            "/status@hermes_bot",
            json!([{"type": "bot_command", "offset": 0, "length": 18}]),
        ),
    ]];
    let mut h = harness(
        pages,
        json!({}),
        &[("TELEGRAM_REQUIRE_MENTION", "true")],
        "TOK-group",
    )
    .await;
    let first = next_message(&mut h).await;
    assert_eq!(first.text, "do it");
    assert_eq!(first.source.chat_type, "group");
    assert_eq!(first.source.chat_name.as_deref(), Some("Team"));
    let second = next_message(&mut h).await;
    assert_eq!(second.message_type, MessageType::Command);
    assert_eq!(second.text, "/status");
    expect_none(&mut h.rx).await;
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn forum_general_topic_routes_as_thread_one() {
    let u = json!({"update_id": 1, "message": {"message_id": 1, "date": 0, "text": "hello",
        "from": {"id": 42, "first_name": "Ada"}, "chat": {"id": -200, "type": "supergroup", "is_forum": true, "title": "F"}}});
    let mut h = harness(vec![vec![u]], json!({}), &[], "TOK-forum").await;
    assert_eq!(
        next_message(&mut h).await.source.thread_id.as_deref(),
        Some("1")
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn photo_is_downloaded_into_the_media_cache() {
    let u = json!({"update_id": 5, "message": {"message_id": 5, "date": 0, "caption": "look",
        "photo": [{"file_id": "small", "width": 1, "height": 1}, {"file_id": "big", "width": 9, "height": 9}],
        "from": {"id": 42, "first_name": "Ada"}, "chat": {"id": 7, "type": "private"}}});
    let mut h = harness(vec![vec![u]], json!({}), &[], "TOK-photo").await;
    let ev = next_message(&mut h).await;
    assert_eq!(ev.message_type, MessageType::Photo);
    assert_eq!(ev.text, "look");
    // Upstream derives the type from the extension: `image/jpg` (adapter.py:6232).
    assert_eq!(ev.media_types, vec!["image/jpg"]);
    assert!(std::path::Path::new(&ev.media_urls[0]).is_file());
    assert_eq!(
        h.fake.calls("getFile")[0]["file_id"],
        "big",
        "largest PhotoSize is fetched"
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn voice_note_is_cached_as_ogg_audio_for_stt() {
    let u = json!({"update_id": 6, "message": {"message_id": 6, "date": 0,
        "voice": {"file_id": "v1", "duration": 2, "file_size": 10},
        "from": {"id": 42, "first_name": "Ada"}, "chat": {"id": 7, "type": "private"}}});
    let mut h = harness(vec![vec![u]], json!({}), &[], "TOK-voice").await;
    let ev = next_message(&mut h).await;
    assert_eq!(ev.message_type, MessageType::Voice);
    assert_eq!(ev.media_types, vec!["audio/ogg"]);
    assert!(ev.media_urls[0].ends_with(".ogg"));
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn redelivered_update_is_dropped_via_receipts() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("telegram_update_receipts_999.json"),
        format!(
            r#"{{"update_ids": {{"21": {}}}}}"#,
            hermes_platforms::util::now_secs()
        ),
    )
    .unwrap();
    let fake = Arc::new(Fake::default());
    fake.pages.lock().unwrap().push_back(vec![
        text_update(21, 7, 42, "old"),
        text_update(22, 7, 42, "new"),
    ]);
    let url = serve(fake.clone()).await;
    let gw = gateway(
        home.path(),
        "telegram",
        Some("TOK-receipts"),
        json!({}),
        &[("TELEGRAM_ALLOW_ALL_USERS", "true")],
    );
    let a = TelegramAdapter::new(
        home.path(),
        "en",
        gw,
        TelegramOptions {
            base_url: Some(url),
            ..Default::default()
        },
    )
    .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    a.connect(tx, false).await.unwrap();
    match recv(&mut rx).await {
        Inbound::Message(m) => assert_eq!(m.text, "new"),
        other => panic!("{other:?}"),
    }
    a.disconnect().await;
    let saved: Value = serde_json::from_str(
        &std::fs::read_to_string(home.path().join("telegram_update_receipts_999.json")).unwrap(),
    )
    .unwrap();
    assert!(saved["update_ids"].get("22").is_some(), "{saved}");
}

#[tokio::test]
async fn approval_card_buttons_resolve_through_the_gateway() {
    let mut h = harness(vec![], json!({}), &[], "TOK-approve").await;
    let prompt = ExecApprovalPrompt {
        chat_id: "7".into(),
        session_key: "agent:main:telegram:dm:7".into(),
        command: "rm -rf /tmp/x".into(),
        description: "recursive delete".into(),
        actions: vec![
            ("a".into(), "once".into(), String::new()),
            ("b".into(), "deny".into(), String::new()),
        ],
        request_id: Some("req-1".into()),
        timeout_secs: 300,
        ..Default::default()
    };
    assert!(h.adapter.send_exec_approval_prompt(&prompt).await.success);
    let card = h.fake.calls("sendMessage").pop().unwrap();
    assert_eq!(card["parse_mode"], "HTML");
    let text = card["text"].as_str().unwrap();
    assert!(text.starts_with("⚠️ <b>"), "{text}");
    assert!(text.contains("<pre>rm -rf /tmp/x</pre>"), "{text}");
    let buttons = card["reply_markup"]["inline_keyboard"][0]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(buttons.len(), 2, "two buttons per row");
    let data = buttons[0]["callback_data"].as_str().unwrap().to_string();
    assert!(data.starts_with("ea:once:"));

    h.fake.pages.lock().unwrap().push_back(vec![json!({"update_id": 40, "callback_query": {"id": "cb1", "data": data,
        "from": {"id": 42, "first_name": "Ada"}, "message": {"message_id": 101, "chat": {"id": 7, "type": "private"}, "text": "card"}}})]);
    match recv(&mut h.rx).await {
        Inbound::Interaction(
            Interaction::Approval {
                request_id,
                choice,
                session_key,
                actor_id,
                ..
            },
            tx,
        ) => {
            assert_eq!(request_id.as_deref(), Some("req-1"));
            assert_eq!(choice, "once");
            assert_eq!(session_key, "agent:main:telegram:dm:7");
            assert_eq!(actor_id, "42");
            tx.send(InteractionReply {
                resolved: 1,
                ..Default::default()
            })
            .unwrap();
        }
        other => panic!("{other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let answers = h.fake.calls("answerCallbackQuery");
    assert_eq!(answers[0]["text"], "✅ Approved once");
    let edit = h.fake.calls("editMessageText").pop().unwrap();
    assert!(
        edit["text"]
            .as_str()
            .unwrap()
            .ends_with("— ✅ Approved once by Ada"),
        "{edit}"
    );
    assert_eq!(edit["reply_markup"]["inline_keyboard"], json!([]));
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn edit_streams_previews_and_skips_saturated_repeats() {
    let h = harness(vec![], json!({}), &[], "TOK-edit").await;
    assert!(
        h.adapter
            .edit_message("7", "5", "partial", true)
            .await
            .success
    );
    let e = h.fake.calls("editMessageText").pop().unwrap();
    assert_eq!(e["parse_mode"], "MarkdownV2");
    assert_eq!(e["message_id"], 5);
    // "not modified" is success.
    h.fake.fail("editMessageText", 400, json!({"ok": false, "error_code": 400, "description": "Bad Request: message is not modified"}));
    assert!(
        h.adapter
            .edit_message("7", "5", "partial", true)
            .await
            .success
    );
    // An oversized final edit splits into continuations.
    let r = h
        .adapter
        .edit_message("7", "5", &"z ".repeat(3000), true)
        .await;
    assert!(r.success);
    assert_eq!(r.continuation_message_ids.len(), 1);
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn webhook_mode_requires_a_secret_and_checks_it() {
    let home = tempfile::tempdir().unwrap();
    let fake = Arc::new(Fake::default());
    let url = serve(fake.clone()).await;
    let gw = gateway(
        home.path(),
        "telegram",
        Some("TOK-wh"),
        json!({}),
        &[
            ("TELEGRAM_WEBHOOK_URL", "https://example.test/tg/hook"),
            ("TELEGRAM_ALLOW_ALL_USERS", "true"),
        ],
    );
    let a = TelegramAdapter::new(
        home.path(),
        "en",
        gw,
        TelegramOptions {
            base_url: Some(url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let e = a.connect(tx, false).await.unwrap_err().to_string();
    assert!(
        e.starts_with("TELEGRAM_WEBHOOK_SECRET is required when TELEGRAM_WEBHOOK_URL is set."),
        "{e}"
    );

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let gw = gateway(
        home.path(),
        "telegram",
        Some("TOK-wh2"),
        json!({}),
        &[
            ("TELEGRAM_WEBHOOK_URL", "https://example.test/tg/hook"),
            ("TELEGRAM_WEBHOOK_SECRET", "s3cret"),
            ("TELEGRAM_WEBHOOK_HOST", "127.0.0.1"),
            ("TELEGRAM_WEBHOOK_PORT", &port),
            ("TELEGRAM_ALLOW_ALL_USERS", "true"),
        ],
    );
    let a = TelegramAdapter::new(
        home.path(),
        "en",
        gw,
        TelegramOptions {
            base_url: Some(url),
            ..Default::default()
        },
    )
    .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    a.connect(tx, false).await.unwrap();
    let set = fake.calls("setWebhook").pop().unwrap();
    assert_eq!(set["url"], "https://example.test/tg/hook");
    assert_eq!(set["secret_token"], "s3cret");
    assert!(fake.calls("getUpdates").is_empty());
    let client = reqwest::Client::new();
    let endpoint = format!("http://127.0.0.1:{port}/tg/hook");
    let forged = client
        .post(&endpoint)
        .json(&text_update(1, 7, 42, "forged"))
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), 403);
    let real = client
        .post(&endpoint)
        .header("X-Telegram-Bot-Api-Secret-Token", "s3cret")
        .json(&text_update(2, 7, 42, "real"))
        .send()
        .await
        .unwrap();
    assert_eq!(real.status(), 200);
    match recv(&mut rx).await {
        Inbound::Message(m) => assert_eq!(m.text, "real"),
        other => panic!("{other:?}"),
    }
    a.disconnect().await;
}

#[tokio::test]
async fn command_menu_syncs_three_scopes_with_capped_descriptions() {
    let h = harness(vec![], json!({}), &[], "TOK-menu").await;
    let cmds = vec![
        ("help".to_string(), "x".repeat(300), String::new()),
        ("new".to_string(), "Start".to_string(), String::new()),
    ];
    h.adapter.sync_commands(&cmds).await.unwrap();
    let calls = h.fake.calls("setMyCommands");
    let scopes: Vec<&str> = calls
        .iter()
        .map(|c| c["scope"]["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        scopes,
        vec!["default", "all_private_chats", "all_group_chats"]
    );
    assert_eq!(
        calls[0]["commands"][0]["description"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        256
    );
    h.adapter.disconnect().await;
}

#[tokio::test]
async fn token_lock_is_written_under_the_lock_dir() {
    let h = harness(vec![], json!({}), &[], "TOK-lock").await;
    // Same process re-acquires its own lock; a foreign holder is simulated by the lock file's pid.
    let dir = std::env::var("HERMES_GATEWAY_LOCK_DIR").unwrap();
    let lock = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("telegram-bot-token-")
                && std::fs::read_to_string(p)
                    .is_ok_and(|s| s.contains(&std::process::id().to_string()))
        });
    assert!(
        lock.is_some(),
        "token lock written under HERMES_GATEWAY_LOCK_DIR"
    );
    h.adapter.disconnect().await;
}
