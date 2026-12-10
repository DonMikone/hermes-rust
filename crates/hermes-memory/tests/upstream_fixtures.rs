//! Go `internal/tools/memory/memory_test.go::TestMatchesUpstream`, byte-exact against
//! `tests/fixtures/{cases,upstream}.json` dumped from upstream by `tools/fixtures/dump_memory.py`.

use hermes_memory::threat::{Scope, first_threat_message};
use hermes_memory::{Memory, MemoryConfig, NoGate, tool};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn matches_upstream() {
    let cases = fixture("cases.json");
    let want = fixture("upstream.json");
    let home = tempfile::tempdir().unwrap();
    let mut memory = Memory::open(home.path(), &MemoryConfig::default()).unwrap();
    let Memory::Builtin(store) = &mut memory else {
        unreachable!()
    };
    for (i, case) in cases.as_array().unwrap().iter().enumerate() {
        let mut args = case.clone();
        // The fixture pads only a top-level content; a batch op keeps the literal.
        if args.get("content").and_then(Value::as_str) == Some("PAD") {
            args["content"] = "p".repeat(1400).into();
        }
        store.reset_consolidation_failures();
        let got = tool::memory_tool(Some(store), &args, &mut NoGate);
        assert_eq!(
            got,
            want["results"][i].as_str().unwrap(),
            "case {i}: {args}"
        );
    }
    for (name, content) in want["files"].as_object().unwrap() {
        let got = std::fs::read_to_string(home.path().join("memories").join(name)).unwrap();
        assert_eq!(got, content.as_str().unwrap(), "{name}");
    }
    let reopened = Memory::open(home.path(), &MemoryConfig::default()).unwrap();
    let want_blocks: Vec<&str> = want["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(reopened.prompt_blocks(), want_blocks);
}

#[test]
fn threat_verdicts_match_upstream() {
    let want = fixture("upstream.json");
    for t in want["threats"].as_array().unwrap() {
        let content = t["content"].as_str().unwrap();
        assert_eq!(
            first_threat_message(content, Scope::Strict).as_deref(),
            t["error"].as_str(),
            "{content}"
        );
    }
}
