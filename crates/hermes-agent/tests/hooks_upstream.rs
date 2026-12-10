//! `tests/fixtures/hooks_upstream.json` (dumped from upstream @ pin) reproduced: command
//! splitting, `_evaluate_result` (all cases), entry/block parsing, stdin payload shapes, event lists.

use hermes_agent::hooks::{
    self, ShellHookSpec, SpawnResult, evaluate_result, parse_hooks, parse_single_entry,
    serialize_payload, split_command,
};
use serde_json::{Value, json};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/hooks_upstream.json")).unwrap()
}

fn spec_wire(s: &ShellHookSpec) -> Value {
    json!({"event": s.event, "command": s.command, "matcher": s.matcher.matcher, "timeout": s.timeout, "fail_closed": s.fail_closed})
}

#[test]
fn split_command_matches_upstream() {
    for c in fixture()["split"].as_array().unwrap() {
        let line = c["line"].as_str().unwrap();
        for (windows, want) in [(false, &c["posix"]), (true, &c["windows"])] {
            let got = split_command(line, windows).ok();
            assert_eq!(json!(got), *want, "{line:?} windows={windows}");
        }
        assert_eq!(c["upstream"], c["posix"], "fixture dumped on POSIX");
    }
}

#[test]
fn evaluate_matches_upstream() {
    let f = fixture();
    let cases = f["evaluate"].as_array().unwrap();
    assert_eq!(cases.len(), 224);
    for c in cases {
        let r = &c["result"];
        let res = SpawnResult {
            returncode: r["returncode"].as_i64().map(|i| i as i32),
            stdout: r["stdout"].as_str().unwrap().into(),
            stderr: r["stderr"].as_str().unwrap().into(),
            timed_out: r["timed_out"].as_bool().unwrap(),
            elapsed_seconds: r["elapsed_seconds"].as_f64().unwrap(),
            error: r["error"].as_str().map(str::to_owned),
        };
        let mut spec = ShellHookSpec::new(c["event"].as_str().unwrap(), "hook.sh");
        spec.fail_closed = c["fail_closed"].as_bool().unwrap();
        let got = evaluate_result(&spec, &res);
        assert_eq!(
            json!(got),
            c["want"],
            "{}/{} fail_closed={}",
            c["event"],
            c["name"],
            spec.fail_closed
        );
    }
}

#[test]
fn entries_match_upstream() {
    for (i, c) in fixture()["entries"].as_array().unwrap().iter().enumerate() {
        let got = parse_single_entry(c["event"].as_str().unwrap(), i, &c["raw"]);
        assert_eq!(
            got.as_ref().map(spec_wire).unwrap_or(Value::Null),
            c["spec"],
            "{c}"
        );
    }
}

#[test]
fn blocks_match_upstream() {
    for c in fixture()["blocks"].as_array().unwrap() {
        let (specs, complete) = parse_hooks(Some(&c["config"]));
        let specs: Vec<_> = specs.iter().map(spec_wire).collect();
        assert_eq!(json!(specs), c["specs"], "{}", c["config"]);
        assert_eq!(json!(complete), c["complete"], "{}", c["config"]);
    }
}

#[test]
fn payloads_match_upstream() {
    for c in fixture()["payloads"].as_array().unwrap() {
        let kwargs = c["kwargs"].as_object().unwrap();
        let got = serialize_payload(c["event"].as_str().unwrap(), kwargs, "default", "@CWD@");
        let got: Value = serde_json::from_str(&got).unwrap();
        assert_eq!(got, c["stdin"]);
        // Key order is wire order.
        let keys: Vec<_> = got.as_object().unwrap().keys().collect();
        let want: Vec<_> = c["stdin"].as_object().unwrap().keys().collect();
        assert_eq!(keys, want);
    }
}

#[test]
fn stdin_bytes_use_python_separators() {
    let kwargs = json!({"tool_name": "t", "args": {"a": [1, 2]}, "session_id": "s", "x": "ü"});
    let got = serialize_payload(
        "pre_tool_call",
        kwargs.as_object().unwrap(),
        "default",
        "/w",
    );
    assert_eq!(
        got,
        r#"{"hook_event_name": "pre_tool_call", "tool_name": "t", "tool_input": {"a": [1, 2]}, "session_id": "s", "cwd": "/w", "profile": "default", "extra": {"x": "ü", "kanban_task_id": ""}}"#
    );
}

#[test]
fn event_lists_and_constants_match_upstream() {
    let f = fixture();
    assert_eq!(json!(hooks::VALID_HOOKS), f["valid_hooks"]);
    assert_eq!(
        json!(hooks::SHELL_UNSUPPORTED_HOOKS),
        f["shell_unsupported_hooks"]
    );
    let k = &f["constants"];
    assert_eq!(
        json!(hooks::DEFAULT_TIMEOUT_SECONDS),
        k["DEFAULT_TIMEOUT_SECONDS"]
    );
    assert_eq!(json!(hooks::MAX_TIMEOUT_SECONDS), k["MAX_TIMEOUT_SECONDS"]);
    assert_eq!(json!(hooks::ALLOWLIST_FILENAME), k["ALLOWLIST_FILENAME"]);
    assert_eq!(
        json!(hooks::DEFAULT_BLOCK_MESSAGE),
        k["_DEFAULT_BLOCK_MESSAGE"]
    );
    assert_eq!(json!(hooks::BLOCK_EXIT_CODE), k["BLOCK_EXIT_CODE"]);
    assert_eq!(
        json!(hooks::STDERR_MESSAGE_LIMIT),
        k["_STDERR_MESSAGE_LIMIT"]
    );
    assert_eq!(json!(hooks::BLOCKING_EVENTS), k["_BLOCKING_EVENTS"]);
    assert_eq!(json!(hooks::TOOL_EVENTS), k["_TOOL_EVENTS"]);
}
