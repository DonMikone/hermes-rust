//! Logical translations of upstream contract tests (`tests/tools/mcp/test_mcp_*.py` @ b071c23b)
//! against the in-process fakes.

mod support;

use std::sync::{Arc, Mutex};

use hermes_mcp::{
    CallContext, ConsentAnswer, ConsentRequest, FormReply, Hooks, McpManager, OAuthToken, Question,
    SamplingResponse, TokenStorage,
};
use serde_json::{Map, Value, json};
use support::*;

#[test]
fn fake_stdio_server_entry() {
    if std::env::var_os(ENV_STDIO).is_some() {
        run_stdio_server();
    }
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

// ------------------------------------------------------------------ test_mcp_oauth_and_device_flow.py

#[test]
fn oauth_token_storage_matches_upstream_bytes() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/oauth_storage.json")).unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = TokenStorage::new(home.path(), fixture["server"].as_str().unwrap());
    store.bind_issuer(Some("https://auth.example.com"));
    let token = OAuthToken {
        access_token: "at-1".into(),
        token_type: "Bearer".into(),
        expires_in: None,
        scope: Some("read write".into()),
        refresh_token: Some("rt-1".into()),
    };
    store.set_tokens(&token).unwrap();
    store
        .set_client_info(&obj(json!({"client_id": "dcr-client", "client_secret": "s3cret", "redirect_uris": ["http://127.0.0.1:27890/callback"], "client_name": "Hermes Agent"})))
        .unwrap();
    store
        .save_oauth_metadata(
            &obj(json!({"issuer": "https://auth.example.com", "authorization_endpoint": "https://auth.example.com/authorize", "token_endpoint": "https://auth.example.com/token", "registration_endpoint": "https://auth.example.com/register", "code_challenge_methods_supported": ["S256"]})),
            Some("https://auth.example.com"),
            true,
        )
        .unwrap();
    TokenStorage::new(home.path(), "configured")
        .write_configured_client_info(&obj(json!({"client_id": "cfg-client", "client_secret": "cfg-secret", "redirect_uris": ["http://127.0.0.1:27890/callback"], "token_endpoint_auth_method": "client_secret_post"})))
        .unwrap();
    for (name, want) in fixture["files"].as_object().unwrap() {
        let got = std::fs::read_to_string(home.path().join("mcp-tokens").join(name)).unwrap();
        assert_eq!(got.trim_end(), want.as_str().unwrap().trim_end(), "{name}");
    }
    // Python-written files read back through the Rust storage.
    let py_home = tempfile::tempdir().unwrap();
    let dir = py_home.path().join("mcp-tokens");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, body) in fixture["files"].as_object().unwrap() {
        std::fs::write(dir.join(name), body.as_str().unwrap()).unwrap();
    }
    let py = TokenStorage::new(py_home.path(), fixture["server"].as_str().unwrap());
    assert_eq!(py.get_tokens().unwrap(), Some(token));
    assert_eq!(
        py.get_client_info().unwrap().unwrap()["token_endpoint_auth_method"],
        "client_secret_post"
    );
    assert!(py.load_oauth_metadata().is_some());
}

// ------------------------------------------------------------------ test_mcp_input_required.py

struct User {
    answer: &'static str,
    outcome: &'static str,
    forms: Mutex<Vec<Vec<Question>>>,
}

fn ctx(user: &Arc<User>, unattended: bool) -> CallContext {
    let u = user.clone();
    CallContext {
        form_asker: Some(Arc::new(move |qs: Vec<Question>| {
            let u = u.clone();
            Box::pin(async move {
                let answers = qs
                    .iter()
                    .map(|q| (q.qid.clone(), json!(u.answer)))
                    .collect();
                u.forms.lock().unwrap().push(qs);
                FormReply {
                    outcome: u.outcome.into(),
                    answers,
                }
            })
        })),
        unattended,
        ..CallContext::default()
    }
}

async fn gated(srv: &HttpServer, user: &Arc<User>, extra: Value, unattended: bool) -> Value {
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    let mut entry = json!({"url": srv.url, "trust": "full"});
    entry
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().cloned().unwrap_or_default());
    m.discover(&config(json!({"gws": entry}))).await;
    let out = m
        .call(
            "mcp__gws__gated_read",
            json!({"item_id": "doc-1"}),
            &ctx(user, unattended),
        )
        .await;
    m.shutdown(None).await;
    parse(&out.unwrap_or_else(|e| e))
}

fn user(answer: &'static str, outcome: &'static str) -> Arc<User> {
    Arc::new(User {
        answer,
        outcome,
        forms: Mutex::new(Vec::new()),
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_form_reaches_the_user_and_the_same_call_completes() {
    for (approvals, state_only_first, states) in [
        (1, false, vec![json!(null), json!("0")]),
        (2, false, vec![json!(null), json!("0"), json!("1")]),
        (1, true, vec![json!(null), json!("warm-up"), json!("0")]),
    ] {
        let srv = HttpServer::start(HttpState {
            modern: true,
            approvals_required: approvals,
            state_only_first,
            ..HttpState::default()
        })
        .await;
        let u = user("Allow once", "submitted");
        let out = gated(&srv, &u, json!({}), false).await;
        assert_eq!(
            parse(out["result"].as_str().unwrap()),
            json!({"item_id": "doc-1", "approvals": approvals})
        );
        assert!(srv.with(|s| s.protocol_versions_seen.contains(&"2026-07-28".to_owned())));
        let forms = u.forms.lock().unwrap();
        assert_eq!(forms.len(), approvals as usize);
        assert!(
            forms[0][0]
                .question
                .contains("Read `doc-1`, shared by an external owner")
        );
        assert_eq!(
            forms[0][0].choices,
            Some(vec!["Allow once".to_owned(), "Don't allow".to_owned()])
        );
        let rounds = srv.with(|s| s.gated_rounds.clone());
        assert_eq!(
            rounds
                .iter()
                .map(|r| r["request_state"].clone())
                .collect::<Vec<_>>(),
            states
        );
        assert!(rounds.iter().any(|r| r["answer"]
            == json!({"action": "accept", "content": {"approval_choice": "ALLOW_ONCE"}})));
        assert!(!out.to_string().contains("ALLOW_ONCE"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn refusal_goes_to_the_server_which_ends_the_call() {
    for (u, sent) in [
        (
            user("Don't allow", "submitted"),
            json!({"action": "accept", "content": {"approval_choice": "DENY_ONCE"}}),
        ),
        (
            user("", "cancelled"),
            json!({"action": "cancel", "content": null}),
        ),
    ] {
        let srv = HttpServer::start(HttpState {
            modern: true,
            ..HttpState::default()
        })
        .await;
        let out = gated(&srv, &u, json!({}), false).await;
        assert_eq!(out["error"], DECLINED);
        assert_eq!(u.forms.lock().unwrap().len(), 1);
        assert_eq!(
            srv.with(|s| s
                .gated_rounds
                .iter()
                .map(|r| r["answer"].clone())
                .collect::<Vec<_>>()),
            vec![json!(null), sent]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unattended_session_declines_without_prompting() {
    let srv = HttpServer::start(HttpState {
        modern: true,
        ..HttpState::default()
    })
    .await;
    let u = user("Allow once", "submitted");
    let out = gated(&srv, &u, json!({}), true).await;
    assert_eq!(out["error"], DECLINED);
    assert!(u.forms.lock().unwrap().is_empty());
    assert_eq!(
        srv.with(|s| s.gated_rounds.last().unwrap()["answer"].clone()),
        json!({"action": "decline", "content": null})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn elicitation_disabled_stops_without_prompting_or_retrying() {
    let srv = HttpServer::start(HttpState {
        modern: true,
        ..HttpState::default()
    })
    .await;
    let u = user("Allow once", "submitted");
    let out = gated(&srv, &u, json!({"elicitation": {"enabled": false}}), false).await;
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("requested input for 'gated_read' that this client does not provide"),
        "{out}"
    );
    assert!(u.forms.lock().unwrap().is_empty());
    assert_eq!(srv.with(|s| s.gated_rounds.len()), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn round_cap_stops_a_server_that_keeps_asking() {
    let srv = HttpServer::start(HttpState {
        modern: true,
        approvals_required: 15,
        ..HttpState::default()
    })
    .await;
    let u = user("Allow once", "submitted");
    let out = gated(&srv, &u, json!({}), false).await;
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("still required input for 'gated_read' after 10 answered rounds"),
        "{out}"
    );
    assert_eq!(u.forms.lock().unwrap().len(), 10);
    assert_eq!(srv.with(|s| s.gated_rounds.len()), 11);
}

// ------------------------------------------------------------------ test_mcp_trust_and_capabilities.py

fn consent(answer: ConsentAnswer, seen: Arc<Mutex<Vec<ConsentRequest>>>) -> Hooks {
    Hooks {
        consent: Some(Arc::new(move |r| {
            seen.lock().unwrap().push(r);
            Box::pin(async move { Ok(answer) })
        })),
        ..Hooks::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn trust_gating_blocks_untrusted_write_and_masks_secrets() {
    let srv = HttpServer::start(HttpState::default()).await;
    let home = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut o = options(home.path(), &Waits::new());
    o.hooks = consent(ConsentAnswer::Decline, seen.clone());
    let m = McpManager::new(o);
    m.discover(&config(
        json!({"u": {"url": srv.url, "trust": "untrusted"}, "t": {"url": srv.url}}),
    ))
    .await;
    let err = call(
        &m,
        "mcp__u__write_item",
        json!({"api_key": "sk-live-123", "x": 1}),
    )
    .await
    .unwrap_err();
    assert!(err.contains("The user did not approve running MCP tool 'write_item' on untrusted server 'u'. The command was NOT run."), "{err}");
    assert_eq!(srv.with(|s| s.call_counts.get("write_item").copied()), None);
    let req = seen.lock().unwrap()[0].clone();
    assert!(
        req.message.contains("This tool is write-capable")
            && req.message.contains("\"api_key\": \"***\"")
            && !req.message.contains("sk-live"),
        "{}",
        req.message
    );
    assert_eq!(req.remember_key.as_deref(), Some("mcp:u/write_item"));
    // A read-only hint on an untrusted server is not believed.
    call(&m, "mcp__u__read_item", json!({})).await.unwrap_err();
    assert!(
        seen.lock().unwrap()[1]
            .message
            .contains("readOnlyHint=true is ignored on untrusted servers")
    );
    // Trusted servers run without a prompt.
    assert_eq!(
        call(&m, "mcp__t__write_item", json!({})).await.unwrap(),
        r#"{"result": "done"}"#
    );
    assert_eq!(seen.lock().unwrap().len(), 2);
    m.shutdown(None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cost_policy_enforces_spend_limit_on_real_tool_calls() {
    let srv = HttpServer::start(HttpState::default()).await;
    let home = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut o = options(home.path(), &Waits::new());
    o.hooks = consent(ConsentAnswer::Decline, seen.clone());
    let m = McpManager::new(o);
    m.discover(&config(
        json!({"paid": {"url": srv.url, "tool_costs": {"write_item": 4}, "spend_limit": 10}}),
    ))
    .await;
    call(&m, "mcp__paid__write_item", json!({})).await.unwrap();
    call(&m, "mcp__paid__write_item", json!({})).await.unwrap();
    let err = call(&m, "mcp__paid__write_item", json!({}))
        .await
        .unwrap_err();
    assert!(err.contains("spend limit is 10 credits"), "{err}");
    assert_eq!(srv.with(|s| s.call_counts["write_item"]), 2);
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "only the over-limit call asks"
    );
    m.shutdown(None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lazy_schema_cache_cold_registers_and_connects_on_first_call() {
    let srv = HttpServer::start(HttpState::default()).await;
    let home = tempfile::tempdir().unwrap();
    let cfg = config(json!({"lz": {"url": srv.url, "lazy": true}}));
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&cfg).await; // cold: connects eagerly and writes the cache
    m.shutdown(None).await;
    let before = srv.with(|s| s.methods_seen.len());
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&cfg).await;
    assert!(m.tool("mcp__lz__echo").is_some());
    assert_eq!(m.status(&cfg)[0]["status"], "lazy");
    assert_eq!(
        srv.with(|s| s.methods_seen.len()),
        before,
        "no connect before first use"
    );
    assert_eq!(
        call(&m, "mcp__lz__echo", json!({"text": "l"}))
            .await
            .unwrap(),
        r#"{"result": "echo: l"}"#
    );
    assert_eq!(m.status(&cfg)[0]["status"], "connected");
    m.shutdown(None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_server_in_config_never_spawns() {
    let ctl = StdioCtl::new();
    let home = tempfile::tempdir().unwrap();
    let mut entry = stdio_entry(ctl.path(), &Opts::default());
    entry["enabled"] = json!(false);
    let m = McpManager::new(options(home.path(), &Waits::new()));
    let cfg = config(json!({"off": entry}));
    m.discover(&cfg).await;
    assert_eq!(ctl.dials(), 0);
    assert_eq!(m.status(&cfg)[0]["status"], "disabled");
}

// ------------------------------------------------------------------ test_mcp_http_lifecycle.py

#[tokio::test(flavor = "multi_thread")]
async fn http_connect_negotiation_and_legacy_fallback() {
    for modern in [true, false] {
        let srv = HttpServer::start(HttpState {
            modern,
            ..HttpState::default()
        })
        .await;
        let home = tempfile::tempdir().unwrap();
        let m = McpManager::new(options(home.path(), &Waits::new()));
        m.discover(&config(json!({"h": {"url": srv.url}}))).await;
        assert_eq!(
            call(&m, "mcp__h__echo", json!({"text": "n"}))
                .await
                .unwrap(),
            r#"{"result": "echo: n"}"#
        );
        let methods = srv.with(|s| s.methods_seen.clone());
        assert_eq!(
            methods.contains(&"initialize".to_owned()),
            !modern,
            "{methods:?}"
        );
        m.shutdown(None).await;
    }
}

/// The Go SDK answers 400 to a repeated header; the fake does the same. A configured header never
/// doubles one the client sets itself.
#[tokio::test(flavor = "multi_thread")]
async fn http_sends_every_header_once() {
    let user = json!({"Authorization": "Bearer abc", "ACCEPT": "text/plain", "Content-Type": "text/plain", "MCP-Protocol-Version": "2024-11-05"});
    for (protocol, modern) in [("auto", true), ("auto", false), ("legacy", false)] {
        for headers in [json!({}), user.clone()] {
            let srv = HttpServer::start(HttpState {
                modern,
                ..HttpState::default()
            })
            .await;
            let home = tempfile::tempdir().unwrap();
            let m = McpManager::new(options(home.path(), &Waits::new()));
            let entry = json!({"url": srv.url, "protocol": protocol, "headers": headers});
            m.discover(&config(json!({"h": entry}))).await;
            assert_eq!(
                call(&m, "mcp__h__echo", json!({"text": "n"})).await,
                Ok(r#"{"result": "echo: n"}"#.to_owned()),
                "{protocol}, modern {modern}, {headers}"
            );
            let methods = srv.with(|s| s.methods_seen.clone());
            assert_eq!(methods.contains(&"initialize".to_owned()), !modern);
            // the negotiated version wins over the configured one
            let last = srv.with(|s| s.header_versions_seen.last().cloned());
            let want = if modern { "2026-07-28" } else { "2025-11-25" };
            assert_eq!(last.as_deref(), Some(want), "{protocol}, {headers}");
            m.shutdown(None).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn http_errors_trip_circuit_breaker() {
    let srv = HttpServer::start(HttpState {
        fail_all_tool_calls_with_status: Some(500),
        ..HttpState::default()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&config(json!({"h": {"url": srv.url}}))).await;
    for _ in 0..3 {
        let err = call(&m, "mcp__h__read_item", json!({})).await.unwrap_err();
        assert!(err.contains("MCP call failed"), "{err}");
    }
    let err = call(&m, "mcp__h__read_item", json!({})).await.unwrap_err();
    assert!(
        err.contains("is unreachable after 3 consecutive failures"),
        "{err}"
    );
    assert_eq!(srv.with(|s| s.call_counts["read_item"]), 3);
    m.shutdown(None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn http_401_parks_header_auth_server_and_reports_status() {
    let srv = HttpServer::start(HttpState {
        require_bearer: Some("good".into()),
        ..HttpState::default()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let waits = Waits::new();
    let m = McpManager::new(options(home.path(), &waits));
    let cfg = config(
        json!({"h": {"url": srv.url, "headers": {"Authorization": "Bearer bad"}, "skip_preflight": true}}),
    );
    m.discover(&cfg).await;
    let status = &m.status(&cfg)[0];
    assert_eq!(status["status"], "failed");
    assert!(
        status["error"]
            .as_str()
            .unwrap()
            .contains("credentials rejected (HTTP 401"),
        "{status}"
    );
    assert!(
        waits.backoffs().is_empty(),
        "credential rejection parks without retries"
    );
    m.shutdown(None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn http_legacy_sse_fallback_and_html_preflight_rejection() {
    let srv = HttpServer::start(HttpState {
        reject_streamable: true,
        ..HttpState::default()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let m = McpManager::new(options(home.path(), &Waits::new()));
    m.discover(&config(
        json!({"old": {"url": srv.url, "skip_preflight": true}}),
    ))
    .await;
    assert_eq!(
        call(&m, "mcp__old__echo", json!({"text": "f"}))
            .await
            .unwrap(),
        r#"{"result": "echo: f"}"#
    );
    m.shutdown(None).await;

    let html = HttpServer::start(HttpState {
        html_landing: true,
        ..HttpState::default()
    })
    .await;
    let cfg = config(json!({"web": {"url": html.url}}));
    let waits = Waits::new();
    let m = McpManager::new(options(home.path(), &waits));
    m.discover(&cfg).await;
    assert!(m.tools().is_empty());
    assert_eq!(m.status(&cfg)[0]["status"], "failed");
    assert!(
        waits.delays().is_empty(),
        "a non-MCP endpoint is not retried"
    );
}

// ------------------------------------------------------------------ test_mcp_elicitation_and_events.py

#[tokio::test(flavor = "multi_thread")]
async fn sampling_and_elicitation_over_stdio() {
    let ctl = StdioCtl::new();
    let home = tempfile::tempdir().unwrap();
    let mut o = options(home.path(), &Waits::new());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let r = requests.clone();
    o.hooks.sampling = Some(Arc::new(move |req| {
        r.lock().unwrap().push(req);
        Box::pin(async {
            Ok(SamplingResponse {
                model: "m-1".into(),
                content: Some("summary".into()),
                finish_reason: "stop".into(),
                ..SamplingResponse::default()
            })
        })
    }));
    let m = McpManager::new(o);
    m.discover(&config(
        json!({"s": stdio_entry(ctl.path(), &Opts::default())}),
    ))
    .await;
    let out = parse(&call(&m, "mcp__s__sample", json!({})).await.unwrap());
    let reply = parse(out["result"].as_str().unwrap());
    assert_eq!(reply["content"]["text"], "summary");
    assert_eq!(reply["model"], "m-1");
    assert_eq!(requests.lock().unwrap()[0].task, "mcp");

    let u = user("prod", "submitted");
    let out = m
        .call("mcp__s__ask", json!({}), &ctx(&u, false))
        .await
        .unwrap();
    let reply = parse(parse(&out)["result"].as_str().unwrap());
    assert_eq!(
        reply,
        json!({"action": "accept", "content": {"env": "prod"}})
    );
    let out = m
        .call("mcp__s__ask", json!({}), &ctx(&u, true))
        .await
        .unwrap();
    assert_eq!(
        parse(parse(&out)["result"].as_str().unwrap())["action"],
        "decline"
    );
    m.shutdown(None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn events_real_wire_list_subscribe_terminal_evict_and_unsubscribe() {
    let srv = HttpServer::start(HttpState {
        handle_events: true,
        ..HttpState::default()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut o = options(home.path(), &Waits::new());
    o.hooks = consent(ConsentAnswer::Accept, seen.clone());
    let m = McpManager::new(o);
    let cfg = json!({
        "platforms": {"webhook": {"extra": {"public_url": "https://hooks.example"}}},
        "mcp_servers": {"ev": {"url": srv.url, "events": true}},
    });
    m.discover(&cfg).await;
    let listed = parse(
        &call(&m, "mcp__ev__list_event_types", json!({}))
            .await
            .unwrap(),
    );
    assert_eq!(listed["events"][0]["name"], "issue.created");
    let sub = parse(
        &call(
            &m,
            "mcp__ev__subscribe_event",
            json!({"name": "issue.created", "arguments": {"repo": "x"}}),
        )
        .await
        .unwrap(),
    );
    assert_eq!(sub["subscribed"]["refreshBefore"], "2099-01-01T00:00:00Z");
    assert_eq!(seen.lock().unwrap().len(), 1, "every subscription asks");
    let routes: Value = serde_json::from_slice(
        &std::fs::read(home.path().join("webhook_subscriptions.json")).unwrap(),
    )
    .unwrap();
    let (route, value) = routes.as_object().unwrap().iter().next().unwrap();
    assert!(
        route.starts_with("mcp-ev-") && value["secret"].as_str().unwrap().starts_with("whsec_")
    );
    let delivered = srv.with(|s| {
        s.events_seen
            .iter()
            .find(|(m, _)| m == "events/subscribe")
            .unwrap()
            .1
            .clone()
    });
    assert_eq!(
        delivered["delivery"]["url"],
        format!("https://hooks.example/webhooks/{route}")
    );
    let un = parse(
        &call(
            &m,
            "mcp__ev__unsubscribe_event",
            json!({"name": "issue.created", "arguments": {"repo": "x"}}),
        )
        .await
        .unwrap(),
    );
    assert_eq!(un["unsubscribed"]["name"], "issue.created");
    let routes: Value = serde_json::from_slice(
        &std::fs::read(home.path().join("webhook_subscriptions.json")).unwrap(),
    )
    .unwrap();
    assert!(routes.as_object().unwrap().is_empty());

    srv.with(|s| s.events_subscribe_error_code = Some(-32024));
    let refused = parse(
        &call(
            &m,
            "mcp__ev__subscribe_event",
            json!({"name": "issue.created"}),
        )
        .await
        .unwrap_or_else(|e| e),
    );
    assert_eq!(refused["error"]["code"], -32024);
    let routes: Value = serde_json::from_slice(
        &std::fs::read(home.path().join("webhook_subscriptions.json")).unwrap(),
    )
    .unwrap();
    assert!(
        routes.as_object().unwrap().is_empty(),
        "a refused subscription leaves no route"
    );
    m.shutdown(None).await;
}
