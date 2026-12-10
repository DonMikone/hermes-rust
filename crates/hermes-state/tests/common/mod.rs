#![allow(dead_code)]

use hermes_state::{OpenOptions, Record, Store};
use rusqlite::Connection;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/upstream_v35.db"
);

/// A fresh store in a temp dir (dropped with the dir).
pub fn fresh() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("state.db"), OpenOptions::default()).unwrap();
    (dir, store)
}

/// A temp copy of the upstream fixture.
pub fn copy_fixture(dir: &Path) -> PathBuf {
    let p = dir.join("state.db");
    std::fs::copy(FIXTURE, &p).unwrap();
    p
}

/// A raw connection on the store file (for setup the API does not offer).
pub fn raw(store: &Store) -> Connection {
    let c = Connection::open(store.path()).unwrap();
    c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    c
}

/// A JSON object literal as a message/patch record.
pub fn rec(v: Value) -> Record {
    v.as_object().cloned().unwrap()
}

/// Create a session with only id + source.
pub fn session(store: &Store, id: &str, source: &str) {
    store
        .create_session(&hermes_state::NewSession {
            id: id.into(),
            source: source.into(),
            ..Default::default()
        })
        .unwrap();
}

/// Append a message built from a JSON literal; returns its row id.
pub fn append(store: &Store, sid: &str, v: Value) -> i64 {
    store.append_message(sid, &mut rec(v)).unwrap()
}

/// `id` of each record.
pub fn ids(rows: &[Record]) -> Vec<i64> {
    rows.iter().map(|r| r["id"].as_i64().unwrap()).collect()
}

/// String field of each record.
pub fn strs(rows: &[Record], key: &str) -> Vec<String> {
    rows.iter()
        .map(|r| r.get(key).and_then(Value::as_str).unwrap_or("").to_string())
        .collect()
}

/// One column of a session row.
pub fn col(store: &Store, sid: &str, column: &str) -> Value {
    store
        .get_session(sid)
        .unwrap()
        .unwrap()
        .get(column)
        .cloned()
        .unwrap_or(Value::Null)
}
