//! Scripted OpenAI-compatible mock provider (axum) for loop tests.
#![allow(dead_code)]

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Response, StatusCode};
use axum::routing::post;
use hermes_agent::{Agent, AgentOptions};
use hermes_core::Config;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One scripted completion.
pub enum Reply {
    Text(String),
    /// `(name, arguments)` tool calls in one assistant message.
    Tools(Vec<(String, Value)>),
    /// HTTP error status with a body.
    Error(u16, String),
    /// First chunk, then a long pause before the rest (interrupt window).
    Slow(String, Duration),
    /// A tool call with raw (possibly invalid) argument text.
    RawTool(String, String),
    /// Text cut by the output cap (`finish_reason: length`).
    Length(String),
    /// HTTP error with a `Retry-After` header (seconds).
    RetryAfter(u16, u64),
}

type Hook = Box<dyn FnMut(usize) + Send>;

#[derive(Clone)]
struct St {
    script: Arc<Mutex<VecDeque<Reply>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    hook: Arc<Mutex<Option<Hook>>>,
}

pub struct Mock {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Value>>>,
    hook: Arc<Mutex<Option<Hook>>>,
}

impl Mock {
    /// Called with the 0-based request number as each request arrives.
    pub fn on_request(&self, f: impl FnMut(usize) + Send + 'static) {
        *self.hook.lock().unwrap() = Some(Box::new(f));
    }

    pub fn request(&self, n: usize) -> Value {
        self.requests.lock().unwrap()[n].clone()
    }

    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    let mut c = json!({"id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "mock-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    if finish.is_some() {
        c["usage"] = json!({"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110});
    }
    format!("data: {c}\n\n")
}

async fn completions(State(st): State<St>, body: String) -> Response<Body> {
    let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let n = {
        let mut r = st.requests.lock().unwrap();
        r.push(req);
        r.len() - 1
    };
    if let Some(h) = st.hook.lock().unwrap().as_mut() {
        h(n);
    }
    let reply = st
        .script
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or(Reply::Text("done".into()));
    let sse = |parts: Vec<String>| {
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(parts.concat()))
            .unwrap()
    };
    match reply {
        Reply::Text(t) => sse(vec![
            chunk(json!({"role": "assistant", "content": t}), None),
            chunk(json!({}), Some("stop")),
            "data: [DONE]\n\n".into(),
        ]),
        Reply::Tools(calls) => {
            let tcs: Vec<Value> = calls
                .iter()
                .enumerate()
                .map(|(i, (name, args))| {
                    json!({"index": i, "id": format!("call_{n}_{i}"), "type": "function",
                           "function": {"name": name, "arguments": args.to_string()}})
                })
                .collect();
            sse(vec![
                chunk(json!({"role": "assistant", "tool_calls": tcs}), None),
                chunk(json!({}), Some("tool_calls")),
                "data: [DONE]\n\n".into(),
            ])
        }
        Reply::Error(status, body) => Response::builder()
            .status(StatusCode::from_u16(status).unwrap())
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
        Reply::RawTool(name, args) => sse(vec![
            chunk(
                json!({"role": "assistant", "tool_calls": [{"index": 0, "id": format!("call_{n}_0"), "type": "function",
                       "function": {"name": name, "arguments": args}}]}),
                None,
            ),
            chunk(json!({}), Some("tool_calls")),
            "data: [DONE]\n\n".into(),
        ]),
        Reply::Length(t) => sse(vec![
            chunk(json!({"role": "assistant", "content": t}), None),
            chunk(json!({}), Some("length")),
            "data: [DONE]\n\n".into(),
        ]),
        Reply::RetryAfter(status, secs) => Response::builder()
            .status(StatusCode::from_u16(status).unwrap())
            .header("content-type", "application/json")
            .header("retry-after", secs.to_string())
            .body(Body::from(
                r#"{"error": {"message": "slow down", "type": "rate_limit_error"}}"#,
            ))
            .unwrap(),
        Reply::Slow(first, pause) => {
            let (tx, rx) = futures::channel::mpsc::unbounded::<Result<String, std::io::Error>>();
            tokio::spawn(async move {
                let _ = tx.unbounded_send(Ok(chunk(
                    json!({"role": "assistant", "content": first}),
                    None,
                )));
                tokio::time::sleep(pause).await;
                let _ = tx.unbounded_send(Ok(chunk(json!({"content": " (late)"}), None)));
                let _ = tx.unbounded_send(Ok(chunk(json!({}), Some("stop"))));
                let _ = tx.unbounded_send(Ok("data: [DONE]\n\n".into()));
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(rx))
                .unwrap()
        }
    }
}

pub async fn start(script: Vec<Reply>) -> Mock {
    let st = St {
        script: Arc::new(Mutex::new(script.into())),
        requests: Arc::default(),
        hook: Arc::default(),
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Mock {
        url: format!("http://{addr}/v1"),
        requests: st.requests,
        hook: st.hook,
    }
}

/// Config routing the main model to `url` (custom endpoint), merged with `extra`.
pub fn config(url: &str, extra: Value) -> Config {
    let mut tree = json!({
        "model": {"provider": "custom", "base_url": url, "default": "mock-model", "api_key": "sk-test"},
        "memory": {"memory_enabled": false, "user_profile_enabled": false},
        "auxiliary": {"title_generation": {"enabled": false}, "background_review": {"enabled": false}},
        "prompt_caching": {"enabled": false},
    });
    if let (Some(t), Value::Object(e)) = (tree.as_object_mut(), extra) {
        for (k, v) in e {
            t.insert(k, v);
        }
    }
    Config { tree }
}

pub async fn agent(home: &Path, config: Config) -> Agent {
    let mut o = AgentOptions::new(home, Arc::new(config), "cli", home);
    o.retry_wait_scale = 0.0;
    o.enabled_toolsets = Some(vec!["file".into()]);
    Agent::new(o).await.expect("agent")
}

/// Role sequence of a recorded request's `messages`.
pub fn roles(req: &Value) -> Vec<String> {
    req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap_or("").to_string())
        .collect()
}
