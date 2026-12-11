//! `/branch` persistence (upstream `tui_gateway/methods_session_seed.py::_persist_branch`) and the
//! `state_meta` compare-and-set / prefix reads `/goal` and `/loop` state rides on.

mod common;

use common::*;
use hermes_state::{BranchSpec, Error, GetMessages, NewSession};
use serde_json::json;

fn spec(child: &str, count: Option<usize>) -> BranchSpec {
    BranchSpec {
        parent: "p".into(),
        child: child.into(),
        title: "Plan #2".into(),
        title_source: "derived".into(),
        source: "tui".into(),
        cwd: Some("/w".into()),
        model: Some("m".into()),
        count,
    }
}

#[test]
fn branch_copies_visible_rows_and_links_the_parent() {
    let (_d, s) = fresh();
    s.create_session(&NewSession {
        id: "p".into(),
        source: "tui".into(),
        system_prompt: Some("sp".into()),
        ..Default::default()
    })
    .unwrap();
    append(
        &s,
        "p",
        json!({"role": "user", "content": "q1", "timestamp": 100.0}),
    );
    append(
        &s,
        "p",
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c"}]}),
    );
    append(
        &s,
        "p",
        json!({"role": "tool", "content": "out", "tool_call_id": "c"}),
    );
    append(
        &s,
        "p",
        json!({"role": "assistant", "content": "a1", "reasoning": "why"}),
    );
    append(&s, "p", json!({"role": "user", "content": "q2"}));

    assert_eq!(s.branch_session(&spec("c", None)).unwrap(), 3);
    let c = s.get_session("c").unwrap().unwrap();
    assert_eq!(c["parent_session_id"], "p");
    assert_eq!(c["_branched_from"], "p");
    assert_eq!(c["system_prompt"], "sp");
    assert_eq!(c["title"], "Plan #2");
    assert_eq!(c["title_source"], "derived");
    let rows = s.get_messages("c", &GetMessages::default()).unwrap();
    let texts: Vec<_> = rows.iter().map(|r| r["content"].clone()).collect();
    assert_eq!(texts, [json!("q1"), json!("a1"), json!("q2")]);
    // The parent's timestamps and reasoning survive the copy.
    assert_eq!(rows[0]["timestamp"], 100.0);
    assert_eq!(rows[1]["reasoning"], "why");
    // A title conflict rolls the child back; `count` keeps only the first N visible rows.
    assert!(matches!(
        s.branch_session(&spec("c2", Some(1))),
        Err(Error::Invalid(_))
    ));
    assert!(s.get_session("c2").unwrap().is_none());
    let mut short = spec("c3", Some(1));
    short.title = "Plan #3".into();
    assert_eq!(s.branch_session(&short).unwrap(), 1);
}

#[test]
fn branch_of_an_empty_parent_creates_nothing() {
    let (_d, s) = fresh();
    s.create_session(&NewSession {
        id: "p".into(),
        source: "tui".into(),
        ..Default::default()
    })
    .unwrap();
    assert!(matches!(
        s.branch_session(&spec("c", None)),
        Err(Error::NotFound)
    ));
    assert!(s.get_session("c").unwrap().is_none());
}

#[test]
fn meta_compare_and_set() {
    let (_d, s) = fresh();
    s.set_meta("loop:a", "1").unwrap();
    assert!(!s.replace_meta("loop:a", "stale", "x").unwrap());
    assert!(s.replace_meta("loop:a", "1", "x").unwrap());
    assert_eq!(s.get_meta("loop:a").unwrap().as_deref(), Some("x"));
}
