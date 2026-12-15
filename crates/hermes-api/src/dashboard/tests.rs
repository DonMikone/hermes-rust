//! Dashboard contract tests (auth handoff, gates, static SPA, route shapes from `webui/ROUTES.md`).

use super::testing::harness;
use super::*;
use serde_json::json;

#[tokio::test]
async fn webui_disabled_refuses_without_download_or_listener() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = DashboardOptions::new(dir.path().to_path_buf());
    o.port = 1; // a listener attempt here would fail loudly instead
    let code = serve(o).await;
    assert_eq!(code, ExitCode::FAILURE);
    assert!(!dir.path().join("cache/webui").exists());
    assert!(!dir.path().join("dashboard.json").exists());
    assert_eq!(
        WEBUI_DISABLED,
        "Web UI is disabled. Enable it with 'hermes-rs config set hermes_rs.webui.enabled true' or rerun 'hermes-rs setup'."
    );
}

#[tokio::test]
async fn launch_page_is_credential_free_with_nonce_csp() {
    let h = harness(false);
    let (s, hd, b) = h.call("GET", "/webapp/launch", None, &[]).await;
    assert_eq!(s, 200);
    let html = String::from_utf8(b).unwrap();
    assert!(!html.contains(&h.st.auth.session_token));
    assert!(html.contains("hermes.webapp.session.v1:"));
    assert!(html.contains("/webapp/window-session"));
    assert_eq!(hd["cache-control"], "no-store");
    assert_eq!(hd["referrer-policy"], "no-referrer");
    let csp = hd["content-security-policy"].to_str().unwrap();
    assert!(csp.starts_with("default-src 'none'; script-src 'nonce-"));
    let nonce = csp
        .split("'nonce-")
        .nth(1)
        .unwrap()
        .split('\'')
        .next()
        .unwrap();
    assert!(html.contains(&format!("<script nonce=\"{nonce}\">")));
}

#[tokio::test]
async fn window_session_redeems_once_same_origin_only() {
    let h = harness(false);
    let t = h.st.auth.mint_launch_ticket().unwrap();
    let hdr = |o: &'static str, t: &str| {
        vec![
            ("origin", o.to_string()),
            ("x-hermes-window-ticket", t.to_string()),
        ]
    };
    let call = |hs: Vec<(&'static str, String)>| {
        let h = &h;
        async move {
            let refs: Vec<(&str, &str)> = hs.iter().map(|(k, v)| (*k, v.as_str())).collect();
            h.call("POST", "/webapp/window-session", None, &refs).await
        }
    };
    let (s, _, _) = call(hdr("http://evil.example", &t)).await;
    assert_eq!(s, 403);
    let (s, hd, b) = call(hdr("http://127.0.0.1:9119", &t)).await;
    assert_eq!(s, 200);
    assert_eq!(hd["cache-control"], "no-store");
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap(),
        json!({"token": h.st.auth.session_token})
    );
    let (s, _, b) = call(hdr("http://127.0.0.1:9119", &t)).await;
    assert_eq!(s, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["detail"],
        "Webapp window link expired or was already used; open a new window"
    );
}

#[tokio::test]
async fn expired_launch_ticket_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let a = auth::Auth::new(false, None).with_ticket_ttl(std::time::Duration::from_millis(20));
    let st = DashInner::new(dir.path().to_path_buf(), a, dir.path().to_path_buf());
    let h = testing::H { dir, st };
    let t = h.st.auth.mint_launch_ticket().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    let (s, _, _) = h
        .call(
            "POST",
            "/webapp/window-session",
            None,
            &[
                ("origin", "http://127.0.0.1:9119"),
                ("x-hermes-window-ticket", &t),
            ],
        )
        .await;
    assert_eq!(s, 403);
}

#[tokio::test]
async fn loopback_token_gate_and_public_paths() {
    let h = harness(false);
    let bad = [(auth::SESSION_HEADER, "nope")];
    let (s, _, b) = h.call("GET", "/api/sessions", None, &bad).await;
    assert_eq!(s, 401);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap(),
        json!({"detail": "Unauthorized"})
    );
    for p in [
        "/api/status",
        "/api/config/schema",
        "/api/config/defaults",
        "/api/model/info",
        "/api/health",
    ] {
        let (s, _, _) = h.call("GET", p, None, &bad).await;
        assert_eq!(s, 200, "{p}");
    }
    let bearer = format!("Bearer {}", h.st.auth.session_token);
    let (s, _, _) = h
        .call(
            "GET",
            "/api/sessions",
            None,
            &[(auth::SESSION_HEADER, ""), ("authorization", &bearer)],
        )
        .await;
    assert_eq!(s, 200);
    let (s, v) = h.json("GET", "/api/auth/me", None).await;
    assert_eq!(s, 200);
    assert_eq!(
        v,
        json!({"user_id": "local", "email": "", "display_name": "Local", "org_id": "", "provider": "loopback", "expires_at": 0})
    );
    // Rebinding guard: a non-loopback Host is refused in token mode.
    let r = router(h.st.clone());
    use tower::ServiceExt;
    let req = axum::http::Request::builder()
        .uri("/api/status")
        .header("host", "evil.example:9119")
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(r.oneshot(req).await.unwrap().status(), 400);
}

#[tokio::test]
async fn gated_mode_login_cookie_and_ws_ticket() {
    let h = harness(true);
    let (s, _, b) = h
        .call("GET", "/api/sessions", None, &[("cookie", "x=1")])
        .await;
    assert_eq!(s, 401);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["error"], "unauthenticated");
    assert_eq!(v["login_url"], "/login");
    let (s, v) = h.json("GET", "/api/auth/providers", None).await;
    assert_eq!(
        (s, v["providers"][0]["name"].as_str()),
        (200, Some("basic"))
    );
    let login =
        |pw: &str| json!({"provider": "basic", "username": "admin", "password": pw, "next": "/"});
    let (s, _, _) = h
        .call(
            "POST",
            "/auth/password-login",
            Some(login("bad")),
            &[("cookie", "")],
        )
        .await;
    assert_eq!(s, 401);
    let (s, hd, b) = h
        .call(
            "POST",
            "/auth/password-login",
            Some(login("pw")),
            &[("cookie", "")],
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap(),
        json!({"ok": true, "next": "/"})
    );
    let set = hd["set-cookie"].to_str().unwrap();
    assert!(set.starts_with("hermes_session_at=") && set.contains("HttpOnly"));
    let cookie = set.split(';').next().unwrap().to_string();
    let (s, _, b) = h
        .call("GET", "/api/auth/me", None, &[("cookie", &cookie)])
        .await;
    assert_eq!(s, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["provider"],
        "basic"
    );
    let (s, _, b) = h
        .call("POST", "/api/auth/ws-ticket", None, &[("cookie", &cookie)])
        .await;
    assert_eq!(s, 200);
    let t: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(t["ttl_seconds"], 30);
    let ticket = t["ticket"].as_str().unwrap();
    // WS upgrade admission: exactly one ticket protocol beside hermes-gateway-v1.
    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        "sec-websocket-protocol",
        format!("hermes-gateway-v1, hermes-gateway-ticket.{ticket}")
            .parse()
            .unwrap(),
    );
    assert_eq!(ws::admit(&h.st, &hdrs, &HashMap::new()), Ok(true));
    assert_eq!(
        ws::admit(&h.st, &hdrs, &HashMap::new()),
        Err((4401, "unauthorized")),
        "one use"
    );
    // Launch handoff does not exist behind the gate.
    let (s, _, _) = h
        .call("GET", "/webapp/launch", None, &[("cookie", &cookie)])
        .await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn cookie_write_from_another_page_is_refused() {
    let h = harness(true);
    let login = json!({"provider": "basic", "username": "admin", "password": "pw", "next": "/"});
    let (_, hd, _) = h
        .call(
            "POST",
            "/auth/password-login",
            Some(login),
            &[("cookie", "")],
        )
        .await;
    let cookie = hd["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    for site in ["cross-site", "same-site"] {
        let (s, _, _) = h
            .call(
                "POST",
                "/api/auth/ws-ticket",
                None,
                &[("cookie", &cookie), ("sec-fetch-site", site)],
            )
            .await;
        assert_eq!(s, 403, "{site}");
    }
    let (s, _, _) = h
        .call(
            "POST",
            "/api/auth/ws-ticket",
            None,
            &[("cookie", &cookie), ("sec-fetch-site", "same-origin")],
        )
        .await;
    assert_eq!(s, 200);
}

#[tokio::test]
async fn login_limit_ignores_forwarded_for_and_caps_buckets() {
    let h = harness(true);
    let bad = json!({"provider": "basic", "username": "admin", "password": "bad"});
    let mut codes = vec![];
    for i in 0..11 {
        let xff = format!("10.0.0.{i}");
        let (s, _, _) = h
            .call(
                "POST",
                "/auth/password-login",
                Some(bad.clone()),
                &[("cookie", ""), ("x-forwarded-for", &xff)],
            )
            .await;
        codes.push(s);
    }
    assert_eq!(codes[..10], [401; 10]);
    assert_eq!(
        codes[10], 429,
        "a fresh X-Forwarded-For does not reset the budget"
    );
    for i in 0..5000 {
        h.st.auth.rate_limited(&format!("ip{i}"));
    }
    assert!(h.st.auth.logins.lock().unwrap().len() <= 4096);
}

#[tokio::test]
async fn loopback_ws_token_admission() {
    let h = harness(false);
    let mut q = HashMap::new();
    assert_eq!(
        ws::admit(&h.st, &HeaderMap::new(), &q),
        Err((4401, "unauthorized"))
    );
    q.insert("token".to_string(), h.st.auth.session_token.clone());
    assert_eq!(ws::admit(&h.st, &HeaderMap::new(), &q), Ok(false));
}

#[tokio::test]
async fn spa_static_serving_with_injected_globals() {
    let h = harness(false);
    for p in ["/", "/p/work/"] {
        let (s, hd, b) = h.call("GET", p, None, &[]).await;
        assert_eq!(s, 200);
        assert_eq!(hd["cache-control"], "no-store");
        let html = String::from_utf8(b).unwrap();
        assert!(html.contains("window.__HERMES_AUTH_REQUIRED__=false"));
        assert!(
            !html.contains(&h.st.auth.session_token),
            "token never injected"
        );
    }
    let (s, hd, b) = h.call("GET", "/assets/app.js", None, &[]).await;
    assert_eq!((s, b), (200, b"console.log(1)".to_vec()));
    assert!(
        hd["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    let (s, _, _) = h.call("GET", "/assets/../../etc/passwd", None, &[]).await;
    assert_ne!(s, 500);
}

#[tokio::test]
async fn status_shape() {
    let h = harness(false);
    let (s, v) = h.json("GET", "/api/status", None).await;
    assert_eq!(s, 200);
    for k in [
        "version",
        "release_date",
        "hermes_home",
        "config_path",
        "config_version",
        "latest_config_version",
        "env_path",
        "active_sessions",
        "auth_required",
        "gateway_running",
        "gateway_pid",
        "gateway_state",
        "gateway_exit_reason",
        "gateway_updated_at",
        "gateway_health_url",
        "gateway_platforms",
    ] {
        assert!(v.get(k).is_some(), "{k}");
    }
    assert_eq!(v["latest_config_version"], 57);
    assert_eq!(v["gateway_running"], false);
}

#[tokio::test]
async fn sessions_list_etag_and_empty_store() {
    let h = harness(false);
    let store = hermes_state::Store::open(
        h.home().join("state.db"),
        hermes_state::OpenOptions::default(),
    )
    .unwrap();
    store
        .create_session(&hermes_state::NewSession {
            id: "s1".into(),
            source: "cli".into(),
            ..Default::default()
        })
        .unwrap();
    let mut row = serde_json::Map::new();
    row.insert("role".into(), json!("user"));
    row.insert("content".into(), json!("hello"));
    store.append_message("s1", &mut row).unwrap();
    drop(store);
    let (s, hd, b) = h
        .call(
            "GET",
            "/api/sessions?limit=20&offset=0&order=created",
            None,
            &[],
        )
        .await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["total"], 1);
    let row = &v["sessions"][0];
    assert_eq!(row["id"], "s1");
    assert_eq!(row["is_active"], true);
    assert_eq!(row["profile"], "default");
    let etag = hd["etag"].to_str().unwrap().to_string();
    let (s, _, b) = h
        .call(
            "GET",
            "/api/sessions?limit=20&offset=0&order=created",
            None,
            &[("if-none-match", &etag)],
        )
        .await;
    assert_eq!((s, b.len()), (304, 0));
    let (s, v) = h.json("GET", "/api/sessions?order=weird", None).await;
    assert_eq!(
        (s, v["detail"].as_str()),
        (400, Some("order must be one of: created, recent"))
    );
    let (_, v) = h
        .json(
            "GET",
            "/api/sessions/s1/messages?limit=500&order=latest",
            None,
        )
        .await;
    assert_eq!(v["session_id"], "s1");
    assert_eq!(v["messages"][0]["content"], "hello");
    let (_, v) = h.json("GET", "/api/sessions/search?q=hello", None).await;
    assert_eq!(v["results"][0]["session_id"], "s1");
    let (_, v) = h.json("GET", "/api/sessions/stats", None).await;
    assert_eq!(
        (v["total"].as_i64(), v["messages"].as_i64()),
        (Some(1), Some(1))
    );
    let (_, v) = h
        .json("GET", "/api/sessions/s1/mutation-snapshot", None)
        .await;
    assert_eq!(
        v,
        json!({"session_id": "s1", "exists": true, "runtime_revision": 0, "runtime_generation": null, "project_id": null})
    );
    let (s, v) = h
        .json("PATCH", "/api/sessions/s1", Some(json!({"title": "x"})))
        .await;
    assert_eq!(
        (s, v["detail"].as_str()),
        (409, Some("client_upgrade_required"))
    );
    let (s, v) = h
        .json(
            "PATCH",
            "/api/sessions/s1",
            Some(json!({"title": "x", "request_id": "r"})),
        )
        .await;
    assert_eq!(
        (s, v["detail"].as_str()),
        (409, Some("mutation_identity_required"))
    );
    let (s, v) = h
        .json(
            "DELETE",
            "/api/sessions/nope?request_id=r&expected_revision=0",
            None,
        )
        .await;
    assert_eq!((s, v), (200, json!({"ok": true, "already_absent": true})));
}

#[tokio::test]
async fn config_env_and_schema_routes() {
    let h = harness(false);
    let (s, v) = h.json("GET", "/api/config/schema", None).await;
    assert_eq!(s, 200);
    assert_eq!(v["category_order"][0], "general");
    assert!(v["fields"].as_object().unwrap().len() > 20);
    let (s, v) = h
        .json(
            "PUT",
            "/api/env",
            Some(json!({"key": "OPENAI_API_KEY", "value": "sk-test-1234567890abcdef"})),
        )
        .await;
    assert_eq!((s, v), (200, json!({"ok": true})));
    let (_, v) = h.json("GET", "/api/env", None).await;
    let row = &v["OPENAI_API_KEY"];
    assert_eq!(row["is_set"], true);
    assert_ne!(row["redacted_value"], "sk-test-1234567890abcdef");
    let (_, v) = h
        .json(
            "POST",
            "/api/env/reveal",
            Some(json!({"key": "OPENAI_API_KEY"})),
        )
        .await;
    assert_eq!(
        v,
        json!({"key": "OPENAI_API_KEY", "value": "sk-test-1234567890abcdef"})
    );
    let (s, _) = h
        .json("DELETE", "/api/env", Some(json!({"key": "OPENAI_API_KEY"})))
        .await;
    assert_eq!(s, 200);
    let (s, v) = h
        .json(
            "PUT",
            "/api/config/raw",
            Some(json!({"yaml_text": "a: [1\n"})),
        )
        .await;
    assert_eq!(s, 400);
    assert!(v["detail"].as_str().unwrap().starts_with("Invalid YAML"));
    let (s, _) = h
        .json(
            "PUT",
            "/api/config/raw",
            Some(json!({"yaml_text": "agent:\n  max_turns: 7\n"})),
        )
        .await;
    assert_eq!(s, 200);
    let (_, v) = h.json("GET", "/api/config", None).await;
    assert_eq!(v["agent"]["max_turns"], 7);
    assert!(v.get("model_context_length").is_some());
    let (_, v) = h.json("GET", "/api/config/raw", None).await;
    assert_eq!(v["yaml"], "agent:\n  max_turns: 7\n");
    let (s, v) = h
        .json(
            "POST",
            "/api/model/set",
            Some(json!({"scope": "main", "provider": "openai-api", "model": "gpt-x"})),
        )
        .await;
    assert_eq!((s, v["ok"].as_bool()), (200, Some(true)));
    let (_, v) = h.json("GET", "/api/model/info", None).await;
    assert_eq!(
        (v["model"].as_str(), v["provider"].as_str()),
        (Some("gpt-x"), Some("openai-api"))
    );
    let (_, v) = h.json("GET", "/api/model/auxiliary", None).await;
    assert_eq!(v["tasks"].as_array().unwrap().len(), 11);
    assert_eq!(v["main"]["model"], "gpt-x");
}

#[tokio::test]
async fn cron_routes() {
    let h = harness(false).with_owner();
    let (s, v) = h
        .json("GET", "/api/cron/delivery-targets?profile=default", None)
        .await;
    assert_eq!(s, 200);
    assert_eq!(
        v["targets"][0],
        json!({"id": "local", "name": "Local (save only)", "home_target_set": true, "home_env_var": null})
    );
    let (s, job) = h
        .json(
            "POST",
            "/api/cron/jobs?profile=default",
            Some(json!({"name": "n", "prompt": "hi", "schedule": "every 2h", "deliver": "local"})),
        )
        .await;
    assert_eq!(s, 200, "{job}");
    assert_eq!(job["profile"], "default");
    let id = job["id"].as_str().unwrap().to_string();
    let (_, list) = h.json("GET", "/api/cron/jobs?profile=all", None).await;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|j| j["id"] == id.as_str())
    );
    let (s, j) = h
        .json(
            "POST",
            &format!("/api/cron/jobs/{id}/pause?profile=default"),
            None,
        )
        .await;
    assert_eq!((s, j["enabled"].as_bool()), (200, Some(false)));
    let (s, j) = h
        .json(
            "PUT",
            &format!("/api/cron/jobs/{id}?profile=default"),
            Some(json!({"updates": {"name": "m"}})),
        )
        .await;
    assert_eq!((s, j["name"].as_str()), (200, Some("m")));
    let (s, v) = h
        .json(
            "DELETE",
            &format!("/api/cron/jobs/{id}?profile=default"),
            None,
        )
        .await;
    assert_eq!((s, v), (200, json!({"ok": true})));
    let (s, _) = h
        .json(
            "DELETE",
            &format!("/api/cron/jobs/{id}?profile=default"),
            None,
        )
        .await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn logs_memory_pairing_hooks_webhooks() {
    let h = harness(false);
    let (s, v) = h.json("GET", "/api/logs?file=nope", None).await;
    assert_eq!(
        (s, v["detail"].as_str()),
        (400, Some("Unknown log file: nope"))
    );
    std::fs::create_dir_all(h.home().join("logs")).unwrap();
    std::fs::write(h.home().join("logs/agent.log"), "a INFO x\nb ERROR y\n").unwrap();
    let (_, v) = h
        .json("GET", "/api/logs?file=agent&level=ERROR", None)
        .await;
    assert_eq!(v, json!({"file": "agent", "lines": ["b ERROR y"]}));
    std::fs::write(h.home().join("memories/MEMORY.md"), "abc").unwrap();
    let (_, v) = h.json("GET", "/api/memory", None).await;
    assert_eq!(v["builtin_files"], json!({"memory": 3, "user": 0}));
    assert_eq!(v["active"], "builtin");
    let (_, v) = h
        .json(
            "POST",
            "/api/memory/reset",
            Some(json!({"target": "memory"})),
        )
        .await;
    assert_eq!(v, json!({"ok": true, "deleted": ["MEMORY.md"]}));
    let (s, _) = h
        .json(
            "POST",
            "/api/memory/reset",
            Some(json!({"target": "bogus"})),
        )
        .await;
    assert_eq!(s, 400);
    let (_, v) = h.json("GET", "/api/pairing", None).await;
    assert_eq!(v, json!({"pending": [], "approved": []}));
    let (s, v) = h
        .json(
            "POST",
            "/api/pairing/approve",
            Some(json!({"platform": "", "request_id": ""})),
        )
        .await;
    assert_eq!(
        (s, v["detail"].as_str()),
        (400, Some("platform and request_id or code are required"))
    );
    // hooks
    let (s, v) = h
        .json(
            "POST",
            "/api/ops/hooks",
            Some(json!({"event": "pre_tool_call", "command": "/bin/true", "approve": true})),
        )
        .await;
    assert_eq!(
        (s, v),
        (
            200,
            json!({"ok": true, "event": "pre_tool_call", "command": "/bin/true", "approved": true})
        )
    );
    let (_, v) = h.json("GET", "/api/ops/hooks", None).await;
    assert_eq!(v["hooks"][0]["command"], "/bin/true");
    assert_eq!(v["hooks"][0]["allowed"], true);
    assert!(
        v["valid_events"]
            .as_array()
            .unwrap()
            .contains(&json!("pre_tool_call"))
    );
    let (s, _) = h
        .json(
            "DELETE",
            "/api/ops/hooks",
            Some(json!({"event": "pre_tool_call", "command": "/bin/true"})),
        )
        .await;
    assert_eq!(s, 200);
    let (_, v) = h.json("GET", "/api/ops/hooks", None).await;
    assert_eq!(v["hooks"], json!([]));
    // webhooks
    let (s, v) = h
        .json(
            "POST",
            "/api/webhooks",
            Some(json!({"name": "gh", "events": ["push"]})),
        )
        .await;
    assert_eq!(
        (s, v["detail"].as_str()),
        (
            400,
            Some("Webhook platform is not enabled. Enable it from the Webhooks page first.")
        )
    );
    let (_, v) = h.json("POST", "/api/webhooks/enable", None).await;
    assert_eq!(v["enabled"], true);
    let (s, v) = h
        .json(
            "POST",
            "/api/webhooks",
            Some(json!({"name": "My Hook", "events": ["push", " "]})),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(v["name"], "my-hook");
    assert_eq!(v["url"], "http://localhost:8644/webhooks/my-hook");
    assert_eq!(v["signature"], "generic");
    assert!(v["secret"].as_str().unwrap().len() >= 32);
    let (_, v) = h.json("GET", "/api/webhooks", None).await;
    assert_eq!(v["subscriptions"][0]["secret_set"], true);
    assert!(v["subscriptions"][0].get("secret").is_none());
    let (_, v) = h
        .json(
            "PUT",
            "/api/webhooks/my-hook/enabled",
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!(v, json!({"ok": true, "name": "my-hook", "enabled": false}));
    let (s, _) = h.json("DELETE", "/api/webhooks/missing", None).await;
    assert_eq!(s, 404);
    let (_, v) = h.json("GET", "/api/messaging/platforms", None).await;
    let ids: Vec<&str> = v["platforms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["telegram", "discord", "mattermost", "slack", "webhook"]
    );
    for (body, want) in [
        (json!({"env": {"SLACK_BOT_TOKEN": "xapp-1"}}), 400),
        (
            json!({"env": {"SLACK_BOT_TOKEN": "xoxb-1", "SLACK_ALLOWED_USERS": "nope"}}),
            400,
        ),
        (
            json!({"env": {"SLACK_BOT_TOKEN": "xoxb-1", "SLACK_ALLOWED_USERS": "U01ABC, *"}}),
            200,
        ),
    ] {
        let (s, _) = h
            .json("PUT", "/api/messaging/platforms/slack", Some(body))
            .await;
        assert_eq!(s, want);
    }
    let (_, v) = h.json("GET", "/api/messaging/platforms", None).await;
    let slack = &v["platforms"][3]["env_vars"];
    assert_eq!(slack[0]["is_set"], true, "valid write lands");
    assert_eq!(slack[2]["value"], "U01ABC, *");
}

#[test]
fn password_line_reader() {
    let mut r = std::io::Cursor::new(b"secret\r\nrest".to_vec());
    assert_eq!(read_password_line(&mut r).unwrap(), "secret");
    let mut r = std::io::Cursor::new(vec![b'a'; 2000]);
    assert!(read_password_line(&mut r).is_err());
}

#[test]
fn store_basic_auth_writes_hash_never_password() {
    let dir = tempfile::tempdir().unwrap();
    hermes_core::home::ensure_hermes_home(dir.path()).unwrap();
    assert!(store_basic_auth(dir.path(), "admin", "pw123").unwrap());
    let text = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
    assert!(!text.contains("pw123"));
    let cfg = load_config(dir.path());
    let b = auth::BasicAuth::from_config(&cfg).unwrap();
    assert!(b.check("admin", "pw123"));
    assert!(
        !store_basic_auth(dir.path(), "admin", "x").unwrap(),
        "secret kept"
    );
}

#[tokio::test]
async fn maintenance_goes_through_the_owner() {
    let h = harness(false).with_owner();
    let (s, v) = h
        .json("POST", "/api/sessions/import", Some(json!({"request_id": "r", "expected_revision": 0, "sessions": [
            {"id": "imp1", "title": "Imported", "messages": [{"role": "user", "content": "hi", "bogus": 1}], "ended_at": 1.0},
            {"id": "imp2", "ended_at": 1.0},
            {"id": "../bad"},
        ]})))
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (v["imported"].as_i64(), v["ok"].as_bool()),
        (Some(2), Some(false))
    );
    assert_eq!(
        v["errors"][0],
        json!({"index": 2, "error": "session id is required"})
    );
    let (_, again) = h
        .json(
            "POST",
            "/api/sessions/import",
            Some(json!({"request_id": "r", "expected_revision": 0, "sessions": [{"id": "imp1"}]})),
        )
        .await;
    assert_eq!(again["skipped_ids"], json!(["imp1"]));
    let (_, v) = h
        .json("GET", "/api/sessions/imp1/messages?limit=10", None)
        .await;
    assert_eq!(v["messages"][0]["content"], "hi");
    let (_, v) = h.json("GET", "/api/sessions/empty/count", None).await;
    assert_eq!(v["count"], 1);
    let (_, v) = h.json("DELETE", "/api/sessions/empty", None).await;
    assert_eq!(v, json!({"ok": true, "deleted": 1}));
    let (_, v) = h
        .json(
            "POST",
            "/api/sessions/bulk-delete",
            Some(json!({"ids": ["imp1", "missing"]})),
        )
        .await;
    assert_eq!(
        (v["ok"].as_bool(), v["deleted"].as_i64()),
        (Some(true), Some(1))
    );
    let (s, v) = h
        .json(
            "POST",
            "/api/sessions/prune",
            Some(json!({"older_than_days": 1})),
        )
        .await;
    assert_eq!((s, v["ok"].as_bool()), (200, Some(true)));
    let (s, _) = h
        .json(
            "POST",
            "/api/sessions/prune",
            Some(json!({"older_than_days": 0})),
        )
        .await;
    assert_eq!(s, 422);
}

/// `test_web_routers_destructive_profile_scope.py`: while several profiles are served an
/// unnamed destructive/privileged request is refused (400) and nothing happens; on a single-
/// profile host an unnamed request still means the launch profile.
#[tokio::test]
async fn destructive_routes_refuse_an_unnamed_profile_while_multiplexing() {
    use std::sync::atomic::Ordering;
    let h = harness(false);
    let mem = h.home().join("memories/MEMORY.md");
    std::fs::write(&mem, "keep").unwrap();
    std::fs::write(
        h.home().join("webhook_subscriptions.json"),
        r#"{"alerts": {"secret": "s", "events": []}}"#,
    )
    .unwrap();
    h.st.multiplex.store(true, Ordering::Relaxed);
    let calls: [(&str, &str, Option<Value>); 7] = [
        ("POST", "/api/memory/reset", Some(json!({"target": "all"}))),
        ("DELETE", "/api/webhooks/alerts", None),
        (
            "POST",
            "/api/ops/hooks",
            Some(json!({"event": "pre_tool_call", "command": "/bin/armed"})),
        ),
        (
            "DELETE",
            "/api/ops/hooks",
            Some(json!({"event": "pre_tool_call", "command": "/bin/true"})),
        ),
        ("DELETE", "/api/sessions/empty", None),
        (
            "POST",
            "/api/sessions/bulk-delete",
            Some(json!({"ids": ["abc"]})),
        ),
        (
            "POST",
            "/api/sessions/prune",
            Some(json!({"older_than_days": 30})),
        ),
    ];
    for (m, p, b) in calls {
        let (s, v) = h.json(m, p, b).await;
        assert_eq!(s, 400, "{m} {p}: {v}");
        assert!(
            v["detail"]
                .as_str()
                .unwrap()
                .contains("requires an explicit profile")
        );
    }
    assert!(mem.exists());
    assert!(
        std::fs::read_to_string(h.home().join("webhook_subscriptions.json"))
            .unwrap()
            .contains("alerts")
    );
    assert!(
        !std::fs::read_to_string(h.home().join("config.yaml"))
            .unwrap_or_default()
            .contains("/bin/armed")
    );
    // Single-profile host: unnamed = the launch profile.
    h.st.multiplex.store(false, Ordering::Relaxed);
    let (s, _) = h
        .json("POST", "/api/memory/reset", Some(json!({"target": "all"})))
        .await;
    assert_eq!(s, 200);
    assert!(!mem.exists());
}
