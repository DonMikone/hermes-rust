//! Context compression: Go `internal/compress` tests (translated; upstream drift noted), upstream parity
//! against `fixtures/compress_upstream.json` (dumped by `fixtures/dump_compress.py` @ pin), and own tests for
//! the in-place and rotated commits, lineage rows and the durable anti-thrash/cooldown state.

use futures::FutureExt;
use hermes_agent::compress::manual::{self, CompressArgs};
use hermes_agent::compress::store::{self, Commit, Committed};
use hermes_agent::compress::*;
use hermes_llm::Message;
use hermes_llm::auxiliary::AuxResponse;
use hermes_llm::transport::LlmError;
use hermes_state::{NewSession, OpenOptions, Store};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BIG_LEN: usize = 4000;

fn big() -> String {
    "x".repeat(BIG_LEN)
}

fn fixture() -> Value {
    let raw = include_str!("fixtures/compress_upstream.json").replace("@BIG@", &big());
    serde_json::from_str(&raw).unwrap()
}

fn msgs(v: &Value) -> Vec<Message> {
    serde_json::from_value(v.clone()).unwrap()
}

/// Same shape as the dump's `conversation()`: user ask, tool call, long tool output, reply.
fn conversation(rounds: usize, start: usize, system: bool) -> Vec<Message> {
    let mut out: Vec<Value> = if system {
        vec![json!({"role": "system", "content": "SYS"})]
    } else {
        vec![]
    };
    for i in start..start + rounds {
        let cid = format!("c{i}");
        out.push(json!({"role": "user", "content": format!("task {i} see src/app/main.rs and #1234 {}", big())}));
        out.push(json!({"role": "assistant", "content": "", "tool_calls": [{"id": cid, "type": "function",
            "function": {"name": "terminal", "arguments": "{\"command\": \"ls -la\", \"timeout\": 5}"}}]}));
        out.push(json!({"role": "tool", "tool_call_id": cid, "content": format!("error {i}: {}", big())}));
        out.push(json!({"role": "assistant", "content": format!("done {i} {}", big())}));
    }
    msgs(&Value::Array(out))
}

type Seen = Arc<Mutex<Vec<SummaryCall>>>;

fn summarizer(reply: Result<&'static str, &'static str>) -> (Summarizer, Seen) {
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let f: Summarizer = Arc::new(move |call: SummaryCall| {
        s.lock().unwrap().push(call);
        async move {
            match reply {
                Ok(text) => Ok(AuxResponse {
                    message: Message {
                        role: "assistant".into(),
                        content: Some(Value::String(text.into())),
                        ..Default::default()
                    },
                    finish_reason: Some("stop".into()),
                    usage: None,
                    provider: String::new(),
                    model: String::new(),
                }),
                Err(e) => Err(LlmError::Request(e.into())),
            }
        }
        .boxed()
    });
    (f, seen)
}

fn compressor(ctx: u64) -> Compressor {
    Compressor::new(
        Settings::default(),
        ModelInfo {
            model: "m".into(),
            provider: "custom".into(),
            context_length: ctx,
            max_tokens: None,
        },
    )
}

fn request(s: &Summarizer) -> Request<'_> {
    Request {
        summarizer: s,
        focus_topic: None,
        force: false,
        bypass_cooldown: false,
        current_tokens: None,
        today: "2026-10-24".into(),
    }
}

fn text(m: &Message) -> String {
    match &m.content {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn check_pairs(msgs: &[Message]) {
    let mut calls = std::collections::HashSet::new();
    for m in msgs {
        for tc in m.tool_calls.iter().flatten() {
            calls.insert(tc["id"].as_str().unwrap().to_string());
        }
        if m.role == "tool" {
            assert!(
                calls.contains(m.tool_call_id.as_deref().unwrap()),
                "orphan tool result {:?}",
                m.tool_call_id
            );
        }
    }
}

/// Wire-visible shape (role, content, tool calls, call id) — what the provider and the store see.
fn shape(msgs: &[Message]) -> Vec<Value> {
    msgs.iter()
        .map(|m| {
            json!({"role": m.role, "content": m.content.clone().unwrap_or(Value::Null),
                   "tool_calls": m.tool_calls.clone().unwrap_or_default(), "tool_call_id": m.tool_call_id})
        })
        .collect()
}

fn assert_same(case: &str, what: &str, got: &[Value], want: &[Value]) {
    assert_eq!(got.len(), want.len(), "{case}: {what} row count");
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        assert_eq!(g, w, "{case}: {what} row {i} differs");
    }
}

fn normalize(v: &Value) -> Vec<Value> {
    msgs(v)
        .iter()
        .map(|m| {
            let mut s = shape(std::slice::from_ref(m)).remove(0);
            if s["content"] == Value::String(String::new())
                && !m.tool_calls.as_ref().is_none_or(Vec::is_empty)
            {
                s["content"] = Value::String(String::new());
            }
            s
        })
        .collect()
}

// ── Go `internal/compress` (translated) ───────────────────────────────────────────────────

#[test]
fn threshold_tokens() {
    for (ctx, max_tokens, threshold, want) in [
        (256_000u64, 0u64, 0.5, 192_000usize), // small windows use at least 0.75
        (1_000_000, 0, 0.5, 500_000),          // large windows keep the configured fraction
        (32_000, 0, 0.5, 27_200),              // the 64K floor cannot pass 85% of the window
        (200_000, 40_000, 0.5, 120_000),       // output reservation shrinks the window
    ] {
        let c = Compressor::new(
            Settings {
                threshold,
                ..Settings::default()
            },
            ModelInfo {
                model: "m".into(),
                provider: String::new(),
                context_length: ctx,
                max_tokens: Some(max_tokens),
            },
        );
        assert_eq!(c.threshold_tokens(), want, "ctx {ctx}");
    }
    let mut c = compressor(256_000);
    assert!(c.should_compress(Some(192_000)));
    assert!(!c.should_compress(Some(191_999)));
}

#[tokio::test]
async fn compress_summarizes_middle() {
    let (s, seen) = summarizer(Ok("<think>scratch</think>## Goal\nship it"));
    let mut c = compressor(40_000);
    let input = conversation(10, 0, true);
    let out = c.compress(&input, &request(&s)).await;
    assert_eq!(out.kind, OutcomeKind::Compressed);
    let got = out.messages;
    assert!(got.len() < input.len());
    // upstream drift: when no standalone role alternates, the summary merges into the first tail row
    // behind `[PRIOR CONTEXT …]` (`_merge_summary_into_tail_row`).
    let summary = got
        .iter()
        .map(text)
        .find(|t| t.contains(SUMMARY_END_MARKER))
        .expect("summary row");
    assert!(summary.contains(&format!("{SUMMARY_PREFIX}\n")));
    assert!(summary.contains("## Goal\nship it") && !summary.contains("scratch"));
    assert_eq!(
        text(got.last().unwrap()),
        text(input.last().unwrap()),
        "newest row stays in the tail"
    );
    assert!(
        got.iter()
            .any(|m| m.role == "user" && text(m).starts_with("task 9")),
        "newest user turn kept"
    );
    check_pairs(&got);
    {
        let calls = seen.lock().unwrap();
        let req = &calls[0].request.messages;
        let system = text(&req[0]);
        for want in [
            "You are a summarization agent",
            "Target ~",
            "The current date is 2026-10-24",
        ] {
            assert!(system.contains(want), "prompt lacks {want:?}");
        }
        // upstream drift: lean mode sends the turns role-typed (context_compressor_typed_input.py), so tool
        // results travel as role=tool rows and the user row carries the pointer, not `[TOOL RESULT c1]:` text.
        assert!(
            req.iter()
                .any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("c1"))
        );
        assert!(
            text(req.last().unwrap()).starts_with("TURNS TO SUMMARIZE:\n[The turns to summarize")
        );
    }

    // A second pass updates the previous summary and protects no head.
    let mut next = got.clone();
    next.extend(conversation(6, 10, false));
    let out2 = c.compress(&next, &request(&s)).await;
    assert_eq!(out2.kind, OutcomeKind::Compressed);
    let calls = seen.lock().unwrap();
    assert!(text(calls[1].request.messages.last().unwrap()).starts_with("PREVIOUS SUMMARY:\n"));
    assert_eq!(c.compression_count, 2);
    check_pairs(&out2.messages);
}

#[tokio::test]
async fn compress_falls_back_deterministically() {
    let (s, _) = summarizer(Err("boom"));
    let mut c = compressor(40_000);
    let out = c.compress(&conversation(10, 0, true), &request(&s)).await;
    assert!(out.used_fallback);
    let summary = out
        .messages
        .iter()
        .map(text)
        .find(|t| t.contains(SUMMARY_END_MARKER))
        .unwrap();
    for want in [
        "deterministic fallback",
        "User asked: \"task ",
        "## Blocked\n- error ",
    ] {
        assert!(summary.contains(want), "fallback lacks {want:?}");
    }
    // The reason line sits past the 8,000-char cap here (upstream elides the same way); it is still reported.
    assert_eq!(out.summary_error.as_deref(), Some("boom"));
    // The failure arms a cooldown; the next automatic check is blocked with a reason.
    let (go, why) = c.should_compress_info(Some(1_000_000));
    assert!(!go && why.unwrap().starts_with("cooldown:"));
}

#[tokio::test]
async fn compress_too_short() {
    let (s, seen) = summarizer(Ok("x"));
    let mut c = compressor(256_000);
    let out = c.compress(&conversation(1, 0, true), &request(&s)).await;
    assert_eq!(out.kind, OutcomeKind::NoOp("insufficient_messages"));
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn sanitize_tool_pairs_drops_orphans() {
    let input = msgs(&json!([
        {"role": "tool", "tool_call_id": "gone", "content": "orphan"},
        {"role": "assistant", "tool_calls": [{"id": "a"}, {"id": "b"}]},
        {"role": "tool", "tool_call_id": "a", "content": "ok"},
        {"role": "user", "content": "next"},
        {"role": "assistant", "tool_calls": [{"id": "live"}]}
    ]));
    let out = sanitize_tool_pairs(input);
    assert_eq!(out.len(), 4);
    assert_eq!(out[0].tool_calls.as_ref().unwrap().len(), 1);
    assert_eq!(
        out[3].tool_calls.as_ref().unwrap()[0]["id"],
        "live",
        "in-flight calls survive"
    );
    let out = sanitize_tool_pairs(msgs(&json!([
        {"role": "assistant", "tool_calls": [{"id": "x"}]},
        {"role": "user", "content": "u"},
        {"role": "assistant", "content": "a"}
    ])));
    assert_eq!(text(&out[0]), "(tool call removed)");
    assert!(out[0].tool_calls.as_ref().is_none_or(Vec::is_empty));
}

#[tokio::test]
async fn summary_timeout_aborts_preserving_history() {
    let pending: Summarizer = Arc::new(|_| futures::future::pending().boxed());
    let mut c = Compressor::new(
        Settings {
            summary_timeout: Duration::from_millis(10),
            ..Settings::default()
        },
        ModelInfo {
            model: "m".into(),
            context_length: 40_000,
            ..Default::default()
        },
    );
    let out = c
        .compress(&conversation(10, 0, true), &request(&pending))
        .await;
    // upstream drift: a transport timeout is a terminal network failure (`_classify_summary_failure`,
    // #29559) — compression aborts with the history unchanged instead of inserting the static fallback.
    let OutcomeKind::Aborted { failure_class, .. } = &out.kind else {
        panic!("{:?}", out.kind)
    };
    assert_eq!(*failure_class, "summary_network_failure");
    assert_eq!(out.messages.len(), conversation(10, 0, true).len());
    // Timeouts climb the 60/300/900 s ladder.
    assert!((55.0..=61.0).contains(&c.cooldown_remaining()));
}

// ── upstream parity (`fixtures/compress_upstream.json`) ───────────────────────────────────

async fn run_case(
    fx: &Value,
    name: &str,
    c: &mut Compressor,
    reply: Result<&'static str, &'static str>,
    focus: Option<&str>,
) {
    let case = &fx["cases"][name];
    let input = msgs(&case["input"]);
    let (s, seen) = summarizer(reply);
    let mut req = request(&s);
    req.focus_topic = focus;
    let out = c.compress(&input, &req).await;
    let calls = seen.lock().unwrap();
    let want_reqs = case["requests"].as_array().unwrap();
    assert_eq!(calls.len(), want_reqs.len(), "{name}: summary calls");
    for (got, want) in calls.iter().zip(want_reqs) {
        assert_same(
            name,
            "request",
            &shape(&got.request.messages),
            &normalize(want),
        );
    }
    assert_same(
        name,
        "output",
        &shape(&out.messages),
        &normalize(&case["output"]),
    );
}

#[tokio::test]
async fn upstream_parity_lean_and_iterative() {
    let fx = fixture();
    let mut c = compressor(40_000);
    run_case(
        &fx,
        "lean",
        &mut c,
        Ok("<think>scratch</think>## Goal\nship it"),
        None,
    )
    .await;
    run_case(
        &fx,
        "lean_iterative",
        &mut c,
        Ok("## Goal\nship it again"),
        None,
    )
    .await;
}

#[tokio::test]
async fn upstream_parity_legacy_tail() {
    let fx = fixture();
    let mut c = Compressor::new(
        Settings {
            tail_mode: TailMode::Legacy,
            ..Settings::default()
        },
        ModelInfo {
            model: "m".into(),
            provider: "custom".into(),
            context_length: 40_000,
            max_tokens: None,
        },
    );
    run_case(&fx, "legacy", &mut c, Ok("## Goal\nlegacy"), None).await;
}

#[tokio::test]
async fn upstream_parity_focus_and_recovery_footer() {
    let fx = fixture();
    let mut c = compressor(40_000);
    c.session_id = "sess-1".into();
    run_case(
        &fx,
        "focus_session",
        &mut c,
        Ok("## Goal\nfocused"),
        Some("database"),
    )
    .await;
}

#[tokio::test]
async fn upstream_parity_fallback() {
    let fx = fixture();
    run_case(&fx, "fallback", &mut compressor(40_000), Err("boom"), None).await;
}

#[tokio::test]
async fn upstream_parity_zero_user_session() {
    let fx = fixture();
    run_case(
        &fx,
        "no_user",
        &mut compressor(40_000),
        Ok("## Historical Task Snapshot\nNone. This session contains no user-authored turns.\n\n## Goal\ncron"),
        None,
    )
    .await;
}

#[test]
fn upstream_parity_thresholds_and_budgets() {
    for t in fixture()["thresholds"].as_array().unwrap() {
        let mt = t["max_tokens"].as_u64().unwrap();
        let c = Compressor::new(
            Settings {
                threshold: t["pct"].as_f64().unwrap(),
                ..Settings::default()
            },
            ModelInfo {
                model: "m".into(),
                provider: String::new(),
                context_length: t["ctx"].as_u64().unwrap(),
                max_tokens: (mt > 0).then_some(mt),
            },
        );
        assert_eq!(
            c.threshold_tokens() as u64,
            t["threshold"].as_u64().unwrap(),
            "{t}"
        );
        assert_eq!(
            c.tail_token_budget() as u64,
            t["tail_budget"].as_u64().unwrap(),
            "{t}"
        );
        assert_eq!(
            c.max_summary_tokens() as u64,
            t["max_summary_tokens"].as_u64().unwrap(),
            "{t}"
        );
    }
}

#[test]
fn upstream_parity_tool_result_stubs() {
    for t in fixture()["tool_summaries"].as_array().unwrap() {
        let got = hermes_agent::compress::prune::summarize_tool_result(
            t["name"].as_str().unwrap(),
            t["args"].as_str().unwrap(),
            t["content"].as_str().unwrap(),
        );
        assert_eq!(got, t["summary"].as_str().unwrap());
    }
}

#[test]
fn upstream_parity_message_token_estimate() {
    let fx = fixture();
    for (name, case) in fx["cases"].as_object().unwrap() {
        assert_eq!(
            estimate_messages_tokens(&msgs(&case["input"])) as u64,
            case["input_tokens"].as_u64().unwrap(),
            "{name}"
        );
    }
}

#[test]
fn model_thresholds_longest_and_scoped_key_wins() {
    let t = vec![
        ("claude".to_string(), 0.6),
        ("claude-opus".to_string(), 0.7),
        ("anthropic:claude-opus".to_string(), 0.8),
    ];
    assert_eq!(
        resolve_model_threshold("claude-opus-4", &t, 0.5, "anthropic"),
        0.8
    );
    assert_eq!(
        resolve_model_threshold("claude-opus-4", &t, 0.5, "openrouter"),
        0.7
    );
    assert_eq!(resolve_model_threshold("gpt-5", &t, 0.5, ""), 0.5);
}

// ── commit: in place / rotation / lineage ─────────────────────────────────────────────────

fn store_with_session(dir: &tempfile::TempDir, sid: &str, transcript: &[Message]) -> Arc<Store> {
    let store = Arc::new(Store::open(dir.path().join("state.db"), OpenOptions::default()).unwrap());
    store
        .create_session(&NewSession {
            id: sid.into(),
            source: "cli".into(),
            model: Some("m".into()),
            ..Default::default()
        })
        .unwrap();
    store.set_session_title(sid, Some("My chat")).unwrap();
    for m in transcript {
        let Value::Object(mut rec) = serde_json::to_value(m).unwrap() else {
            unreachable!()
        };
        store.append_message(sid, &mut rec).unwrap();
    }
    store
}

async fn compressed_outcome(input: &[Message]) -> Outcome {
    let (s, _) = summarizer(Ok("## Goal\nship it"));
    let out = compressor(40_000).compress(input, &request(&s)).await;
    assert_eq!(out.kind, OutcomeKind::Compressed);
    out
}

fn count(store: &Store, sql: &str, sid: &str) -> i64 {
    store
        .read(|c| Ok(c.query_row(sql, [sid], |r| r.get(0))?))
        .unwrap()
}

#[tokio::test]
async fn commit_in_place_archives_old_rows_and_keeps_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let input = conversation(10, 0, false);
    let store = store_with_session(&dir, "s1", &input);
    let out = compressed_outcome(&input).await;
    let committed = store::commit(
        Commit {
            store: store.clone(),
            session_id: "s1".into(),
            original_tokens: estimate_messages_tokens(&input),
            in_place: true,
            lock_holder: None,
            watermark: None,
            system_prompt: Some(format!("SYS\n\n{COMPRESSION_NOTE}")),
            model: Some("m".into()),
            model_config: None,
            cwd: None,
            verbatim_tail: vec![],
        },
        out.messages.clone(),
    )
    .await
    .unwrap();
    assert_eq!(committed.session_id(), Some("s1"));
    let n_out = out.messages.len() as i64;
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM messages WHERE session_id = ? AND active = 1",
            "s1"
        ),
        n_out
    );
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM messages WHERE session_id = ? AND active = 0 AND compacted = 1",
            "s1"
        ),
        input.len() as i64,
        "every pre-compaction row stays searchable as compacted history"
    );
    assert_eq!(
        count(
            &store,
            "SELECT message_count FROM sessions WHERE id = ?",
            "s1"
        ),
        n_out
    );
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM sessions WHERE end_reason IS NOT NULL AND id = ?",
            "s1"
        ),
        0
    );
    let live = store
        .get_messages_as_conversation("s1", false, false, false)
        .unwrap();
    assert!(live.iter().any(|r| {
        r["content"]
            .as_str()
            .is_some_and(|c| c.contains(SUMMARY_END_MARKER))
    }));
}

#[tokio::test]
async fn commit_rotation_publishes_lineage_child() {
    let dir = tempfile::tempdir().unwrap();
    let input = conversation(10, 0, false);
    let store = store_with_session(&dir, "parent", &input);
    let out = compressed_outcome(&input).await;
    let committed = store::commit(
        Commit {
            store: store.clone(),
            session_id: "parent".into(),
            original_tokens: estimate_messages_tokens(&input),
            in_place: false,
            lock_holder: None,
            watermark: None,
            system_prompt: Some("SYS".into()),
            model: Some("m".into()),
            model_config: None,
            cwd: None,
            verbatim_tail: vec![],
        },
        out.messages.clone(),
    )
    .await
    .unwrap();
    let Committed::Rotated {
        old_session_id,
        new_session_id,
        ..
    } = &committed
    else {
        panic!("{committed:?}")
    };
    assert_eq!(old_session_id, "parent");
    let parent = store.get_session("parent").unwrap().unwrap();
    assert_eq!(parent["end_reason"], "compression");
    let child = store.get_session(new_session_id).unwrap().unwrap();
    assert_eq!(child["parent_session_id"], "parent");
    assert_eq!(child["source"], "cli");
    assert_eq!(
        store.get_session_title(new_session_id).unwrap().as_deref(),
        Some("My chat"),
        "title carried"
    );
    assert_eq!(
        store.get_compression_tip("parent").unwrap(),
        *new_session_id
    );
    assert_eq!(
        store.get_compression_chain("parent").unwrap(),
        vec!["parent".to_string(), new_session_id.clone()]
    );
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM messages WHERE session_id = ?",
            new_session_id
        ),
        out.messages.len() as i64
    );
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM messages WHERE session_id = ? AND active = 1",
            "parent"
        ),
        input.len() as i64
    );
    // Session ids keep upstream's `<YYYYmmdd_HHMMSS>_<6 hex>` shape.
    let (stamp, hex) = new_session_id.rsplit_once('_').unwrap();
    assert_eq!((stamp.len(), hex.len()), (15, 6));
}

#[tokio::test]
async fn commit_refuses_a_growing_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let input = conversation(2, 0, false);
    let store = store_with_session(&dir, "s1", &input);
    let mut grown = input.clone();
    grown.push(Message {
        role: "user".into(),
        content: Some(Value::String(big())),
        ..Default::default()
    });
    let committed = store::commit_blocking(
        Commit {
            store: store.clone(),
            session_id: "s1".into(),
            original_tokens: estimate_messages_tokens(&input),
            in_place: true,
            lock_holder: None,
            watermark: None,
            system_prompt: None,
            model: None,
            model_config: None,
            cwd: None,
            verbatim_tail: vec![],
        },
        grown,
    )
    .unwrap();
    assert_eq!(committed, Committed::RefusedWouldGrow);
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM messages WHERE session_id = ? AND active = 1",
            "s1"
        ),
        input.len() as i64
    );
}

#[tokio::test]
async fn commit_in_place_holds_the_compression_lease() {
    let dir = tempfile::tempdir().unwrap();
    let input = conversation(10, 0, false);
    let store = store_with_session(&dir, "s1", &input);
    let out = compressed_outcome(&input).await;
    assert!(
        store
            .try_acquire_compression_lock("s1", "other", 60.0)
            .unwrap()
    );
    let err = store::commit_blocking(
        Commit {
            store: store.clone(),
            session_id: "s1".into(),
            original_tokens: estimate_messages_tokens(&input),
            in_place: true,
            lock_holder: Some("me".into()),
            watermark: None,
            system_prompt: None,
            model: None,
            model_config: None,
            cwd: None,
            verbatim_tail: vec![],
        },
        out.messages,
    );
    assert!(err.is_err(), "a foreign lease blocks the in-place commit");
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM messages WHERE session_id = ? AND compacted = 1",
            "s1"
        ),
        0
    );
}

// ── durable gates ─────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ineffective_compactions_trip_the_breaker_durably() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with_session(&dir, "s1", &[]);
    let mut c = compressor(256_000);
    c.bind_session(store.clone(), "s1");
    for _ in 0..2 {
        c.record_completed_compaction(false, false);
        c.update_from_usage(200_000); // still over the 192K trigger: ineffective
    }
    assert_eq!(c.ineffective_compression_count(), 2);
    assert_eq!(
        c.should_compress_info(Some(200_000)),
        (false, Some("ineffective".into()))
    );
    // A fresh compressor bound to the same row inherits the tripped guard.
    let mut fresh = compressor(256_000);
    fresh.bind_session(store.clone(), "s1");
    assert!(!fresh.should_compress(Some(200_000)));
    assert_eq!(
        count(
            &store,
            "SELECT compression_ineffective_count FROM sessions WHERE id = ?",
            "s1"
        ),
        2
    );
    // A real reading under the trigger clears the strikes.
    fresh.update_from_usage(10_000);
    assert!(fresh.should_compress(Some(200_000)));
}

#[tokio::test]
async fn failure_cooldown_is_persisted_and_merge_maxed() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with_session(&dir, "s1", &[]);
    let mut c = compressor(40_000);
    c.bind_session(store.clone(), "s1");
    c.record_failure_cooldown(600.0, "no auxiliary LLM provider configured");
    c.record_failure_cooldown(30.0, "later");
    assert!(
        c.cooldown_remaining() > 590.0,
        "a shorter cooldown never shortens a live one"
    );
    let mut fresh = compressor(40_000);
    fresh.bind_session(store, "s1");
    assert!(fresh.cooldown_remaining() > 590.0);
    assert_eq!(fresh.last_summary_error(), Some("later"));
    // Manual /compress clears it.
    let (s, _) = summarizer(Ok("## Goal\nok"));
    let mut req = request(&s);
    req.force = true;
    let out = fresh.compress(&conversation(10, 0, true), &req).await;
    assert!(!out.used_fallback);
}

#[tokio::test]
async fn structural_no_op_backs_off_until_the_transcript_grows() {
    let (s, _) = summarizer(Ok("x"));
    let mut c = compressor(256_000);
    let short = conversation(1, 0, true);
    c.compress(&short, &request(&s)).await;
    assert_eq!(
        c.should_compress_info(Some(300_000))
            .1
            .unwrap()
            .split(':')
            .next(),
        Some("structural_backoff")
    );
    c.lift_structural_backoff_if_grown(short.len() + 1);
    assert!(c.should_compress(Some(300_000)));
}

// ── manual /compress ──────────────────────────────────────────────────────────────────────

#[test]
fn parse_compress_args_forms() {
    assert_eq!(
        manual::parse_compress_args(""),
        CompressArgs {
            keep_last: 2,
            ..Default::default()
        }
    );
    let a = manual::parse_compress_args("here 3 --preview");
    assert!(a.partial && a.preview && a.keep_last == 3);
    assert_eq!(manual::parse_compress_args("up to here").keep_last, 2);
    assert_eq!(
        manual::parse_compress_args("--keep=500").keep_last,
        100,
        "clamped"
    );
    assert_eq!(manual::parse_compress_args("-k x").keep_last, 2);
    assert_eq!(
        manual::parse_compress_args("the db migration")
            .focus_topic
            .as_deref(),
        Some("the db migration")
    );
    assert!(manual::parse_compress_args("--aggressive").aggressive);
}

#[tokio::test]
async fn compress_now_partial_keeps_verbatim_tail() {
    let (s, _) = summarizer(Ok("## Goal\nship it"));
    let mut c = compressor(40_000);
    let history = conversation(10, 0, true);
    let args = manual::parse_compress_args("here 2");
    let manual::ManualResult::Ran {
        outcome,
        verbatim_tail,
    } = manual::compress_now(&mut c, &history, &args, request(&s), 0).await
    else {
        panic!()
    };
    assert_eq!(
        verbatim_tail.len(),
        8,
        "the last two exchanges stay verbatim"
    );
    assert_eq!(verbatim_tail[0].role, "user");
    assert_eq!(outcome.kind, OutcomeKind::Compressed);
    let joined = store::rejoin_head_and_tail(outcome.messages, &verbatim_tail);
    assert_eq!(text(joined.last().unwrap()), text(history.last().unwrap()));
    let f = manual::feedback(&history, &joined, 100, 50, None, false);
    assert_eq!(
        f.headline,
        format!("Compressed: {} → {} messages", history.len(), joined.len())
    );
    assert_eq!(f.token_line, "Approx request size: ~100 → ~50 tokens");
    let preview = manual::compress_now(
        &mut c,
        &history,
        &manual::parse_compress_args("--preview"),
        request(&s),
        1234,
    )
    .await;
    let manual::ManualResult::Preview(lines) = preview else {
        panic!()
    };
    assert_eq!(
        lines[1],
        format!(
            "Would compress {} of {} message(s) (~1,234 tokens currently in context).",
            history.len(),
            history.len()
        )
    );
}
