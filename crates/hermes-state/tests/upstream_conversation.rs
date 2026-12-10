//! Logical translations of upstream conversation-store contract tests
//! (`tests/persistence_sqlite/conversation_store/*`, `conversation/test_search*`, `test_session_title_validation`).

mod common;

use common::*;
use hermes_state::compression::CompressionChild;
use hermes_state::titles::sanitize_title;
use hermes_state::{
    Error, GetMessages, ListOptions, NewSession, Record, SearchQuery, Store, sanitize_fts5_query,
};
use serde_json::{Value, json};

fn q(text: &str) -> SearchQuery {
    SearchQuery {
        query: text.into(),
        ..Default::default()
    }
}

fn search_ids(s: &Store, sq: SearchQuery) -> Vec<i64> {
    ids(&s.search_messages(&sq).unwrap())
}

fn child_of(id: &str, parent: &str, source: &str) -> NewSession {
    NewSession {
        id: id.into(),
        source: source.into(),
        parent_session_id: Some(parent.into()),
        ..Default::default()
    }
}

fn set_times(s: &Store, id: &str, started: f64, ended: Option<(f64, &str)>) {
    let c = raw(s);
    c.execute(
        "UPDATE sessions SET started_at = ? WHERE id = ?",
        rusqlite::params![started, id],
    )
    .unwrap();
    if let Some((at, reason)) = ended {
        c.execute(
            "UPDATE sessions SET ended_at = ?, end_reason = ? WHERE id = ?",
            rusqlite::params![at, reason, id],
        )
        .unwrap();
    }
}

// ---- test_session_titles.py ---------------------------------------------------------------------------

#[test]
fn set_and_get_title() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    assert!(s.set_session_title("s1", Some("My Session")).unwrap());
    assert_eq!(col(&s, "s1", "title"), "My Session");
}

#[test]
fn title_empty_string_normalized_to_none() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    s.set_session_title("s1", Some("My Title")).unwrap();
    s.set_session_title("s1", Some("")).unwrap();
    assert_eq!(col(&s, "s1", "title"), Value::Null);
}

#[test]
fn title_conflict_yields_only_to_ended_empty_visible_holder() {
    for (has_message, hidden, ended, yields) in [
        (false, false, true, true),
        (false, false, false, false),
        (false, true, true, false),
        (true, false, true, false),
    ] {
        let (_d, s) = fresh();
        session(&s, "ghost", "desktop");
        s.set_session_title("ghost", Some("Canada")).unwrap();
        if has_message {
            append(&s, "ghost", json!({"role": "user", "content": "m0"}));
        }
        s.set_session_hidden("ghost", hidden).unwrap();
        if ended {
            s.end_session("ghost", "user_exit").unwrap();
        }
        session(&s, "real", "desktop");
        append(&s, "real", json!({"role": "user", "content": "Hello"}));
        if !yields {
            let err = s.set_session_title("real", Some("Canada")).unwrap_err();
            assert!(err.to_string().contains("already in use"), "{err}");
            assert_eq!(col(&s, "ghost", "title"), "Canada");
            continue;
        }
        assert!(s.set_session_title("real", Some("Canada")).unwrap());
        assert_eq!(col(&s, "ghost", "title"), Value::Null);
        assert_eq!(
            s.resolve_session_by_title("Canada").unwrap().as_deref(),
            Some("real")
        );
        append(
            &s,
            "ghost",
            json!({"role": "user", "content": "late first message"}),
        );
        assert_eq!(col(&s, "ghost", "message_count"), 1);
    }
}

fn compression_chain(s: &Store, t0: f64) {
    session(s, "root", "cli");
    set_times(s, "root", t0, Some((t0 + 100.0, "compression")));
    s.create_session(&child_of("tip", "root", "cli")).unwrap();
    set_times(s, "tip", t0 + 200.0, None);
}

#[test]
fn rename_continuation_back_to_base_transfers_title() {
    let (_d, s) = fresh();
    compression_chain(&s, hermes_state::now() - 3600.0);
    s.set_session_title("root", Some("fingerprint-scanner"))
        .unwrap();
    s.set_session_title("tip", Some("fingerprint-scanner #2"))
        .unwrap();
    assert!(
        s.set_session_title("tip", Some("fingerprint-scanner"))
            .unwrap()
    );
    assert_eq!(col(&s, "tip", "title"), "fingerprint-scanner");
    assert_eq!(col(&s, "root", "title"), Value::Null);
}

#[test]
fn unrelated_session_still_conflicts() {
    let (_d, s) = fresh();
    session(&s, "a", "cli");
    session(&s, "b", "cli");
    s.set_session_title("a", Some("shared")).unwrap();
    assert!(
        s.set_session_title("b", Some("shared"))
            .unwrap_err()
            .to_string()
            .contains("already in use")
    );
    assert_eq!(col(&s, "a", "title"), "shared");
}

#[test]
fn projected_tip_inherits_root_title_when_untitled() {
    let (_d, s) = fresh();
    compression_chain(&s, hermes_state::now() - 3600.0);
    s.set_session_title("root", Some("Bot Chat")).unwrap();
    let opts = ListOptions {
        limit: 50,
        order_by_last_active: true,
        ..Default::default()
    };
    let rows = s
        .list_sessions_rich(&ListOptions {
            search_query: Some("Bot Chat".into()),
            ..opts.clone()
        })
        .unwrap();
    let got: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r["id"].clone(),
                r["title"].clone(),
                r["_lineage_root_id"].clone(),
            )
        })
        .collect();
    assert_eq!(got, [(json!("tip"), json!("Bot Chat"), json!("root"))]);
    s.set_session_title("tip", Some("renamed tip")).unwrap();
    let rows = s.list_sessions_rich(&opts).unwrap();
    assert_eq!(
        (strs(&rows, "id"), strs(&rows, "title")),
        (vec!["tip".to_string()], vec!["renamed tip".to_string()])
    );
}

#[test]
fn sanitize_title_cases() {
    assert_eq!(
        sanitize_title(Some("My Project")).unwrap().as_deref(),
        Some("My Project")
    );
    assert_eq!(
        sanitize_title(Some("hello\u{0}world")).unwrap().as_deref(),
        Some("helloworld")
    );
    assert_eq!(
        sanitize_title(Some("\u{7}\u{8}test\u{1b}"))
            .unwrap()
            .as_deref(),
        Some("test")
    );
    assert!(
        sanitize_title(Some(&"A".repeat(101)))
            .unwrap_err()
            .to_string()
            .contains("too long")
    );
    assert_eq!(sanitize_title(Some(" \u{200b}\u{202e} ")).unwrap(), None);
}

#[test]
fn title_lineage_resolution() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    s.set_session_title("s1", Some("my project")).unwrap();
    assert_eq!(
        s.resolve_session_by_title("my project").unwrap().as_deref(),
        Some("s1")
    );
    assert_eq!(s.resolve_session_by_title("nonexistent").unwrap(), None);
    assert_eq!(
        s.get_next_title_in_lineage("other project").unwrap(),
        "other project"
    );
}

#[test]
fn resolve_title_with_underscore() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    s.set_session_title("s1", Some("test_project")).unwrap();
    session(&s, "s2", "cli");
    s.set_session_title("s2", Some("testXproject #2")).unwrap();
    assert_eq!(
        s.resolve_session_by_title("test_project")
            .unwrap()
            .as_deref(),
        Some("s1")
    );
}

#[test]
fn automatic_title_reports_invalid_source() {
    let (_d, s) = fresh();
    session(&s, "title", "cli");
    let err = s.set_auto_title("title", "automatic", "user").unwrap_err();
    assert_eq!(err.to_string(), "invalid automatic title source: 'user'");
    assert_eq!(s.get_session_title("title").unwrap(), None);
}

#[test]
fn automatic_titles_respect_provenance() {
    let (_d, s) = fresh();
    session(&s, "a", "cli");
    assert!(s.set_auto_title("a", "derived one", "derived").unwrap());
    assert!(s.set_auto_title("a", "llm one", "llm").unwrap());
    assert!(!s.set_auto_title("a", "derived again", "derived").unwrap());
    assert!(!s.set_auto_title("a", "llm again", "llm").unwrap());
    assert!(s.set_session_title("a", Some("mine")).unwrap());
    assert!(!s.set_auto_title("a", "llm late", "llm").unwrap());
    assert_eq!(
        s.get_session_title_source("a").unwrap().as_deref(),
        Some("user")
    );
}

// ---- test_message_uid.py ------------------------------------------------------------------------------

fn uid_ok(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        s.len() == 32
            && s.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    })
}

#[test]
fn insert_mints_a_uid_and_stamps_the_callers_dict() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    let mut msgs = vec![
        rec(json!({"role": "user", "content": "q"})),
        rec(json!({"role": "assistant", "content": "a"})),
    ];
    s.append_messages_batch("s", &mut msgs, None).unwrap();
    let stored = s.get_messages("s", &GetMessages::default()).unwrap();
    assert_eq!(strs(&stored, "message_uid"), strs(&msgs, "message_uid"));
    assert!(stored.iter().all(|r| uid_ok(&r["message_uid"])));
}

#[test]
fn uid_is_per_occurrence_not_derived_from_content_or_time() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    let twin = json!({"role": "user", "content": "ok", "timestamp": 1_700_000_000.5});
    let mut twins = vec![rec(twin.clone()), rec(twin)];
    s.append_messages_batch("s", &mut twins, None).unwrap();
    assert_ne!(twins[0]["message_uid"], twins[1]["message_uid"]);
}

#[test]
fn restore_carries_the_uid_without_include_row_ids() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    for i in 0..4 {
        append(
            &s,
            "s",
            json!({"role": if i % 2 == 0 { "user" } else { "assistant" }, "content": format!("msg {i}")}),
        );
    }
    let stored = s.get_messages("s", &GetMessages::default()).unwrap();
    let restored = s
        .get_messages_as_conversation("s", false, false, false)
        .unwrap();
    assert!(!restored[0].contains_key("_row_id"));
    assert_eq!(strs(&restored, "message_uid"), strs(&stored, "message_uid"));
    assert_eq!(restored[0]["_db_persisted"], true);
}

#[test]
fn a_row_inserted_without_a_uid_by_an_older_writer_gets_one() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    raw(&s)
        .execute("INSERT INTO messages (session_id, role, content, timestamp) VALUES ('s', 'user', 'old writer', 1.0)", [])
        .unwrap();
    let conv = s
        .get_messages_as_conversation("s", false, false, false)
        .unwrap();
    assert!(uid_ok(&conv[0]["message_uid"]));
}

#[test]
fn tool_call_uids_are_minted_on_the_assistant_and_paired_onto_the_results() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    let calls = json!([{"id": "call_1", "type": "function", "function": {"name": "t", "arguments": "{}"}},
                       {"id": "call_2", "type": "function", "function": {"name": "t", "arguments": "{}"}}]);
    let mut batch = vec![
        rec(json!({"role": "assistant", "content": "", "tool_calls": calls})),
        rec(json!({"role": "tool", "content": "r1", "tool_call_id": "call_1", "tool_name": "t"})),
    ];
    s.append_messages_batch("s", &mut batch, None).unwrap();
    let uids = batch[0]["_tool_call_uids"].as_object().unwrap().clone();
    assert_eq!(uids.len(), 2);
    assert_ne!(uids["call_1"], uids["call_2"]);
    assert!(uids.values().all(uid_ok));
    assert_eq!(batch[1]["_tool_call_uid"], uids["call_1"]);
    let stored_calls: String = raw(&s)
        .query_row(
            "SELECT tool_calls FROM messages WHERE role = 'assistant'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!stored_calls.contains("uid"));
    let mut second = vec![rec(
        json!({"role": "tool", "content": "r2", "tool_call_id": "call_2", "tool_name": "t"}),
    )];
    s.append_messages_batch("s", &mut second, None).unwrap();
    assert!(!second[0].contains_key("_tool_call_uid"));
    let restored = s
        .get_messages_as_conversation("s", false, false, false)
        .unwrap();
    assert_eq!(restored[0]["_tool_call_uids"], Value::Object(uids.clone()));
    assert_eq!(restored[1]["_tool_call_uid"], uids["call_1"]);
    assert_eq!(restored[2]["_tool_call_uid"], uids["call_2"]);
}

#[test]
fn a_reused_provider_id_pairs_with_the_nearest_call_only() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    let call =
        json!([{"id": "call_x", "type": "function", "function": {"name": "t", "arguments": "{}"}}]);
    let tool =
        |c: &str| json!({"role": "tool", "content": c, "tool_call_id": "call_x", "tool_name": "t"});
    append(&s, "s", json!({"role": "user", "content": "q1"}));
    append(
        &s,
        "s",
        json!({"role": "assistant", "content": "", "tool_calls": call}),
    );
    append(&s, "s", tool("r1"));
    append(&s, "s", json!({"role": "user", "content": "q2"}));
    let c = raw(&s);
    c.execute(
        "INSERT INTO messages (session_id, role, content, tool_calls, timestamp) VALUES ('s', 'assistant', '', ?, 5.0)",
        [call.to_string()],
    )
    .unwrap();
    c.execute(
        "INSERT INTO messages (session_id, role, content, tool_call_id, tool_name, timestamp) VALUES ('s', 'tool', 'r2', 'call_x', 't', 6.0)",
        [],
    )
    .unwrap();
    append(&s, "s", json!({"role": "user", "content": "q3"}));
    append(
        &s,
        "s",
        json!({"role": "assistant", "content": "", "tool_calls": call}),
    );
    append(&s, "s", tool("r3"));
    append(&s, "s", json!({"role": "user", "content": "q4"}));
    append(&s, "s", tool("stray"));
    let restored = s
        .get_messages_as_conversation("s", false, false, false)
        .unwrap();
    let by = |c: &str| restored.iter().find(|m| m["content"] == c).unwrap().clone();
    let (u1, u3) = (
        by("r1")["_tool_call_uid"].clone(),
        by("r3")["_tool_call_uid"].clone(),
    );
    assert!(uid_ok(&u1) && uid_ok(&u3) && u1 != u3);
    assert!(!by("r2").contains_key("_tool_call_uid"));
    assert!(!by("stray").contains_key("_tool_call_uid"));
}

#[test]
fn a_result_pairs_with_the_assistant_that_named_it_not_the_nearest_one() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    let call = |id: &str| json!([{"id": id, "type": "function", "function": {"name": "t", "arguments": "{}"}}]);
    let mut msgs: Vec<Record> = [
        json!({"role": "user", "content": "q"}),
        json!({"role": "assistant", "content": "", "tool_calls": call("call_1")}),
        json!({"role": "assistant", "content": "", "tool_calls": call("call_2")}),
        json!({"role": "tool", "content": "r2", "tool_call_id": "call_2"}),
        json!({"role": "tool", "content": "r1", "tool_call_id": "call_1"}),
    ]
    .into_iter()
    .map(rec)
    .collect();
    s.append_messages_batch("s", &mut msgs, None).unwrap();
    let (first, second) = (
        msgs[1]["_tool_call_uids"]["call_1"].clone(),
        msgs[2]["_tool_call_uids"]["call_2"].clone(),
    );
    raw(&s)
        .execute("UPDATE messages SET tool_call_uid = NULL", [])
        .unwrap();
    let restored: Vec<Value> = s
        .get_messages_as_conversation("s", false, false, false)
        .unwrap()
        .into_iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["_tool_call_uid"].clone())
        .collect();
    assert_eq!(restored, [second, first]);
}

#[test]
fn one_response_repeating_a_provider_id_shares_one_uid_its_results_all_carry() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    let c =
        json!({"id": "call_x", "type": "function", "function": {"name": "t", "arguments": "{}"}});
    let mut msgs: Vec<Record> = [
        json!({"role": "user", "content": "q"}),
        json!({"role": "assistant", "content": "", "tool_calls": [c.clone(), c]}),
        json!({"role": "tool", "content": "a", "tool_call_id": "call_x", "tool_name": "t"}),
        json!({"role": "tool", "content": "b", "tool_call_id": "call_x", "tool_name": "t"}),
    ]
    .into_iter()
    .map(rec)
    .collect();
    s.append_messages_batch("s", &mut msgs, None).unwrap();
    let shared = msgs[1]["_tool_call_uids"]["call_x"].clone();
    assert!(shared.is_string());
    assert_eq!(
        (
            msgs[2]["_tool_call_uid"].clone(),
            msgs[3]["_tool_call_uid"].clone()
        ),
        (shared.clone(), shared)
    );
}

// ---- test_get_messages_around.py ----------------------------------------------------------------------

fn seed_alternating(s: &Store, sid: &str, n: usize, prefix: &str) -> Vec<i64> {
    session(s, sid, "cli");
    (0..n)
        .map(|i| append(s, sid, json!({"role": if i % 2 == 0 { "user" } else { "assistant" }, "content": format!("{prefix}{i}")})))
        .collect()
}

#[test]
fn returns_window_around_anchor() {
    let (_d, s) = fresh();
    let ids_ = seed_alternating(&s, "s1", 10, "msg ");
    let v = s.get_messages_around("s1", ids_[5], 2).unwrap();
    assert_eq!(ids(&v.window), ids_[3..8]);
    assert_eq!((v.messages_before, v.messages_after), (2, 2));
}

#[test]
fn window_zero_returns_only_anchor() {
    let (_d, s) = fresh();
    let ids_ = seed_alternating(&s, "s1", 5, "msg ");
    let v = s.get_messages_around("s1", ids_[2], 0).unwrap();
    assert_eq!(
        (ids(&v.window), v.messages_before, v.messages_after),
        (vec![ids_[2]], 0, 0)
    );
}

#[test]
fn at_session_start_messages_before_is_short() {
    let (_d, s) = fresh();
    let ids_ = seed_alternating(&s, "s1", 10, "msg ");
    let v = s.get_messages_around("s1", ids_[0], 5).unwrap();
    assert_eq!(
        (v.messages_before, v.messages_after, v.window.len()),
        (0, 5, 6)
    );
}

#[test]
fn scroll_forward_re_anchored_on_last_id() {
    let (_d, s) = fresh();
    let ids_ = seed_alternating(&s, "s1", 20, "msg ");
    let v1 = s.get_messages_around("s1", ids_[5], 3).unwrap();
    let last = *ids(&v1.window).last().unwrap();
    let v2 = s.get_messages_around("s1", last, 3).unwrap();
    assert!(ids(&v2.window).contains(&last));
    assert!(ids(&v2.window).iter().max() > ids(&v1.window).iter().max());
}

#[test]
fn around_content_is_decoded_and_tool_calls_deserialized() {
    let (_d, s) = fresh();
    let ids_ = seed_alternating(&s, "s1", 3, "msg ");
    let v = s.get_messages_around("s1", ids_[1], 1).unwrap();
    assert!(
        v.window
            .iter()
            .all(|m| m["content"].as_str().is_some_and(|c| c.starts_with("msg ")))
    );
    session(&s, "s2", "cli");
    append(
        &s,
        "s2",
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "t1", "function": {"name": "x", "arguments": "{}"}}]}),
    );
    let mid = append(
        &s,
        "s2",
        json!({"role": "tool", "content": "result", "tool_name": "x"}),
    );
    let v = s.get_messages_around("s2", mid, 2).unwrap();
    assert!(v.window.iter().find(|m| m["role"] == "assistant").unwrap()["tool_calls"].is_array());
}

// ---- test_get_anchored_view.py ------------------------------------------------------------------------

const KEEP: Option<&[&str]> = Some(&["user", "assistant"]);

#[test]
fn returns_window_with_bookend_start_and_end() {
    let (_d, s) = fresh();
    let ids_ = seed_alternating(&s, "s1", 30, "prose msg ");
    let v = s.get_anchored_view("s1", ids_[15], 3, 3, KEEP).unwrap();
    assert_eq!(v.window.len(), 7);
    assert_eq!(ids(&v.bookend_start), ids_[..3]);
    assert_eq!(ids(&v.bookend_end), ids_[27..]);
    assert_eq!(ids(&v.window).iter().filter(|i| **i == ids_[15]).count(), 1);
}

#[test]
fn tool_role_filtered_from_window_but_anchor_kept() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    let mut users = Vec::new();
    for i in 0..5 {
        users.push(append(
            &s,
            "s1",
            json!({"role": "user", "content": format!("u{i}")}),
        ));
        append(
            &s,
            "s1",
            json!({"role": "tool", "content": format!("tool output {i}"), "tool_name": "x"}),
        );
    }
    let v = s.get_anchored_view("s1", users[2], 5, 0, KEEP).unwrap();
    assert!(!strs(&v.window, "role").contains(&"tool".to_string()));
    let tool_id = users[2] + 1;
    let v = s.get_anchored_view("s1", tool_id, 5, 0, KEEP).unwrap();
    assert!(ids(&v.window).contains(&tool_id));
}

#[test]
fn bookends_only_from_anchor_session() {
    let (_d, s) = fresh();
    let ids1 = seed_alternating(&s, "s1", 20, "prose msg ");
    seed_alternating(&s, "s2", 20, "prose msg ");
    let v = s.get_anchored_view("s1", ids1[10], 2, 3, KEEP).unwrap();
    assert!(
        v.bookend_start
            .iter()
            .chain(&v.bookend_end)
            .all(|m| m["session_id"] == "s1")
    );
    assert!(
        s.get_anchored_view("s2", ids1[10], 2, 3, KEEP)
            .unwrap()
            .window
            .is_empty()
    );
}

// ---- test_reasoning_roundtrip.py ----------------------------------------------------------------------

fn reasoning() -> (Value, Value, Value) {
    (
        json!([{"type": "reasoning.text", "text": "compare both branches first", "format": "unknown"}]),
        json!([{"id": "rs_1", "type": "reasoning", "encrypted_content": "opaque-blob"}]),
        json!([{"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}]),
    )
}

fn assistant_of(s: &Store, sid: &str) -> Record {
    s.get_messages_as_conversation(sid, false, false, false)
        .unwrap()
        .into_iter()
        .find(|m| m["role"] == "assistant")
        .unwrap()
}

#[test]
fn reasoning_fields_round_trip_and_survive_fork() {
    let (_d, s) = fresh();
    let (details, items, msg_items) = reasoning();
    session(&s, "src", "cli");
    append(&s, "src", json!({"role": "user", "content": "hi"}));
    append(
        &s,
        "src",
        json!({"role": "assistant", "content": "done", "reasoning_details": details,
        "codex_reasoning_items": items, "codex_message_items": msg_items}),
    );
    let check = |sid: &str| {
        let m = assistant_of(&s, sid);
        assert_eq!(
            (
                &m["reasoning_details"],
                &m["codex_reasoning_items"],
                &m["codex_message_items"]
            ),
            (&details, &items, &msg_items),
            "{sid}"
        );
    };
    check("src");
    // The fork handler's copy step: raw get_messages rows into a fresh transcript, twice.
    for (from, to) in [("src", "fork1"), ("fork1", "fork2")] {
        session(&s, to, "cli");
        let mut rows = s.get_messages(from, &GetMessages::default()).unwrap();
        s.replace_messages(to, &mut rows, false, false).unwrap();
        check(to);
    }
    // A stored row's serialized TEXT is not double-encoded on append.
    let row = s
        .get_messages("src", &GetMessages::default())
        .unwrap()
        .into_iter()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert!(row["reasoning_details"].is_string());
    session(&s, "copy", "cli");
    append(
        &s,
        "copy",
        json!({"role": "assistant", "content": "done", "reasoning_details": row["reasoning_details"]}),
    );
    assert_eq!(assistant_of(&s, "copy")["reasoning_details"], details);
}

// ---- test_message_search.py / test_search_or_relaxed_fallback.py --------------------------------------

#[test]
fn search_finds_content_with_context_and_no_full_body() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    append(
        &s,
        "s1",
        json!({"role": "user", "content": "How do I deploy with Docker?"}),
    );
    append(
        &s,
        "s1",
        json!({"role": "assistant", "content": "Use docker compose up."}),
    );
    let rows = s.search_messages(&q("docker")).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| {
        r["snippet"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("docker")
    }));
    assert!(rows.iter().all(|r| !r.contains_key("content")));
    assert!(
        rows.iter()
            .all(|r| r["context"].as_array().is_some_and(|c| !c.is_empty()))
    );
    let bare = s
        .search_messages(&SearchQuery {
            with_context: false,
            ..q("docker")
        })
        .unwrap();
    assert!(bare.iter().all(|r| !r.contains_key("context")));
}

#[test]
fn sanitize_fts5_query_strips_dangerous_chars() {
    let s = sanitize_fts5_query;
    assert_eq!(s("hello world"), "hello world");
    assert!(!s("C++").contains('+'));
    assert!(!s("\"unterminated").contains('"'));
    assert!(!s("(problem").contains('('));
    assert!(!s("{test}").contains('{'));
    assert_eq!(s("hello AND"), "hello");
    assert_eq!(s("OR world"), "world");
    assert_eq!(s("***"), "");
    assert_eq!(s("deploy*"), "deploy*");
    assert_eq!(
        s("TODO: fix").split_whitespace().collect::<Vec<_>>(),
        ["TODO", "fix"]
    );
    assert!(!s("error:timeout").contains(':'));
    assert!(!s("50%").contains('%'));
    assert!(s("完成50%").contains('%'));
}

#[test]
fn sanitized_queries_stay_parsable() {
    let c = rusqlite::Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE VIRTUAL TABLE t USING fts5(content); INSERT INTO t (content) VALUES ('meet me at user host about gateway run py it s 50 a b');")
        .unwrap();
    for query in [
        "it's",
        "gateway/run.py",
        "user@host",
        "a,b",
        "why?",
        "e=mc2",
        "a;b",
        "a!b",
        "a&b",
        "a|b",
        "x~y",
        "#tag",
        "$dollar",
        "[bracket]",
        "<tag>",
        r"C:\path\file",
        "50%",
    ] {
        let sanitized = sanitize_fts5_query(query);
        if !sanitized.trim().is_empty() {
            c.query_row(
                "SELECT count(*) FROM t WHERE t MATCH ?",
                [&sanitized],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        }
    }
    let n: i64 = c
        .query_row(
            "SELECT count(*) FROM t WHERE t MATCH ?",
            [sanitize_fts5_query("gate*")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn long_search_query_is_capped_and_does_not_crash() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    append(
        &s,
        "s1",
        json!({"role": "user", "content": "bounded sanitizer target"}),
    );
    let query = format!("{}{}", "\"".repeat(50_000), " bounded".repeat(10_000));
    let started = std::time::Instant::now();
    s.search_messages(&q(&query)).unwrap();
    assert!(started.elapsed().as_secs_f64() < 2.0);
}

#[test]
fn cjk_search_routes() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    append(
        &s,
        "s1",
        json!({"role": "user", "content": "讨论Agent通信协议"}),
    );
    assert_eq!(
        s.search_messages(&q("Agent通信")).unwrap().len(),
        1,
        "mixed CJK/English falls back to LIKE"
    );
    session(&s, "p1", "cli");
    session(&s, "p2", "cli");
    append(
        &s,
        "p1",
        json!({"role": "user", "content": "达成100%完成率"}),
    );
    append(
        &s,
        "p2",
        json!({"role": "user", "content": "达成100完成率是目标"}),
    );
    let rows = s.search_messages(&q("100%完成")).unwrap();
    assert_eq!(
        strs(&rows, "session_id"),
        ["p1"],
        "LIKE wildcards in CJK queries are literal"
    );
    // >= 3 CJK chars per token goes through the trigram index.
    session(&s, "t1", "cli");
    append(
        &s,
        "t1",
        json!({"role": "user", "content": "我们讨论记忆断裂的问题"}),
    );
    assert_eq!(
        strs(&s.search_messages(&q("记忆断裂")).unwrap(), "session_id"),
        ["t1"]
    );
}

#[test]
fn exclude_sources_on_list_and_search() {
    let (_d, s) = fresh();
    for (id, src) in [("s1", "cli"), ("s2", "tool"), ("s3", "telegram")] {
        session(&s, id, src);
    }
    let listed = strs(
        &s.list_sessions_rich(&ListOptions {
            exclude_sources: vec!["tool".into()],
            ..Default::default()
        })
        .unwrap(),
        "id",
    );
    assert!(
        listed.contains(&"s1".into())
            && listed.contains(&"s3".into())
            && !listed.contains(&"s2".into())
    );
    append(
        &s,
        "s1",
        json!({"role": "user", "content": "Python deployment question"}),
    );
    append(
        &s,
        "s2",
        json!({"role": "user", "content": "Python automated question"}),
    );
    let rows = s
        .search_messages(&SearchQuery {
            exclude_sources: Some(vec!["tool".into()]),
            ..q("Python")
        })
        .unwrap();
    assert_eq!(strs(&rows, "source"), ["cli"]);
}

#[test]
fn tool_name_and_tool_call_args_are_searchable() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    append(
        &s,
        "s1",
        json!({"role": "assistant", "content": "", "tool_name": "UNIQUETOOLNAME"}),
    );
    append(
        &s,
        "s1",
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function",
        "function": {"name": "web_search", "arguments": "{\"query\": \"UNIQUESEARCHTOKEN\"}"}}]}),
    );
    assert_eq!(s.search_messages(&q("UNIQUETOOLNAME")).unwrap().len(), 1);
    assert_eq!(s.search_messages(&q("UNIQUESEARCHTOKEN")).unwrap().len(), 1);
}

#[test]
fn search_sessions_by_id_matches_exact_prefix_and_substring() {
    let (_d, s) = fresh();
    for (sid, content) in [
        ("20260603_090200_abcd12", "content without id"),
        ("20260602_111111_other99", "other content"),
    ] {
        session(&s, sid, "cli");
        append(&s, sid, json!({"role": "user", "content": content}));
    }
    for needle in ["20260603_090200_abcd12", "20260603", "ABCD12"] {
        assert_eq!(
            strs(&s.search_sessions_by_id(needle, 20, true).unwrap(), "id"),
            ["20260603_090200_abcd12"],
            "{needle}"
        );
    }
}

#[test]
fn paraphrased_query_recovers_via_or_retry() {
    let (_d, s) = fresh();
    session(&s, "s1", "cli");
    let id = append(
        &s,
        "s1",
        json!({"role": "user", "content": "Sarah prefers the standup meeting scheduled for Thursday mornings"}),
    );
    assert_eq!(
        search_ids(&s, q("when does Sarah like her standup scheduled")),
        [id]
    );
    // Exact semantics are left alone: explicit OR/NOT and absent terms do not relax.
    assert!(search_ids(&s, q("Sarah NOT standup")).is_empty());
    assert!(search_ids(&s, q("zebra quokka")).is_empty());
}

// ---- test_compression_chain_projection.py / test_compression_lineage_guard.py --------------------------

fn build_chain(s: &Store, t0: f64) {
    session(s, "root1", "cli");
    set_times(s, "root1", t0, None);
    append(
        s,
        "root1",
        json!({"role": "user", "content": "help me refactor auth"}),
    );
    s.create_session(&child_of("delegate1", "root1", "cli"))
        .unwrap();
    set_times(s, "delegate1", t0 + 600.0, Some((t0 + 650.0, "completed")));
    append(
        s,
        "delegate1",
        json!({"role": "user", "content": "delegate task"}),
    );
    set_times(s, "root1", t0, Some((t0 + 1800.0, "compression")));
    s.create_session(&child_of("mid1", "root1", "cli")).unwrap();
    set_times(s, "mid1", t0 + 1801.0, None);
    append(s, "mid1", json!({"role": "user", "content": "continuing"}));
    set_times(s, "mid1", t0 + 1801.0, Some((t0 + 3600.0, "compression")));
    s.create_session(&child_of("tip1", "mid1", "cli")).unwrap();
    set_times(s, "tip1", t0 + 3601.0, None);
    append(
        s,
        "tip1",
        json!({"role": "user", "content": "latest message"}),
    );
}

#[test]
fn get_compression_tip_walks_full_chain() {
    let (_d, s) = fresh();
    build_chain(&s, hermes_state::now() - 7200.0);
    for id in ["root1", "mid1", "tip1"] {
        assert_eq!(s.get_compression_tip(id).unwrap(), "tip1", "{id}");
    }
    assert_eq!(
        s.resume_lineage_ids("tip1").unwrap(),
        ["root1", "mid1", "tip1"]
    );
    assert_eq!(s.resolve_resume_session_id("root1").unwrap(), "tip1");
    assert_eq!(s.get_conversation_root("tip1").unwrap(), "root1");
}

#[test]
fn list_surfaces_tip_for_compressed_root_with_lineage_ids() {
    let (_d, s) = fresh();
    build_chain(&s, hermes_state::now() - 7200.0);
    let rows = s
        .list_sessions_rich(&ListOptions {
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    let projected = rows
        .iter()
        .find(|r| r["_lineage_root_id"] == "root1")
        .unwrap();
    assert_eq!(projected["id"], "tip1");
    assert_eq!(projected["_lineage_ids"], json!(["root1", "mid1", "tip1"]));
    assert_eq!(projected["continuation_kind"], "compression");
    assert_eq!(projected["preview"], "latest message");
    assert_eq!(
        strs(&rows, "id")
            .iter()
            .filter(|i| ["mid1", "tip1", "root1"].contains(&i.as_str()))
            .count(),
        1
    );
}

#[test]
fn list_handles_broken_chain_gracefully() {
    let (_d, s) = fresh();
    session(&s, "lonely", "cli");
    s.end_session("lonely", "compression").unwrap();
    let rows = s
        .list_sessions_rich(&ListOptions {
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(strs(&rows, "id"), ["lonely"]);
    assert!(!rows[0].contains_key("_lineage_root_id"));
}

#[test]
fn a_chat_never_continues_into_its_markerless_worker_row() {
    let (_d, s) = fresh();
    session(&s, "chat", "telegram");
    s.create_session(&child_of("worker", "chat", "subagent"))
        .unwrap();
    s.end_session("chat", "compression").unwrap();
    assert_eq!(s.get_compression_tip("chat").unwrap(), "chat");
    // A chat the user adopted a worker row onto still continues.
    session(&s, "chat2", "telegram");
    s.create_session(&NewSession {
        model_config: Some(rec(json!({"_chat_adopted": true}))),
        ..child_of("adopted", "chat2", "subagent")
    })
    .unwrap();
    s.end_session("chat2", "compression").unwrap();
    assert_eq!(s.get_compression_tip("chat2").unwrap(), "adopted");
}

#[test]
fn reset_fork_of_compressed_parent_is_not_a_lineage_member() {
    let (_d, s) = fresh();
    session(&s, "p", "cli");
    s.end_session("p", "compression").unwrap();
    s.create_session(&NewSession {
        model_config: Some(rec(json!({"_reset_from": "p"}))),
        ..child_of("reset", "p", "cli")
    })
    .unwrap();
    assert_eq!(s.get_compression_tip("p").unwrap(), "p");
    assert_eq!(s.get_compression_lineage("reset").unwrap(), ["reset"]);
}

#[test]
fn compression_lineage_includes_continuation_with_foreign_markers() {
    let (_d, s) = fresh();
    session(&s, "p", "cli");
    s.end_session("p", "compression").unwrap();
    // The continuation inherited a marker naming another row: still a continuation of `p`.
    s.create_session(&NewSession {
        model_config: Some(rec(json!({"_delegate_from": "some-original-parent"}))),
        ..child_of("c", "p", "subagent")
    })
    .unwrap();
    assert_eq!(s.get_compression_lineage("c").unwrap(), ["p", "c"]);
    assert_eq!(s.get_compression_lineage("p").unwrap(), ["p", "c"]);
}

#[test]
fn compression_lease_blocks_non_owner_but_allows_owner_flush() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    assert!(s.try_acquire_turn_lease("s", "owner", 300.0).unwrap());
    assert!(!s.try_acquire_turn_lease("s", "intruder", 300.0).unwrap());
    let mut m = rec(json!({"role": "user", "content": "x"}));
    let err = s
        .append_message_leased("s", &mut m, Some("intruder"), 300.0)
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Session turn lease lost; refusing transcript write for 's'"
    );
    s.append_message_leased("s", &mut m, Some("owner"), 300.0)
        .unwrap();
    assert!(
        s.try_acquire_compression_lock("s", "compressor", 300.0)
            .unwrap()
    );
    assert!(!s.try_acquire_compression_lock("s", "other", 300.0).unwrap());
    // Ordinary appends never check the compression lock.
    append(&s, "s", json!({"role": "assistant", "content": "y"}));
    assert_eq!(
        s.get_compression_lock_holder("s").unwrap().as_deref(),
        Some("compressor")
    );
    s.release_compression_lock("s", "compressor").unwrap();
    assert_eq!(s.get_compression_lock_holder("s").unwrap(), None);
}

// ---- compression writes (rotation and in-place) -------------------------------------------------------

#[test]
fn publish_compression_child_rotates_with_the_concurrent_tail_and_keeps_uids() {
    let (_d, s) = fresh();
    s.create_session(&NewSession {
        id: "s".into(),
        source: "telegram".into(),
        session_key: Some("k".into()),
        user_id: Some("u".into()),
        ..Default::default()
    })
    .unwrap();
    let mut msgs: Vec<Record> = [
        json!({"role": "user", "content": "q"}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "t", "arguments": "{}"}}]}),
        json!({"role": "tool", "content": "r", "tool_call_id": "call_1", "tool_name": "t"}),
    ]
    .into_iter()
    .map(rec)
    .collect();
    s.append_messages_batch("s", &mut msgs, None).unwrap();
    let watermark = s.get_active_message_watermark("s").unwrap();
    append(
        &s,
        "s",
        json!({"role": "user", "content": "arrived during the summary"}),
    );
    assert!(s.try_acquire_compression_lock("s", "c1", 300.0).unwrap());
    let restored = s
        .get_messages_as_conversation("s", false, false, false)
        .unwrap();
    let mut handoff: Vec<Record> = std::iter::once(rec(json!({"role": "user", "content": "[CONTEXT COMPACTION — REFERENCE ONLY] summary", "_compressed_summary": true})))
        .chain(restored[1..3].iter().cloned().map(|mut m| {
            m.shift_remove("timestamp");
            m
        }))
        .collect();
    let child = CompressionChild {
        parent_session_id: "s",
        child_session_id: "s2",
        source: "telegram",
        compression_lock_holder: Some("c1"),
        watermark: Some(watermark),
        ..Default::default()
    };
    s.publish_compression_child(&child, &mut handoff).unwrap();
    assert_eq!(col(&s, "s", "end_reason"), "compression");
    let c = s.get_session("s2").unwrap().unwrap();
    assert_eq!(
        (
            c["parent_session_id"].as_str(),
            c["session_key"].as_str(),
            c["user_id"].as_str()
        ),
        (Some("s"), Some("k"), Some("u"))
    );
    assert_eq!(
        (c["message_count"].clone(), c["tool_call_count"].clone()),
        (json!(4), json!(1))
    );
    let conv = s
        .get_messages_as_conversation("s2", false, false, false)
        .unwrap();
    assert_eq!(conv[3]["content"], "arrived during the summary");
    let uid = msgs[1]["_tool_call_uids"]["call_1"].clone();
    assert_eq!(
        (
            conv[1]["_tool_call_uids"]["call_1"].clone(),
            conv[2]["_tool_call_uid"].clone()
        ),
        (uid.clone(), uid)
    );
    // Carried rows keep the parent original's timestamp.
    assert_eq!(handoff[1]["timestamp"], msgs[1]["timestamp"]);
    assert_eq!(s.get_compression_tip("s").unwrap(), "s2");
    // A lost lease refuses publication.
    let err = s
        .publish_compression_child(
            &CompressionChild {
                parent_session_id: "s2",
                child_session_id: "s3",
                source: "telegram",
                compression_lock_holder: Some("gone"),
                ..Default::default()
            },
            &mut [rec(json!({"role": "user", "content": "x"}))],
        )
        .unwrap_err();
    assert!(matches!(err, Error::CompressionInProgress(_)));
}

#[test]
fn archive_and_compact_keeps_history_searchable_and_clones_the_tail() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    for c in ["alpha question", "alpha answer"] {
        append(
            &s,
            "s",
            json!({"role": if c.ends_with("question") { "user" } else { "assistant" }, "content": c}),
        );
    }
    let watermark = s.get_active_message_watermark("s").unwrap();
    append(&s, "s", json!({"role": "user", "content": "late tail"}));
    let mut compacted = vec![rec(
        json!({"role": "user", "content": "[CONTEXT COMPACTION — REFERENCE ONLY] summary of alpha", "_compressed_summary": true}),
    )];
    let active = s
        .archive_and_compact(
            "s",
            &mut compacted,
            Some(watermark),
            None,
            Some(&rec(json!({"compression_count": 1}))),
        )
        .unwrap();
    assert_eq!(active, 2);
    let live = s.get_messages("s", &GetMessages::default()).unwrap();
    assert_eq!(
        strs(&live, "content"),
        [
            "[CONTEXT COMPACTION — REFERENCE ONLY] summary of alpha",
            "late tail"
        ]
    );
    assert_eq!(col(&s, "s", "message_count"), 2);
    assert_eq!(
        s.get_session_model_config_value("s", "compression_count")
            .unwrap(),
        Some(json!(1))
    );
    // Archived rows stay searchable (compacted = 1); the cloned tail's original is a rewind-only copy.
    assert_eq!(s.search_messages(&q("alpha answer")).unwrap().len(), 1);
    assert_eq!(s.search_messages(&q("tail")).unwrap().len(), 1);
    let display = s
        .get_messages(
            "s",
            &GetMessages {
                include_compacted: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        strs(&display, "content")[..2],
        ["alpha question", "alpha answer"]
    );
}
