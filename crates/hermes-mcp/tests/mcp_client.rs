//! Translation of the Go port's `internal/tools/mcpclient/{mcpclient,reconnect,utility}_test.go`
//! against in-process fake servers. Expected values follow upstream @ b071c23b where it drifted.

mod support;

use std::collections::HashMap;
use std::time::Duration;

use hermes_mcp::{McpManager, McpTool};
use serde_json::{Value, json};
use support::*;

#[test]
fn fake_stdio_server_entry() {
    if std::env::var_os(ENV_STDIO).is_some() {
        run_stdio_server();
    }
}

struct Stdio {
    m: McpManager,
    ctl: StdioCtl,
    waits: std::sync::Arc<Waits>,
    _home: tempfile::TempDir,
}

async fn stdio_with(
    name: &str,
    opts: Opts,
    extra: Value,
    ctl: StdioCtl,
    waits: std::sync::Arc<Waits>,
) -> Stdio {
    let home = tempfile::tempdir().unwrap();
    let mut entry = stdio_entry(ctl.path(), &opts);
    if let Value::Object(extra) = extra {
        entry.as_object_mut().unwrap().extend(extra);
    }
    let m = McpManager::new(options(home.path(), &waits));
    m.discover(&config(json!({ name: entry }))).await;
    Stdio {
        m,
        ctl,
        waits,
        _home: home,
    }
}

async fn stdio(name: &str, opts: Opts, extra: Value) -> Stdio {
    stdio_with(name, opts, extra, StdioCtl::new(), Waits::new()).await
}

fn by_name(tools: Vec<McpTool>) -> HashMap<String, McpTool> {
    tools.into_iter().map(|t| (t.name.clone(), t)).collect()
}

const BASIC: &str = r#"{"tools": {"include": ["echo", "boom", "data"]}}"#;

fn basic() -> Value {
    serde_json::from_str(BASIC).unwrap()
}

// ------------------------------------------------------------------ mcpclient_test.go

#[tokio::test(flavor = "multi_thread")]
async fn tools_register_and_call() {
    let s = stdio("my-srv", Opts::default(), basic()).await;
    let ts = by_name(s.m.tools());
    assert_eq!(ts.len(), 3, "{:?}", ts.keys());
    let echo = &ts["mcp__my_srv__echo"];
    assert_eq!(echo.toolset, "mcp-my-srv");
    assert_eq!(echo.schema["description"], "Echo the text.");
    assert_eq!(
        echo.schema["parameters"],
        json!({"properties": {"text": {"description": "what to say", "nullable": true, "type": "string"}}, "required": ["text"], "type": "object"})
    );
    assert_eq!(
        ts["mcp__my_srv__boom"].schema["description"],
        "MCP tool boom from my-srv"
    );

    // upstream drift: tools/mcp/handlers.py:701 — json.dumps default separators (`", "`, `": "`).
    let out = call(&s.m, "mcp__my_srv__echo", json!({"text": "hi <b>"}))
        .await
        .unwrap();
    assert_eq!(out, r#"{"result": "echo: hi <b>"}"#);
    let err = call(&s.m, "mcp__my_srv__boom", json!({}))
        .await
        .unwrap_err();
    assert!(err.contains("bad [REDACTED]"), "{err}");
    let out = call(&s.m, "mcp__my_srv__data", json!({})).await.unwrap();
    let v = parse(&out);
    assert_eq!(v["_meta"], json!({"com.example/y": "z"}), "{out}");
    assert!(
        !out.contains("modelcontextprotocol.io/x") && !out.contains("structuredContent"),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn filter_include_exclude() {
    let s = stdio(
        "s",
        Opts::default(),
        json!({"tools": {"include": ["echo", "boom", "data"], "exclude": ["b*"]}}),
    )
    .await;
    // upstream drift: tools/mcp/handlers.py:1201 — include wins over exclude, so `boom` stays.
    assert_eq!(
        s.m.tool_names(),
        vec!["mcp__s__boom", "mcp__s__data", "mcp__s__echo"]
    );
    let s = stdio(
        "s",
        Opts::default(),
        json!({"tools": {"exclude": ["b*", "ask", "sample", "drop_me", "progress"]}}),
    )
    .await;
    assert_eq!(s.m.tool_names(), vec!["mcp__s__data", "mcp__s__echo"]);
    let s = stdio(
        "s",
        Opts::default(),
        json!({"tools": {"include": ["echo"], "exclude": ["echo"]}}),
    )
    .await;
    assert_eq!(s.m.tool_names(), vec!["mcp__s__echo"]);
    let s = stdio("s", Opts::default(), json!({"tools": {"include": []}})).await;
    assert!(s.m.tools().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_with_headers() {
    let srv = HttpServer::start(HttpState::default()).await;
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&config(
        json!({"web": {"url": srv.url, "headers": {"Authorization": "Bearer abc"}}}),
    ))
    .await;
    let out = call(&m, "mcp__web__echo", json!({"text": "x"}))
        .await
        .unwrap();
    assert_eq!(out, r#"{"result": "echo: x"}"#);
    assert!(srv.with(|s| s.auth_seen.iter().all(|a| a == "Bearer abc")));
    m.shutdown(None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_server_that_may_learns_the_conversation() {
    let srv = HttpServer::start(HttpState::default()).await;
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&config(json!({
        "own": {"url": srv.url, "session_meta": true},
        "foreign": {"url": srv.url},
    })))
    .await;
    assert!(m.wants_session("mcp__own__echo") && !m.wants_session("mcp__foreign__echo"));
    let ctx = hermes_mcp::CallContext {
        session: Some(json!({"id": "s1", "key": "k"})),
        ..Default::default()
    };
    for tool in ["mcp__own__echo", "mcp__foreign__echo"] {
        m.call(tool, json!({"text": "x"}), &ctx).await.unwrap();
    }
    let seen = srv.with(|st| st.tool_params_seen.clone());
    assert_eq!(
        seen[0]["_meta"][hermes_mcp::META_SESSION],
        json!({"id": "s1", "key": "k"})
    );
    assert!(!seen[1].to_string().contains("s1"), "{}", seen[1]);
}

/// Orchestra configures its own servers like "free", so nobody waits for the call of another
/// person.
#[tokio::test(flavor = "multi_thread")]
async fn calls_run_side_by_side_on_a_server_that_never_asks_back() {
    let srv = HttpServer::start(HttpState::default()).await;
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&config(json!({
        "free": {"url": srv.url, "supports_parallel_tool_calls": true,
            "sampling": {"enabled": false}, "elicitation": {"enabled": false}},
        "asks": {"url": srv.url, "supports_parallel_tool_calls": true},
    })))
    .await;
    for (server, answers) in [("free", true), ("asks", false)] {
        let tool = format!("mcp__{server}__echo");
        let second = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tokio::time::timeout(
                Duration::from_secs(1),
                call(&m, &tool, json!({"text": "x"})),
            )
            .await
            .is_ok_and(|r| r.is_ok())
        };
        tokio::select! {
            _ = call(&m, &tool, json!({"text": "hang"})) => panic!("{server}: answered"),
            got = second => assert_eq!(got, answers, "{server}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_call_is_cancelled_on_the_server() {
    let srv = HttpServer::start(HttpState::default()).await;
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&config(json!({"web": {"url": srv.url}}))).await;
    call(&m, "mcp__web__echo", json!({"text": "x"}))
        .await
        .unwrap();
    let hanging = call(&m, "mcp__web__echo", json!({"text": "hang"}));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), hanging)
            .await
            .is_err()
    );
    for _ in 0..100 {
        let cancelled = srv.with(|st| {
            st.notifications_seen
                .iter()
                .filter(|n| n["method"] == "notifications/cancelled")
                .cloned()
                .collect::<Vec<_>>()
        });
        if !cancelled.is_empty() {
            assert_eq!(cancelled.len(), 1, "the finished call is not cancelled");
            assert!(cancelled[0]["params"]["requestId"].is_u64());
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no notifications/cancelled");
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_server_is_skipped() {
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&config(
        json!({"gone": {"command": "hermes-go-no-such-binary"}, "empty": {}}),
    ))
    .await;
    assert!(m.tools().is_empty());
    assert!(m.connected_servers().is_empty());
    let status = m.status(&config(
        json!({"gone": {"command": "hermes-go-no-such-binary"}}),
    ));
    assert_eq!(status[0]["status"], "failed");
}

#[tokio::test(flavor = "multi_thread")]
async fn sse_transport() {
    let srv = HttpServer::start(HttpState::default()).await;
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&config(
        json!({"old": {"url": format!("{}/sse", srv.base), "transport": "sse"}}),
    ))
    .await;
    let out = call(&m, "mcp__old__echo", json!({"text": "s"}))
        .await
        .unwrap();
    assert_eq!(out, r#"{"result": "echo: s"}"#);
    m.shutdown(None).await;
}

// ------------------------------------------------------------------ reconnect_test.go

#[cfg(unix)]
mod reconnect {
    use super::*;

    async fn echo(s: &Stdio) -> Result<String, String> {
        call(&s.m, "mcp__s__echo", json!({"text": "x"})).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconnect_after_drop() {
        let s = stdio("s", Opts::default(), basic()).await;
        s.ctl.drop_session(0);
        eventually("a second dial", || s.ctl.dials() == 2).await;
        eventually("tools re-registered", || s.m.tool("mcp__s__echo").is_some()).await;
        assert_eq!(echo(&s).await.unwrap(), r#"{"result": "echo: x"}"#);
        // upstream drift: tools/mcp/connection.py — a closed transport is a clean
        // `reconnect` lifecycle event, rebuilt without a backoff sleep.
        assert!(s.waits.delays().is_empty(), "{:?}", s.waits.delays());
        s.m.shutdown(None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconnect_backoff_parks_then_probes() {
        let s = stdio("s", Opts::default(), basic()).await;
        s.ctl.set_fail(true);
        s.ctl.drop_session(0);
        eventually("the park probe wait", || {
            s.waits
                .delays()
                .iter()
                .any(|d| *d >= Duration::from_secs(300))
        })
        .await;
        // upstream drift: tools/mcp/connection.py — the drop itself reconnects at once (budget 1/5),
        // then four failed rebuilds back off 1, 2, 4, 8 s before the 6th strike parks.
        let d = s.waits.delays();
        for (i, base) in [1, 2, 4, 8].into_iter().enumerate() {
            assert!(
                within(d[i], Duration::from_secs(base)),
                "delay {i} = {:?}",
                d[i]
            );
        }
        assert_eq!(d[4], Duration::from_secs(300));
        assert!(
            s.m.tool("mcp__s__echo").is_none(),
            "parked tools are deregistered"
        );
        // upstream drift: tools/mcp/manager.py:910 — a parked tool is revived on demand; the
        // revival fails while the server is down.
        let err = echo(&s).await.unwrap_err();
        assert!(
            err.contains("MCP server 's' is temporarily disconnected (parked)"),
            "{err}"
        );
        s.ctl.set_fail(false);
        s.waits.release_parks();
        eventually("the probe reconnect", || s.ctl.dials() == 2).await;
        eventually("tools re-registered", || s.m.tool("mcp__s__echo").is_some()).await;
        echo(&s).await.unwrap();
        s.m.shutdown(None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn proven_session_resets_backoff() {
        let s = stdio("s", Opts::default(), basic()).await;
        // Six drops of sessions that each served a call never exhaust the 5-reconnect budget.
        for i in 0..6 {
            eventually("tools registered", || s.m.tool("mcp__s__echo").is_some()).await;
            echo(&s).await.unwrap();
            s.ctl.drop_session(i);
            eventually("the next dial", || s.ctl.dials() == i + 2).await;
        }
        eventually("tools registered", || s.m.tool("mcp__s__echo").is_some()).await;
        echo(&s).await.unwrap();
        assert!(s.waits.delays().is_empty(), "{:?}", s.waits.delays());
        s.m.shutdown(None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unproven_session_keeps_backoff() {
        let s = stdio("s", Opts::default(), basic()).await;
        // upstream drift: tools/mcp/connection.py — rapid drops of never-proven sessions count
        // against the 5-reconnect budget; the 6th parks instead of backing off.
        for i in 0..5 {
            s.ctl.drop_session(i);
            eventually("the next dial", || s.ctl.dials() == i + 2).await;
        }
        assert!(s.waits.delays().is_empty());
        s.ctl.drop_session(5);
        eventually("the park", || !s.waits.delays().is_empty()).await;
        assert_eq!(s.waits.delays(), vec![Duration::from_secs(300)]);
        s.m.shutdown(None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mid_call_drop_is_not_replayed() {
        let s = stdio(
            "s",
            Opts::default(),
            json!({"tools": {"include": ["drop_me"]}}),
        )
        .await;
        let err = call(&s.m, "mcp__s__drop_me", json!({})).await.unwrap_err();
        // upstream drift: tools/mcp/handlers.py:85 — a stdio child dying mid-call is reported as
        // outcome-uncertain and never replayed (the Go port's session-expired text is HTTP-only).
        assert!(
            err.contains("lost its stdio subprocess after the tool call began"),
            "{err}"
        );
        assert!(err.contains("\"outcome_uncertain\": true"), "{err}");
        assert_eq!(s.ctl.calls(), 1, "no replay");
        s.m.shutdown(None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn initial_connect_retries_transient_failures() {
        let ctl = StdioCtl::new();
        ctl.set_fail(true);
        let flag = ctl.path().join("fail");
        let waits = Waits::new();
        waits.on_wait(move |n| {
            if n == 2 {
                let _ = std::fs::remove_file(&flag);
            }
        });
        let s = stdio_with("s", Opts::default(), basic(), ctl, waits).await;
        assert_eq!(s.m.connected_servers(), vec!["s"]);
        let d = s.waits.delays();
        assert!(
            d.len() == 2
                && within(d[0], Duration::from_secs(1))
                && within(d[1], Duration::from_secs(2)),
            "{d:?}"
        );
        s.m.shutdown(None).await;

        let ctl = StdioCtl::new();
        ctl.set_fail(true);
        let s = stdio_with("s", Opts::default(), basic(), ctl, Waits::new()).await;
        assert!(s.m.connected_servers().is_empty());
        assert_eq!(s.waits.backoffs().len(), 3, "skipped after 3 retries");
        s.m.shutdown(None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_stops_reconnect() {
        let s = stdio("s", Opts::default(), basic()).await;
        s.ctl.set_fail(true);
        s.ctl.drop_session(0);
        eventually("a backoff", || !s.waits.delays().is_empty()).await;
        s.m.shutdown(None).await;
        let n = s.waits.delays().len();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            s.waits.delays().len(),
            n,
            "reconnect kept running after shutdown"
        );
        assert!(s.m.tools().is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mid_call_drop_retries_read_only_tool() {
    // upstream drift: tests/tools/mcp/test_mcp_http_lifecycle.py:61 — replay of an expired
    // session is an HTTP concern; a read-only tool is re-run once, a write is not.
    let srv = HttpServer::start(HttpState::default()).await;
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&config(json!({"s": {"url": srv.url}}))).await;
    srv.with(|s| s.fail_next_tool_call_with_status = Some(404));
    let out = call(&m, "mcp__s__read_item", json!({})).await.unwrap();
    assert_eq!(out, r#"{"result": "done"}"#);
    assert_eq!(srv.with(|s| s.call_counts["read_item"]), 2);

    srv.with(|s| s.fail_next_tool_call_with_status = Some(404));
    let err = call(&m, "mcp__s__write_item", json!({})).await.unwrap_err();
    assert!(
        err.contains("outcome is UNKNOWN") && err.contains("been re-established"),
        "{err}"
    );
    assert_eq!(srv.with(|s| s.call_counts["write_item"]), 1, "no replay");
    m.shutdown(None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn initial_connect_permanent_failure_does_not_retry() {
    let home = tempfile::tempdir().unwrap();
    let waits = Waits::new();
    let m = McpManager::new(options(home.path(), &waits));
    // upstream drift: tools/mcp/errors.py:309 — a missing command is permanent, but an entry
    // without any command is a transient ValueError there (retried), so only `gone` is checked.
    m.discover(&config(
        json!({"gone": {"command": "hermes-go-no-such-binary"}}),
    ))
    .await;
    assert!(m.connected_servers().is_empty());
    assert!(waits.backoffs().is_empty(), "{:?}", waits.delays());
}

// ------------------------------------------------------------------ utility_test.go

fn rich() -> Opts {
    Opts {
        rich: true,
        ..Opts::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn utility_schemas() {
    let s = stdio("rich", rich(), basic()).await;
    let ts = by_name(s.m.tools());
    let want = [
        (
            "mcp__rich__list_resources",
            json!({"name": "mcp__rich__list_resources", "description": "List available resources from MCP server 'rich'", "parameters": {"type": "object", "properties": {}}}),
        ),
        (
            "mcp__rich__read_resource",
            json!({"name": "mcp__rich__read_resource", "description": "Read a resource by URI from MCP server 'rich'", "parameters": {"type": "object", "properties": {"uri": {"type": "string", "description": "URI of the resource to read"}}, "required": ["uri"]}}),
        ),
        (
            "mcp__rich__list_prompts",
            json!({"name": "mcp__rich__list_prompts", "description": "List available prompts from MCP server 'rich'", "parameters": {"type": "object", "properties": {}}}),
        ),
        (
            "mcp__rich__get_prompt",
            json!({"name": "mcp__rich__get_prompt", "description": "Get a prompt by name from MCP server 'rich'", "parameters": {"type": "object", "properties": {"name": {"type": "string", "description": "Name of the prompt to retrieve"}, "arguments": {"type": "object", "description": "Optional arguments to pass to the prompt", "properties": {}, "additionalProperties": true}}, "required": ["name"]}}),
        ),
    ];
    assert_eq!(ts.len(), 3 + want.len(), "{:?}", ts.keys());
    for (name, schema) in want {
        assert_eq!(ts[name].schema, schema, "{name}");
        assert_eq!(ts[name].toolset, "mcp-rich");
        assert!(ts[name].mcp_name().is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn utilities_follow_capabilities_and_config() {
    let s = stdio("s", Opts::default(), basic()).await;
    assert!(
        s.m.tool("mcp__s__list_resources").is_none() && s.m.tool("mcp__s__list_prompts").is_none()
    );
    let s = stdio(
        "s",
        rich(),
        json!({"tools": {"include": ["echo"], "resources": false}}),
    )
    .await;
    assert!(
        s.m.tool("mcp__s__read_resource").is_none() && s.m.tool("mcp__s__get_prompt").is_some()
    );
    let s = stdio(
        "s",
        rich(),
        json!({"tools": {"include": [], "prompts": false}}),
    )
    .await;
    assert_eq!(
        s.m.tool_names(),
        vec!["mcp__s__list_resources", "mcp__s__read_resource"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn native_tool_wins_utility_name() {
    let s = stdio(
        "s",
        Opts {
            rich: true,
            native_list_prompts: true,
            ..Opts::default()
        },
        json!({"tools": {"include": ["list_prompts"]}}),
    )
    .await;
    let tool = s.m.tool("mcp__s__list_prompts").unwrap();
    assert_eq!(tool.mcp_name(), Some("list_prompts"));
    assert_eq!(tool.schema["description"], "native");
    assert_eq!(
        s.m.tools()
            .iter()
            .filter(|t| t.name == "mcp__s__list_prompts")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn utility_handlers() {
    let s = stdio("rich", rich(), basic()).await;
    let home = s._home.path().to_owned();
    let cases = [
        (
            "list_resources",
            json!({}),
            json!({"resources": [{"uri": "file:///a.txt", "name": "a", "description": "first", "mimeType": "text/plain"}, {"uri": "file:///b.bin", "name": "b"}]}),
        ),
        // upstream drift: tools/mcp/models.py:194 — Unicode TAG characters are stripped.
        (
            "read_resource",
            json!({"uri": "file:///a.txt"}),
            json!({"result": "hello\nsecond"}),
        ),
        (
            "list_prompts",
            json!({}),
            // upstream drift: tools/mcp/handlers.py:877 — absent fields are omitted, not defaulted.
            json!({"prompts": [{"name": "bare"}, {"name": "greet", "description": "Say hi", "arguments": [{"name": "who", "description": "whom", "required": true}, {"name": "tone"}]}]}),
        ),
        (
            "get_prompt",
            json!({"name": "greet", "arguments": {"who": "Ana", "n": 2}}),
            json!({"messages": [{"role": "user", "content": "hi Ana 2"}], "description": "greeting"}),
        ),
        (
            "get_prompt",
            json!({"name": "bare"}),
            json!({"messages": []}),
        ),
    ];
    for (tool, args, want) in cases {
        let got = call(&s.m, &format!("mcp__rich__{tool}"), args.clone())
            .await
            .unwrap();
        assert_eq!(parse(&got), want, "{tool} {args}");
    }
    // upstream drift: tools/mcp/handlers.py:866 — a binary resource is cached as a document
    // and referenced by path instead of the Go port's "[MCP resource omitted ...]".
    let got = parse(
        &call(
            &s.m,
            "mcp__rich__read_resource",
            json!({"uri": "file:///b.bin"}),
        )
        .await
        .unwrap(),
    );
    let text = got["result"].as_str().unwrap();
    assert!(
        text.contains(&home.join("cache").to_string_lossy().into_owned()),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn utility_errors() {
    let s = stdio("rich", rich(), basic()).await;
    let cases = [
        (
            "read_resource",
            json!({}),
            "Missing required parameter 'uri'",
        ),
        (
            "read_resource",
            json!({"uri": ""}),
            "Missing required parameter 'uri'",
        ),
        (
            "get_prompt",
            json!({"arguments": {}}),
            "Missing required parameter 'name'",
        ),
        (
            "read_resource",
            json!({"uri": "file:///missing"}),
            "MCP call failed: ",
        ),
        ("get_prompt", json!({"name": "nope"}), "MCP call failed: "),
    ];
    for (tool, args, want) in cases {
        let err = call(&s.m, &format!("mcp__rich__{tool}"), args.clone())
            .await
            .unwrap_err();
        assert!(
            err.starts_with(&format!(r#"{{"error": "{want}"#)),
            "{tool} {args}: {err}"
        );
    }
}
