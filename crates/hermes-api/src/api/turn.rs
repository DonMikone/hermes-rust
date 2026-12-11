//! One API turn through the owner's session authority (upstream `gateway/session_api_turn.py`
//! `admit_api_turn` + `observe_api_turn`): the turn is admitted to the session FIFO under the
//! `api` principal, its canonical events are observed through an in-process viewer, and the
//! settled admission is the outcome.

use hermes_gateway::authority::{Authority, LiveSession, RpcError, Viewer};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::mpsc;

/// The principal every API admission is recorded under (`principal_id='api'`).
pub const PRINCIPAL: &str = "api";
/// Session source/platform of API turns.
pub const SOURCE: &str = "api_server";
/// Capabilities of the in-process API viewer.
pub const CAPS: &[&str] = &[
    "session:create",
    "session:read",
    "session:submit",
    "session:control",
    "session:approve",
    "session:respond",
    "session:mutate",
];

/// What to run.
#[derive(Clone, Debug, Default)]
pub struct TurnSpec {
    pub session_id: String,
    /// Persisted user text.
    pub text: String,
    /// Model-facing content when it differs (parts).
    pub content: Option<Value>,
    /// Admission identity (idempotent per principal + session).
    pub request_id: String,
    /// Model/provider/transport chosen for this turn.
    pub selection: super::routing::Selection,
    /// Per-request system prompt layered for this turn only (never persisted).
    pub ephemeral_system_prompt: Option<String>,
    /// Transcript to seed when the session has no stored messages yet.
    pub seed_history: Vec<Value>,
    /// Source recorded on a newly created session row.
    pub source: String,
}

/// A live observation of the turn.
#[derive(Clone, Debug, PartialEq)]
pub enum TurnEvent {
    Delta(String),
    Reasoning(String),
    Interim {
        text: String,
        already_streamed: bool,
    },
    ToolStart {
        id: String,
        name: String,
        args: Value,
        preview: Option<String>,
    },
    ToolComplete {
        id: String,
        name: String,
        args: Value,
        result: Value,
        duration: f64,
    },
    Status {
        kind: String,
        text: String,
    },
    /// `approval.request` / `clarify.request` prompt payload.
    Prompt(Value),
    /// `approval.settled` / `clarify.settled`.
    PromptSettled {
        kind: String,
        prompt_id: String,
    },
}

/// The settled turn (upstream `run_conversation` result projection).
#[derive(Clone, Debug, Default)]
pub struct TurnResult {
    pub final_response: String,
    /// `complete` | `error` | `interrupted`.
    pub status: String,
    pub error: Option<String>,
    pub partial: bool,
    pub reasoning: Option<String>,
    pub usage: Value,
    pub session_id: String,
    /// This turn's stored rows (assistant/tool), oldest first.
    pub messages: Vec<Value>,
    pub admission_id: String,
}

impl TurnResult {
    /// The `run_conversation` result dict the upstream mappers read.
    pub fn as_result(&self) -> Value {
        let interrupted = self.status == "interrupted";
        let failed = self.status == "error" && !self.partial;
        json!({"final_response": self.final_response, "completed": self.status == "complete",
            "interrupted": interrupted, "failed": failed, "partial": self.partial,
            "error": self.error, "session_id": self.session_id})
    }
}

/// An admitted turn: events on `events`, the outcome from `finish`.
pub struct Turn {
    pub session_id: String,
    pub admission_id: String,
    pub live: Arc<LiveSession>,
    pub events: mpsc::UnboundedReceiver<TurnEvent>,
    /// The runtime selection the turn was admitted with.
    pub selection: super::routing::Selection,
    done: tokio::task::JoinHandle<TurnResult>,
}

impl Turn {
    /// Wait for the settled outcome.
    pub async fn finish(self) -> TurnResult {
        self.done.await.unwrap_or_else(|_| TurnResult {
            status: "error".into(),
            error: Some("turn observer failed".into()),
            ..Default::default()
        })
    }

    /// Wait for the outcome and drop the event stream.
    pub async fn finish_quiet(mut self) -> TurnResult {
        self.events.close();
        self.finish().await
    }
}

/// An in-process viewer with the API capabilities.
pub fn api_viewer() -> (Arc<Viewer>, mpsc::Receiver<Value>) {
    Viewer::new(
        &format!("{PRINCIPAL}:{}", uuid::Uuid::new_v4().simple()),
        CAPS.iter().map(|s| s.to_string()).collect(),
    )
}

/// Make sure the stored row exists (creating it with `spec.source`), seeding history once.
fn ensure_row(authority: &Authority, spec: &TurnSpec) -> Result<(), RpcError> {
    let Some(store) = &authority.store else {
        return Ok(());
    };
    let existing = store
        .get_session(&spec.session_id)
        .map_err(|_| RpcError::storage())?;
    if existing.is_none() {
        store
            .create_session(&hermes_state::NewSession {
                id: spec.session_id.clone(),
                source: if spec.source.is_empty() {
                    SOURCE.into()
                } else {
                    spec.source.clone()
                },
                // A route alias is the standing selection (`_stored_session_model` resolves it).
                model: spec
                    .selection
                    .alias
                    .clone()
                    .or_else(|| spec.selection.model.clone()),
                ..Default::default()
            })
            .map_err(|_| RpcError::storage())?;
    }
    if !spec.seed_history.is_empty()
        && store
            .message_count(Some(&spec.session_id))
            .map_err(|_| RpcError::storage())?
            == 0
    {
        for m in &spec.seed_history {
            let mut row = crate::util::pick(m, &["role", "content", "tool_calls", "tool_call_id"]);
            store
                .append_message(&spec.session_id, &mut row)
                .map_err(|_| RpcError::storage())?;
        }
    }
    Ok(())
}

fn last_message_id(authority: &Authority, sid: &str) -> i64 {
    authority
        .store
        .as_ref()
        .and_then(|s| {
            s.get_messages(
                sid,
                &hermes_state::GetMessages {
                    latest: true,
                    limit: Some(1),
                    ..Default::default()
                },
            )
            .ok()
        })
        .and_then(|rows| {
            rows.last()
                .and_then(|r| r.get("id"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(0)
}

/// The stored rows of `sid` after `after_id`.
pub fn rows_after(authority: &Authority, sid: &str, after_id: i64) -> Vec<Value> {
    authority
        .store
        .as_ref()
        .and_then(|s| {
            s.get_messages(
                sid,
                &hermes_state::GetMessages {
                    after_id: Some(after_id),
                    ..Default::default()
                },
            )
            .ok()
        })
        .unwrap_or_default()
        .into_iter()
        .map(Value::Object)
        .collect()
}

fn map_event(ty: &str, p: &Value) -> Option<TurnEvent> {
    let text = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Some(match ty {
        "message.delta" => TurnEvent::Delta(p.get("text").and_then(Value::as_str)?.to_string()),
        "reasoning.delta" | "thinking.delta" => TurnEvent::Reasoning(text("text")),
        "message.interim" => TurnEvent::Interim {
            text: text("text"),
            already_streamed: p
                .get("already_streamed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "tool.start" => TurnEvent::ToolStart {
            id: text("tool_id"),
            name: text("name"),
            args: p.get("args").cloned().unwrap_or(json!({})),
            preview: p.get("preview").and_then(Value::as_str).map(str::to_string),
        },
        "tool.complete" => TurnEvent::ToolComplete {
            id: text("tool_id"),
            name: text("name"),
            args: p.get("args").cloned().unwrap_or(json!({})),
            result: p.get("result").cloned().unwrap_or(Value::Null),
            duration: p.get("duration_s").and_then(Value::as_f64).unwrap_or(0.0),
        },
        "status.update" => TurnEvent::Status {
            kind: text("kind"),
            text: text("text"),
        },
        "approval.request" | "clarify.request" => TurnEvent::Prompt(p.clone()),
        "approval.settled" | "clarify.settled" => TurnEvent::PromptSettled {
            kind: ty.split('.').next().unwrap_or("").to_string(),
            prompt_id: text("prompt_id"),
        },
        _ => return None,
    })
}

/// Admit `spec` and start observing it.
pub fn start(authority: &Arc<Authority>, spec: TurnSpec) -> Result<Turn, RpcError> {
    ensure_row(authority, &spec)?;
    let live = authority.open_session(
        Some(&spec.session_id),
        SOURCE,
        SOURCE,
        None,
        spec.selection.model.clone(),
        spec.selection.provider.clone(),
        None,
        None,
    )?;
    let (viewer, mut frames) = api_viewer();
    authority.attach(&viewer, &live, true)?;
    let watermark = last_message_id(authority, &spec.session_id);
    let sel = &spec.selection;
    let overrides = hermes_gateway::authority::TurnOverrides {
        ephemeral_system_prompt: spec.ephemeral_system_prompt.clone(),
        model: sel.model.clone(),
        provider: sel.provider.clone(),
        base_url: sel.base_url.clone(),
        api_key: sel.api_key.clone(),
    };
    let receipt = authority.submit_with(
        &live,
        PRINCIPAL,
        &spec.request_id,
        &spec.text,
        spec.content,
        overrides,
    )?;
    let admission_id = receipt["admission_id"].as_str().unwrap_or("").to_string();
    let (tx, rx) = mpsc::unbounded_channel();
    let auth = authority.clone();
    let live2 = live.clone();
    let aid = admission_id.clone();
    let sid = spec.session_id.clone();
    let done = tokio::spawn(async move {
        let _keep = viewer;
        let mut complete: Option<Value> = None;
        let settle = auth.wait_settled(&live2, &aid);
        tokio::pin!(settle);
        let settled = loop {
            tokio::select! {
                biased;
                f = frames.recv() => match f {
                    Some(f) => handle_frame(&f, &aid, &tx, &mut complete),
                    None => break settle.await,
                },
                s = &mut settle => {
                    // Drain frames already published before the settle.
                    while let Ok(f) = frames.try_recv() {
                        handle_frame(&f, &aid, &tx, &mut complete);
                    }
                    break s;
                }
            }
        };
        let (outcome, result) = settled.unwrap_or_default();
        let c = complete.unwrap_or_default();
        let status = c
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| match outcome.as_str() {
                "completed" => "complete".into(),
                "interrupted" => "interrupted".into(),
                _ => "error".into(),
            });
        let final_response = result
            .get("final_response")
            .and_then(Value::as_str)
            .or_else(|| c.get("text").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let session_id = auth
            .store
            .as_ref()
            .and_then(|s| s.resolve_resume_session_id(&sid).ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sid.clone());
        let mut usage = c.get("usage").cloned().unwrap_or(json!({}));
        if usage.get("total_tokens").is_none() {
            let i = usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let o = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            usage["total_tokens"] = json!(i + o);
        }
        for k in ["input_tokens", "output_tokens"] {
            if usage.get(k).is_none() {
                usage[k] = json!(0);
            }
        }
        let mut messages = rows_after(&auth, &sid, watermark);
        if session_id != sid {
            messages.extend(rows_after(&auth, &session_id, 0));
        }
        messages.retain(|m| m["role"] != "user");
        TurnResult {
            final_response,
            status,
            error: c.get("error").and_then(Value::as_str).map(str::to_string),
            partial: c.get("partial").and_then(Value::as_bool).unwrap_or(false),
            reasoning: c
                .get("reasoning")
                .and_then(Value::as_str)
                .map(str::to_string),
            usage,
            session_id,
            messages,
            admission_id: aid.clone(),
        }
    });
    Ok(Turn {
        session_id: spec.session_id,
        admission_id,
        live,
        events: rx,
        selection: spec.selection,
        done,
    })
}

fn handle_frame(
    f: &Value,
    aid: &str,
    tx: &mpsc::UnboundedSender<TurnEvent>,
    complete: &mut Option<Value>,
) {
    let p = &f["params"];
    // Only this admission's execution: events between turns carry no admission id.
    if p.get("admission_id").and_then(Value::as_str) != Some(aid) {
        return;
    }
    let ty = p["type"].as_str().unwrap_or("");
    if ty == "message.complete" {
        *complete = Some(p["payload"].clone());
        return;
    }
    if let Some(ev) = map_event(ty, &p["payload"]) {
        let _ = tx.send(ev);
    }
}

/// Interrupt the running execution of `live` (generation-fenced when known).
pub fn interrupt(authority: &Authority, live: &LiveSession, message: &str) {
    let _ = authority.interrupt(live, None, false, Some(message));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_canonical_events() {
        assert_eq!(
            map_event("message.delta", &json!({"text": "hi"})),
            Some(TurnEvent::Delta("hi".into()))
        );
        assert_eq!(map_event("message.delta", &json!({"text": null})), None);
        assert!(matches!(
            map_event("approval.settled", &json!({"prompt_id": "p"})),
            Some(TurnEvent::PromptSettled { kind, .. }) if kind == "approval"
        ));
        assert_eq!(map_event("session.info", &json!({})), None);
    }

    #[test]
    fn result_flags_follow_status() {
        let r = TurnResult {
            status: "interrupted".into(),
            ..Default::default()
        };
        let v = r.as_result();
        assert_eq!(v["interrupted"], true);
        assert_eq!(v["completed"], false);
        let r = TurnResult {
            status: "error".into(),
            partial: true,
            ..Default::default()
        };
        assert_eq!(r.as_result()["failed"], false);
    }
}
