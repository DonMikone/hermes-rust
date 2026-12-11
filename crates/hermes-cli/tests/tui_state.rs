//! Event reducer of the ratatui TUI (`hermes-gateway-v1` frames → transcript/prompts/status).

use hermes_cli::tui::state::{App, Entry, Prompt, ToolState};
use serde_json::{Value, json};

fn app() -> App {
    let mut a = App::new(true, false);
    a.load_snapshot(
        &json!({"session_id": "s1", "stored_session_id": "st1", "replay_epoch": "e1",
        "last_sequence": 0, "messages": [], "info": {"model": "m1", "title": "t"}}),
    );
    a
}

fn ev(seq: u64, ty: &str, payload: Value) -> Value {
    json!({"type": ty, "session_id": "s1", "replay_epoch": "e1", "seq": seq, "payload": payload})
}

fn feed(a: &mut App, frames: &[(&str, Value)]) {
    for (ty, p) in frames {
        let seq = a.last_seq + 1;
        a.apply(&ev(seq, ty, p.clone()));
    }
}

#[test]
fn deltas_stream_into_one_reply_and_segment_boundaries_split_it() {
    let mut a = app();
    feed(
        &mut a,
        &[
            ("session.info", json!({"running": true})),
            ("message.delta", json!({"text": "Hel"})),
            ("message.delta", json!({"text": "lo"})),
            ("message.delta", json!({"text": null})),
            ("message.delta", json!({"text": "after"})),
        ],
    );
    assert_eq!(
        a.entries,
        vec![
            Entry::Assistant {
                text: "Hello".into(),
                streaming: false
            },
            Entry::Assistant {
                text: "after".into(),
                streaming: true
            },
        ]
    );
    feed(
        &mut a,
        &[(
            "message.complete",
            json!({"text": "Hello after", "status": "complete", "usage": {"context_tokens": 500, "context_length": 1000, "total_tokens": 700}}),
        )],
    );
    assert!(matches!(
        a.entries.last(),
        Some(Entry::Assistant {
            streaming: false,
            ..
        })
    ));
    assert_eq!(
        a.entries.len(),
        2,
        "streamed text is not duplicated by message.complete"
    );
    assert_eq!(a.usage.context_percent(), Some(50));
    assert_eq!(a.usage.total, 700);
}

#[test]
fn complete_without_stream_adds_reply_and_error_status_adds_error_row() {
    let mut a = app();
    feed(
        &mut a,
        &[
            ("session.info", json!({"running": true})),
            (
                "message.complete",
                json!({"text": "whole", "status": "complete", "reasoning": "why"}),
            ),
            ("session.info", json!({"running": true})),
            (
                "message.complete",
                json!({"text": "", "status": "error", "error": "boom"}),
            ),
        ],
    );
    assert_eq!(
        a.entries,
        vec![
            Entry::Reasoning {
                text: "why".into(),
                streaming: false
            },
            Entry::Assistant {
                text: "whole".into(),
                streaming: false
            },
            Entry::Error("boom".into()),
        ]
    );
}

#[test]
fn replayed_and_foreign_frames_are_ignored() {
    let mut a = app();
    a.apply(&ev(1, "message.delta", json!({"text": "a"})));
    a.apply(&ev(1, "message.delta", json!({"text": "a"})));
    let mut other = ev(2, "message.delta", json!({"text": "x"}));
    other["session_id"] = json!("other");
    a.apply(&other);
    assert_eq!(
        a.entries,
        vec![Entry::Assistant {
            text: "a".into(),
            streaming: true
        }]
    );
    // A new replay epoch restarts sequencing.
    let mut fresh = ev(1, "message.delta", json!({"text": "b"}));
    fresh["replay_epoch"] = json!("e2");
    a.apply(&fresh);
    assert!(matches!(&a.entries[0], Entry::Assistant { text, .. } if text == "ab"));
}

#[test]
fn tool_panel_lifecycle_and_failure_detection() {
    let mut a = app();
    feed(
        &mut a,
        &[
            ("message.delta", json!({"text": "let me look"})),
            (
                "tool.start",
                json!({"tool_id": "t1", "name": "terminal", "args": {"command": "ls\n-la"}}),
            ),
            (
                "tool.progress",
                json!({"tool_id": "t1", "name": "terminal", "progress": 1.0, "total": 4.0, "message": "listing"}),
            ),
        ],
    );
    let Entry::Tool(t) = &a.entries[1] else {
        panic!("{:?}", a.entries)
    };
    assert_eq!((t.preview.as_str(), t.state), ("ls", ToolState::Running));
    assert_eq!(t.progress.as_deref(), Some("listing (25%)"));
    assert!(matches!(
        &a.entries[0],
        Entry::Assistant {
            streaming: false,
            ..
        }
    ));
    feed(
        &mut a,
        &[
            (
                "tool.complete",
                json!({"tool_id": "t1", "name": "terminal", "duration_s": 0.5, "result": "{\"error\": \"denied\"}"}),
            ),
            (
                "tool.start",
                json!({"tool_id": "t2", "name": "read_file", "preview": "a.txt"}),
            ),
            ("session.info", json!({"running": false})),
        ],
    );
    let states: Vec<_> = a
        .entries
        .iter()
        .filter_map(|e| match e {
            Entry::Tool(t) => Some((t.id.as_str(), t.state, t.duration_s)),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        vec![
            ("t1", ToolState::Failed, Some(0.5)),
            ("t2", ToolState::Failed, None)
        ],
        "an error result fails the panel; a turn ending mid-tool fails the open one"
    );
}

#[test]
fn approval_rows_follow_gateway_choices_and_settle() {
    let mut a = app();
    feed(
        &mut a,
        &[
            (
                "approval.request",
                json!({"kind": "approval", "prompt_id": "p1", "command": "rm -rf x", "description": "delete", "choices": ["once", "deny"]}),
            ),
            (
                "approval.request",
                json!({"kind": "approval", "prompt_id": "p1", "command": "dup", "choices": ["once"]}),
            ),
            (
                "clarify.request",
                json!({"kind": "clarify", "prompt_id": "c1", "question": "Which?", "choices": ["a", "b"]}),
            ),
        ],
    );
    assert_eq!(
        a.prompts.len(),
        2,
        "a repeated prompt id is not queued twice"
    );
    let Prompt::Approval(p) = &a.prompts[0] else {
        panic!()
    };
    assert_eq!(p.rows, vec!["once", "deny", "tell"]);
    feed(
        &mut a,
        &[(
            "approval.cancelled",
            json!({"session_id": "s1", "stored_session_id": "st1", "reason": "interrupt", "cancelled_count": 1, "request_ids": ["p1"]}),
        )],
    );
    assert_eq!(a.prompts.len(), 1);
    feed(&mut a, &[("clarify.settled", json!({"prompt_id": "c1"}))]);
    assert!(a.prompts.is_empty());
}

#[test]
fn replay_gap_requests_resync_and_status_events_update_chrome() {
    let mut a = app();
    feed(
        &mut a,
        &[
            (
                "session.title",
                json!({"session_id": "st1", "title": "Renamed"}),
            ),
            (
                "status.update",
                json!({"kind": "compressing", "text": "compacting…"}),
            ),
            (
                "session.usage",
                json!({"context_tokens": 10, "context_length": 100, "cost_usd": 0.01, "compression_count": 2}),
            ),
            (
                "subagent.start",
                json!({"goal": "scan", "task_count": 1, "task_index": 0, "subagent_id": "sa1"}),
            ),
            (
                "subagent.tool",
                json!({"goal": "scan", "task_count": 1, "task_index": 0, "subagent_id": "sa1", "tool_name": "grep"}),
            ),
        ],
    );
    assert_eq!(a.title, "Renamed");
    assert_eq!(a.status, "compacting…");
    assert_eq!(
        (
            a.usage.context_percent(),
            a.usage.compressions,
            a.usage.cost_usd
        ),
        (Some(10), 2, Some(0.01))
    );
    assert_eq!(a.active_subagents().next().unwrap().last, "grep");
    feed(
        &mut a,
        &[(
            "subagent.complete",
            json!({"goal": "scan", "task_count": 1, "task_index": 0, "subagent_id": "sa1", "status": "completed"}),
        )],
    );
    assert_eq!(a.active_subagents().count(), 0);
    a.apply(&json!({"type": "session.replay_gap", "session_id": "s1", "payload": {"replay_epoch": "e1", "latest_seq": 99}}));
    assert!(a.needs_resync);
}

#[test]
fn snapshot_projects_transcript_and_pending_prompts() {
    let mut a = App::new(true, false);
    a.load_snapshot(&json!({
        "session_id": "s9", "stored_session_id": "st9", "replay_epoch": "e", "last_sequence": 7,
        "running": true, "execution_generation": 3,
        "info": {"model": "gpt", "provider": "openai", "title": "Old"},
        "messages": [
            {"role": "user", "text": "hi"},
            {"role": "assistant", "text": "", "reasoning": "hmm",
             "tool_calls": [{"id": "c1", "function": {"name": "web_search", "arguments": "{}"}}]},
            {"role": "tool", "text": "{}", "tool_call_id": "c1", "name": "web_search"},
            {"role": "assistant", "text": "done"}
        ],
        "prompts": [{"kind": "clarify", "prompt_id": "q1", "question": "Q?", "choices": [], "multi_select": false}]
    }));
    assert_eq!(a.session_id.as_deref(), Some("s9"));
    assert_eq!(
        (a.last_seq, a.execution_generation, a.running),
        (7, 3, true)
    );
    assert_eq!(a.model, "gpt");
    assert_eq!(a.entries.len(), 4);
    assert!(
        matches!(&a.entries[2], Entry::Tool(t) if t.name == "web_search" && t.state == ToolState::Done)
    );
    assert!(matches!(&a.prompts[0], Prompt::Clarify(c) if c.question == "Q?"));
}
