//! Translation of Go `internal/state/store_test.go` (expectations follow upstream @ pin).

mod common;

use common::*;
use hermes_state::{
    Error, GetMessages, ListOptions, NewSession, OpenOptions, ReadOnly, SearchQuery, Store,
    TokenUsage,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// `type:name -> normalized sql` of every object, minus sqlite_sequence and FTS5 shadow tables.
fn schema_objects(path: &std::path::Path) -> BTreeSet<(String, String)> {
    let c = Connection::open(path).unwrap();
    let mut stmt = c
        .prepare("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL")
        .unwrap();
    let shadow =
        regex::Regex::new(r"^messages_fts(_trigram)?_(data|idx|docsize|config|content)$").unwrap();
    stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })
    .unwrap()
    .map(Result::unwrap)
    .filter(|(_, name, _)| name != "sqlite_sequence" && !shadow.is_match(name))
    .map(|(kind, name, sql)| {
        (
            format!("{kind}:{name}"),
            sql.split_whitespace().collect::<Vec<_>>().join(" "),
        )
    })
    .collect()
}

#[test]
fn fresh_store_matches_upstream_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub").join("state.db");
    let store = Store::open(&path, OpenOptions::default()).unwrap();
    assert_eq!(
        schema_objects(&path),
        schema_objects(std::path::Path::new(FIXTURE))
    );
    let v: i64 = store
        .read(|c| Ok(c.query_row("SELECT version FROM schema_version", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(v, 35);
    // Provenance rows of a fresh upstream store.
    for key in [
        "store_instance_id",
        "store_created_at_utc",
        "db_file_generation",
    ] {
        assert!(
            store.get_meta(key).unwrap().is_some_and(|v| !v.is_empty()),
            "{key}"
        );
    }
    assert_eq!(
        store.get_meta("fts_storage_version").unwrap().as_deref(),
        Some("3")
    );
    assert_eq!(
        store.get_meta("message_uid_backfill").unwrap().as_deref(),
        Some("1")
    );
    assert_eq!(
        store.get_meta("legacy_refusal_repair").unwrap().as_deref(),
        Some("1")
    );
}

#[test]
fn reads_upstream_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(copy_fixture(dir.path()), OpenOptions::default()).unwrap();
    assert_eq!(store.read_only(), None);

    let s = store
        .get_session("20260101_000000_aaaaaa")
        .unwrap()
        .unwrap();
    assert_eq!(s["source"], "cli");
    assert_eq!(s["model"], "anthropic/claude-sonnet-4");
    assert_eq!(s["cwd"], "/work");
    assert_eq!(s["title"], "Listing work files");
    assert_eq!(s["end_reason"], "user_exit");
    assert_eq!(s["message_count"], 4);
    assert_eq!(s["tool_call_count"], 1);

    let msgs = store
        .get_messages("20260101_000000_aaaaaa", &GetMessages::default())
        .unwrap();
    assert_eq!(
        strs(&msgs, "role"),
        ["user", "assistant", "tool", "assistant"]
    );
    assert_eq!(msgs[1]["tool_calls"][0]["function"]["name"], "terminal");
    assert_eq!(msgs[1]["reasoning"], "Need a listing.");
    assert_eq!(msgs[2]["tool_name"], "terminal");
    assert_eq!(msgs[2]["tool_call_id"], "call_1");
    assert_eq!(msgs[3]["token_count"], 12);

    // The replay projection pairs the result with the call's occurrence uid upstream minted.
    let conv = store
        .get_messages_as_conversation("20260101_000000_aaaaaa", false, false, false)
        .unwrap();
    let call_uid = conv[1]["_tool_call_uids"]["call_1"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(conv[2]["_tool_call_uid"], call_uid.as_str());
    assert_eq!(conv[0]["message_uid"].as_str().unwrap().len(), 32);

    // Compression lineage: parent ended 'compression', child continues under "#2".
    let (root, tip) = ("20260102_000000_bbbbbb", "20260102_000100_cccccc");
    assert_eq!(store.get_compression_chain(root).unwrap(), [root, tip]);
    assert_eq!(store.get_compression_tip(root).unwrap(), tip);
    assert_eq!(store.get_compression_lineage(tip).unwrap(), [root, tip]);
    assert_eq!(
        store.get_session_title(tip).unwrap().as_deref(),
        Some("Deploy steps #2")
    );
    assert_eq!(
        store
            .resolve_session_by_title("Deploy steps")
            .unwrap()
            .as_deref(),
        Some(tip)
    );
    assert_eq!(
        store.get_next_title_in_lineage("Deploy steps").unwrap(),
        "Deploy steps #3"
    );
    let child = store.get_session(tip).unwrap().unwrap();
    assert_eq!(child["parent_session_id"], root);
    assert_eq!(child["user_id"], "42");
    let summary = store.get_messages(tip, &GetMessages::default()).unwrap();
    assert_eq!(summary[0]["_compressed_summary"], true);
    let lineage = store
        .get_messages_as_conversation(tip, true, false, false)
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(lineage.len(), 5);
    assert_eq!(lineage[0], "Remember the deploy steps");

    // Subagent: delegate marker, hidden from default listings; the list projects the compression root.
    let sub = store
        .get_session("20260103_000000_dddddd")
        .unwrap()
        .unwrap();
    assert_eq!(sub["source"], "subagent");
    assert_eq!(sub["end_reason"], "completed");
    let listed = store
        .list_sessions_rich(&ListOptions {
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    let listed_ids = strs(&listed, "id");
    assert!(!listed_ids.contains(&"20260103_000000_dddddd".to_string()));
    assert_eq!(listed_ids.iter().filter(|i| i.as_str() == tip).count(), 1);
    let projected = listed.iter().find(|r| r["id"] == tip).unwrap();
    assert_eq!(projected["_lineage_root_id"], root);
    assert_eq!(projected["continuation_kind"], "compression");

    let hits = store
        .search_messages(&SearchQuery {
            query: "rollback".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["session_id"], tip);
    assert!(
        hits[0]["snippet"]
            .as_str()
            .unwrap()
            .contains(">>>rollback<<<")
    );
    assert_eq!(hits[0]["source"], "telegram");

    // Writes keep working on an upstream store at the same schema version.
    append(
        &store,
        "20260101_000000_aaaaaa",
        json!({"role": "user", "content": "more"}),
    );
    assert_eq!(col(&store, "20260101_000000_aaaaaa", "message_count"), 5);
    // ... and a compression-closed parent refuses appends.
    let err = store
        .append_message(root, &mut rec(json!({"role": "user", "content": "x"})))
        .unwrap_err();
    assert!(matches!(err, Error::CompressionClosed(_)), "{err}");
}

#[test]
fn write_and_search() {
    let (_dir, s) = fresh();
    s.create_session(&NewSession {
        id: "a".into(),
        source: "cli".into(),
        model: Some("tiny".into()),
        cwd: Some("/w".into()),
        ..Default::default()
    })
    .unwrap();
    let calls = json!([
        {"id": "c1", "type": "function", "function": {"name": "terminal", "arguments": "{}"}},
        {"id": "c2", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
    ]);
    for m in [
        json!({"role": "user", "content": "please configure the nginx reverse proxy"}),
        json!({"role": "assistant", "content": "", "tool_calls": calls}),
        json!({"role": "tool", "tool_call_id": "c1", "tool_name": "terminal", "content": "nginx: configuration ok"}),
        json!({"role": "assistant", "content": "The proxy is configured."}),
    ] {
        append(&s, "a", m);
    }
    s.update_token_counts(
        "a",
        &TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        },
        Some("cli"),
    )
    .unwrap();
    s.end_session("a", "cli_close").unwrap();
    s.end_session("a", "later").unwrap();
    let sess = s.get_session("a").unwrap().unwrap();
    assert_eq!(
        (
            sess["message_count"].clone(),
            sess["tool_call_count"].clone()
        ),
        (json!(4), json!(2))
    );
    assert_eq!(sess["input_tokens"], 10);
    assert_eq!(sess["end_reason"], "cli_close");

    let (uid, uids, order): (String, String, i64) = raw(&s)
        .query_row(
            "SELECT message_uid, tool_call_uids, display_order FROM messages WHERE id = 2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let uids: serde_json::Map<String, Value> = serde_json::from_str(&uids).unwrap();
    assert_eq!((uid.len(), uids.len(), order), (32, 2, 2));

    let search = |q: SearchQuery| {
        let mut ids: Vec<i64> = ids(&s.search_messages(&q).unwrap());
        ids.sort();
        ids
    };
    let q = |text: &str| SearchQuery {
        query: text.into(),
        ..Default::default()
    };
    assert_eq!(search(q("nginx")), [1, 3], "fts");
    assert_eq!(
        search(SearchQuery {
            role_filter: Some(vec!["user".into(), "assistant".into()]),
            ..q("nginx")
        }),
        [1]
    );
    assert_eq!(
        search(SearchQuery {
            role_filter: Some(vec!["tool".into()]),
            ..q("configuration")
        }),
        [3],
        "tool role uses like"
    );
    assert_eq!(search(q("everse")), [1], "trigram substring");
    assert_eq!(search(q("proxy banana")), [1, 4], "or relaxed");
    assert!(
        search(SearchQuery {
            exclude_sources: Some(vec!["cli".into()]),
            ..q("nginx")
        })
        .is_empty()
    );
    let started = sess["started_at"].as_f64().unwrap() as i64;
    assert!(
        search(SearchQuery {
            after_ts: Some(started + 10),
            ..q("nginx")
        })
        .is_empty()
    );
    assert!(
        search(q("\"unterminated")).is_empty(),
        "syntax error is empty"
    );

    let w = s.get_messages_around("a", 2, 1).unwrap();
    assert_eq!(
        (w.window.len(), w.messages_before, w.messages_after),
        (3, 1, 1)
    );
    assert!(s.get_messages_around("b", 2, 1).unwrap().window.is_empty());
    let recent = s
        .list_sessions_rich(&ListOptions {
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(
        recent[0]["preview"],
        "please configure the nginx reverse proxy"
    );
}

#[test]
fn other_schema_version_opens_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let p = copy_fixture(dir.path());
    Connection::open(&p)
        .unwrap()
        .execute("UPDATE schema_version SET version = 33", [])
        .unwrap();
    let s = Store::open(&p, OpenOptions::default()).unwrap();
    assert_eq!(s.read_only(), Some(ReadOnly::Schema(33)));
    let err = s
        .append_message(
            "20260101_000000_aaaaaa",
            &mut rec(json!({"role": "user", "content": "x"})),
        )
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "hermes-rs: state.db schema v33 differs from supported v35; opened read-only. Run upstream hermes once to migrate."
    );
    // Reads still work, and the journal mode was left alone.
    assert_eq!(
        s.get_session_title("20260101_000000_aaaaaa")
            .unwrap()
            .as_deref(),
        Some("Listing work files")
    );
    let mode: String = Connection::open(&p)
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
}

#[test]
fn open_errors() {
    let dir = tempfile::tempdir().unwrap();
    let missing = Store::open(
        dir.path().join("none.db"),
        OpenOptions {
            read_only: true,
            ..Default::default()
        },
    );
    assert!(matches!(missing, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound));
    let p = dir.path().join("other.db");
    Connection::open(&p)
        .unwrap()
        .execute("CREATE TABLE x(y)", [])
        .unwrap();
    let err = Store::open(&p, OpenOptions::default()).unwrap_err();
    assert!(
        err.to_string().contains("not a Hermes state store"),
        "{err}"
    );
}

#[test]
fn sanitize_matches_upstream() {
    let cases: Vec<(String, String, Option<String>)> =
        serde_json::from_str(include_str!("fixtures/sanitize.json")).unwrap();
    for (input, want, relaxed) in cases {
        let got = hermes_state::sanitize_fts5_query(&input);
        assert_eq!(got, want, "sanitize({input:?})");
        assert_eq!(
            hermes_state::search::or_relaxed_query(&got),
            relaxed,
            "or_relaxed({got:?})"
        );
    }
}

#[test]
fn concurrent_append_message() {
    let (_dir, s) = fresh();
    for id in ["a", "b"] {
        session(&s, id, "test");
    }
    std::thread::scope(|scope| {
        for id in ["a", "b"] {
            let s = &s;
            scope.spawn(move || {
                for i in 0..50 {
                    append(
                        s,
                        id,
                        json!({"role": "user", "content": format!("{id}-{i}")}),
                    );
                }
            });
        }
    });
    for id in ["a", "b"] {
        assert_eq!(
            s.get_messages(id, &GetMessages::default()).unwrap().len(),
            50
        );
        assert_eq!(col(&s, id, "message_count"), 50);
    }
}

#[test]
fn concurrent_writers_across_connections_wait_out_the_lock() {
    // Two stores on one file (two processes sharing a home): BEGIN IMMEDIATE + jittered retry, no lost rows.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("state.db");
    let a = Store::open(&p, OpenOptions::default()).unwrap();
    let b = Store::open(&p, OpenOptions::default()).unwrap();
    session(&a, "x", "cli");
    std::thread::scope(|scope| {
        for s in [&a, &b] {
            scope.spawn(move || {
                for i in 0..40 {
                    append(s, "x", json!({"role": "user", "content": format!("m{i}")}));
                }
            });
        }
    });
    assert_eq!(col(&a, "x", "message_count"), 80);
}
