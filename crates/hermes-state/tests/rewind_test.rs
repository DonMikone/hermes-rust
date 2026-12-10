//! Translation of Go `internal/state/rewind_test.go`.

mod common;

use common::*;
use hermes_state::{Error, GetMessages, NewSession};
use serde_json::json;

#[test]
fn rewind() {
    let calls =
        json!([{"id": "c1", "type": "function", "function": {"name": "todo", "arguments": "{}"}}]);
    let turns = [
        json!({"role": "user", "content": "one"}),
        json!({"role": "assistant", "content": "a1"}),
        json!({"role": "user", "content": "two"}),
        json!({"role": "assistant", "content": "", "tool_calls": calls}),
        json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
        json!({"role": "assistant", "content": "a2"}),
    ];
    for (name, n, want_archived, want_active) in [
        ("last turn", 1, 4, vec!["one", "a1"]),
        ("zero means one", 0, 4, vec!["one", "a1"]),
        ("two turns", 2, 6, vec![]),
        ("clamps to oldest", 9, 6, vec![]),
    ] {
        let (_d, s) = fresh();
        session(&s, "a", "cli");
        for t in &turns {
            append(&s, "a", t.clone());
        }
        assert_eq!(
            s.rewind_user_turns("a", n).unwrap(),
            want_archived,
            "{name}"
        );
        let active = s.get_messages("a", &GetMessages::default()).unwrap();
        assert_eq!(strs(&active, "content"), want_active, "{name}");
        let sess = s.get_session("a").unwrap().unwrap();
        assert_eq!(sess["message_count"], want_active.len(), "{name}");
        assert_eq!(sess["tool_call_count"], 0, "{name}");
        assert_eq!(sess["rewind_count"], 1, "{name}");
        let all = s
            .get_messages(
                "a",
                &GetMessages {
                    include_inactive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            all.len(),
            turns.len(),
            "rows stay for audit and search ({name})"
        );
        if want_active.is_empty() {
            assert!(
                matches!(s.rewind_user_turns("a", 1), Err(Error::NotFound)),
                "{name}"
            );
        }
    }
}

#[test]
fn rewind_refuses_a_live_turn_lease() {
    let (_d, s) = fresh();
    session(&s, "a", "cli");
    append(&s, "a", json!({"role": "user", "content": "one"}));
    assert!(
        s.try_acquire_turn_lease("a", "other-process", 300.0)
            .unwrap()
    );
    let err = s.rewind_user_turns("a", 1).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Session has an active turn lease; refusing transcript mutation for 'a'"
    );
    s.release_turn_lease("a", "other-process").unwrap();
    assert_eq!(s.rewind_user_turns("a", 1).unwrap(), 1);
}

#[test]
fn delete_session_if_empty() {
    let (_d, s) = fresh();
    for (id, parent) in [
        ("empty", None),
        ("titled", None),
        ("parent", None),
        ("child", Some("parent")),
        ("talk", None),
        ("undone", None),
    ] {
        s.create_session(&NewSession {
            id: id.into(),
            source: "cli".into(),
            parent_session_id: parent.map(Into::into),
            ..Default::default()
        })
        .unwrap();
    }
    s.set_session_title("titled", Some("t")).unwrap();
    for id in ["talk", "undone"] {
        append(&s, id, json!({"role": "user", "content": "hi"}));
    }
    s.rewind_user_turns("undone", 1).unwrap();
    for (id, want) in [
        ("empty", true),
        ("titled", false),
        ("parent", false),
        ("talk", false),
        ("undone", false),
        ("missing", false),
    ] {
        assert_eq!(s.delete_session_if_empty(id).unwrap(), want, "{id}");
    }
    assert!(s.get_session("empty").unwrap().is_none());
}
