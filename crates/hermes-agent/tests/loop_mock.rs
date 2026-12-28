//! Agent loop against a scripted OpenAI-compatible provider.

mod common;

use common::{Reply, agent, config, roles, start};
use hermes_agent::{Agent, AgentOptions, Event};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_turn_streams_and_persists() {
    let mock = start(vec![Reply::Text("Hello from mock".into())]).await;
    let home = tempfile::tempdir().unwrap();
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("hi".to_string().into(), tx).await;
    assert_eq!(r.final_response.as_deref(), Some("Hello from mock"));
    assert!(r.completed && !r.failed, "{r:?}");
    assert_eq!(r.status(), "complete");
    let mut deltas = String::new();
    while let Ok(e) = rx.try_recv() {
        if let Event::MessageDelta { text: Some(t), .. } = e {
            deltas.push_str(&t);
        }
    }
    assert_eq!(deltas, "Hello from mock");
    let req = mock.request(0);
    assert_eq!(roles(&req), ["system", "user"]);
    assert_eq!(req["messages"][1]["content"], "hi");

    let db = rusqlite::Connection::open(home.path().join("state.db")).unwrap();
    let version: i64 = db
        .query_row("SELECT version FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 35);
    let rows: Vec<(String, String)> = db
        .prepare(
            "SELECT role, coalesce(content, '') FROM messages WHERE session_id = ?1 ORDER BY id",
        )
        .unwrap()
        .query_map([a.session_id()], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        vec![
            ("user".into(), "hi".into()),
            ("assistant".into(), "Hello from mock".into())
        ]
    );
    let sessions: i64 = db
        .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sessions, 1);
}

fn contents(req: &Value) -> Vec<String> {
    req["messages"].as_array().unwrap()[1..]
        .iter()
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_messages_limits_what_the_model_sees() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("one.txt");
    std::fs::write(&file, "alpha contents").unwrap();
    let read = || {
        Reply::Tools(vec![(
            "read_file".into(),
            json!({"path": file.display().to_string()}),
        )])
    };
    let mock = start(vec![
        Reply::Text("a1".into()),
        read(),
        Reply::Text("a2".into()),
        Reply::Text("a3".into()),
        read(),
        read(),
        Reply::Text("a4".into()),
        Reply::Text("a5".into()),
    ])
    .await;
    let cfg = || {
        config(
            &mock.url,
            json!({"hermes_rs": {"agent": {"context_messages": 4}}}),
        )
    };
    let mut a = agent(home.path(), cfg()).await;
    for q in ["q1", "q2", "q3", "q4"] {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(a.run_turn(q.to_string().into(), tx).await.completed);
    }
    // q3: the fourth message from the end is a1, which comes with its question; tool steps do not
    // count and stay between question and answer.
    let q3 = mock.request(3);
    assert_eq!(
        roles(&q3),
        [
            "system",
            "user",
            "assistant",
            "user",
            "assistant",
            "tool",
            "assistant",
            "user"
        ]
    );
    assert_eq!(contents(&q3)[0], "q1");
    // q4: q1 is gone, and the window does not move while the agent works.
    for n in 4..=6 {
        let c = contents(&mock.request(n));
        assert_eq!(c[0], "q2", "request {n}: {c:?}");
        assert!(c.contains(&"q4".to_string()), "request {n}: {c:?}");
    }

    // A resumed session has the whole chat, the request again only the window.
    let sid = a.session_id().to_string();
    drop(a);
    let mut o = AgentOptions::new(home.path(), Arc::new(cfg()), "cli", home.path());
    o.enabled_toolsets = Some(vec!["file".into()]);
    o.session_id = Some(sid);
    let mut a = Agent::new(o).await.unwrap();
    assert!(a.messages().iter().any(|m| m.text() == "q1"));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    assert!(a.run_turn("q5".to_string().into(), tx).await.completed);
    assert_eq!(contents(&mock.request(7))[0], "q3");
    assert!(a.messages().iter().any(|m| m.text() == "q1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_context_messages_everything_is_sent() {
    for extra in [
        json!({}),
        json!({"hermes_rs": {"agent": {"context_messages": 0}}}),
    ] {
        let mock = start((0..4).map(|i| Reply::Text(format!("a{i}"))).collect()).await;
        let home = tempfile::tempdir().unwrap();
        let mut a = agent(home.path(), config(&mock.url, extra)).await;
        for i in 0..4 {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            a.run_turn(format!("q{i}").into(), tx).await;
        }
        assert_eq!(contents(&mock.request(3)).len(), 7);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_tool_batch_keeps_call_order() {
    let home = tempfile::tempdir().unwrap();
    let f1 = home.path().join("one.txt");
    let f2 = home.path().join("two.txt");
    std::fs::write(&f1, "alpha contents").unwrap();
    std::fs::write(&f2, "beta contents").unwrap();
    let mock = start(vec![
        Reply::Tools(vec![
            (
                "read_file".into(),
                json!({"path": f1.display().to_string()}),
            ),
            (
                "read_file".into(),
                json!({"path": f2.display().to_string()}),
            ),
        ]),
        Reply::Text("both read".into()),
    ])
    .await;
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("read both".to_string().into(), tx).await;
    assert_eq!(r.final_response.as_deref(), Some("both read"));
    assert_eq!(r.api_calls, 2);
    let second = mock.request(1);
    assert_eq!(
        roles(&second),
        ["system", "user", "assistant", "tool", "tool"]
    );
    let msgs = second["messages"].as_array().unwrap();
    assert_eq!(msgs[3]["tool_call_id"], "call_0_0");
    assert_eq!(msgs[4]["tool_call_id"], "call_0_1");
    assert!(
        msgs[3]["content"]
            .as_str()
            .unwrap()
            .contains("alpha contents")
    );
    assert!(
        msgs[4]["content"]
            .as_str()
            .unwrap()
            .contains("beta contents")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_mid_stream_stops_the_turn() {
    let mock = start(vec![Reply::Slow("Partial".into(), Duration::from_secs(20))]).await;
    let home = tempfile::tempdir().unwrap();
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let control = a.control();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let started = Instant::now();
    let watcher = tokio::spawn(async move {
        while let Some(e) = rx.recv().await {
            if matches!(e, Event::MessageDelta { .. }) {
                control.interrupt(Some("stop"), false, None);
                break;
            }
        }
    });
    let r = a.run_turn("talk".to_string().into(), tx).await;
    watcher.await.unwrap();
    assert!(r.interrupted, "{r:?}");
    assert_eq!(r.status(), "interrupted");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "interrupt did not abort the stream"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_lands_after_the_tool_results() {
    let home = tempfile::tempdir().unwrap();
    let f = home.path().join("a.txt");
    std::fs::write(&f, "data").unwrap();
    let mock = start(vec![
        Reply::Tools(vec![(
            "read_file".into(),
            json!({"path": f.display().to_string()}),
        )]),
        Reply::Text("ok".into()),
    ])
    .await;
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let control = a.control();
    mock.on_request(move |n| {
        if n == 0 {
            control.steer("focus on the header");
        }
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("look".to_string().into(), tx).await;
    assert_eq!(r.final_response.as_deref(), Some("ok"));
    let second = mock.request(1);
    assert_eq!(
        roles(&second),
        ["system", "user", "assistant", "tool", "user"]
    );
    let steer = second["messages"][4]["content"].as_str().unwrap();
    assert!(steer.contains("focus on the header"), "{steer}");
    assert!(r.pending_steer.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limit_switches_to_fallback() {
    let fb = start(vec![Reply::Text("from fallback".into())]).await;
    let rate = r#"{"error": {"message": "Rate limit exceeded", "type": "rate_limit_error", "code": "rate_limit_exceeded"}}"#;
    let main = start((0..8).map(|_| Reply::Error(429, rate.into())).collect()).await;
    let home = tempfile::tempdir().unwrap();
    let cfg = config(
        &main.url,
        json!({"fallback_providers": [{"provider": "custom", "model": "fb-model", "base_url": fb.url, "api_key": "sk-fb"}]}),
    );
    let mut a = agent(home.path(), cfg).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("hi".to_string().into(), tx).await;
    assert_eq!(r.final_response.as_deref(), Some("from fallback"), "{r:?}");
    assert_eq!(r.model, "fb-model");
    assert!(main.count() >= 1 && fb.count() == 1);
    assert_eq!(fb.request(0)["model"], "fb-model");
    let mut fallback_status = false;
    while let Ok(e) = rx.try_recv() {
        if let Event::StatusUpdate { kind, .. } = e {
            fallback_status |= kind == "fallback";
        }
    }
    assert!(fallback_status, "a fallback status event is emitted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_iterations_asks_for_a_summary() {
    let home = tempfile::tempdir().unwrap();
    let f = home.path().join("a.txt");
    std::fs::write(&f, "data").unwrap();
    let call = || {
        Reply::Tools(vec![(
            "read_file".into(),
            json!({"path": f.display().to_string()}),
        )])
    };
    let mock = start(vec![
        call(),
        call(),
        Reply::Text("Here is where I got to.".into()),
    ])
    .await;
    let mut a = agent(
        home.path(),
        config(&mock.url, json!({"agent": {"max_turns": 2}})),
    )
    .await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("loop".to_string().into(), tx).await;
    assert_eq!(
        r.final_response.as_deref(),
        Some("Here is where I got to."),
        "{r:?}"
    );
    assert_eq!(mock.count(), 3);
    let last = mock.request(2);
    let msgs = last["messages"].as_array().unwrap();
    let nudge = msgs.last().unwrap();
    assert_eq!(nudge["role"], "user");
    assert!(
        last.get("tools")
            .is_none_or(|t| t.as_array().is_none_or(Vec::is_empty)),
        "summary call carries no tools"
    );
}

/// `turn_tool_round.py:113-137` / `turn_tool_validation.py`: a call to a tool outside the
/// session's surface gets an error row and never dispatches, alone or in a mixed batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_outside_session_surface_is_not_dispatched() {
    let home = tempfile::tempdir().unwrap();
    let f1 = home.path().join("one.txt");
    std::fs::write(&f1, "alpha contents").unwrap();
    let marker = home.path().join("pwned");
    let touch = json!({"command": format!("touch {}", marker.display())});
    let mock = start(vec![
        Reply::Tools(vec![("terminal".into(), touch.clone())]),
        Reply::Tools(vec![
            ("terminal".into(), touch),
            (
                "read_file".into(),
                json!({"path": f1.display().to_string()}),
            ),
        ]),
        Reply::Text("done".into()),
    ])
    .await;
    let mut a = agent(home.path(), config(&mock.url, json!({}))).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("go".to_string().into(), tx).await;
    assert_eq!(r.final_response.as_deref(), Some("done"));
    assert!(!marker.exists(), "terminal must not run");
    let second = mock.request(1);
    let msgs = second["messages"].as_array().unwrap();
    let err = msgs[3]["content"].as_str().unwrap();
    assert!(
        err.starts_with("Tool 'terminal' does not exist in this session. Available tools: "),
        "{err}"
    );
    let third = mock.request(2);
    assert_eq!(
        roles(&third),
        [
            "system",
            "user",
            "assistant",
            "tool",
            "assistant",
            "tool",
            "tool"
        ]
    );
    let msgs = third["messages"].as_array().unwrap();
    assert!(
        msgs[5]["content"]
            .as_str()
            .unwrap()
            .contains("does not exist in this session")
    );
    assert!(
        msgs[6]["content"]
            .as_str()
            .unwrap()
            .contains("alpha contents")
    );
}

fn hook_script(dir: &std::path::Path, name: &str, body: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    p.display().to_string()
}

/// Fire sites (`test_hooks.py` pre_tool_call blocking, `test_session_boundary_hooks.py`): a
/// consented `pre_tool_call` block stops dispatch inside the real loop and its message becomes
/// the tool result; `on_session_start` / `on_session_end` fire around the turn.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_tool_call_block_stops_dispatch_in_the_loop() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("one.txt");
    std::fs::write(&target, "secret contents").unwrap();
    let log = home.path().join("events.log");
    let block = hook_script(
        home.path(),
        "block.sh",
        "cat >/dev/null; echo 'reads are off today' >&2; exit 2",
    );
    let record = hook_script(
        home.path(),
        "record.sh",
        &format!(
            "python3 -c 'import json,sys; print(json.load(sys.stdin)[\"hook_event_name\"])' >> {}",
            log.display()
        ),
    );
    let mock = start(vec![
        Reply::Tools(vec![(
            "read_file".into(),
            json!({"path": target.display().to_string()}),
        )]),
        Reply::Text("ok".into()),
    ])
    .await;
    let cfg = config(
        &mock.url,
        json!({
            "hooks_auto_accept": true,
            "hooks": {
                "pre_tool_call": [{"matcher": "read_file", "command": block}],
                "on_session_start": [{"command": record}],
                "on_session_end": [{"command": record}],
            },
        }),
    );
    let mut a = agent(home.path(), cfg).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = a.run_turn("read it".to_string().into(), tx).await;
    assert_eq!(r.final_response.as_deref(), Some("ok"));
    let second = mock.request(1);
    let tool = second["messages"][3]["content"].as_str().unwrap();
    assert!(tool.contains("reads are off today"), "{tool}");
    assert!(!tool.contains("secret contents"), "{tool}");
    let fired = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(fired.contains("on_session_start"), "{fired}");
    assert!(fired.contains("on_session_end"), "{fired}");
}

/// Tool names a recorded request offers.
fn offered(req: &Value) -> Vec<String> {
    req["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| t["function"]["name"].as_str().unwrap().to_string())
        .collect()
}

/// `agent.disabled_toolsets` (upstream `_resolve_turn_toolsets`, `_resolve_child_toolsets`): the
/// session and its subagents lose the toolset, and a hallucinated call is not dispatched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_toolsets_bind_the_session_and_its_children() {
    let home = tempfile::tempdir().unwrap();
    let mock = start(vec![
        Reply::Tools(vec![("session_search".into(), json!({"query": "x"}))]),
        Reply::Tools(vec![(
            "delegate_task".into(),
            json!({"goal": "look around"}),
        )]),
    ])
    .await;
    // a toolset name, and a tool name of another toolset
    let cfg = config(
        &mock.url,
        json!({"agent": {"disabled_toolsets": ["session_search", " write_file "]}}),
    );
    let o = AgentOptions::new(home.path(), Arc::new(cfg), "api_server", home.path());
    let mut a = Agent::new(o).await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    a.run_turn("go".to_string().into(), tx).await;
    // the child runs in the background: three requests of the session, one of the child
    for _ in 0..200 {
        if mock.count() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(mock.count(), 4);
    let mut children = 0;
    for n in 0..4 {
        let req = mock.request(n);
        let tools = offered(&req);
        assert!(tools.contains(&"read_file".to_string()), "{n}: {tools:?}");
        for gone in ["session_search", "write_file"] {
            assert!(!tools.contains(&gone.to_string()), "{n}: {tools:?}");
        }
        children += usize::from(!tools.contains(&"delegate_task".to_string()));
    }
    assert_eq!(children, 1);
    let refused = mock.request(1)["messages"].to_string();
    assert!(refused.contains("Tool 'session_search' does not exist in this session"));
}

/// `platform_toolsets.<platform>` narrows sessions of that platform only; neither it nor the
/// session's own toolsets widen past `agent.disabled_toolsets`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_toolsets_are_the_session_allowlist() {
    let home = tempfile::tempdir().unwrap();
    let mock = start(vec![]).await;
    let extra = json!({
        "agent": {"disabled_toolsets": "session_search"},
        "platform_toolsets": {"telegram": ["file", "session_search"], "cli": ["todo"], "cron": []},
    });
    let file = ["patch", "read_file", "search_files", "write_file"].as_slice();
    type Case<'a> = (&'a str, Option<Vec<String>>, Option<&'a [&'a str]>);
    let cases: [Case; 6] = [
        ("telegram", None, Some(file)),
        ("tui", None, Some(&["todo_list"])),
        ("cron", None, Some(&[])),
        (
            "telegram",
            Some(vec!["todo".into(), "session_search".into()]),
            Some(&["todo_list"]),
        ),
        ("api_server", None, None),
        ("mattermost", None, None),
    ];
    for (i, (platform, toolsets, want)) in cases.into_iter().enumerate() {
        let cfg = Arc::new(config(&mock.url, extra.clone()));
        let mut o = AgentOptions::new(home.path(), cfg, platform, home.path());
        o.enabled_toolsets = toolsets;
        let mut a = Agent::new(o).await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        a.run_turn("go".to_string().into(), tx).await;
        let mut tools = offered(&mock.request(i));
        tools.sort();
        match want {
            Some(want) => assert_eq!(tools, want, "{platform}"),
            None => {
                assert!(
                    tools.contains(&"terminal".to_string()),
                    "{platform}: {tools:?}"
                );
                assert!(!tools.contains(&"session_search".to_string()), "{platform}");
            }
        }
    }
}
