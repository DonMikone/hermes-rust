//! Interop smoke: hermes-rs writes a store, upstream Python reads it back with equal content and
//! recomputes the same display identities. Skipped when the upstream venv is not installed.

mod common;

use common::*;
use hermes_state::{NewSession, OpenOptions, Store};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

const PYTHON: &str = "/tmp/hermes-py/bin/python";
const UPSTREAM: &str = "/tmp/hermes-upstream";

const READER: &str = r#"
import json, sys, warnings
warnings.simplefilter("ignore")
from pathlib import Path
from persistence.sqlite._holder import StoreHolder
from persistence.sqlite.conversation._store.messages import (
    get_messages_as_conversation, _display_identity, _display_dedupe_key)
from persistence.sqlite.conversation._store.sessions import get_session
from persistence.sqlite.conversation._store.titles import get_session_title
h = StoreHolder(Path(sys.argv[1]), read_only=True)
s = get_session(h, "rs1")
conv = get_messages_as_conversation(h, "rs1")
with h._read_ctx() as conn:
    rows = conn.execute("SELECT * FROM messages WHERE session_id = 'rs1' ORDER BY id").fetchall()
    same = [r["display_identity"] is None or bytes(r["display_identity"]) == _display_identity(_display_dedupe_key(h, r))
            for r in rows]
print(json.dumps({
    "title": get_session_title(h, "rs1"), "model": s["model"], "system_prompt": s["system_prompt"],
    "message_count": s["message_count"], "tool_call_count": s["tool_call_count"],
    "conv": [{k: v for k, v in m.items() if k not in ("_db_persisted", "timestamp")} for m in conv],
    "identity_match": same,
}))
"#;

#[test]
fn python_reads_what_rust_wrote() {
    if !Path::new(PYTHON).exists() || !Path::new(UPSTREAM).join("persistence").exists() {
        eprintln!("skipped: upstream venv not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Store::open(&path, OpenOptions::default()).unwrap();
    store
        .create_session(&NewSession {
            id: "rs1".into(),
            source: "cli".into(),
            model: Some("anthropic/claude-sonnet-4".into()),
            system_prompt: Some("You are Hermes. «ünïcode»".into()),
            ..Default::default()
        })
        .unwrap();
    let mut msgs: Vec<_> = [
        json!({"role": "user", "content": "Grüße — list /work 'quoted' \"double\" \\ back\tslash 😀"}),
        json!({"role": "user", "content": [{"type": "text", "text": "look"}, {"type": "image_url", "image_url": {"url": "data:x"}}]}),
        json!({"role": "assistant", "content": "", "reasoning": "Need a listing.",
               "reasoning_details": [{"type": "reasoning.text", "text": "think", "format": "unknown"}],
               "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "terminal", "arguments": "{\"command\": \"ls\"}"}}],
               "finish_reason": "tool_calls"}),
        json!({"role": "tool", "tool_call_id": "call_1", "tool_name": "terminal", "content": "{\"output\": \"a.txt\"}"}),
        json!({"role": "assistant", "content": "Two files.", "finish_reason": "stop", "token_count": 7, "timestamp": 1.0e9}),
    ]
    .into_iter()
    .map(rec)
    .collect();
    store.append_messages_batch("rs1", &mut msgs, None).unwrap();
    store.set_session_title("rs1", Some("Interop ✓")).unwrap();
    let hashed: i64 = raw(&store)
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE display_identity IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        hashed, 5,
        "every row carries a display identity for Python to verify"
    );
    drop(store);

    let out = Command::new(PYTHON)
        .args(["-c", READER, path.to_str().unwrap()])
        .current_dir(UPSTREAM)
        .env("PYTHONPATH", UPSTREAM)
        .env("HERMES_HOME", dir.path())
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "python failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let got: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();

    assert_eq!(got["title"], "Interop ✓");
    assert_eq!(got["model"], "anthropic/claude-sonnet-4");
    assert_eq!(got["system_prompt"], "You are Hermes. «ünïcode»");
    assert_eq!(
        (got["message_count"].clone(), got["tool_call_count"].clone()),
        (json!(5), json!(1))
    );
    assert!(
        got["identity_match"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v == true),
        "{}",
        got["identity_match"]
    );

    let conv = got["conv"].as_array().unwrap();
    assert_eq!(conv.len(), 5);
    for (py, rs) in conv.iter().zip(&msgs) {
        for key in [
            "role",
            "content",
            "tool_calls",
            "tool_call_id",
            "tool_name",
            "reasoning",
            "reasoning_details",
            "finish_reason",
            "message_uid",
            "_tool_call_uids",
        ] {
            if let Some(v) = rs
                .get(key)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
            {
                assert_eq!(py.get(key), Some(v), "{key} of {rs:?}");
            }
        }
    }
    // The tool result is paired with the call's occurrence uid on the Python side too.
    assert_eq!(
        conv[3]["_tool_call_uid"],
        conv[2]["_tool_call_uids"]["call_1"]
    );
}
