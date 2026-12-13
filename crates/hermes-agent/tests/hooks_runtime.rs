//! Translated Go `internal/hooks/{hooks,lifecycle}_test.go` and upstream contract tests
//! (`tests/agent/test_shell_hooks*.py`, `test_hook_output_spill.py`): parsing, consent, real
//! subprocess runs, aggregation, timeouts, tree kill, spill.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_agent::hooks::{
    Hooks, HooksOptions, PRE_TOOL_CALL_TIMEOUT_BLOCK_MESSAGE, PreToolAction, ShellHookSpec,
    SpillConfig, aggregate_pre_tool_call, allowlist_entry_for, allowlist_path, allowlisted_pairs,
    parse_hooks, parse_response, read_allowlist, record_approval, revoke, script_is_executable,
    script_mtime_iso, spill_if_oversized,
};
use hermes_core::Config;
use serde_json::{Map, Value, json};

fn script(dir: &Path, name: &str, body: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p.to_string_lossy().into_owned()
}

fn cfg(tree: Value) -> Config {
    Config { tree }
}

/// Hooks for `hooks` config, auto-accepted.
fn hooks_for(home: &Path, hooks: Value) -> Hooks {
    Hooks::from_config(
        &cfg(json!({"hooks": hooks, "hooks_auto_accept": true})),
        home,
        HooksOptions::default(),
    )
}

fn kw(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

fn lines(p: &Path) -> Vec<Value> {
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

// --- Go TestParse (upstream drift: `pre_compress` is no longer a valid event, hermes_cli/plugins.py:114) ---

#[test]
fn parse() {
    let raw = json!({
        "pre_tool_call": [
            {"command": " a.sh ", "matcher": " terminal|patch ", "timeout": 999, "failClosed": true},
            {"command": "b.sh", "timeout": "x", "fail_closed": "yes"},
            {"command": ""},
            "nope",
        ],
        "post_tool_call": [{"command": "c.sh", "fail_closed": true, "timeout": 0, "matcher": "("}],
        "pre_llm_call": [{"command": "d.sh", "matcher": "x"}],
        "pre_compress": [{"command": "f.sh"}],
        "bogus": [{"command": "e.sh"}],
        "output_spill": {"x": 1},
        "on_session_end": null,
    });
    let (got, complete) = parse_hooks(Some(&raw));
    assert!(!complete);
    assert_eq!(got.len(), 4);
    let (a, b, c, d) = (&got[0], &got[1], &got[2], &got[3]);
    assert_eq!(
        (
            a.command.as_str(),
            a.matcher.matcher.as_deref(),
            a.timeout,
            a.fail_closed
        ),
        ("a.sh", Some("terminal|patch"), 300, true)
    );
    assert_eq!((b.timeout, b.fail_closed), (60, false));
    assert_eq!(
        (
            c.event.as_str(),
            c.fail_closed,
            c.timeout,
            c.matcher.matcher.as_deref()
        ),
        ("post_tool_call", false, 60, Some("("))
    );
    assert_eq!(
        (
            d.event.as_str(),
            d.command.as_str(),
            d.matcher.matcher.as_deref()
        ),
        ("pre_llm_call", "d.sh", None)
    );
    assert!(a.matcher.matches_tool(Some("patch")) && !a.matcher.matches_tool(Some("patch2")));
    assert!(!a.matcher.matches_tool(Some("read_file")) && !a.matcher.matches_tool(None));
    // Invalid regex → literal equality.
    assert!(c.matcher.matches_tool(Some("(")) && !c.matcher.matches_tool(Some("x")));
    let (none, ok) = parse_hooks(Some(&json!("not a map")));
    assert!(none.is_empty() && !ok);
    assert!(parse_hooks(None).0.is_empty() && parse_hooks(None).1);
}

#[test]
fn matcher_whitespace_and_alternation() {
    let (s, _) = parse_hooks(Some(&json!({"pre_tool_call": [
        {"command": "x", "matcher": "  terminal"},
        {"command": "y", "matcher": "   "},
        {"command": "z", "matcher": "terminal|read_file"},
    ]})));
    assert_eq!(s[0].matcher.matcher.as_deref(), Some("terminal"));
    assert!(s[0].matcher.matches_tool(Some("terminal")));
    assert_eq!(s[1].matcher.matcher, None);
    assert!(s[1].matcher.matches_tool(Some("anything")));
    assert!(
        s[2].matcher.matches_tool(Some("read_file"))
            && !s[2].matcher.matches_tool(Some("write_file"))
    );
}

#[test]
fn python_only_event_refused_without_marking_incomplete() {
    let (s, complete) = parse_hooks(Some(
        &json!({"transform_api_error_classification": [{"command": "x"}]}),
    ));
    assert!(s.is_empty() && complete);
}

#[test]
fn parse_response_dialects() {
    assert_eq!(
        parse_response("pre_tool_call", r#"{"decision": "block", "reason": "no"}"#),
        Some(json!({"action": "block", "message": "no"}))
    );
    assert_eq!(parse_response("pre_tool_call", "  "), None);
    assert_eq!(
        parse_response("pre_tool_call", r#"{"decision": "approve"}"#),
        None,
        "CC approve = auto-allow, not the gate"
    );
    assert_eq!(
        parse_response(
            "pre_verify",
            r#"{"action": "Continue", "message": " more "}"#
        ),
        Some(json!({"action": "continue", "message": "more"}))
    );
    assert_eq!(
        parse_response("post_llm_call", r#"{"context": " c "}"#),
        Some(json!({"context": " c "}))
    );
    assert_eq!(
        parse_response("post_llm_call", r#"{"action": "block", "message": "m"}"#),
        None,
        "observers cannot block"
    );
    assert_eq!(
        parse_response("pre_llm_call", r#"{"action": "block", "message": "stop"}"#),
        Some(json!({"action": "block", "message": "stop"}))
    );
}

// --- Go TestConsent + upstream consent contract ---

#[test]
fn consent_allowlist_reading() {
    let dir = tempfile::tempdir().unwrap();
    assert!(allowlisted_pairs(dir.path()).is_empty());
    assert!(read_allowlist(dir.path()).1, "missing file is readable");
    let body = "\u{FEFF}{\"approvals\":[{\"event\":\"pre_tool_call\",\"command\":\"a.sh\"},\"junk\",{\"event\":\"post_tool_call\"}],\"keep\":1}";
    std::fs::write(allowlist_path(dir.path()), body).unwrap();
    let pairs = allowlisted_pairs(dir.path());
    assert!(pairs.contains(&("pre_tool_call".into(), "a.sh".into())));
    assert_eq!(pairs.len(), 1);
    std::fs::write(allowlist_path(dir.path()), "{broken").unwrap();
    assert!(!read_allowlist(dir.path()).1);
    std::fs::write(allowlist_path(dir.path()), r#"{"approvals": 5}"#).unwrap();
    assert!(!read_allowlist(dir.path()).1);
}

#[test]
fn record_approval_keeps_unknown_keys_sorted_private_and_replaces_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let s = script(dir.path(), "h.sh", "exit 0");
    std::fs::write(
        allowlist_path(dir.path()),
        r#"{"zeta": {"b": 1, "a": 2}, "approvals": []}"#,
    )
    .unwrap();
    record_approval(dir.path(), "pre_tool_call", &s);
    record_approval(dir.path(), "pre_tool_call", &s);
    let text = std::fs::read_to_string(allowlist_path(dir.path())).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["approvals"].as_array().unwrap().len(),
        1,
        "duplicate approval replaced"
    );
    let e = &v["approvals"][0];
    assert!(e["approved_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        e["script_mtime_at_approval"].as_str(),
        script_mtime_iso(&s).as_deref()
    );
    assert!(
        text.starts_with("{\n  \"approvals\": [\n    {\n      \"approved_at\""),
        "sorted keys, indent 2: {text}"
    );
    assert!(text.contains("\"zeta\": {\n    \"a\": 2,\n    \"b\": 1\n  }"));
    let mode = std::fs::metadata(allowlist_path(dir.path()))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    assert!(allowlist_entry_for(dir.path(), "pre_tool_call", &s).is_some());
    assert_eq!(revoke(dir.path(), &s).unwrap(), 1);
    assert!(allowlist_entry_for(dir.path(), "pre_tool_call", &s).is_none());
}

#[test]
fn tilde_script_mtime_and_executable_checks() {
    let dir = tempfile::tempdir().unwrap();
    let s = script(dir.path(), "x.py", "exit 0");
    assert!(
        script_mtime_iso(&format!("python3 {s} --flag")).is_some(),
        "script token picked by extension"
    );
    assert!(script_mtime_iso("/no/such/hook.sh").is_none());
    assert!(script_is_executable(&s));
    std::fs::set_permissions(&s, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!script_is_executable(&s), "bare script needs X_OK");
    assert!(
        script_is_executable(&format!("python3 {s}")),
        "interpreter-prefixed needs R_OK only"
    );
}

#[test]
fn unconsented_hooks_are_skipped_without_tty_or_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let c = cfg(json!({"hooks": {"on_session_start": [{"command": "x.sh"}]}}));
    let h = Hooks::from_config(
        &c,
        dir.path(),
        HooksOptions {
            interactive: false,
            ..Default::default()
        },
    );
    assert!(h.is_empty());
    assert!(
        !allowlist_path(dir.path()).exists(),
        "never written without consent"
    );
    // Subsequent use: an allowlisted pair registers without prompting.
    record_approval(dir.path(), "on_session_start", "x.sh");
    assert!(Hooks::from_config(&c, dir.path(), HooksOptions::default()).has("on_session_start"));
}

#[test]
fn opt_ins_record_approval() {
    for (auto, accepted) in [
        (json!(true), true),
        (json!("YES"), true),
        (json!(null), false),
        (json!(1), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(
            json!({"hooks": {"on_session_start": [{"command": "x.sh"}]}, "hooks_auto_accept": auto}),
        );
        let h = Hooks::from_config(&c, dir.path(), HooksOptions::default());
        assert_eq!(h.has("on_session_start"), accepted, "{auto}");
        assert_eq!(allowlisted_pairs(dir.path()).len(), usize::from(accepted));
    }
    let dir = tempfile::tempdir().unwrap();
    let c = cfg(json!({"hooks": {"pre_tool_call": [{"command": "y.sh"}]}}));
    let h = Hooks::from_config(
        &c,
        dir.path(),
        HooksOptions {
            accept_hooks: true,
            ..Default::default()
        },
    );
    assert!(h.has("pre_tool_call") && !h.has("post_tool_call"));
}

#[test]
fn double_registration_once_but_matchers_separate() {
    let dir = tempfile::tempdir().unwrap();
    let h = hooks_for(
        dir.path(),
        json!({"pre_tool_call": [
            {"command": "a.sh"}, {"command": "a.sh"},
            {"command": "a.sh", "matcher": "terminal"}, {"command": "a.sh", "matcher": "patch"},
        ]}),
    );
    assert_eq!(h.shell_specs().len(), 3);
}

#[test]
fn sync_registers_new_and_unregisters_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let c = cfg(json!({"hooks": {"on_session_start": [{"command": "a.sh"}, {"command": "b.sh"}]}}));
    record_approval(dir.path(), "on_session_start", "a.sh");
    let h = Hooks::from_config(&c, dir.path(), HooksOptions::default());
    assert_eq!(h.shell_specs().len(), 1);
    record_approval(dir.path(), "on_session_start", "b.sh");
    h.sync_from_config(&c);
    assert_eq!(h.shell_specs().len(), 2);
    revoke(dir.path(), "a.sh").unwrap();
    h.sync_from_config(&c);
    assert_eq!(
        h.shell_specs()
            .iter()
            .map(|s| s.command.as_str())
            .collect::<Vec<_>>(),
        ["b.sh"]
    );
    // A malformed entry suspends removal; an empty config changes nothing.
    let broken = cfg(json!({"hooks": {"on_session_start": [{"bad": 1}]}}));
    h.sync_from_config(&broken);
    assert_eq!(h.shell_specs().len(), 1);
    h.sync_from_config(&cfg(json!({})));
    assert_eq!(h.shell_specs().len(), 1);
    // Removed from config → unregistered.
    h.sync_from_config(&cfg(json!({"hooks": {}})));
    assert!(h.is_empty());
}

#[test]
fn concurrent_allowlist_writes_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
    let threads: Vec<_> = (0..16)
        .map(|i| {
            let home = home.clone();
            std::thread::spawn(move || {
                for j in 0..5 {
                    record_approval(&home, "pre_tool_call", &format!("hook-{i}-{j}.sh"));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(allowlisted_pairs(&home).len(), 80);
}

/// Rust and upstream Python append concurrently under the shared flock.
#[test]
fn concurrent_allowlist_writes_interoperate_with_python() {
    let py = Path::new("/tmp/hermes-py/bin/python");
    let upstream = Path::new("/tmp/hermes-upstream");
    if !py.exists() || !upstream.exists() {
        eprintln!("skipped: upstream venv not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
    let child = std::process::Command::new(py)
        .current_dir(upstream)
        .env("HERMES_HOME", &home)
        .args(["-c", "from agent.shell_hooks import _record_approval\nfor i in range(40): _record_approval('post_tool_call', f'py-{i}.sh')"])
        .spawn()
        .unwrap();
    for i in 0..40 {
        record_approval(&home, "pre_tool_call", &format!("rs-{i}.sh"));
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(allowlisted_pairs(&home).len(), 80);
}

// --- Go TestWrapPayloadsAndModify / TestWrapBlocks, upstream aggregation contract ---

#[tokio::test]
async fn payloads_delivered_and_modify_merged() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("p.jsonl");
    let rec = script(
        dir.path(),
        "rec.sh",
        &format!("cat >> {}; echo >> {}", log.display(), log.display()),
    );
    let modify = script(
        dir.path(),
        "mod.sh",
        r#"cat >/dev/null; echo '{"action":"modify","args":{"command":"ls"}}'"#,
    );
    let modify_cc = script(
        dir.path(),
        "mod2.sh",
        r#"cat >/dev/null; echo '{"decision":"modify","tool_input":{"extra":1}}'"#,
    );
    let h = hooks_for(
        dir.path(),
        json!({
            "pre_tool_call": [{"command": modify}, {"command": rec}, {"command": modify_cc}],
            "post_tool_call": [{"command": rec, "matcher": "terminal"}, {"command": rec, "matcher": "other"}],
        }),
    );
    let d = h
        .pre_tool_call(kw(json!({"tool_name": "terminal", "args": {"command": "rm -rf /", "timeout": 5}, "task_id": "", "session_id": "s1", "tool_call_id": "c1"})))
        .await;
    assert_eq!(d.action, PreToolAction::None);
    assert_eq!(
        Value::Object(d.modified_args.unwrap()),
        json!({"command": "ls", "timeout": 5, "extra": 1})
    );
    h.fire("post_tool_call", kw(json!({"tool_name": "terminal", "args": {"command": "ls"}, "session_id": "s1", "result": "<b>done</b>"}))).await;
    let p = lines(&log);
    assert_eq!(p.len(), 2, "matcher filters the second post hook");
    assert_eq!(
        p[0],
        json!({"hook_event_name": "pre_tool_call", "tool_name": "terminal", "tool_input": {"command": "rm -rf /", "timeout": 5},
               "session_id": "s1", "cwd": std::env::current_dir().unwrap().to_string_lossy(), "profile": p[0]["profile"],
               "extra": {"task_id": "", "tool_call_id": "c1", "telemetry_schema_version": "hermes.observer.v1", "kanban_task_id": ""}})
    );
    assert_eq!(p[1]["extra"]["result"], "<b>done</b>");
    assert_eq!(p[1]["hook_event_name"], "post_tool_call");
}

#[tokio::test]
async fn blocks_and_timeouts() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let block = script(
        d,
        "block.sh",
        "cat >/dev/null; echo 'no shell today' >&2; exit 2",
    );
    let approve = script(
        d,
        "approve.sh",
        r#"cat >/dev/null; echo '{"action":"approve","message":"check","rule_key":" k "}'"#,
    );
    let sleep = script(d, "sleep.sh", "sleep 5");
    let call = || kw(json!({"tool_name": "terminal", "args": {}}));
    let run = |hooks: Value| {
        let h = hooks_for(d, json!({"pre_tool_call": hooks}));
        async move { h.pre_tool_call(call()).await.action }
    };
    assert_eq!(
        run(json!([{"command": block}])).await,
        PreToolAction::Block("no shell today".into())
    );
    assert_eq!(
        run(json!([{"command": approve}, {"command": block}])).await,
        PreToolAction::Block("no shell today".into()),
        "block wins over an earlier approve"
    );
    assert_eq!(
        run(json!([{"command": approve}])).await,
        PreToolAction::Approve {
            message: Some("check".into()),
            rule_key: Some("k".into())
        }
    );
    assert_eq!(
        run(json!([{"command": sleep, "timeout": 1}])).await,
        PreToolAction::None,
        "timeout fails open"
    );
    assert_eq!(
        run(json!([{"command": sleep, "timeout": 1, "fail_closed": true}])).await,
        PreToolAction::Block(format!("hook {sleep} failed closed: timed out after 1s"))
    );
    assert_eq!(
        run(json!([{"command": "hermes-rs-no-such-hook", "fail_closed": true}])).await,
        PreToolAction::Block("hook hermes-rs-no-such-hook failed closed: command not found".into())
    );
    assert_eq!(
        run(json!([{"command": "hermes-rs-no-such-hook"}])).await,
        PreToolAction::None,
        "missing command fails open"
    );
    assert_eq!(
        run(json!([{"command": block, "matcher": "patch"}])).await,
        PreToolAction::None,
        "other tool"
    );
    let crash = script(d, "crash.sh", "kill -9 $$");
    assert_eq!(
        run(json!([{"command": crash, "fail_closed": true}])).await,
        PreToolAction::Block(format!(
            "hook {crash} failed closed: hook exited -9 with no directive"
        ))
    );
}

#[tokio::test]
async fn exit_2_on_observer_event_does_not_block() {
    let dir = tempfile::tempdir().unwrap();
    let block = script(dir.path(), "b.sh", "echo nope >&2; exit 2");
    let h = hooks_for(dir.path(), json!({"post_tool_call": [{"command": block}]}));
    assert!(
        h.fire("post_tool_call", kw(json!({"tool_name": "x"})))
            .await
            .is_empty()
    );
}

#[test]
fn aggregation_precedence() {
    let r = |v: Value| v.as_array().unwrap().clone();
    let orig = Some(kw(json!({"a": 1, "b": 2})));
    let d = aggregate_pre_tool_call(
        r(json!([
            {"action": "modify", "args": {"a": 9}},
            {"action": "approve", "message": "first"},
            {"action": "block"},
            {"action": "approve", "message": "second"},
            {"action": "modify", "args": {"c": 3}},
        ])),
        orig.clone(),
    );
    assert_eq!(
        d.action,
        PreToolAction::Approve {
            message: Some("first".into()),
            rule_key: None
        },
        "block without message ignored"
    );
    assert_eq!(
        Value::Object(d.modified_args.unwrap()),
        json!({"a": 9, "b": 2, "c": 3})
    );
    let d = aggregate_pre_tool_call(
        r(json!([{"action": "modify", "args": {}}, {"action": "block", "message": "m"}])),
        orig,
    );
    assert_eq!(
        (d.action, d.modified_args),
        (PreToolAction::Block("m".into()), None)
    );
}

#[tokio::test]
async fn dispatcher_timeout_blocks_pre_tool_call_and_suppresses() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("runs");
    let slow = script(
        dir.path(),
        "slow.sh",
        &format!("echo x >> {}; sleep 3", marker.display()),
    );
    let c = cfg(
        json!({"hooks": {"pre_tool_call": [{"command": slow}], "post_tool_call": [{"command": slow}]},
                       "hooks_auto_accept": true, "plugins": {"hook_callback_timeout": 0.3}}),
    );
    let h = Hooks::from_config(&c, dir.path(), HooksOptions::default());
    let call = |id: &str| kw(json!({"tool_name": "t", "args": {}, "tool_call_id": id}));
    assert_eq!(
        h.pre_tool_call(call("1")).await.action,
        PreToolAction::Block(PRE_TOOL_CALL_TIMEOUT_BLOCK_MESSAGE.into())
    );
    // Suppressed for 60 s: skipped (fail closed) without spawning.
    assert_eq!(
        h.pre_tool_call(call("2")).await.action,
        PreToolAction::Block(PRE_TOOL_CALL_TIMEOUT_BLOCK_MESSAGE.into())
    );
    assert!(
        h.fire("post_tool_call", call("3")).await.is_empty(),
        "observer timeout just skips"
    );
    // Both abandoned workers still ran (process start can be slow on a loaded macOS runner).
    let runs = || {
        std::fs::read_to_string(&marker)
            .map(|t| t.lines().count())
            .unwrap_or(0)
    };
    for _ in 0..50 {
        if runs() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(runs(), 2);
}

#[tokio::test]
async fn subagent_stop_runs_on_the_caller_without_dispatcher_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let slow = script(
        dir.path(),
        "slow.sh",
        r#"cat >/dev/null; sleep 0.6; echo '{"context":"done"}'"#,
    );
    let c = cfg(
        json!({"hooks": {"subagent_stop": [{"command": slow}]}, "hooks_auto_accept": true, "plugins": {"hook_callback_timeout": 0.2}}),
    );
    let h = Hooks::from_config(&c, dir.path(), HooksOptions::default());
    assert_eq!(
        h.fire("subagent_stop", kw(json!({"parent_session_id": "p"})))
            .await,
        vec![json!({"context": "done"})]
    );
}

// --- Go lifecycle_test: pre_llm_call context joining, observer payloads ---

#[tokio::test]
async fn pre_llm_call_context_and_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let ctx = |n: &str, v: &str| {
        script(
            d,
            n,
            &format!(r#"cat >/dev/null; echo '{{"context":"{v}"}}'"#),
        )
    };
    let (first, second) = (ctx("c1.sh", "first"), ctx("c2.sh", "second"));
    let block = script(
        d,
        "b.sh",
        r#"cat >/dev/null; echo '{"decision":"block","reason":" veto "}'"#,
    );
    let h = hooks_for(
        d,
        json!({"pre_llm_call": [{"command": first}, {"command": block}, {"command": second}]}),
    );
    let out = h
        .pre_llm_call(kw(
            json!({"session_id": "s1", "user_message": "hi", "conversation_history": []}),
        ))
        .await;
    assert_eq!(out.context, "first\n\nsecond");
    assert_eq!(out.blocks, ["veto"]);
}

#[tokio::test]
async fn observer_payload_shape_for_lifecycle_events() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("p.jsonl");
    let rec = script(
        dir.path(),
        "rec.sh",
        &format!("cat >> {}; echo >> {}", log.display(), log.display()),
    );
    let h = hooks_for(
        dir.path(),
        json!({"on_session_start": [{"command": rec}], "subagent_start": [{"command": rec}]}),
    );
    h.fire(
        "on_session_start",
        kw(json!({"session_id": "s1", "model": "m1", "platform": "cli"})),
    )
    .await;
    h.fire("subagent_start", kw(json!({"parent_session_id": "parent", "parent_turn_id": "", "child_session_id": "child"}))).await;
    let p = lines(&log);
    assert_eq!(p[0]["tool_name"], Value::Null);
    assert_eq!(
        p[0]["extra"],
        json!({"model": "m1", "platform": "cli", "telemetry_schema_version": "hermes.observer.v1", "kanban_task_id": ""})
    );
    assert_eq!(
        p[1]["session_id"], "parent",
        "parent_session_id fills session_id"
    );
    assert_eq!(p[1]["extra"]["child_session_id"], "child");
}

#[tokio::test]
async fn hook_child_sees_routed_home() {
    let dir = tempfile::tempdir().unwrap();
    let s = script(
        dir.path(),
        "env.sh",
        r#"cat >/dev/null; printf '{"context":"%s"}' "$HERMES_HOME""#,
    );
    let h = hooks_for(dir.path(), json!({"post_llm_call": [{"command": s}]}));
    let out = h.fire("post_llm_call", Map::new()).await;
    assert_eq!(out, vec![json!({"context": dir.path().to_string_lossy()})]);
}

#[tokio::test]
async fn run_once_reflects_production_path() {
    let dir = tempfile::tempdir().unwrap();
    let s = script(dir.path(), "b.sh", "exit 2");
    let h = hooks_for(dir.path(), json!({}));
    let (r, parsed) = h
        .run_once(&ShellHookSpec::new("pre_tool_call", &s), &Map::new())
        .await;
    assert_eq!(r.returncode, Some(2));
    assert_eq!(
        parsed,
        Some(json!({"action": "block", "message": "Blocked by shell hook."}))
    );
}

// --- tree kill (test_shell_hooks_tree_kill.py) ---

fn alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .unwrap()
        .success()
}

#[tokio::test]
async fn timeout_kills_descendants_and_hook_leads_own_group() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let s = script(
        dir.path(),
        "tree.sh",
        &format!(
            "sleep 30 >/dev/null 2>&1 & echo $! > {}; ps -o pgid= -p $$ >> {}; wait",
            pidfile.display(),
            pidfile.display()
        ),
    );
    let mut spec = ShellHookSpec::new("post_tool_call", &s);
    spec.timeout = 3; // generous: a freshly written script's first exec can be slow on macOS
    let r = hermes_agent::hooks::spawn(&spec, "{}", dir.path(), false).await;
    assert!(r.timed_out && r.returncode.is_none());
    let text = std::fs::read_to_string(&pidfile).unwrap();
    let mut it = text.split_whitespace();
    let grandchild: i32 = it.next().unwrap().parse().unwrap();
    let pgid: i32 = it.next().unwrap().parse().unwrap();
    assert_ne!(
        pgid,
        std::process::id() as i32,
        "hook leads its own process group"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!alive(grandchild), "descendant killed with the group");
}

#[tokio::test]
async fn successful_hook_preserves_detached_helpers() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let s = script(
        dir.path(),
        "det.sh",
        &format!(
            "sleep 5 >/dev/null 2>&1 </dev/null & echo $! > {}",
            pidfile.display()
        ),
    );
    let r = hermes_agent::hooks::spawn(
        &ShellHookSpec::new("post_tool_call", &s),
        "{}",
        dir.path(),
        false,
    )
    .await;
    assert_eq!(r.returncode, Some(0));
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(pid));
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
}

#[tokio::test]
async fn spawn_errors() {
    let dir = tempfile::tempdir().unwrap();
    let r = hermes_agent::hooks::spawn(
        &ShellHookSpec::new("x", "'unterminated"),
        "",
        dir.path(),
        false,
    )
    .await;
    assert_eq!(
        r.error.as_deref(),
        Some("command ''unterminated' cannot be parsed: No closing quotation")
    );
    let plain = dir.path().join("plain.sh");
    std::fs::write(&plain, "echo").unwrap();
    let r = hermes_agent::hooks::spawn(
        &ShellHookSpec::new("x", plain.to_str().unwrap()),
        "",
        dir.path(),
        false,
    )
    .await;
    assert_eq!(r.error.as_deref(), Some("command not executable"));
}

#[tokio::test]
async fn multiplex_scrubs_secrets_from_hook_env() {
    // SAFETY: a name no other test reads.
    unsafe { std::env::set_var("HERMES_BRIDGED_SCRUBTEST", "leak") };
    let dir = tempfile::tempdir().unwrap();
    let s = script(
        dir.path(),
        "env.sh",
        "echo \"v=${HERMES_BRIDGED_SCRUBTEST}\"",
    );
    let spec = ShellHookSpec::new("post_tool_call", &s);
    let open = hermes_agent::hooks::spawn(&spec, "{}", dir.path(), false).await;
    let scrubbed = hermes_agent::hooks::spawn(&spec, "{}", dir.path(), true).await;
    assert_eq!(open.stdout.trim(), "v=leak");
    assert_eq!(scrubbed.stdout.trim(), "v=");
}

// --- spill (test_hook_output_spill.py) ---

#[test]
fn spill_config_defaults_and_coercion() {
    assert_eq!(SpillConfig::from_tree(&json!({})), SpillConfig::default());
    let c = SpillConfig::from_tree(
        &json!({"hooks": {"output_spill": {"enabled": 0, "max_chars": "0", "preview_head": "7", "preview_tail": -1, "directory": 5}}}),
    );
    assert_eq!(
        c,
        SpillConfig {
            enabled: false,
            max_chars: 10_000,
            preview_head: 7,
            preview_tail: 500,
            directory: None
        }
    );
}

#[test]
fn spill_under_cap_unchanged_and_oversized_preview() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = SpillConfig {
        max_chars: 10,
        preview_head: 3,
        preview_tail: 2,
        ..SpillConfig::default()
    };
    assert_eq!(spill_if_oversized("", dir.path(), None, "hook", &cfg), "");
    assert_eq!(
        spill_if_oversized("short", dir.path(), None, "hook", &cfg),
        "short"
    );
    let text = "abcdefghijklmnopqrstuvwxyz".repeat(500);
    let out = spill_if_oversized(&text, dir.path(), Some("a/../b"), "plugin hook", &cfg);
    let sdir: PathBuf = dir.path().join("hook_outputs").join("a___b");
    let files: Vec<_> = std::fs::read_dir(&sdir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(
        std::fs::read_to_string(&files[0]).unwrap(),
        format!("{text}\n")
    );
    assert_eq!(
        std::fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&sdir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        out,
        format!(
            "[plugin hook output truncated — 13,000 chars; full content saved to {}]\n--- head ---\nabc\n--- tail ---\nyz",
            files[0].display()
        )
    );
    let disabled = SpillConfig {
        enabled: false,
        ..cfg
    };
    assert_eq!(
        spill_if_oversized(&text, dir.path(), None, "hook", &disabled),
        text
    );
}
