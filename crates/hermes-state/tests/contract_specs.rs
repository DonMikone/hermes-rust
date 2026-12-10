//! Behavioural specs from upstream `tests/contracts/conversation/{test_lineage,test_search_contract}.py`
//! and the persistence conformance cells 1 (prefix durability) and 3 (rotation atomicity).

mod common;

use common::*;
use hermes_state::compression::CompressionChild;
use hermes_state::{NewSession, OpenOptions, SearchQuery, Store};
use serde_json::json;

const T0: f64 = 1_789_120_800.0; // 2026-09-11T10:00Z

fn cont(s: &Store, parent: &str, child: &str) {
    s.end_session(parent, "compression").unwrap();
    s.create_session(&NewSession {
        id: child.into(),
        source: "cli".into(),
        parent_session_id: Some(parent.into()),
        ..Default::default()
    })
    .unwrap();
}

fn chain(s: &Store, ids: &[&str]) {
    session(s, ids[0], "cli");
    for pair in ids.windows(2) {
        cont(s, pair[0], pair[1]);
    }
}

fn kid(s: &Store, id: &str, parent: &str, source: &str, cfg: Option<serde_json::Value>) {
    s.create_session(&NewSession {
        id: id.into(),
        source: source.into(),
        parent_session_id: Some(parent.into()),
        model_config: cfg.map(rec),
        ..Default::default()
    })
    .unwrap();
}

// ---- test_lineage.py ----------------------------------------------------------------------------------

#[test]
fn unknown_and_solo_ids_project_to_themselves() {
    let (_d, s) = fresh();
    assert_eq!(s.get_compression_tip("ghost").unwrap(), "ghost");
    assert_eq!(s.get_conversation_root("ghost").unwrap(), "ghost");
    assert_eq!(s.resolve_resume_session_id("ghost").unwrap(), "ghost");
    assert!(s.get_compression_lineage("ghost").unwrap().is_empty());
    assert_eq!(s.get_compression_chain("ghost").unwrap(), ["ghost"]);
    assert!(s.get_compression_chain("").unwrap().is_empty());
    session(&s, "solo", "cli");
    assert_eq!(s.get_compression_tip("solo").unwrap(), "solo");
    assert_eq!(s.get_compression_lineage("solo").unwrap(), ["solo"]);
    assert_eq!(s.resolve_resume_session_id("solo").unwrap(), "solo");
}

#[test]
fn tip_follows_the_chain_and_is_visibility_blind() {
    let (_d, s) = fresh();
    chain(&s, &["root", "mid", "tip"]);
    for id in ["root", "mid", "tip"] {
        assert_eq!(s.get_compression_tip(id).unwrap(), "tip");
    }
    assert_eq!(s.get_compression_chain("mid").unwrap(), ["mid", "tip"]);
    assert_eq!(
        s.get_compression_lineage("mid").unwrap(),
        ["root", "mid", "tip"]
    );
    s.set_session_hidden("tip", true).unwrap();
    s.set_session_archived("tip", true).unwrap();
    assert_eq!(s.get_compression_tip("root").unwrap(), "tip");
}

#[test]
fn tip_never_steps_into_a_fork_or_tool_child() {
    let (_d, s) = fresh();
    session(&s, "root", "cli");
    s.end_session("root", "compression").unwrap();
    kid(
        &s,
        "branch",
        "root",
        "cli",
        Some(json!({"_branched_from": "root"})),
    );
    kid(
        &s,
        "delegate",
        "root",
        "cli",
        Some(json!({"_delegate_from": "root"})),
    );
    kid(&s, "tool", "root", "tool", None);
    assert_eq!(s.get_compression_tip("root").unwrap(), "root");
    kid(&s, "cont", "root", "cli", None);
    assert_eq!(s.get_compression_tip("root").unwrap(), "cont");
}

#[test]
fn tip_requires_the_parent_to_have_compressed() {
    let (_d, s) = fresh();
    session(&s, "root", "cli");
    kid(&s, "kid", "root", "cli", None);
    assert_eq!(s.get_compression_tip("root").unwrap(), "root");
    s.end_session("root", "idle").unwrap();
    assert_eq!(s.get_compression_tip("root").unwrap(), "root");
    s.reopen_session("root").unwrap();
    s.end_session("root", "compression").unwrap();
    assert_eq!(s.get_compression_tip("root").unwrap(), "kid");
}

#[test]
fn tip_prefers_a_compressed_then_a_live_child_over_a_stale_ended_sibling() {
    let (_d, s) = fresh();
    session(&s, "root", "cli");
    cont(&s, "root", "stale");
    s.end_session("stale", "ws_orphan_reap").unwrap();
    kid(&s, "live", "root", "cli", None);
    assert_eq!(s.get_compression_tip("root").unwrap(), "live");
    kid(&s, "older", "root", "cli", None);
    s.end_session("older", "compression").unwrap();
    kid(&s, "older-next", "older", "cli", None);
    assert_eq!(s.get_compression_tip("root").unwrap(), "older-next");
}

#[test]
fn tip_among_equal_candidates_picks_the_most_recently_active() {
    let (_d, s) = fresh();
    session(&s, "root", "cli");
    cont(&s, "root", "first");
    std::thread::sleep(std::time::Duration::from_millis(5));
    kid(&s, "second", "root", "cli", None);
    assert_eq!(s.get_compression_tip("root").unwrap(), "second");
    append(
        &s,
        "first",
        json!({"role": "user", "content": "late", "timestamp": 4_102_444_800.0}),
    );
    assert_eq!(s.get_compression_tip("root").unwrap(), "first");
    // The chain steps into the preferred continuation while the lineage descends through the oldest.
    s.end_session("first", "user_exit").unwrap();
    assert_eq!(s.get_compression_chain("root").unwrap(), ["root", "second"]);
    assert_eq!(
        s.get_compression_lineage("root").unwrap(),
        ["root", "first"]
    );
}

// ---- test_search_contract.py --------------------------------------------------------------------------

fn sq(text: &str) -> SearchQuery {
    SearchQuery {
        query: text.into(),
        ..Default::default()
    }
}

fn hit_ids(s: &Store, q: SearchQuery) -> Vec<i64> {
    let mut v = ids(&s.search_messages(&q).unwrap());
    v.sort();
    v
}

#[test]
fn visibility_hides_rewound_and_hidden_rows() {
    let (_d, s) = fresh();
    session(&s, "vis", "cli");
    let live = append(
        &s,
        "vis",
        json!({"role": "user", "content": "visterm alpha live", "timestamp": T0 + 1.0}),
    );
    let rewound = append(
        &s,
        "vis",
        json!({"role": "assistant", "content": "visterm trailing rewound", "timestamp": T0 + 2.0}),
    );
    append(
        &s,
        "vis",
        json!({"role": "user", "content": "visterm hidden scaffold", "timestamp": T0 + 3.0, "display_kind": "hidden"}),
    );
    let notice = append(
        &s,
        "vis",
        json!({"role": "user", "content": "visterm notice shown", "timestamp": T0 + 4.0, "display_kind": "async_delegation_complete"}),
    );
    let archived = append(
        &s,
        "vis",
        json!({"role": "user", "content": "visterm echo original", "timestamp": T0 + 5.0}),
    );
    let c = raw(&s);
    c.execute("UPDATE messages SET active = 0 WHERE id = ?", [rewound])
        .unwrap();
    c.execute(
        "UPDATE messages SET active = 0, compacted = 1 WHERE id = ?",
        [archived],
    )
    .unwrap();
    assert_eq!(hit_ids(&s, sq("visterm")), [live, notice, archived]);
    assert_eq!(
        hit_ids(
            &s,
            SearchQuery {
                include_inactive: true,
                ..sq("visterm")
            }
        ),
        [live, rewound, notice, archived]
    );
    assert!(hit_ids(&s, sq("trailing")).is_empty());
    assert!(
        hit_ids(
            &s,
            SearchQuery {
                include_inactive: true,
                role_filter: Some(vec!["tool".into(), "user".into()]),
                ..sq("hidden")
            }
        )
        .is_empty()
    );
}

#[test]
fn session_scope_source_role_and_start_filters() {
    let (_d, s) = fresh();
    let mut found = Vec::new();
    for (i, source) in ["cron", "subagent", "telegram"].iter().enumerate() {
        let sid = format!("s-{source}");
        session(&s, &sid, source);
        raw(&s)
            .execute(
                "UPDATE sessions SET started_at = ? WHERE id = ?",
                rusqlite::params![T0 + 100.0 * (i as f64 + 2.0), sid],
            )
            .unwrap();
        found.push(append(
            &s,
            &sid,
            json!({"role": "user", "content": "sourced needle row"}),
        ));
    }
    session(&s, "s-early", "cli");
    raw(&s)
        .execute(
            "UPDATE sessions SET started_at = ? WHERE id = 's-early'",
            [T0],
        )
        .unwrap();
    let early = append(
        &s,
        "s-early",
        json!({"role": "user", "content": "sourced needle row"}),
    );
    let mut every = found.clone();
    every.push(early);
    every.sort();
    assert_eq!(hit_ids(&s, sq("sourced")), every);
    assert_eq!(
        hit_ids(
            &s,
            SearchQuery {
                source_filter: Some(vec!["cron".into()]),
                ..sq("sourced")
            }
        ),
        [found[0]]
    );
    assert!(
        hit_ids(
            &s,
            SearchQuery {
                source_filter: Some(vec![]),
                ..sq("sourced")
            }
        )
        .is_empty()
    );
    assert_eq!(
        hit_ids(
            &s,
            SearchQuery {
                exclude_sources: Some(vec![]),
                ..sq("sourced")
            }
        ),
        every
    );
    assert_eq!(
        hit_ids(
            &s,
            SearchQuery {
                role_filter: Some(vec![]),
                ..sq("sourced")
            }
        ),
        every
    );
    assert!(
        hit_ids(
            &s,
            SearchQuery {
                role_filter: Some(vec!["assistant".into()]),
                ..sq("sourced")
            }
        )
        .is_empty()
    );
    let start = T0 as i64;
    assert_eq!(
        hit_ids(
            &s,
            SearchQuery {
                after_ts: Some(start + 200),
                ..sq("sourced")
            }
        ),
        found
    );
    assert_eq!(
        hit_ids(
            &s,
            SearchQuery {
                after_ts: Some(start + 201),
                ..sq("sourced")
            }
        ),
        found[1..]
    );
    assert_eq!(
        hit_ids(
            &s,
            SearchQuery {
                after_ts: Some(start + 200),
                before_ts: Some(start + 400),
                ..sq("sourced")
            }
        ),
        found[..2]
    );
    assert_eq!(
        hit_ids(
            &s,
            SearchQuery {
                session_ids: Some(vec!["s-early".into()]),
                ..sq("sourced")
            }
        ),
        [early]
    );
    assert!(
        hit_ids(
            &s,
            SearchQuery {
                session_ids: Some(vec![]),
                ..sq("sourced")
            }
        )
        .is_empty()
    );
}

#[test]
fn sort_limit_and_offset() {
    let (_d, s) = fresh();
    session(&s, "order", "cli");
    let rows: Vec<i64> =
        (0..7).map(|i| append(&s, "order", json!({"role": "user", "content": format!("pagetoken item {i}"), "timestamp": T0 + i as f64}))).collect();
    let page = |sort: &str, limit: i64, offset: i64| {
        ids(&s
            .search_messages(&SearchQuery {
                sort: Some(sort.into()),
                limit,
                offset,
                ..sq("pagetoken")
            })
            .unwrap())
    };
    assert_eq!(
        page("newest", 20, 0),
        rows.iter().rev().copied().collect::<Vec<_>>()
    );
    assert_eq!(page("oldest", 20, 0), rows);
    assert_eq!(page("oldest", 3, 2), rows[2..5]);
    assert!(page("oldest", 0, 0).is_empty());
    assert_eq!(page("oldest", -1, 0), rows);
    assert_eq!(page("oldest", 2, -3), rows[..2]);
    assert!(page("oldest", 20, 7).is_empty());
}

#[test]
fn an_offset_past_a_smaller_result_reaches_the_next_retry() {
    let (_d, s) = fresh();
    session(&s, "edge", "cli");
    let rows: Vec<i64> = [
        "the quick brown fox",
        "quick bridge",
        "brown quick",
        "quick needle",
        "QUICK",
        "unrelated words",
    ]
    .iter()
    .enumerate()
    .map(|(i, t)| {
        append(
            &s,
            "edge",
            json!({"role": "user", "content": t, "timestamp": T0 + i as f64}),
        )
    })
    .collect();
    let q = |offset| {
        ids(&s
            .search_messages(&SearchQuery {
                sort: Some("oldest".into()),
                offset,
                ..sq("quick brown")
            })
            .unwrap())
    };
    assert_eq!(q(0), [rows[0], rows[2]]);
    assert_eq!(q(2), [rows[2], rows[3], rows[4]]);
}

#[test]
fn hit_carries_row_and_session_fields_and_marked_snippets() {
    let (_d, s) = fresh();
    s.create_session(&NewSession {
        id: "lex".into(),
        source: "cli".into(),
        model: Some("lex-model".into()),
        ..Default::default()
    })
    .unwrap();
    raw(&s)
        .execute(
            "UPDATE sessions SET started_at = ? WHERE id = 'lex'",
            [T0 - 5.0],
        )
        .unwrap();
    let tool = append(
        &s,
        "lex",
        json!({"role": "tool", "content": "toolbody quick result", "tool_name": "web_search", "timestamp": T0 + 4.0}),
    );
    let hits = s.search_messages(&sq("toolbody")).unwrap();
    assert_eq!(hits.len(), 1);
    let h = &hits[0];
    assert_eq!(
        (
            h["id"].as_i64(),
            h["session_id"].as_str(),
            h["role"].as_str(),
            h["timestamp"].as_f64(),
            h["tool_name"].as_str()
        ),
        (
            Some(tool),
            Some("lex"),
            Some("tool"),
            Some(T0 + 4.0),
            Some("web_search")
        )
    );
    assert_eq!(
        (
            h["source"].as_str(),
            h["model"].as_str(),
            h["session_started"].as_f64()
        ),
        (Some("cli"), Some("lex-model"), Some(T0 - 5.0))
    );
    assert_eq!(h["snippet"], ">>>toolbody<<< quick result");
    assert_eq!(
        s.search_messages(&sq("web_search")).unwrap()[0]["snippet"],
        ">>>web_search<<<"
    );
    let long_body = format!(
        "{}zanzibar {}",
        "prefix ".repeat(300),
        "suffix ".repeat(300)
    );
    append(
        &s,
        "lex",
        json!({"role": "assistant", "content": long_body, "timestamp": T0 + 60.0}),
    );
    let snippet = s.search_messages(&sq("zanzibar")).unwrap()[0]["snippet"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        snippet.starts_with("...prefix")
            && snippet.ends_with("suffix...")
            && snippet.contains(">>>zanzibar<<<"),
        "{snippet}"
    );
    assert!(snippet.len() < 400);
}

#[test]
fn hit_context_is_the_neighbouring_rows_whatever_their_visibility() {
    let (_d, s) = fresh();
    session(&s, "ctx", "cli");
    append(
        &s,
        "ctx",
        json!({"role": "user", "content": "ctxterm alpha lead", "timestamp": T0 + 1.0}),
    );
    let rewound = append(
        &s,
        "ctx",
        json!({"role": "assistant", "content": format!("rewound reply {}", "x".repeat(300)), "timestamp": T0 + 2.0}),
    );
    raw(&s)
        .execute("UPDATE messages SET active = 0 WHERE id = ?", [rewound])
        .unwrap();
    append(
        &s,
        "ctx",
        json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "u"}}], "timestamp": T0 + 4.0}),
    );
    append(
        &s,
        "ctx",
        json!({"role": "user", "content": {"text": "dictvalue"}, "timestamp": T0 + 5.0}),
    );
    append(
        &s,
        "ctx",
        json!({"role": "user", "content": "closing ctxterm", "timestamp": T0 + 7.0}),
    );
    let hits = s
        .search_messages(&SearchQuery {
            sort: Some("oldest".into()),
            ..sq("ctxterm")
        })
        .unwrap();
    let ctx = |i: usize| -> Vec<String> {
        hits[i]["context"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["content"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        ctx(0),
        [
            "ctxterm alpha lead".to_string(),
            format!("rewound reply {}", "x".repeat(186))
        ]
    );
    assert_eq!(ctx(1), ["", "closing ctxterm"]);
    let dict = s.search_messages(&sq("dictvalue")).unwrap();
    let ctx: Vec<&str> = dict[0]["context"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["content"].as_str().unwrap())
        .collect();
    assert_eq!(ctx, ["[multimodal content]", "", "closing ctxterm"]);
}

// ---- tests/conformance/persistence: cells 1 and 3 ------------------------------------------------------

#[test]
fn cell1_prefix_durability() {
    // Every append is its own committed transaction: a process that dies mid-turn (no close, no flush)
    // leaves the whole prefix readable to the next opener.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("state.db");
    let s = Store::open(&p, OpenOptions::default()).unwrap();
    session(&s, "s", "cli");
    for i in 0..5 {
        append(
            &s,
            "s",
            json!({"role": "user", "content": format!("turn {i}")}),
        );
    }
    std::mem::forget(s); // no Drop: the connection is abandoned like a SIGKILL
    let reopened = Store::open(&p, OpenOptions::default()).unwrap();
    assert_eq!(reopened.message_count(Some("s")).unwrap(), 5);
    assert_eq!(col(&reopened, "s", "message_count"), 5);
}

#[test]
fn cell3_rotation_atomicity() {
    // A publication that fails part-way leaves the live parent and no child: never an ended parent with
    // a missing or partial continuation.
    let (_d, s) = fresh();
    session(&s, "parent", "cli");
    append(&s, "parent", json!({"role": "user", "content": "q"}));
    session(&s, "taken", "cli");
    let mut handoff = vec![rec(json!({"role": "user", "content": "summary"}))];
    let child = CompressionChild {
        parent_session_id: "parent",
        child_session_id: "taken",
        source: "cli",
        ..Default::default()
    };
    assert!(s.publish_compression_child(&child, &mut handoff).is_err());
    assert_eq!(col(&s, "parent", "ended_at"), serde_json::Value::Null);
    assert_eq!(s.message_count(Some("taken")).unwrap(), 0);
    let child = CompressionChild {
        child_session_id: "fresh",
        ..child
    };
    s.publish_compression_child(&child, &mut handoff).unwrap();
    assert_eq!(col(&s, "parent", "end_reason"), "compression");
    assert_eq!(s.get_compression_tip("parent").unwrap(), "fresh");
}
