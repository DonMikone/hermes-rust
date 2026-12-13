//! `POST /v1/chat/completions` (upstream `_handle_chat_completions`,
//! `_write_sse_chat_completion`).

use super::runs::{run_event, split_content};
use super::turn::{self, TurnEvent, TurnResult, TurnSpec};
use super::{ApiState, sse_response};
use crate::util::ok_or_return;
use crate::util::{self, err, json_response, openai_error};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// `_parse_chat_messages`: `(system_prompt, conversation)`.
pub fn parse_chat_messages(messages: &[Value]) -> Result<(Option<String>, Vec<Value>), Response> {
    let mut system: Option<String> = None;
    let mut conv = Vec::new();
    for (idx, m) in messages.iter().enumerate() {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let raw = m.get("content").cloned().unwrap_or(json!(""));
        match role {
            "system" => {
                let c = util::normalize_chat_content(&raw);
                system = Some(match system {
                    None => c,
                    Some(s) => format!("{s}\n{c}"),
                });
            }
            "user" | "assistant" => {
                let c = util::normalize_multimodal_content(&raw)
                    .map_err(|e| util::multimodal_error(e, &format!("messages[{idx}].content")))?;
                conv.push(json!({"role": role, "content": c}));
            }
            _ => {}
        }
    }
    Ok((system, conv))
}

/// `_result_flags` → `(completed, partial, failed, error)`.
fn flags(r: &TurnResult) -> (bool, bool, bool, Option<String>) {
    let completed = r.status == "complete";
    (
        completed,
        r.partial,
        r.status == "error" && !r.partial,
        r.error.clone().map(|e| util::redact(&e)),
    )
}

/// `_finish_reason`.
pub fn finish_reason(
    completed: bool,
    partial: bool,
    failed: bool,
    err: Option<&str>,
) -> &'static str {
    if partial && err.is_some_and(|e| e.to_lowercase().contains("truncat")) {
        return "length";
    }
    if failed || (!completed && err.is_some_and(|e| !e.is_empty())) {
        return "error";
    }
    if completed { "stop" } else { "cancelled" }
}

/// `_hermes_extras`.
fn hermes_extras(
    completed: bool,
    partial: bool,
    failed: bool,
    err: Option<&str>,
    finish: &str,
) -> Value {
    let code = if finish == "length" {
        "output_truncated"
    } else {
        "agent_error"
    };
    json!({"completed": completed, "partial": partial, "failed": failed, "error": err, "error_code": code})
}

/// POST /v1/chat/completions.
pub async fn chat_completions(
    State(st): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = st.check_auth(&headers) {
        return r;
    }
    if let Some(r) = st.draining_response() {
        return r;
    }
    let slot = ok_or_return!(st.reserve());
    let Some(body) = super::parse_json(&body) else {
        return err("Invalid JSON in request body", 400);
    };
    let body = body.as_object().cloned().unwrap_or_default();
    let messages = match body.get("messages") {
        Some(Value::Array(a)) if !a.is_empty() => a.clone(),
        _ => return util::invalid_request("Missing or invalid 'messages' field"),
    };
    let stream = util::coerce_bool(body.get("stream"), false);
    let (system, conv) = ok_or_return!(parse_chat_messages(&messages));
    let user = conv
        .last()
        .map(|m| m["content"].clone())
        .unwrap_or(json!(""));
    let history: Vec<Value> = conv
        .iter()
        .take(conv.len().saturating_sub(1))
        .cloned()
        .collect();
    if !util::content_has_visible_payload(&user) {
        return util::invalid_request("No user message found in messages");
    }
    let key_header = ok_or_return!(st.session_key_header(&headers));
    let provided = headers
        .get("x-hermes-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string();
    let session_id = if !provided.is_empty() {
        if st.cfg.key.is_empty() {
            return err(
                "Session continuation requires API key authentication. Configure API_SERVER_KEY to enable this feature.",
                403,
            );
        }
        if util::has_control(&provided) || util::is_path_unsafe(&provided) {
            return util::invalid_request("Invalid session ID");
        }
        if provided.len() > util::MAX_SESSION_HEADER_LEN {
            return util::invalid_request("Session ID too long");
        }
        st.authority
            .store
            .as_ref()
            .and_then(|s| s.get_compression_tip(&provided).ok())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| provided.clone())
    } else {
        let first_user = conv
            .iter()
            .find(|m| m["role"] == "user")
            .map(|m| match &m["content"] {
                Value::String(s) => s.clone(),
                other => hermes_core::pyjson::dumps(other, hermes_core::pyjson::Style::UNICODE),
            })
            .unwrap_or_default();
        util::derive_chat_session_id(system.as_deref(), &first_user)
    };
    let completion_id = format!("chatcmpl-{}", &util::hex_uuid()[..29]);
    let model = body
        .get("model")
        .cloned()
        .unwrap_or(json!(st.cfg.model_name));
    let created = util::now_secs();
    let request_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(|k| format!("chat:{}:{k}", st.idempotency_scope()))
        .unwrap_or_else(util::hex_uuid);
    let (text, content) = split_content(&user);
    let selection = match super::routing::select(
        &st.cfg.model_routes,
        &st.cfg.model_name,
        &body,
        st.cfg.direct_model_requests,
    ) {
        Ok(s) => s,
        Err(e) => return err(&e, 400),
    };
    let spec = TurnSpec {
        session_id: session_id.clone(),
        text,
        content,
        request_id,
        selection,
        ephemeral_system_prompt: system.clone(),
        // Header continuations load history from the store, never from the body.
        seed_history: if provided.is_empty() {
            history
        } else {
            Vec::new()
        },
        source: turn::SOURCE.into(),
    };
    let t = match turn::start(&st.authority, spec) {
        Ok(t) => t,
        Err(e) => return super::runs::store_error(&e),
    };
    let echo_sid = if provided.is_empty() {
        session_id.clone()
    } else {
        provided.clone()
    };
    if stream {
        // The completion id doubles as a run id for POST /v1/runs/{id}/approval.
        st.runs.register(
            &completion_id,
            &st.idempotency_scope(),
            vec![("session_id", json!(session_id))],
            false,
        );
        st.runs
            .bind(&completion_id, t.live.clone(), &t.admission_id);
        st.runs.set_status(
            &completion_id,
            "running",
            vec![("session_id", json!(session_id))],
        );
        let mut extra = vec![("X-Hermes-Session-Id", echo_sid)];
        if let Some(k) = &key_header {
            extra.push(("X-Hermes-Session-Key", k.clone()));
        }
        let hdrs = st.sse_headers(&headers, &extra);
        let (tx, rx) = mpsc::channel::<String>(256);
        let st2 = st.clone();
        tokio::spawn(async move {
            let _slot = slot;
            write_stream(st2, t, tx, completion_id, model, created).await;
        });
        return sse_response(hdrs, super::runs::receiver_stream(rx));
    }
    let r = t.finish_quiet().await;
    drop(slot);
    let (completed, partial, failed, err_msg) = flags(&r);
    let fr = finish_reason(completed, partial, failed, err_msg.as_deref());
    let mut hdrs = vec![(
        "X-Hermes-Session-Id",
        if provided.is_empty() {
            r.session_id.clone()
        } else {
            provided
        },
    )];
    if let Some(k) = &key_header {
        hdrs.push(("X-Hermes-Session-Key", k.clone()));
    }
    let final_response = r.final_response.clone();
    if final_response.is_empty() && (failed || partial) {
        let mut body = openai_error(
            err_msg
                .as_deref()
                .unwrap_or("Agent run did not produce a response."),
            "server_error",
            None,
            Some("agent_incomplete"),
        );
        body["error"]["hermes"] =
            json!({"completed": completed, "partial": partial, "failed": failed});
        hdrs.push(("X-Hermes-Completed", "false".into()));
        hdrs.push((
            "X-Hermes-Partial",
            if partial { "true" } else { "false" }.into(),
        ));
        return json_response(502, body, &hdrs);
    }
    let mut data = json!({"id": completion_id, "object": "chat.completion", "created": created, "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": final_response}, "finish_reason": fr}],
        "usage": util::chat_usage(&r.usage)});
    let reasoning: Vec<&str> = r
        .messages
        .iter()
        .filter(|m| m["role"] == "assistant")
        .filter_map(|m| m["reasoning"].as_str())
        .filter(|s| !s.trim().is_empty())
        .collect();
    if !reasoning.is_empty() {
        data["choices"][0]["message"]["reasoning_content"] = json!(reasoning.join("\n\n"));
    }
    if partial || failed || !completed {
        data["hermes"] = hermes_extras(completed, partial, failed, err_msg.as_deref(), fr);
        hdrs.push(("X-Hermes-Completed", "false".into()));
        hdrs.push((
            "X-Hermes-Partial",
            if partial { "true" } else { "false" }.into(),
        ));
        if let Some(e) = &err_msg {
            hdrs.push(("X-Hermes-Error", e.chars().take(200).collect()));
        }
    }
    json_response(200, data, &hdrs)
}

async fn write_stream(
    st: ApiState,
    mut t: turn::Turn,
    tx: mpsc::Sender<String>,
    id: String,
    model: Value,
    created: i64,
) {
    let chunk = |delta: Value, finish: Value| {
        json!({"id": id, "object": "chat.completion.chunk", "created": created, "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    };
    let mut alive = true;
    let send = async |s: String, alive: &mut bool| {
        if *alive && tx.send(s).await.is_err() {
            *alive = false;
        }
    };
    send(
        util::sse_frame(
            &chunk(json!({"role": "assistant"}), Value::Null),
            None,
            None,
            true,
        ),
        &mut alive,
    )
    .await;
    let mut content_sent = false;
    let mut started: Vec<String> = Vec::new();
    loop {
        let ev =
            match tokio::time::timeout(std::time::Duration::from_secs(10), t.events.recv()).await {
                Err(_) => {
                    send(": keepalive\n\n".into(), &mut alive).await;
                    continue;
                }
                Ok(None) => break,
                Ok(Some(ev)) => ev,
            };
        let frame = match ev {
            TurnEvent::Delta(d) => {
                if !d.is_empty() {
                    content_sent = true;
                }
                Some(util::sse_frame(
                    &chunk(json!({"content": d}), Value::Null),
                    None,
                    None,
                    true,
                ))
            }
            TurnEvent::Reasoning(d) => Some(util::sse_frame(
                &chunk(json!({"reasoning_content": d}), Value::Null),
                None,
                None,
                true,
            )),
            TurnEvent::ToolStart {
                id: call,
                name,
                preview,
                ..
            } if st.cfg.tool_progress_events && !call.is_empty() && !name.starts_with('_') => {
                started.push(call.clone());
                let label = preview
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| name.clone());
                Some(util::sse_frame(
                    &json!({"tool": name, "emoji": "⚡", "label": label, "toolCallId": call, "status": "running"}),
                    Some("hermes.tool.progress"),
                    None,
                    true,
                ))
            }
            TurnEvent::ToolComplete { id: call, name, .. }
                if st.cfg.tool_progress_events && started.contains(&call) =>
            {
                started.retain(|c| *c != call);
                Some(util::sse_frame(
                    &json!({"tool": name, "toolCallId": call, "status": "completed"}),
                    Some("hermes.tool.progress"),
                    None,
                    true,
                ))
            }
            TurnEvent::Status { kind, text } => {
                let text = util::redact(&text).trim().to_string();
                (!text.is_empty()).then(|| {
                    util::sse_frame(
                        &json!({"kind": kind, "text": text}),
                        Some("hermes.status"),
                        None,
                        true,
                    )
                })
            }
            TurnEvent::Prompt(p) if p["kind"] == "approval" => {
                let ev = super::runs::run_event_for(&id, &TurnEvent::Prompt(p.clone()))
                    .unwrap_or_else(|| run_event(&id, "approval.request", vec![]));
                st.runs.set_status(
                    &id,
                    "waiting_for_approval",
                    vec![
                        ("last_event", json!("approval.request")),
                        ("approval", ev.clone()),
                    ],
                );
                Some(util::sse_frame(&ev, Some("approval.request"), None, true))
            }
            TurnEvent::PromptSettled { .. } => {
                st.runs.set_status(&id, "running", vec![]);
                None
            }
            _ => None,
        };
        if let Some(f) = frame {
            send(f, &mut alive).await;
        }
        if !alive {
            turn::interrupt(&st.authority, &t.live, "SSE client disconnected");
        }
    }
    let r = t.finish().await;
    let result = r.as_result();
    let (status, _) = super::runs::terminal_run_status(&result);
    st.runs.set_status(&id, &status, vec![]);
    st.runs.retire(&id);
    if !alive {
        return;
    }
    let (completed, partial, failed, err_msg) = flags(&r);
    let fr = finish_reason(completed, partial, failed, err_msg.as_deref());
    if !content_sent && !r.final_response.is_empty() {
        send(
            util::sse_frame(
                &chunk(json!({"content": r.final_response}), Value::Null),
                None,
                None,
                true,
            ),
            &mut alive,
        )
        .await;
    }
    let mut fin = chunk(json!({}), json!(fr));
    fin["usage"] = util::chat_usage(&r.usage);
    if fr != "stop" {
        if let Some(e) = &err_msg {
            fin["error"] = json!({"message": e, "type": "agent_error"});
        }
        fin["hermes"] = hermes_extras(completed, partial, failed, err_msg.as_deref(), fr);
    }
    send(util::sse_frame(&fin, None, None, true), &mut alive).await;
    send("data: [DONE]\n\n".into(), &mut alive).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_reasons() {
        assert_eq!(finish_reason(true, false, false, None), "stop");
        assert_eq!(finish_reason(false, false, false, None), "cancelled");
        assert_eq!(
            finish_reason(false, true, false, Some("Response truncated")),
            "length"
        );
        assert_eq!(finish_reason(false, false, true, Some("boom")), "error");
        assert_eq!(finish_reason(false, false, false, Some("x")), "error");
    }

    #[test]
    fn system_messages_merge_and_roles_filter() {
        let (sys, conv) = parse_chat_messages(&[
            json!({"role": "system", "content": "a"}),
            json!({"role": "system", "content": [{"type": "text", "text": "b"}]}),
            json!({"role": "tool", "content": "x"}),
            json!({"role": "user", "content": "hi"}),
        ])
        .unwrap();
        assert_eq!(sys.as_deref(), Some("a\nb"));
        assert_eq!(conv, vec![json!({"role": "user", "content": "hi"})]);
    }
}
