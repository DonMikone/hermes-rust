//! Logical translations of upstream core contract tests (`tests/persistence_sqlite/core/*`,
//! `housekeeping/test_downgrade_delete_guard.py`, `housekeeping/test_ledger_delete_consistency.py`).

mod common;

use common::*;
use hermes_state::store::{MIN_SQLITE, sqlite_version, synchronous_level};
use hermes_state::{
    DbPragmas, Error, GetMessages, JournalMode, OpenOptions, Patience, SearchQuery, Store,
};
use rusqlite::Connection;
use serde_json::json;
use std::time::{Duration, Instant};

fn pragma_i64(c: &Connection, name: &str) -> i64 {
    c.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
        .unwrap()
}

fn journal(path: &std::path::Path) -> String {
    Connection::open(path)
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap()
}

fn fts_integrity(s: &Store) {
    let c = raw(s);
    for t in ["messages_fts", "messages_fts_trigram"] {
        c.execute(
            &format!("INSERT INTO {t}({t}, rank) VALUES('integrity-check', 1)"),
            [],
        )
        .unwrap();
    }
}

fn trigram_rows(s: &Store) -> i64 {
    raw(s)
        .query_row(
            "SELECT COUNT(*) FROM messages_fts_trigram_docsize",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

// ---- test_schema_init.py / test_database_pragmas.py / test_journal_mode_config.py ----------------------

#[test]
fn wal_mode_with_companions_on_a_fresh_store() {
    let (_d, s) = fresh();
    assert!(s.wal_active());
    assert_eq!(journal(s.path()), "wal");
    let size_limit = s.read(|c| Ok(pragma_i64(c, "journal_size_limit"))).unwrap();
    assert!(
        size_limit == 67_108_864 || size_limit == -1,
        "reader sees its own default or the limit: {size_limit}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(s.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn configured_delete_applies_to_a_fresh_store_but_never_downgrades_wal() {
    let dir = tempfile::tempdir().unwrap();
    let delete = OpenOptions {
        journal_mode: JournalMode::Delete,
        ..Default::default()
    };
    let p = dir.path().join("fresh.db");
    assert!(!Store::open(&p, delete.clone()).unwrap().wal_active());
    assert_eq!(journal(&p), "delete");
    let p = dir.path().join("wal.db");
    drop(Store::open(&p, OpenOptions::default()).unwrap());
    let s = Store::open(&p, delete).unwrap();
    assert!(s.wal_active());
    assert_eq!(journal(&p), "wal");
    assert_eq!(
        JournalMode::from_config(Some(" DELETE ")),
        JournalMode::Delete
    );
    assert_eq!(
        JournalMode::from_config(Some("truncate")),
        JournalMode::Wal,
        "invalid values fall back to WAL"
    );
    assert_eq!(JournalMode::from_config(None), JournalMode::Wal);
}

#[test]
fn configured_pragmas_reach_all_connection_types() {
    let dir = tempfile::tempdir().unwrap();
    let opts = OpenOptions {
        pragmas: DbPragmas {
            cache_size: Some(-4096),
            wal_autocheckpoint: Some(500),
            journal_size_limit: Some(1_048_576),
            ..Default::default()
        },
        ..Default::default()
    };
    let p = dir.path().join("state.db");
    let w = Store::open(&p, opts.clone()).unwrap();
    // Reads go through the WAL reader connection, writes through the writer: both carry the pragmas.
    assert_eq!(w.read(|c| Ok(pragma_i64(c, "cache_size"))).unwrap(), -4096);
    assert_eq!(
        w.write(|c| Ok(pragma_i64(c, "wal_autocheckpoint")))
            .unwrap(),
        500
    );
    assert_eq!(
        w.write(|c| Ok(pragma_i64(c, "journal_size_limit")))
            .unwrap(),
        1_048_576
    );
    let ro = Store::open(
        &p,
        OpenOptions {
            read_only: true,
            ..opts
        },
    )
    .unwrap();
    assert_eq!(ro.read(|c| Ok(pragma_i64(c, "cache_size"))).unwrap(), -4096);
}

#[test]
fn synchronous_pragma_spellings_and_darwin_floor() {
    for (raw, want) in [
        ("OFF", Some(0)),
        ("normal", Some(1)),
        ("Full", Some(2)),
        ("EXTRA", Some(3)),
        (" 2 ", Some(2)),
        ("4", None),
        ("on", None),
        ("", None),
    ] {
        assert_eq!(synchronous_level(raw), want, "{raw:?}");
    }
    let dir = tempfile::tempdir().unwrap();
    let open = |level| {
        let s = Store::open(
            dir.path().join("state.db"),
            OpenOptions {
                pragmas: DbPragmas {
                    synchronous: Some(level),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        s.write(|c| Ok(pragma_i64(c, "synchronous"))).unwrap()
    };
    assert_eq!(open(3), 3, "raising is always allowed");
    assert_eq!(
        open(1),
        if cfg!(target_os = "macos") { 2 } else { 1 },
        "macOS never goes below FULL"
    );
}

#[test]
fn linked_sqlite_is_past_the_wal_reset_bug() {
    assert!(sqlite_version() >= MIN_SQLITE, "{:?}", sqlite_version());
}

#[test]
fn set_then_get_meta() {
    let (_d, s) = fresh();
    assert_eq!(s.get_meta("nope").unwrap(), None);
    s.set_meta("k", "v1").unwrap();
    s.set_meta("k", "v2").unwrap();
    assert_eq!(s.get_meta("k").unwrap().as_deref(), Some("v2"));
}

// ---- test_state_db_file_identity.py -------------------------------------------------------------------

#[test]
fn file_generation_stamp_and_application_id() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("state.db");
    let s = Store::open(&p, OpenOptions::default()).unwrap();
    let token = s.get_meta("db_file_generation").unwrap().unwrap();
    assert_eq!(token.len(), 32);
    let app_id = pragma_i64(&raw(&s), "application_id");
    assert_eq!(
        app_id,
        i64::from_str_radix(&token[..8], 16).unwrap() & 0x7FFF_FFFF
    );
    drop(s);
    // Reopening keeps the first opener's stamp.
    let s = Store::open(&p, OpenOptions::default()).unwrap();
    assert_eq!(s.get_meta("db_file_generation").unwrap().unwrap(), token);
    // The upstream fixture's nonzero application_id is never changed.
    let dir2 = tempfile::tempdir().unwrap();
    let fx = copy_fixture(dir2.path());
    let before = pragma_i64(&Connection::open(&fx).unwrap(), "application_id");
    drop(Store::open(&fx, OpenOptions::default()).unwrap());
    assert_eq!(
        pragma_i64(&Connection::open(&fx).unwrap(), "application_id"),
        before
    );
}

// ---- test_write_lock_patience.py ----------------------------------------------------------------------

#[test]
fn transcript_patience_outlasts_a_multi_second_lock_hold() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    let path = s.path().to_path_buf();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let sibling = std::thread::spawn(move || {
        let holder = Connection::open(path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        locked_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        holder.execute_batch("COMMIT").unwrap();
        Instant::now()
    });
    locked_rx.recv().unwrap();
    append(&s, "s", json!({"role": "user", "content": "waited"}));
    let done = Instant::now();
    assert!(
        done >= sibling.join().unwrap(),
        "the append landed only after the sibling released the lock"
    );
    assert_eq!(col(&s, "s", "message_count"), 1);
}

#[test]
fn exhausted_patience_names_the_real_cause() {
    let (_d, s) = fresh();
    let holder = raw(&s);
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = Instant::now();
    let err = s
        .write_with(Patience::Activity, |c| {
            Ok(c.execute("UPDATE state_meta SET value = value", [])?)
        })
        .unwrap_err();
    assert!(err.is_lock(), "{err}");
    assert!(err.to_string().contains("database is locked"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(3));
    holder.execute_batch("ROLLBACK").unwrap();
    s.write(|c| Ok(c.execute("UPDATE state_meta SET value = value", [])?))
        .unwrap();
}

// ---- test_fts_*.py ------------------------------------------------------------------------------------

#[test]
fn fts_update_of_triggers_are_narrowed_and_status_updates_skip_them() {
    let (_d, s) = fresh();
    let update_trigger: String = raw(&s)
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'messages_fts_update'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        update_trigger.contains("AFTER UPDATE OF content, tool_name, tool_calls, role"),
        "{update_trigger}"
    );
    session(&s, "s", "cli");
    append(&s, "s", json!({"role": "user", "content": "status only"}));
    raw(&s)
        .execute("UPDATE messages SET active = 0, compacted = 1", [])
        .unwrap();
    fts_integrity(&s);
    assert_eq!(
        s.search_messages(&SearchQuery {
            query: "status".into(),
            ..Default::default()
        })
        .unwrap()
        .len(),
        1
    );
}

#[test]
fn tool_rows_bound_fts_content_but_explicit_tool_search_is_complete() {
    let (_d, s) = fresh();
    session(&s, "session", "cli");
    let long = |head: &str, tail: &str| format!("{head} {} {tail}", "filler ".repeat(2000));
    let tool_id = append(
        &s,
        "session",
        json!({"role": "tool", "content": long("indexed-prefix-token", "tool-tail-token"), "tool_name": "terminal"}),
    );
    let user_id = append(
        &s,
        "session",
        json!({"role": "user", "content": long("user-prefix-token", "user-tail-token")}),
    );
    let q = |text: &str| SearchQuery {
        query: text.into(),
        ..Default::default()
    };
    assert_eq!(
        ids(&s.search_messages(&q("indexed-prefix-token")).unwrap()),
        [tool_id]
    );
    assert!(s.search_messages(&q("tool-tail-token")).unwrap().is_empty());
    assert_eq!(
        ids(&s
            .search_messages(&SearchQuery {
                role_filter: Some(vec!["tool".into()]),
                ..q("tool-tail-token")
            })
            .unwrap()),
        [tool_id]
    );
    assert_eq!(
        ids(&s.search_messages(&q("user-tail-token")).unwrap()),
        [user_id]
    );
    // A role change switches between bounded and full indexing without corrupting the index.
    raw(&s)
        .execute("UPDATE messages SET role = 'user' WHERE id = ?", [tool_id])
        .unwrap();
    fts_integrity(&s);
    assert_eq!(
        ids(&s.search_messages(&q("tool-tail-token")).unwrap()),
        [tool_id]
    );
}

#[test]
fn trigram_indexes_conversations_but_not_cron_or_subagent_rows() {
    let (_d, s) = fresh();
    session(&s, "chat", "cli");
    session(&s, "cron", "cron");
    session(&s, "sub", "subagent");
    s.create_session(&hermes_state::NewSession {
        id: "delegate".into(),
        source: "telegram".into(),
        model_config: Some(rec(json!({"_delegate_from": "chat"}))),
        ..Default::default()
    })
    .unwrap();
    for sid in ["chat", "cron", "sub", "delegate"] {
        append(
            &s,
            sid,
            json!({"role": "user", "content": format!("{sid} 记忆断裂问题 standupword")}),
        );
    }
    append(
        &s,
        "chat",
        json!({"role": "tool", "content": "tool 记忆断裂问题", "tool_name": "x"}),
    );
    assert_eq!(
        trigram_rows(&s),
        1,
        "only the chat's non-tool row is trigram-indexed"
    );
    let q = |text: &str| SearchQuery {
        query: text.into(),
        ..Default::default()
    };
    // Every row stays searchable through the standard index ...
    assert_eq!(s.search_messages(&q("standupword")).unwrap().len(), 4);
    // ... CJK goes through the trigram index (chat only) unless the filter wants excluded rows (LIKE).
    assert_eq!(
        strs(&s.search_messages(&q("记忆断裂")).unwrap(), "session_id"),
        ["chat"]
    );
    let cron = s
        .search_messages(&SearchQuery {
            source_filter: Some(vec!["cron".into()]),
            ..q("记忆断裂")
        })
        .unwrap();
    assert_eq!(strs(&cron, "session_id"), ["cron"]);
    // Updating and deleting unindexed rows keeps the external-content indexes consistent.
    raw(&s)
        .execute(
            "UPDATE messages SET content = 'changed' WHERE session_id IN ('cron', 'sub')",
            [],
        )
        .unwrap();
    raw(&s)
        .execute("DELETE FROM messages WHERE session_id = 'delegate'", [])
        .unwrap();
    fts_integrity(&s);
}

#[test]
fn transcript_revision_moves_on_display_rewrites() {
    let (_d, s) = fresh();
    session(&s, "s", "cli");
    let id = append(&s, "s", json!({"role": "assistant", "content": "answer"}));
    let before = col(&s, "s", "transcript_revision").as_i64().unwrap();
    raw(&s)
        .execute(
            "UPDATE messages SET display_metadata = '{\"reactions\": []}' WHERE id = ?",
            [id],
        )
        .unwrap();
    raw(&s)
        .execute(
            "UPDATE messages SET content = 'rewritten' WHERE id = ?",
            [id],
        )
        .unwrap();
    assert_eq!(
        col(&s, "s", "transcript_revision").as_i64().unwrap(),
        before + 2
    );
}

#[test]
fn open_drops_the_retired_cjk_index_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let p = copy_fixture(dir.path());
    let c = Connection::open(&p).unwrap();
    // The retired index's trigger names a table/tokenizer this runtime cannot load.
    c.execute_batch(
        "CREATE TRIGGER messages_fts_cjk_insert AFTER INSERT ON messages BEGIN
           INSERT INTO messages_fts_cjk(rowid, content) VALUES (new.id, new.content);
         END;",
    )
    .unwrap();
    assert!(c.execute("INSERT INTO messages (session_id, role, content, timestamp) VALUES ('20260101_000000_aaaaaa', 'user', 'x', 1.0)", []).is_err());
    drop(c);
    let s = Store::open(&p, OpenOptions::default()).unwrap();
    append(
        &s,
        "20260101_000000_aaaaaa",
        json!({"role": "user", "content": "after retirement"}),
    );
    let left: i64 = raw(&s)
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'messages_fts_cjk%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
}

// ---- housekeeping: delete guard and ledger consistency ------------------------------------------------

fn admit(s: &Store, sid: &str, admission: &str, status: &str) {
    raw(s)
        .execute(
            "INSERT INTO session_admissions (admission_id, request_id, principal_id, target_session_id, lineage_json, \
             payload_json, payload_digest, intent, status, outcome) VALUES (?, 'r', 'human', ?, '[]', '{}', 'd', 'queue', ?, ?)",
            rusqlite::params![admission, sid, status, (status == "terminal").then_some("completed")],
        )
        .unwrap();
}

fn older_release_delete(path: &std::path::Path, sid: &str) -> rusqlite::Result<()> {
    let c = Connection::open(path)?;
    c.execute_batch("PRAGMA foreign_keys=ON; BEGIN IMMEDIATE")?;
    let res = (|| {
        c.execute(
            "UPDATE sessions SET parent_session_id = NULL WHERE parent_session_id = ?",
            [sid],
        )?;
        c.execute("DELETE FROM messages WHERE session_id = ?", [sid])?;
        c.execute("DELETE FROM sessions WHERE id = ?", [sid])?;
        c.execute_batch("COMMIT")
    })();
    if res.is_err() {
        let _ = c.execute_batch("ROLLBACK");
    }
    res
}

#[test]
fn an_older_release_delete_of_a_ledgered_session_is_refused_with_the_way_back() {
    let (_d, s) = fresh();
    session(&s, "ledgered", "cli");
    append(&s, "ledgered", json!({"role": "user", "content": "kept"}));
    admit(&s, "ledgered", "a1", "terminal");
    session(&s, "plain", "cli");
    let err = older_release_delete(s.path(), "ledgered")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("newer Hermes") && err.contains("Downgrading is unsupported"),
        "{err}"
    );
    older_release_delete(s.path(), "plain").unwrap();
    assert_eq!(
        strs(
            &s.get_messages("ledgered", &GetMessages::default()).unwrap(),
            "content"
        ),
        ["kept"]
    );
    // This release's own delete retires the ledger first and is never refused by the guard.
    assert_eq!(s.delete_session("ledgered", false).unwrap(), ["ledgered"]);
    assert!(s.get_session("ledgered").unwrap().is_none());
    let tombstone = s
        .get_meta("gateway.retired_session.v1.ledgered")
        .unwrap()
        .unwrap();
    let tombstone: serde_json::Value = serde_json::from_str(&tombstone).unwrap();
    assert_eq!(tombstone["own"], true);
}

#[test]
fn delete_refuses_live_work_and_bulk_delete_skips_it() {
    let (_d, s) = fresh();
    for sid in ["busy", "unknown", "idle"] {
        session(&s, sid, "cli");
    }
    admit(&s, "busy", "a1", "queued");
    admit(&s, "unknown", "a2", "unknown");
    assert!(matches!(
        s.delete_session("busy", false),
        Err(Error::Refused("session_busy"))
    ));
    assert!(matches!(
        s.delete_session("unknown", false),
        Err(Error::Refused("unknown_execution"))
    ));
    assert!(
        s.get_session("busy").unwrap().is_some(),
        "a refused delete changes nothing"
    );
    let (count, removed, skipped) = s
        .delete_sessions(
            &[
                "busy".into(),
                "unknown".into(),
                "idle".into(),
                "missing".into(),
            ],
            false,
            true,
        )
        .unwrap();
    assert_eq!(
        (count, removed, skipped),
        (
            1,
            vec!["idle".to_string()],
            vec!["busy".to_string(), "unknown".to_string()]
        )
    );
}

#[test]
fn delete_cascades_delegate_children_and_whole_compression_chains() {
    let (_d, s) = fresh();
    session(&s, "root", "cli");
    s.end_session("root", "compression").unwrap();
    s.create_session(&hermes_state::NewSession {
        id: "tip".into(),
        source: "cli".into(),
        parent_session_id: Some("root".into()),
        ..Default::default()
    })
    .unwrap();
    s.create_session(&hermes_state::NewSession {
        id: "worker".into(),
        source: "subagent".into(),
        parent_session_id: Some("tip".into()),
        model_config: Some(rec(json!({"_delegate_from": "tip"}))),
        ..Default::default()
    })
    .unwrap();
    append(&s, "worker", json!({"role": "user", "content": "w"}));
    let mut removed = s.delete_session("tip", true).unwrap();
    removed.sort();
    assert_eq!(removed, ["root", "tip", "worker"]);
    assert_eq!(s.message_count(None).unwrap(), 0);
}
