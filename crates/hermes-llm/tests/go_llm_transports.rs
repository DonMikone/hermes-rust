//! Go `internal/llm/{llm,anthropic,openai}` tests translated onto the Rust transports, end to end
//! over HTTP against a scripted local server. Expectations follow upstream @ pin where Go differs
//! (`// upstream drift:` notes).

use futures::StreamExt;
use hermes_llm::error::{ApiError, ClassifyCtx, FailoverReason, classify, classify_llm};
use hermes_llm::{ChatRequest, LlmError, Message, StreamEvent, Transport};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Default, Clone)]
struct Seen {
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Seen {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    }
}

/// One-shot HTTP server: answers every request with `status`, `extra` headers and an SSE `body`.
async fn serve(status: u16, extra: &'static str, body: String) -> (String, Arc<Mutex<Seen>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut got = Vec::new();
            let mut buf = vec![0u8; 65536];
            let (head, req_body) = loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got).to_string();
                if let Some(i) = text.find("\r\n\r\n") {
                    let len = text[..i]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if got.len() >= i + 4 + len || n == 0 {
                        break (text[..i].to_string(), text[i + 4..].to_string());
                    }
                }
                if n == 0 {
                    break (text, String::new());
                }
            };
            let mut lines = head.lines();
            let path = lines
                .next()
                .unwrap_or("")
                .split(' ')
                .nth(1)
                .unwrap_or("")
                .to_string();
            let headers = lines
                .filter_map(|l| {
                    l.split_once(':')
                        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                })
                .collect();
            *s.lock().unwrap() = Seen {
                path,
                headers,
                body: serde_json::from_str(&req_body).unwrap_or(Value::Null),
            };
            let resp = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: text/event-stream\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    (format!("http://{addr}"), seen)
}

fn event(name: &str, data: &str) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

fn sse(lines: &[&str]) -> String {
    lines.iter().map(|l| format!("data: {l}\n\n")).collect()
}

fn user(text: &str) -> Message {
    Message {
        role: "user".into(),
        content: Some(json!(text)),
        ..Default::default()
    }
}

struct Out {
    text: String,
    reasoning: String,
    tool_deltas: usize,
    usage: Option<Value>,
    message: Message,
    finish: Option<String>,
}

async fn stream(t: Transport, req: &ChatRequest) -> Result<Out, LlmError> {
    let mut s = t.stream(req).await?;
    let mut o = Out {
        text: String::new(),
        reasoning: String::new(),
        tool_deltas: 0,
        usage: None,
        message: Message::default(),
        finish: None,
    };
    while let Some(ev) = s.next().await {
        match ev? {
            StreamEvent::TextDelta(t) => o.text.push_str(&t),
            StreamEvent::ReasoningDelta(t) => o.reasoning.push_str(&t),
            StreamEvent::ToolCallDelta { .. } => o.tool_deltas += 1,
            StreamEvent::Usage(u) => o.usage = Some(u),
            StreamEvent::Done {
                message,
                finish_reason,
            } => {
                o.message = *message;
                o.finish = finish_reason;
                return Ok(o);
            }
        }
    }
    Err(LlmError::EmptyStream("no Done".into()))
}

fn retryable(e: &LlmError) -> bool {
    classify_llm(e, &ClassifyCtx::default()).retryable
}

const TOOL_STREAM: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"stop_reason":null,"usage":{"input_tokens":12,"output_tokens":1,"cache_read_input_tokens":100,"cache_creation_input_tokens":7}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Reading."}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tu_1","name":"read_file","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":2}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":30}}

event: message_stop
data: {"type":"message_stop"}

"#;

fn anthropic_req(base: &str, key: &str, messages: Vec<Message>) -> ChatRequest {
    ChatRequest {
        base_url: base.into(),
        api_key: key.into(),
        model: "claude-opus-5-5".into(),
        provider: "anthropic".into(),
        messages,
        ..Default::default()
    }
}

fn read_file_tool() -> Value {
    json!({"type": "function", "function": {"name": "read_file", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}}})
}

#[tokio::test]
async fn anthropic_stream_tool_use() {
    let (base, seen) = serve(200, "", TOOL_STREAM.into()).await;
    let mut req = anthropic_req(
        &base,
        "sk-ant-api-test",
        vec![
            Message {
                role: "system".into(),
                content: Some(json!("stable")),
                ..Default::default()
            },
            user("read a.txt"),
        ],
    );
    req.tools = vec![read_file_tool()];
    let o = stream(Transport::AnthropicMessages, &req).await.unwrap();
    let s = seen.lock().unwrap().clone();
    assert_eq!(s.path, "/v1/messages");
    assert_eq!(s.header("x-api-key"), Some("sk-ant-api-test"));
    assert!(s.header("anthropic-version").is_some());
    assert_eq!(s.body["stream"], true);
    assert_eq!(
        (o.text.as_str(), o.reasoning.as_str()),
        ("Reading.", "plan")
    );
    assert!(o.tool_deltas >= 1);
    // upstream drift: OpenAI finish vocabulary (`tool_use` → `tool_calls`).
    assert_eq!(o.finish.as_deref(), Some("tool_calls"));
    assert_eq!(o.message.text(), "Reading.");
    let tc = &o.message.tool_calls.as_ref().unwrap()[0];
    assert_eq!(
        (tc["id"].as_str(), tc["function"]["name"].as_str()),
        (Some("tu_1"), Some("read_file"))
    );
    let args: Value = serde_json::from_str(tc["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args["path"], "a.txt");
    let u = hermes_llm::usage::normalize_usage(
        o.usage.as_ref().unwrap(),
        "anthropic",
        "anthropic_messages",
    );
    assert_eq!(
        (u.cache_read_tokens, u.cache_write_tokens, u.output_tokens),
        (100, 7, 30)
    );
    assert!(
        o.message.extra.contains_key("anthropic_content_blocks"),
        "native replay form kept"
    );
}

#[tokio::test]
async fn anthropic_replay_keeps_thinking_and_merges_tool_results() {
    let (base, _) = serve(200, "", TOOL_STREAM.into()).await;
    let first = stream(
        Transport::AnthropicMessages,
        &anthropic_req(&base, "k", vec![user("go")]),
    )
    .await
    .unwrap()
    .message;
    let stored = serde_json::to_string(&first).unwrap();
    let tool = |id: &str, c: &str| Message {
        role: "tool".into(),
        tool_call_id: Some(id.into()),
        content: Some(json!(c)),
        ..Default::default()
    };
    // Tools must be offered: without them upstream flattens tool turns to text.
    let mut req = anthropic_req(
        "https://api.anthropic.com",
        "k",
        vec![
            user("go"),
            first,
            tool("tu_1", "data"),
            tool("tu_2", "boom"),
        ],
    );
    req.tools = vec![read_file_tool()];
    let body = hermes_llm::wire::build(Transport::AnthropicMessages, &req);
    let msgs = body["messages"].as_array().unwrap();
    // upstream drift: a result for an unknown tool id (tu_2) is dropped as an orphan
    // (`anthropic_adapter` orphan repair), and there is no `is_error` flag on tool rows.
    assert_eq!(msgs.len(), 3, "{body}");
    let asst = &msgs[1]["content"][0];
    assert_eq!(
        (asst["type"].as_str(), asst["signature"].as_str()),
        (Some("thinking"), Some("sig"))
    );
    assert_eq!(msgs[2]["role"], "user");
    assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
    // Stored history never picks up this request's cache markers.
    assert!(!stored.contains("cache_control"));
}

#[tokio::test]
async fn anthropic_stream_errors() {
    let (base, _) = serve(
        529,
        "",
        r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#.into(),
    )
    .await;
    let e = stream(
        Transport::AnthropicMessages,
        &anthropic_req(&base, "k", vec![user("x")]),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(e, LlmError::Http { status: 529, .. }) && retryable(&e),
        "{e}"
    );

    let (base, _) = serve(
        429,
        "retry-after: 9\r\n",
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"busy"}}"#.into(),
    )
    .await;
    let e = stream(
        Transport::AnthropicMessages,
        &anthropic_req(&base, "k", vec![user("x")]),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(e, LlmError::Http { retry_after: Some(r), .. } if r == 9.0),
        "{e}"
    );

    let (base, _) = serve(
        400,
        "",
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#.into(),
    )
    .await;
    let e = stream(
        Transport::AnthropicMessages,
        &anthropic_req(&base, "k", vec![user("x")]),
    )
    .await
    .err()
    .unwrap();
    assert!(!retryable(&e), "{e}");

    let body = event(
        "message_start",
        r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"m","content":[],"usage":{"input_tokens":1,"output_tokens":1}}}"#,
    );
    let (base, _) = serve(200, "", body).await;
    let e = stream(
        Transport::AnthropicMessages,
        &anthropic_req(&base, "k", vec![user("x")]),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(e, LlmError::EmptyStream(_)) && retryable(&e),
        "{e}"
    );
}

fn cut_tool_stream(stop: &str, with_tool: bool) -> String {
    let mut b = event(
        "message_start",
        r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"m","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1}}}"#,
    );
    b += &event(
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    );
    b += &event(
        "content_block_delta",
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"cut"}}"#,
    );
    b += &event(
        "content_block_stop",
        r#"{"type":"content_block_stop","index":0}"#,
    );
    if with_tool {
        b += &event(
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tu_9","name":"terminal","input":{}}}"#,
        );
        b += &event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"rm -rf /tm"}}"#,
        );
        b += &event(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":1}"#,
        );
    }
    b += &event(
        "message_delta",
        &format!(
            r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop}"}},"usage":{{"output_tokens":40}}}}"#
        ),
    );
    b += &event("message_stop", r#"{"type":"message_stop"}"#);
    b
}

// Go anthropic/truncation_stop_test.go — upstream drift: `end_turn` stays `stop` even with tool_use
// blocks (`anthropic_adapter` stop-reason map); the loop keys on the tool calls themselves.
#[tokio::test]
async fn anthropic_max_tokens_wins_over_tool_use_blocks() {
    for (stop, with_tool, want) in [
        ("max_tokens", true, "length"),
        ("max_tokens", false, "length"),
        ("tool_use", true, "tool_calls"),
        ("end_turn", true, "stop"),
        ("end_turn", false, "stop"),
    ] {
        let (base, _) = serve(200, "", cut_tool_stream(stop, with_tool)).await;
        let o = stream(
            Transport::AnthropicMessages,
            &anthropic_req(&base, "k", vec![user("go")]),
        )
        .await
        .unwrap();
        assert_eq!(o.finish.as_deref(), Some(want), "{stop} tools={with_tool}");
    }
}

#[tokio::test]
async fn anthropic_truncated_tool_use_replays_with_paired_row() {
    let (base, _) = serve(200, "", cut_tool_stream("max_tokens", true)).await;
    let m = stream(
        Transport::AnthropicMessages,
        &anthropic_req(&base, "k", vec![user("go")]),
    )
    .await
    .unwrap()
    .message;
    let calls = m.tool_calls.clone().unwrap();
    assert_eq!(calls.len(), 1);
    let id = calls[0]["id"].as_str().unwrap().to_string();
    let args = calls[0]["function"]["arguments"].as_str().unwrap();
    assert!(
        serde_json::from_str::<Value>(args).is_ok(),
        "truncated args must serialize as JSON: {args}"
    );
    let tool = Message {
        role: "tool".into(),
        tool_call_id: Some(id),
        content: Some(json!("not executed")),
        ..Default::default()
    };
    let mut replay = anthropic_req("https://api.anthropic.com", "k", vec![user("go"), m, tool]);
    replay.tools = vec![
        json!({"type": "function", "function": {"name": "terminal", "parameters": {"type": "object"}}}),
    ];
    let body = hermes_llm::wire::build(Transport::AnthropicMessages, &replay);
    assert!(serde_json::to_string(&body).is_ok());
    assert_eq!(body["messages"].as_array().unwrap().len(), 3);
}

fn chat_req(base: &str, key: &str, messages: Vec<Message>) -> ChatRequest {
    ChatRequest {
        base_url: base.into(),
        api_key: key.into(),
        model: "m".into(),
        provider: "custom".into(),
        messages,
        ..Default::default()
    }
}

#[tokio::test]
async fn openai_stream_text() {
    let body = sse(&[
        r#"{"choices":[{"delta":{"content":"<think>hmm</think>Hel"}}]}"#,
        r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":"stop"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":4}}}"#,
        "[DONE]",
    ]);
    let (base, seen) = serve(200, "", body).await;
    let sys = Message {
        role: "system".into(),
        content: Some(json!("a\n\nb")),
        ..Default::default()
    };
    let o = stream(
        Transport::ChatCompletions,
        &chat_req(&format!("{base}/v1/"), "k", vec![sys, user("hi")]),
    )
    .await
    .unwrap();
    let s = seen.lock().unwrap().clone();
    assert_eq!(s.path, "/v1/chat/completions");
    assert_eq!(s.header("authorization"), Some("Bearer k"));
    assert_eq!(
        s.body["messages"][0],
        json!({"role": "system", "content": "a\n\nb"})
    );
    assert_eq!(s.body["stream"], true);
    // upstream drift: inline think tags are scrubbed by the agent's StreamingThinkScrubber
    // (`think.rs`), not by the transport; the transport delivers the raw text.
    assert_eq!(o.message.text(), "<think>hmm</think>Hello");
    let mut scrub = hermes_llm::think::ThinkScrubber::new();
    let (visible, reasoning) = scrub.feed(&o.text);
    assert_eq!(
        (visible + &scrub.flush(), reasoning),
        ("Hello".to_string(), "hmm".to_string())
    );
    assert_eq!(o.finish.as_deref(), Some("stop"));
    let u =
        hermes_llm::usage::normalize_usage(o.usage.as_ref().unwrap(), "custom", "chat_completions");
    assert_eq!(
        (u.input_tokens, u.output_tokens, u.cache_read_tokens),
        (6, 2, 4)
    );
}

#[tokio::test]
async fn openai_stream_tool_calls() {
    let body = sse(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read_file","arguments":"{\"pa"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"x\"}"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"ls","arguments":""}}]},"finish_reason":"tool_calls"}]}"#,
        "[DONE]",
    ]);
    let (base, seen) = serve(200, "", body).await;
    let asst = Message {
        role: "assistant".into(),
        tool_calls: Some(vec![
            json!({"id": "old", "type": "function", "function": {"name": "ls", "arguments": "{}"}}),
        ]),
        ..Default::default()
    };
    let tool = Message {
        role: "tool".into(),
        tool_call_id: Some("old".into()),
        content: Some(json!("a.txt")),
        ..Default::default()
    };
    let mut req = chat_req(&base, "", vec![user("go"), asst, tool]);
    req.tools = vec![read_file_tool()];
    let o = stream(Transport::ChatCompletions, &req).await.unwrap();
    let s = seen.lock().unwrap().clone();
    assert_eq!(s.body["tools"][0]["function"]["name"], "read_file");
    assert_eq!(s.body["messages"][1]["role"], "assistant");
    assert_eq!(s.body["messages"][2]["tool_call_id"], "old");
    assert_eq!(o.finish.as_deref(), Some("tool_calls"));
    let calls = o.message.tool_calls.unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        (
            calls[0]["id"].as_str(),
            calls[0]["function"]["name"].as_str()
        ),
        (Some("c1"), Some("read_file"))
    );
    assert_eq!(calls[0]["function"]["arguments"], r#"{"path":"x"}"#);
    // upstream drift: empty arguments stay "" on the wire message; the tool dispatcher reads "" as {}.
    assert!(matches!(
        calls[1]["function"]["arguments"].as_str(),
        Some("" | "{}")
    ));
}

#[tokio::test]
async fn openai_stream_errors() {
    let (base, _) = serve(429, "", r#"{"error":"slow down"}"#.into()).await;
    let e = stream(
        Transport::ChatCompletions,
        &chat_req(&base, "", vec![user("x")]),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(e, LlmError::Http { status: 429, .. }) && retryable(&e),
        "{e}"
    );

    let (base, _) = serve(
        429,
        "retry-after: 12\r\n",
        r#"{"error":"slow down"}"#.into(),
    )
    .await;
    let e = stream(
        Transport::ChatCompletions,
        &chat_req(&base, "", vec![user("x")]),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(e, LlmError::Http { retry_after: Some(r), .. } if r == 12.0),
        "{e}"
    );

    // A cut stream (text, no finish_reason, no usage) is a partial turn: `Done` without a finish
    // reason, which the loop treats as interrupted (`ErrStreamInterrupted`).
    let (base, _) = serve(
        200,
        "",
        sse(&[r#"{"choices":[{"delta":{"content":"par"}}]}"#]),
    )
    .await;
    let o = stream(
        Transport::ChatCompletions,
        &chat_req(&base, "", vec![user("x")]),
    )
    .await
    .unwrap();
    assert_eq!((o.message.text().as_str(), o.finish), ("par", None));

    let (base, _) = serve(
        200,
        "",
        sse(&[r#"{"error":{"message":"overloaded","code":503}}"#]),
    )
    .await;
    let e = stream(
        Transport::ChatCompletions,
        &chat_req(&base, "", vec![user("x")]),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(
            e,
            LlmError::ProviderStream {
                status: Some(503),
                ..
            }
        ),
        "{e}"
    );
    // Go "canceled context": a dropped future is the Rust cancellation; nothing to assert.
}

#[tokio::test]
async fn openai_length_with_tool_call_keeps_length() {
    let body = sse(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"terminal","arguments":"{\"command\":\"rm -rf /tmp/x"}}]}}]}"#,
        r#"{"choices":[{"finish_reason":"length"}]}"#,
        "[DONE]",
    ]);
    let (base, _) = serve(200, "", body).await;
    let o = stream(
        Transport::ChatCompletions,
        &chat_req(&format!("{base}/v1/"), "k", vec![user("hi")]),
    )
    .await
    .unwrap();
    assert_eq!(o.finish.as_deref(), Some("length"));
    assert_eq!(o.message.tool_calls.unwrap().len(), 1);
}

#[test]
fn stop_reason_table() {
    use hermes_llm::stream::normalize_finish_reason as n;
    for (raw, want) in [
        ("length", "length"),
        ("max_tokens", "length"),
        ("tool_calls", "tool_calls"),
        ("function_call", "tool_calls"),
        ("stop", "stop"),
        ("end", "stop"),
    ] {
        assert_eq!(n(raw), want, "{raw}");
    }
}

// Go internal/llm/llm_test.go TestIsRetryable → the error classifier's `retryable` verdict.
// SystemText has no Rust counterpart (system prompts are ordinary `system` messages).
#[test]
fn is_retryable() {
    let http = |status: u16| LlmError::Http {
        status,
        body: String::new(),
        retry_after: None,
        headers: vec![],
    };
    for (e, want) in [
        (http(429), true),
        (http(529), true),
        (http(500), true),
        (http(400), false),
        (http(401), false),
        (
            LlmError::Transport("stream interrupted: connection reset".into()),
            true,
        ),
        (LlmError::EmptyStream("x".into()), true),
    ] {
        assert_eq!(retryable(&e), want, "{e}");
    }
    let c = classify(
        &ApiError {
            text: "boom".into(),
            error_type: "ValueError".into(),
            ..Default::default()
        },
        &ClassifyCtx::default(),
    );
    assert_eq!(c.reason, FailoverReason::Unknown);
}
