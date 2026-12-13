//! The shared HTTP client and the streaming call for all three wires.

use crate::stream::{Assembler, ResponsesAcc, SseParser};
use crate::transport::{ChatRequest, LlmError, StreamEvent, Transport};
use crate::wire::{self, HttpRequest};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

/// Process-wide HTTP client (connection pool shared by every request).
pub fn http_client() -> &'static reqwest::Client {
    &CLIENT
}

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
        .expect("reqwest client")
});

/// Routes (`provider|base_url|model`) that rejected streaming; later calls go non-streaming.
static NON_STREAMING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

fn route_key(req: &ChatRequest) -> String {
    format!("{}|{}|{}", req.provider, req.base_url, req.model)
}

fn env_secs(name: &str) -> Option<f64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| *v > 0.0)
}

/// `_stream_timeouts` → `(base, read)`: a per-provider request timeout wins over `base`
/// (`HERMES_API_TIMEOUT`, 1800 s) and `HERMES_STREAM_READ_TIMEOUT` (120 s). Local servers get the
/// whole base; cloud reasoning streams get at least the stale-stream patience.
fn stream_timeouts(req: &ChatRequest, base: Option<f64>, body: &Value) -> (f64, f64) {
    if let Some(cfg) = req.provider_request_timeout {
        return (cfg, cfg);
    }
    let base = base.filter(|t| *t > 0.0).unwrap_or(1800.0);
    let read = env_secs("HERMES_STREAM_READ_TIMEOUT").unwrap_or(120.0);
    if read != 120.0 {
        return (base, read);
    }
    if crate::url::is_local_endpoint(&req.base_url) {
        return (base, base);
    }
    let stale = cloud_stale_timeout(req, body);
    (
        base,
        if stale.is_finite() && stale > read {
            stale
        } else {
            read
        },
    )
}

/// `_cloud_stale_timeout_for` minus the run-budget cap (an agent-level bound that only shortens).
fn cloud_stale_timeout(req: &ChatRequest, body: &Value) -> f64 {
    if let Some(t) = req.provider_stale_timeout {
        return t;
    }
    let base = env_secs("HERMES_STREAM_STALE_TIMEOUT").unwrap_or(180.0);
    // `_scale_stale_timeout_for_context`
    let tokens = payload_chars(body) / 4;
    let t = if tokens > 100_000 {
        base.max(300.0)
    } else if tokens > 50_000 {
        base.max(240.0)
    } else {
        base
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(&req.model);
    crate::error::reasoning_stale_timeout_floor(model).map_or(t, |f| t.max(f))
}

/// Text chars of a request body (`estimate_request_context_tokens`).
/// ponytail: inline images count as zero, not the learned per-image token price.
fn payload_chars(v: &Value) -> usize {
    match v {
        Value::String(s) if s.starts_with("data:") => 0,
        Value::String(s) => s.chars().count(),
        Value::Array(a) => a.iter().map(payload_chars).sum(),
        Value::Object(o) => o.values().map(payload_chars).sum(),
        _ => 0,
    }
}

/// Seconds → `Duration`, saturating (non-finite → effectively no limit).
fn secs(t: f64) -> Duration {
    Duration::try_from_secs_f64(t.max(0.0)).unwrap_or(Duration::MAX / 2)
}

fn header_pairs(h: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    h.iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|v| (k.as_str().to_string(), v.to_string()))
        })
        .collect()
}

/// Send `h`; waiting for the response head is one socket read, bounded by `read` (httpx read
/// timeout), never a whole-response deadline.
async fn send(h: &HttpRequest, read: Duration) -> Result<reqwest::Response, LlmError> {
    let mut rb = http_client().post(&h.url).json(&h.body);
    for (k, v) in &h.headers {
        rb = rb.header(k, v);
    }
    let resp = tokio::time::timeout(read, rb.send())
        .await
        .map_err(|_| LlmError::Transport(format!("request timed out after {}s", read.as_secs())))?
        .map_err(|e| LlmError::Transport(e.to_string()))?;
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    let headers = header_pairs(resp.headers());
    let retry_after = crate::retry::retry_after_from_headers(&headers);
    let body = resp.text().await.unwrap_or_default();
    Err(LlmError::Http {
        status,
        body,
        retry_after,
        headers,
    })
}

fn rejects_stream_options(e: &LlmError) -> bool {
    let LlmError::Http {
        status: 400 | 422,
        body,
        ..
    } = e
    else {
        return false;
    };
    let b = body.to_ascii_lowercase();
    b.contains("stream_options")
        && [
            "extra",
            "not supported",
            "unrecognized",
            "unexpected",
            "unknown",
        ]
        .iter()
        .any(|k| b.contains(k))
}

fn rejects_streaming(e: &LlmError) -> bool {
    let s = e.to_string().to_ascii_lowercase();
    s.contains("stream") && s.contains("not supported")
}

/// Send `req` over `transport` and stream normalized events; the last item is `Done`.
pub async fn stream(
    transport: Transport,
    req: &ChatRequest,
) -> Result<BoxStream<'static, Result<StreamEvent, LlmError>>, LlmError> {
    let kwargs = wire::build(transport, req);
    let mut h = wire::http(transport, req, kwargs, None);
    let (base, read) = stream_timeouts(req, h.timeout, &h.body);
    let (base, read) = (secs(base), secs(read));
    let key = route_key(req);
    if NON_STREAMING.lock().is_ok_and(|s| s.contains(&key)) {
        h.body["stream"] = Value::Bool(false);
        if let Some(o) = h.body.as_object_mut() {
            o.remove("stream_options");
        }
    }
    let resp = match send(&h, read).await {
        Ok(r) => r,
        Err(e) if rejects_stream_options(&e) => {
            h.body.as_object_mut().map(|o| o.remove("stream_options"));
            send(&h, read).await?
        }
        Err(e) if rejects_streaming(&e) => {
            tracing::warn!(
                "Streaming is not supported for this model/provider. Switching to non-streaming."
            );
            if let Ok(mut s) = NON_STREAMING.lock() {
                s.insert(key);
            }
            h.body["stream"] = Value::Bool(false);
            h.body.as_object_mut().map(|o| o.remove("stream_options"));
            send(&h, read).await?
        }
        Err(e) => return Err(e),
    };
    let responses = (transport == Transport::Responses).then(|| {
        let offered = req
            .tools
            .iter()
            .filter_map(|t| {
                t.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        ResponsesAcc::new(
            wire::responses::issuer_kind(req),
            req.model.clone(),
            offered,
        )
    });
    let asm = Assembler::new(transport, responses);
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|ct| ct.contains("event-stream"));
    if !is_sse {
        let body = tokio::time::timeout(base, resp.text())
            .await
            .map_err(|_| {
                LlmError::Transport(format!("request timed out after {}s", base.as_secs()))
            })?
            .map_err(|e| LlmError::Transport(e.to_string()))?;
        let mut out = Vec::new();
        let mut asm = asm;
        match serde_json::from_str::<Value>(&body) {
            Ok(v) => asm.on_final_json(&v, &mut out)?,
            // Some gateways send SSE with a JSON content type.
            Err(_) => {
                let mut p = SseParser::default();
                let mut evs = Vec::new();
                p.feed(body.as_bytes(), &mut evs);
                p.finish(&mut evs);
                for e in &evs {
                    asm.on_sse(e, &mut out)?;
                }
            }
        }
        asm.finish(&mut out)?;
        return Ok(futures::stream::iter(out.into_iter().map(Ok)).boxed());
    }
    Ok(pump(resp, asm, read))
}

struct Pump {
    body: BoxStream<'static, reqwest::Result<bytes::Bytes>>,
    parser: SseParser,
    asm: Option<Assembler>,
    queue: VecDeque<Result<StreamEvent, LlmError>>,
    read_timeout: Duration,
}

fn pump(
    resp: reqwest::Response,
    asm: Assembler,
    read_timeout: Duration,
) -> BoxStream<'static, Result<StreamEvent, LlmError>> {
    let st = Pump {
        body: resp.bytes_stream().boxed(),
        parser: SseParser::default(),
        asm: Some(asm),
        queue: VecDeque::new(),
        read_timeout,
    };
    futures::stream::unfold(st, |mut st| async move {
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some((ev, st));
            }
            let mut asm = st.asm.take()?;
            let mut sse = Vec::new();
            let mut out = Vec::new();
            match tokio::time::timeout(st.read_timeout, st.body.next()).await {
                Err(_) => {
                    let secs = st.read_timeout.as_secs();
                    return Some((
                        Err(LlmError::Transport(format!(
                            "stream read timed out after {secs}s"
                        ))),
                        st,
                    ));
                }
                Ok(Some(Err(e))) => return Some((Err(LlmError::Transport(e.to_string())), st)),
                Ok(Some(Ok(bytes))) => st.parser.feed(&bytes, &mut sse),
                Ok(None) => {
                    st.parser.finish(&mut sse);
                    let r = sse
                        .iter()
                        .try_for_each(|e| asm.on_sse(e, &mut out))
                        .and_then(|_| asm.finish(&mut out));
                    st.queue.extend(out.into_iter().map(Ok));
                    if let Err(e) = r {
                        st.queue.push_back(Err(e));
                    }
                    continue;
                }
            }
            let r = sse.iter().try_for_each(|e| asm.on_sse(e, &mut out));
            st.queue.extend(out.into_iter().map(Ok));
            match r {
                Ok(()) => st.asm = Some(asm),
                Err(e) => st.queue.push_back(Err(e)),
            }
        }
    })
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req(base_url: &str, model: &str) -> ChatRequest {
        ChatRequest {
            base_url: base_url.into(),
            model: model.into(),
            ..Default::default()
        }
    }

    #[test]
    fn stream_timeouts_follow_upstream_precedence() {
        let body = json!({"messages": [{"content": "hi"}]});
        // Cloud: read raised to the 180 s stale patience; the base never cuts the stream.
        let cloud = req("https://api.example.com/v1", "gpt-4o");
        assert_eq!(stream_timeouts(&cloud, Some(600.0), &body), (600.0, 180.0));
        // Reasoning floor raises it further.
        let o3 = req("https://api.example.com/v1", "o3-mini");
        assert_eq!(stream_timeouts(&o3, None, &body).1, 300.0);
        // Large context scales it.
        let big = json!({"messages": [{"content": "x".repeat(300_000)}]});
        assert_eq!(stream_timeouts(&cloud, None, &big).1, 240.0);
        // Local servers get the whole base.
        let local = req("http://127.0.0.1:8080/v1", "m");
        assert_eq!(stream_timeouts(&local, None, &body), (1800.0, 1800.0));
        // A per-provider request timeout wins over both.
        let cfg = ChatRequest {
            provider_request_timeout: Some(600.0),
            ..cloud.clone()
        };
        assert_eq!(stream_timeouts(&cfg, Some(1800.0), &body), (600.0, 600.0));
        // An explicit per-provider stale timeout can lower patience back to the read default.
        let stale = ChatRequest {
            provider_stale_timeout: Some(60.0),
            ..o3
        };
        assert_eq!(stream_timeouts(&stale, None, &body).1, 120.0);
    }
}
