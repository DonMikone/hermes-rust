//! Translation of Go `internal/state/catalog_test.go` (expectations follow upstream @ pin).

mod common;

use common::*;
use hermes_state::{Error, GetMessages, ListOptions, NewSession};
use serde_json::{Value, json};

fn api(id: &str) -> NewSession {
    NewSession {
        id: id.into(),
        source: "api_server".into(),
        ..Default::default()
    }
}

fn list_ids(s: &hermes_state::Store, o: ListOptions) -> Vec<String> {
    strs(&s.list_sessions_rich(&o).unwrap(), "id")
}

#[test]
fn create_api_session_conflicts_and_titles() {
    let (_d, s) = fresh();
    s.create_session_with_title(
        &NewSession {
            system_prompt: Some("sp".into()),
            ..api("a")
        },
        Some(" My\u{200b}  title\n"),
    )
    .unwrap();
    let r = s.get_session("a").unwrap().unwrap();
    assert_eq!(
        (
            r["title"].as_str(),
            r["system_prompt"].as_str(),
            r["source"].as_str()
        ),
        (Some("My title"), Some("sp"), Some("api_server"))
    );
    assert!(matches!(
        s.create_session_with_title(&api("a"), None),
        Err(Error::Refused("session_exists"))
    ));
    let err = s
        .create_session_with_title(&api("b"), Some("My title"))
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Title 'My title' is already in use by session a"
    );
    assert!(
        s.get_session("b").unwrap().is_none(),
        "a refused create wrote a row"
    );
    let err = s
        .create_session_with_title(&api("c"), Some(&"x".repeat(101)))
        .unwrap_err();
    assert_eq!(err.to_string(), "Title too long (101 chars, max 100)");
    // An empty ended ghost gives its title up.
    s.end_session("a", "api_close").unwrap();
    s.create_session_with_title(&api("d"), Some("My title"))
        .unwrap();
    assert_eq!(col(&s, "a", "title"), Value::Null);
    assert_eq!(col(&s, "d", "title"), "My title");
}

#[test]
fn rename_session() {
    let (_d, s) = fresh();
    session(&s, "a", "api_server");
    session(&s, "b", "api_server");
    append(&s, "a", json!({"role": "user", "content": "hi"}));
    assert!(s.set_session_title("a", Some("Plan")).unwrap());
    let err = s.set_session_title("b", Some("Plan")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Title 'Plan' is already in use by session a"
    );
    s.set_session_title("a", Some("")).unwrap();
    assert_eq!(col(&s, "a", "title"), Value::Null);
    // upstream drift: titles.py:_set_session_title_in_transaction — a missing row is "nothing changed", not an error.
    assert!(!s.set_session_title("zz", Some("x")).unwrap());
}

#[test]
fn set_flag() {
    let (_d, s) = fresh();
    session(&s, "a", "api_server");
    s.set_session_hidden("a", true).unwrap();
    s.set_session_archived("a", true).unwrap();
    let r = s.get_session("a").unwrap().unwrap();
    assert_eq!(
        (
            r["hidden"].clone(),
            r["archived"].clone(),
            r["pinned"].clone()
        ),
        (json!(1), json!(1), json!(0))
    );
    s.set_session_pinned("a", true).unwrap();
    let r = s.get_session("a").unwrap().unwrap();
    assert_eq!(
        (r["hidden"].clone(), r["pinned"].clone()),
        (json!(0), json!(1)),
        "a pin must unhide"
    );
    s.set_session_read("a", false).unwrap();
    assert_eq!(col(&s, "a", "last_read_at"), json!(0.0));
}

#[test]
fn list_sessions_filters() {
    let (_d, s) = fresh();
    let mk = |id: &str, source: &str, parent: Option<&str>, cfg: Option<Value>| {
        s.create_session(&NewSession {
            id: id.into(),
            source: source.into(),
            parent_session_id: parent.map(Into::into),
            model_config: cfg.map(rec),
            ..Default::default()
        })
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
    };
    mk("root", "api_server", None, None);
    mk("cli", "cli", None, None);
    mk("cont", "api_server", Some("root"), None);
    mk(
        "branch",
        "api_server",
        Some("root"),
        Some(json!({"_branched_from": "root"})),
    );
    mk(
        "sub",
        "api_server",
        None,
        Some(json!({"_delegate_from": "root"})),
    );
    mk("hid", "api_server", None, None);
    mk("arch", "api_server", None, None);
    mk("pin", "api_server", None, None);
    s.set_session_hidden("hid", true).unwrap();
    s.set_session_archived("arch", true).unwrap();
    s.set_session_pinned("pin", true).unwrap();
    s.set_session_archived("pin", true).unwrap();
    // Activity moves root to the front.
    append(
        &s,
        "root",
        json!({"role": "user", "content": format!("line one\nline two {}", "y".repeat(60))}),
    );

    let base = ListOptions {
        limit: 50,
        order_by_last_active: true,
        include_pinned: true,
        ..Default::default()
    };
    let got = s.list_sessions_rich(&base).unwrap();
    assert_eq!(strs(&got, "id"), ["root", "branch", "cli", "pin"]);
    let preview = got[0]["preview"].as_str().unwrap();
    assert!(
        preview.starts_with("line one line two")
            && preview.ends_with("...")
            && preview.chars().count() == 63,
        "{preview}"
    );
    assert!(got[0]["last_active"].as_f64() > got[1]["last_active"].as_f64());

    // upstream drift: sessions.py:_session_filter_where — the delegate filter only applies when children are
    // excluded, so a widened list includes the subagent run.
    let wide = ListOptions {
        include_children: true,
        include_hidden: true,
        source: Some("api_server".into()),
        ..base.clone()
    };
    assert_eq!(
        list_ids(&s, wide),
        ["root", "hid", "sub", "branch", "cont", "pin"]
    );
    // The pinned back-fill lands past the page.
    assert_eq!(
        list_ids(
            &s,
            ListOptions {
                limit: 1,
                offset: 1,
                ..base.clone()
            }
        ),
        ["branch", "pin"]
    );
    s.set_session_title("cli", Some("50%_off")).unwrap();
    // upstream drift: sessions.py:list_sessions_rich — the pinned back-fill ignores the search filter, so the
    // search runs without it.
    assert_eq!(
        list_ids(
            &s,
            ListOptions {
                search_query: Some("%_o".into()),
                include_pinned: false,
                ..base
            }
        ),
        ["cli"]
    );
}

#[test]
fn delete_session_keeps_children() {
    let (_d, s) = fresh();
    session(&s, "p", "api_server");
    s.create_session(&NewSession {
        parent_session_id: Some("p".into()),
        ..api("c")
    })
    .unwrap();
    append(
        &s,
        "p",
        json!({"role": "user", "content": "searchable needle"}),
    );
    assert_eq!(s.delete_session("p", false).unwrap(), ["p"]);
    assert!(s.get_session("p").unwrap().is_none());
    assert_eq!(col(&s, "c", "parent_session_id"), Value::Null);
    assert!(
        s.get_messages("p", &GetMessages::default())
            .unwrap()
            .is_empty()
    );
    assert!(s.delete_session("p", false).unwrap().is_empty());
    // The tombstone keeps a late backfill from recreating the deleted row.
    assert!(matches!(
        s.create_session(&api("p")),
        Err(Error::Refused("not_found"))
    ));
}

#[test]
fn message_page() {
    let (_d, s) = fresh();
    session(&s, "a", "api_server");
    for c in ["m1", "m2", "m3", "m4"] {
        append(&s, "a", json!({"role": "user", "content": c}));
    }
    let page = |limit, offset, latest| {
        strs(
            &s.get_messages(
                "a",
                &GetMessages {
                    limit: Some(limit),
                    offset,
                    latest,
                    ..Default::default()
                },
            )
            .unwrap(),
            "content",
        )
    };
    assert_eq!(page(2, 0, true), ["m3", "m4"]);
    assert_eq!(page(2, 1, false), ["m2", "m3"]);
}

#[test]
fn fork_session_and_lineage_title() {
    let (_d, s) = fresh();
    s.create_session_with_title(
        &NewSession {
            model: Some("m".into()),
            system_prompt: Some("sp".into()),
            ..api("src")
        },
        Some("Plan"),
    )
    .unwrap();
    append(&s, "src", json!({"role": "user", "content": "q"}));
    append(
        &s,
        "src",
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1"}]}),
    );
    assert_eq!(s.get_next_title_in_lineage("Fresh").unwrap(), "Fresh");
    s.fork_session("src", "f1").unwrap();
    assert_eq!(s.get_next_title_in_lineage("Plan").unwrap(), "Plan #2");
    s.set_session_title("f1", Some("Plan #2")).unwrap();
    assert_eq!(s.get_next_title_in_lineage("Plan #2").unwrap(), "Plan #3");
    let f = s.get_session("f1").unwrap().unwrap();
    assert_eq!(f["parent_session_id"], "src");
    assert_eq!(f["source"], "api_server");
    assert_eq!(f["model"], "m");
    assert_eq!(f["system_prompt"], "sp");
    assert_eq!(f["model_config"], r#"{"_branched_from":"src"}"#);
    assert_eq!(f["_branched_from"], "src");
    assert_eq!(
        (f["message_count"].clone(), f["tool_call_count"].clone()),
        (json!(2), json!(1))
    );
    let ms = s.get_messages("f1", &GetMessages::default()).unwrap();
    assert_eq!(ms[0]["content"], "q");
    assert_eq!(ms[1]["tool_calls"], json!([{"id": "c1"}]));
    assert_eq!(col(&s, "src", "end_reason"), "branched");
    assert!(matches!(
        s.fork_session("src", "f1"),
        Err(Error::Refused("session_exists"))
    ));
    assert!(matches!(s.fork_session("nope", "f2"), Err(Error::NotFound)));
    let listed = list_ids(
        &s,
        ListOptions {
            limit: 50,
            ..Default::default()
        },
    );
    assert!(
        listed.contains(&"f1".to_string()),
        "a fork must stay listed: {listed:?}"
    );
}

#[test]
fn store_active_messages() {
    let (_d, s) = fresh();
    session(&s, "a", "api_server");
    append(&s, "a", json!({"role": "user", "content": "q1"}));
    append(
        &s,
        "a",
        json!({"role": "assistant", "content": "a1", "tool_calls": [{"id": "c1"}], "reasoning": "why"}),
    );
    raw(&s)
        .execute("UPDATE messages SET active = 0 WHERE content = 'a1'", [])
        .unwrap();
    append(
        &s,
        "a",
        json!({"role": "tool", "content": "out", "tool_call_id": "c1", "tool_name": "shell"}),
    );
    let rows = s.get_messages("a", &GetMessages::default()).unwrap();
    assert_eq!(strs(&rows, "content"), ["q1", "out"]);
    assert_eq!(rows[1]["tool_name"], "shell");
    assert!(
        s.get_messages("nope", &GetMessages::default())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn store_set_model_lock() {
    let (_d, s) = fresh();
    s.create_session_with_title(&api("a"), Some("Plan"))
        .unwrap();
    raw(&s)
        .execute(
            "UPDATE sessions SET model_config = ? WHERE id = 'a'",
            [r#"{"_branched_from":"src"}"#],
        )
        .unwrap();
    s.update_session_runtime_lock(
        "a",
        Some("sonnet-4"),
        Some("anthropic"),
        None,
        Some("raw_request"),
        true,
    )
    .unwrap();
    let cfg = |s: &hermes_state::Store| -> Value {
        serde_json::from_str(col(s, "a", "model_config").as_str().unwrap()).unwrap()
    };
    assert_eq!(col(&s, "a", "model"), "sonnet-4");
    let c = cfg(&s);
    assert_eq!(c["_branched_from"], "src", "lineage marker lost");
    let lock = &c["browser_model_lock"];
    assert_eq!(
        (
            lock["model"].as_str(),
            lock["provider"].as_str(),
            lock["route_source"].as_str()
        ),
        (Some("sonnet-4"), Some("anthropic"), Some("raw_request"))
    );
    assert_eq!(lock["confirmed"], true);
    // A prior lock is replaced wholesale, not merged field by field.
    s.update_session_runtime_lock("a", Some("haiku"), None, None, None, true)
        .unwrap();
    let c = cfg(&s);
    assert_eq!(
        (
            c["browser_model_lock"]["model"].as_str(),
            c["browser_model_lock"]["provider"].as_str()
        ),
        (Some("haiku"), Some(""))
    );
    assert_eq!(col(&s, "a", "model"), "haiku");
    // upstream drift: sessions.py:_write_model_config_patch — a missing row is a no-op, not an error.
    s.update_session_runtime_lock("nope", Some("x"), None, None, None, true)
        .unwrap();
}
