//! `process_manage` tool (`tools/process_manage_tool.py`): list/poll/log/wait/kill/write/submit/
//! close/handoff for `terminal(background=true)` processes.

use futures::future::BoxFuture;
use serde_json::{Value, json};

use super::process::{not_found, redact_result};
use crate::registry::tool_error;
use crate::spec::{ToolCtx, ToolResult};
use hermes_core::pyjson;

const MAX_HANDOFF_NOTE: &str = "handoff requires `data`: one sentence saying what the process is for and what the parent should do with its result.";

pub fn handle(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    Box::pin(async move {
        let a = args.as_object().cloned().unwrap_or_default();
        let action = a.get("action").map(pyjson::py_str).unwrap_or_default();
        let sid = a
            .get("session_id")
            .filter(|v| !v.is_null())
            .map(pyjson::py_str)
            .unwrap_or_default();
        let reg = ctx.state.processes.clone();
        if action == "list" {
            let list = reg
                .list(None)
                .into_iter()
                .filter(|p| owned_json(&ctx, p))
                .collect::<Vec<_>>();
            return Ok(pyjson::dumps(
                &redact_result(json!({"processes": list})),
                pyjson::Style::UNICODE,
            ));
        }
        if action == "handoff" {
            if sid.is_empty() {
                return Ok(tool_error("session_id is required for handoff"));
            }
            if ctx.delegate_depth == 0 {
                return Ok(pyjson::dumps(
                    &json!({"error": "handoff is only available to a running subagent with a live parent; you are not one."}),
                    pyjson::Style::UNICODE,
                ));
            }
            let note = a
                .get("data")
                .map(pyjson::py_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if note.is_empty() {
                return Ok(pyjson::dumps(
                    &json!({"error": MAX_HANDOFF_NOTE}),
                    pyjson::Style::UNICODE,
                ));
            }
            let session = reg
                .resolve(&sid)
                .filter(|s| owns(&ctx, &s.task_id, &s.owner_task_id, &s.session_key));
            return Ok(pyjson::dumps(
                &match session {
                    Some(s) if reg.transfer(&s.id, &note) => json!({
                        "status": "handed_off", "session_id": s.id, "command": s.command,
                        "note": "Your parent now owns this process and will receive its completion; you will not. Mention the handoff in your final answer.",
                    }),
                    _ => {
                        json!({"error": format!("cannot hand off {sid}: not a running process you own (already exited? read its result with poll/log and report it instead).")})
                    }
                },
                pyjson::Style::UNICODE,
            ));
        }
        if !matches!(
            action.as_str(),
            "poll" | "log" | "wait" | "kill" | "write" | "submit" | "close"
        ) {
            return Ok(tool_error(&format!(
                "Unknown process action: {action}. Use: list, poll, log, wait, kill, write, submit, close, handoff"
            )));
        }
        if sid.is_empty() {
            return Ok(tool_error(&format!("session_id is required for {action}")));
        }
        let Some(session) = reg
            .resolve(&sid)
            .filter(|s| owns(&ctx, &s.task_id, &s.owner_task_id, &s.session_key))
        else {
            return Ok(pyjson::dumps(&not_found(&sid), pyjson::Style::UNICODE));
        };
        let id = session.id.clone();
        let int = |k: &str| {
            a.get(k)
                .filter(|v| !v.is_null())
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        };
        let data = a.get("data").map(pyjson::py_str).unwrap_or_default();
        let max_wait = super::env::TermConfig::resolve(&ctx).map_or(180, |c| c.timeout as i64);
        let ack = a.get("acknowledge") == Some(&Value::Bool(true));
        let (offset, limit, timeout) = (int("offset"), int("limit").unwrap_or(200), int("timeout"));
        let act = action.clone();
        let r = tokio::task::spawn_blocking(move || match act.as_str() {
            "poll" => (reg.poll(&id, ack), true),
            "log" => (reg.read_log(&id, offset, limit), true),
            "wait" => (reg.wait(&id, timeout, max_wait), true),
            "kill" => (reg.kill(&id, "process.kill"), true),
            "write" => (reg.write_stdin(&id, &data), false),
            "submit" => (reg.submit_stdin(&id, &data), false),
            _ => (reg.close_stdin(&id), false),
        })
        .await
        .map_err(|e| e.to_string())?;
        Ok(pyjson::dumps(
            &if r.1 { redact_result(r.0) } else { r.0 },
            pyjson::Style::UNICODE,
        ))
    })
}

/// `session_action_allowed`: the caller's task or conversation owns the process.
fn owns(ctx: &ToolCtx, task_id: &str, owner: &str, session_key: &str) -> bool {
    task_id == ctx.task_id
        || owner == ctx.task_id
        || (!ctx.session_id.is_empty() && session_key == ctx.session_id)
}

fn owned_json(ctx: &ToolCtx, p: &Value) -> bool {
    p.get("session_id")
        .and_then(Value::as_str)
        .and_then(|id| ctx.state.processes.get(id))
        .is_some_and(|s| owns(ctx, &s.task_id, &s.owner_task_id, &s.session_key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn actions_and_errors() {
        let d = tempfile::tempdir().unwrap();
        let c = ToolCtx::new(
            Arc::new(hermes_core::Config::default()),
            d.path().into(),
            d.path().into(),
        );
        let call = |a: Value| handle(c.clone(), a);
        assert!(
            call(json!({"action": "poll"}))
                .await
                .unwrap()
                .contains("session_id is required for poll")
        );
        assert!(
            call(json!({"action": "frob"}))
                .await
                .unwrap()
                .contains("Unknown process action: frob.")
        );
        assert_eq!(
            call(json!({"action": "poll", "session_id": "proc_nope"}))
                .await
                .unwrap(),
            r#"{"status": "not_found", "error": "No process with ID proc_nope"}"#
        );
        let r: Value = serde_json::from_str(
            &crate::terminal::handle(
                c.clone(),
                json!({"command": "cat", "background": true, "pty": true}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let sid = r["session_id"].as_str().unwrap().to_owned();
        let prefix = &sid[5..10];
        assert_eq!(
            call(json!({"action": "submit", "session_id": prefix, "data": "ping"}))
                .await
                .unwrap(),
            // "ping" + Enter: `\r`, or `\r\n` on a Windows PTY.
            format!(
                r#"{{"status": "ok", "bytes_written": {}}}"#,
                if cfg!(windows) { 6 } else { 5 }
            )
        );
        assert!(
            call(json!({"action": "close", "session_id": sid}))
                .await
                .unwrap()
                .contains("EOF sent")
        );
        let w: Value = serde_json::from_str(
            &call(json!({"action": "wait", "session_id": sid, "timeout": 5}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(w["status"], "exited");
        assert!(w["output"].as_str().unwrap().contains("ping"));
        let l: Value =
            serde_json::from_str(&call(json!({"action": "list"})).await.unwrap()).unwrap();
        assert_eq!(l["processes"][0]["status"], "exited");
        let h: Value = serde_json::from_str(
            &call(json!({"action": "handoff", "session_id": sid, "data": "x"}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            h["error"]
                .as_str()
                .unwrap()
                .starts_with("handoff is only available")
        );
    }
}
