//! The real agent through the owner (`agent_bridge::factory`): a turn returns when it completes,
//! and what the agent emits afterwards — the model-generated `session.title` — still reaches the
//! session's event stream.
#![cfg(unix)]

use axum::Router;
use axum::body::Body;
use axum::http::Response;
use axum::routing::post;
use hermes_gateway::client::{Discovery, connect_endpoint, discover};
use hermes_gateway::runtime::{OwnerOptions, start_owner};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn chunk(delta: Value, finish: Option<&str>) -> String {
    let mut c = json!({"id": "c", "object": "chat.completion.chunk", "model": "mock-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    if finish.is_some() {
        c["usage"] = json!({"prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13});
    }
    format!("data: {c}\n\n")
}

/// Chat turns answer at once; the title request (`response_format`) answers after the turn ended.
async fn completions(body: String) -> Response<Body> {
    let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let title = req.get("response_format").is_some();
    let text = if title {
        tokio::time::sleep(Duration::from_millis(600)).await;
        "Release Notes Digest"
    } else {
        "Here is the summary."
    };
    if req["stream"] == true {
        let sse = [
            chunk(json!({"role": "assistant", "content": text}), None),
            chunk(json!({}), Some("stop")),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(sse))
            .unwrap();
    }
    let j = json!({"id": "c", "object": "chat.completion", "model": "mock-model",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13}});
    Response::builder()
        .header("content-type", "application/json")
        .body(Body::from(j.to_string()))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_session_title_arrives_after_the_turn() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let app = Router::new().route("/v1/chat/completions", post(completions));
        axum::serve(listener, app).await.unwrap();
    });
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    std::fs::write(
        home.join("config.yaml"),
        format!(
            "model:\n  provider: custom\n  base_url: {url}\n  default: mock-model\n  api_key: sk-test\n\
             memory:\n  memory_enabled: false\n  user_profile_enabled: false\n\
             auxiliary:\n  background_review:\n    enabled: false\n\
             prompt_caching:\n  enabled: false\n"
        ),
    )
    .unwrap();
    let _rt = start_owner(OwnerOptions {
        home: home.clone(),
        config: Arc::new(hermes_core::Config::load(&home).unwrap()),
        factory: hermes_gateway::agent_bridge::factory(),
        verbs: Default::default(),
    })
    .await
    .unwrap();
    let h = home.clone();
    let Discovery::Ready(ep) = tokio::task::spawn_blocking(move || discover(&h))
        .await
        .unwrap()
    else {
        panic!()
    };
    let mut c = connect_endpoint(&ep, None).await.unwrap();
    let sid = c
        .rpc(
            "session.create",
            json!({"source": "cli", "cwd": home.to_string_lossy()}),
        )
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    c.rpc(
        "prompt.submit",
        json!({"session_id": sid, "text": "Summarize the release notes for version two please"}),
    )
    .await
    .unwrap();
    let mut completed = false;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(20), c.next_event())
            .await
            .expect("event in time")
            .expect("connection open");
        match ev["type"].as_str() {
            Some("message.complete") => {
                assert_eq!(ev["payload"]["text"], "Here is the summary.");
                completed = true;
            }
            Some("session.title") if ev["payload"]["title"] == "Release Notes Digest" => {
                assert!(completed, "the model title lands after the turn: {ev}");
                break;
            }
            _ => {}
        }
    }
    // The owner's session state follows the late title too.
    let info = c
        .rpc("session.info", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(info["title"], "Release Notes Digest");
}

/// `agent.disabled_toolsets` from config.yaml reaches the real agent of every owner surface:
/// messaging, the API server, cron and `session.create`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_toolsets_bind_every_surface() {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let sink = seen.clone();
    tokio::spawn(async move {
        let handler = move |body: String| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(&body).unwrap());
            completions(body)
        };
        let app = Router::new().route("/v1/chat/completions", post(handler));
        axum::serve(listener, app).await.unwrap();
    });
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    std::fs::write(
        home.join("config.yaml"),
        format!(
            "model:\n  provider: custom\n  base_url: {url}\n  default: mock-model\n  api_key: sk-test\n\
             agent:\n  disabled_toolsets: [session_search]\n\
             memory:\n  memory_enabled: false\n  user_profile_enabled: false\n\
             auxiliary:\n  background_review:\n    enabled: false\n  title_generation:\n    enabled: false\n\
             prompt_caching:\n  enabled: false\n"
        ),
    )
    .unwrap();
    let rt = start_owner(OwnerOptions {
        home: home.clone(),
        config: Arc::new(hermes_core::Config::load(&home).unwrap()),
        factory: hermes_gateway::agent_bridge::factory(),
        verbs: Default::default(),
    })
    .await
    .unwrap();
    for source in ["telegram", "mattermost", "api_server", "cron", "cli"] {
        seen.lock().unwrap().clear();
        let live = rt
            .authority
            .open_session(None, source, source, None, None, None, None, None)
            .unwrap();
        let receipt = rt
            .authority
            .submit(&live, "test", source, "go", None)
            .unwrap();
        let aid = receipt["admission_id"].as_str().unwrap();
        let settled = rt.authority.wait_settled(&live, aid);
        let (outcome, _) = tokio::time::timeout(Duration::from_secs(20), settled)
            .await
            .expect("turn in time")
            .unwrap();
        assert_eq!(outcome, "completed", "{source}");
        let requests = seen.lock().unwrap().clone();
        let tools = requests[0]["tools"].to_string();
        assert!(tools.contains("\"read_file\""), "{source}: {tools}");
        assert!(!tools.contains("\"name\":\"session_search\""), "{source}");
    }
}
