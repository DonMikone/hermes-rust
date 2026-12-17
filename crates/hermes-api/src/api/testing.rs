//! Test harness: a real session authority over a temp home and `state.db`, driven by a scripted
//! agent (`echo`, `slow`, `fail`, `tool`, `toolwait` = a tool that runs until interrupted,
//! `approve:<cmd>`, `reason`, `spec` = the build spec as JSON).

use super::{ApiInner, ApiServerConfig, ApiState};
use axum::body::Body;
use axum::http::Request;
use hermes_gateway::agent::{
    AgentControl, AgentFactory, AgentSpec, ApprovalHook, SessionAgent, TurnOutcome, TurnRequest,
};
use hermes_gateway::authority::{Authority, AuthorityOptions};
use hermes_gateway::platform::BoxFut;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tower::ServiceExt;

pub const KEY: &str = "test-key-0123456789abcdef";

struct Ctl(Arc<AtomicBool>);

impl AgentControl for Ctl {
    fn interrupt(&self, _m: Option<&str>) {
        self.0.store(true, Ordering::SeqCst);
    }
    fn steer(&self, _t: &str) -> bool {
        true
    }
    fn redirect(&self, _t: &str) -> bool {
        true
    }
}

struct Scripted {
    sid: String,
    store: Option<Arc<hermes_state::Store>>,
    approval: Option<ApprovalHook>,
    stop: Arc<AtomicBool>,
    /// What the owner built this agent with.
    built: Value,
}

impl Scripted {
    fn persist(&self, role: &str, content: &str, extra: Value) {
        if let Some(s) = &self.store {
            let mut row: Map<String, Value> = Map::new();
            row.insert("role".into(), json!(role));
            row.insert("content".into(), json!(content));
            if let Value::Object(m) = extra {
                row.extend(m);
            }
            let _ = s.append_message(&self.sid, &mut row);
        }
    }
}

impl SessionAgent for Scripted {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            self.stop.store(false, Ordering::SeqCst);
            let ev = |t: &str, p: Value| {
                let _ = req.events.send(json!({"type": t, "payload": p}));
            };
            self.persist("user", &req.text, json!({}));
            let text = req.text.clone();
            let (final_text, status, error) = if text == "slow" {
                ev("message.delta", json!({"text": "working"}));
                while !self.stop.load(Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                (String::new(), "interrupted", None)
            } else if text == "toolwait" {
                ev(
                    "tool.start",
                    json!({"tool_id": "call_1", "name": "terminal", "args": {"command": "sleep 60"}, "preview": "sleep 60"}),
                );
                while !self.stop.load(Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                ev(
                    "tool.complete",
                    json!({"tool_id": "call_1", "name": "terminal", "result": "interrupted"}),
                );
                (String::new(), "interrupted", None)
            } else if text == "fail" {
                (String::new(), "error", Some("boom".to_string()))
            } else if let Some(cmd) = text.strip_prefix("approve:") {
                let hook = self.approval.clone().expect("approval hook");
                let answer = hook(json!({"command": cmd, "description": "dangerous"})).await;
                (format!("approval:{answer}"), "complete", None)
            } else if text == "tool" {
                ev(
                    "tool.start",
                    json!({"tool_id": "call_1", "name": "terminal", "args": {"command": "ls"}, "preview": "ls"}),
                );
                self.persist("assistant", "", json!({"tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "terminal", "arguments": "{\"command\": \"ls\"}"}}]}));
                ev(
                    "tool.complete",
                    json!({"tool_id": "call_1", "name": "terminal", "result": "file.txt", "duration_s": 0.01234}),
                );
                self.persist(
                    "tool",
                    "file.txt",
                    json!({"tool_call_id": "call_1", "tool_name": "terminal"}),
                );
                ev("message.delta", json!({"text": "done"}));
                ("done".to_string(), "complete", None)
            } else if text == "spec" {
                let out = self.built.to_string();
                ev("message.delta", json!({"text": out}));
                (out, "complete", None)
            } else if text == "reason" {
                ev("reasoning.delta", json!({"text": "thinking"}));
                ev("message.delta", json!({"text": "answer"}));
                ("answer".to_string(), "complete", None)
            } else {
                let out = format!("Echo: {text}");
                ev("message.delta", json!({"text": "Echo: "}));
                ev("message.delta", json!({"text": text}));
                (out, "complete", None)
            };
            if !final_text.is_empty() {
                self.persist("assistant", &final_text, json!({}));
            }
            let mut p = json!({"text": final_text, "status": status,
                "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}});
            if let Some(e) = &error {
                p["error"] = json!(e);
            }
            ev("message.complete", p);
            TurnOutcome {
                final_response: Some(final_text).filter(|s| !s.is_empty()),
                status: status.into(),
                error,
                session_id: self.sid.clone(),
                usage: None,
            }
        })
    }
    fn control(&self) -> Arc<dyn AgentControl> {
        Arc::new(Ctl(self.stop.clone()))
    }
    fn session_id(&self) -> String {
        self.sid.clone()
    }
}

/// The scripted factory.
pub fn factory() -> AgentFactory {
    Arc::new(|spec: AgentSpec| {
        Box::pin(async move {
            let built = json!({"model": spec.model, "provider": spec.provider, "base_url": spec.base_url,
                "api_key": spec.api_key, "ephemeral_system_prompt": spec.ephemeral_system_prompt});
            Ok(Box::new(Scripted {
                built,
                sid: spec.session_id.unwrap_or_default(),
                store: spec.store,
                approval: spec.approval,
                stop: Arc::new(AtomicBool::new(false)),
            }) as Box<dyn SessionAgent>)
        })
    })
}

pub struct Harness {
    pub _dir: tempfile::TempDir,
    pub authority: Arc<Authority>,
    pub state: ApiState,
}

pub fn cfg() -> ApiServerConfig {
    ApiServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        key: KEY.into(),
        cors_origins: vec![],
        model_name: "hermes-agent".into(),
        max_concurrent_runs: 10,
        tool_progress_events: true,
        direct_model_requests: false,
        model_routes: vec![],
    }
}

pub async fn harness() -> Harness {
    harness_with(cfg()).await
}

pub async fn harness_with(cfg: ApiServerConfig) -> Harness {
    build(cfg, true)
}

/// A harness whose owner has no `state.db`.
pub async fn harness_no_store() -> Harness {
    build(cfg(), false)
}

fn build(cfg: ApiServerConfig, with_store: bool) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
    let store = with_store.then(|| {
        Arc::new(
            hermes_state::Store::open(home.join("state.db"), hermes_state::OpenOptions::default())
                .unwrap(),
        )
    });
    let authority = Authority::new(AuthorityOptions {
        home: home.clone(),
        profile_id: "default".into(),
        instance_id: "test".into(),
        config: Arc::new(hermes_core::Config {
            tree: hermes_core::config::defaults().clone(),
        }),
        store,
        factory: factory(),
    });
    let state = ApiInner::new(authority.clone(), cfg);
    state.runs.open_idempotency(&home);
    Harness {
        _dir: dir,
        authority,
        state,
    }
}

impl Harness {
    /// One request through the router: `(status, headers, body bytes)`.
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (u16, axum::http::HeaderMap, Vec<u8>) {
        let mut b = Request::builder().method(method).uri(path);
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        {
            b = b.header("authorization", format!("Bearer {KEY}"));
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let body = match body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => Body::empty(),
        };
        let resp = super::router(self.state.clone())
            .oneshot(b.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, bytes.to_vec())
    }

    pub async fn json(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let (s, _, b) = self.call(method, path, body, &[]).await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }
}

/// Parse SSE frames into `(event, data)`.
pub fn sse_frames(raw: &[u8]) -> Vec<(Option<String>, Value)> {
    String::from_utf8_lossy(raw)
        .split("\n\n")
        .filter_map(|f| {
            let mut ev = None;
            let mut data = None;
            for line in f.lines() {
                if let Some(e) = line.strip_prefix("event: ") {
                    ev = Some(e.to_string());
                } else if let Some(d) = line.strip_prefix("data: ") {
                    data = Some(d.to_string());
                }
            }
            let d = data?;
            Some((ev, serde_json::from_str(&d).unwrap_or(Value::String(d))))
        })
        .collect()
}
