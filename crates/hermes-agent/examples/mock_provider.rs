//! OpenAI-compatible mock provider with a fixed answer (benchmarks, end-to-end checks).
//!
//! `cargo run -p hermes-agent --example mock_provider -- --port 18080 [--answer TEXT]`

use axum::Router;
use axum::body::Body;
use axum::http::Response;
use axum::routing::{get, post};
use serde_json::{Value, json};

fn arg(name: &str) -> Option<String> {
    let mut it = std::env::args().skip_while(|a| a != name);
    it.next().and(it.next())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let port: u16 = arg("--port").and_then(|p| p.parse().ok()).unwrap_or(18080);
    let answer = arg("--answer").unwrap_or_else(|| "Hello from the mock provider.".into());
    let reply = answer.clone();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |body: String| {
                let answer = reply.clone();
                async move {
                    let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let model = req["model"].as_str().unwrap_or("mock-model").to_string();
                    let usage = json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15});
                    if req["stream"].as_bool().unwrap_or(false) {
                        let c = |delta: Value, finish: Value| {
                            let mut v = json!({"id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": model,
                                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
                            if !finish.is_null() {
                                v["usage"] = usage.clone();
                            }
                            format!("data: {v}\n\n")
                        };
                        let body = [
                            c(json!({"role": "assistant", "content": answer}), Value::Null),
                            c(json!({}), json!("stop")),
                            "data: [DONE]\n\n".to_string(),
                        ]
                        .concat();
                        Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
                    } else {
                        let v = json!({"id": "chatcmpl-mock", "object": "chat.completion", "model": model,
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": answer}, "finish_reason": "stop"}],
                            "usage": usage});
                        Response::builder().header("content-type", "application/json").body(Body::from(v.to_string())).unwrap()
                    }
                }
            }),
        )
        .route(
            "/v1/models",
            get(|| async { axum::Json(json!({"object": "list", "data": [{"id": "mock-model", "object": "model", "context_length": 128000}]})) }),
        );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    eprintln!("mock provider listening on http://127.0.0.1:{port}/v1 (answer: {answer:?})");
    axum::serve(listener, app).await.expect("serve");
}
