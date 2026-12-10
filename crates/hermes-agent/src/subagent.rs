//! Subagents (`agent/subagents/*`): `delegate_task` spawn (single / parallel batch, optional
//! background dispatch), `list` / `steer` / `stop` / `continue` over the live children of this
//! conversation. Wired as the tools' `ctx.delegate` hook.

use crate::EventSink;
use crate::agent::HooksExt;
use crate::agent::{Agent, AgentOptions};
use crate::control::Control;
use crate::event::{Event, SubagentPayload};
use crate::strings::s;
use hermes_tools::spec::JsonHook;
use hermes_tools::{ToolCtx, ToolResult, tool_error};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// `DELEGATE_BLOCKED_TOOLS`.
pub const DELEGATE_BLOCKED_TOOLS: &[&str] = &[
    "delegate_task",
    "clarify",
    "memory",
    "send_message",
    "cronjob_manage",
    "desktop_project",
];

struct Child {
    goal: String,
    model: String,
    status: String,
    control: Arc<Control>,
    started: Instant,
    /// The finished child, kept for `action='continue'`.
    agent: Option<Arc<tokio::sync::Mutex<Agent>>>,
}

/// The spawn tree of one conversation.
#[derive(Default)]
pub struct Subagents {
    children: Mutex<HashMap<String, Child>>,
    next: AtomicU64,
}

impl Subagents {
    pub fn active_count(&self) -> usize {
        self.children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|c| c.status == "running")
            .count()
    }
}

fn knob<'a>(config: &'a hermes_core::Config, key: &str) -> Option<&'a Value> {
    config
        .get(&format!("delegation.{key}"))
        .filter(|v| !v.is_null())
}

fn int_knob(config: &hermes_core::Config, key: &str, default: i64) -> i64 {
    match knob(config, key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

/// `delegation.max_spawn_depth` (floor 1).
pub fn max_spawn_depth(config: &hermes_core::Config) -> u32 {
    int_knob(config, "max_spawn_depth", 1).max(1) as u32
}

fn max_children(config: &hermes_core::Config) -> usize {
    int_knob(config, "max_concurrent_children", 10).max(1) as usize
}

/// `_build_child_system_prompt`.
pub fn child_system_prompt(
    workspace: Option<&std::path::Path>,
    role: &str,
    max_depth: u32,
    child_depth: u32,
) -> String {
    let mut parts =
        vec!["You are a focused subagent working on a specific delegated task.".to_string()];
    if let Some(ws) = workspace.filter(|w| !w.as_os_str().is_empty()) {
        parts.push(format!(
            "\nWORKSPACE PATH:\n{}\nUse this exact path for local repository/workdir operations unless the task explicitly says otherwise.",
            ws.display()
        ));
        let limits = crate::prompt::context_files::Limits {
            max_chars: crate::prompt::context_files::CONTEXT_FILE_MAX_CHARS,
            read_timeout: crate::prompt::context_files::DEFAULT_READ_TIMEOUT,
        };
        let mut cx = crate::prompt::context_files::Ctx {
            limits: &limits,
            warnings: vec![],
        };
        let files = crate::prompt::context_files::build_context_files_prompt(Some(ws), &mut cx);
        if !files.trim().is_empty() {
            parts.push(format!(
                "{}{}",
                s("SUBAGENT_CONTEXT_FILES_INTRO"),
                files.trim()
            ));
        }
    }
    parts.push(s("SUBAGENT_COMPLETION_INSTRUCTIONS").to_string());
    if role == "orchestrator" {
        let note = if child_depth + 1 >= max_depth {
            s("SUBAGENT_LEAF_CHILDREN_NOTE")
        } else {
            s("SUBAGENT_NESTED_CHILDREN_NOTE")
        };
        parts.push(format!(
            "{}NOTE: You are at depth {child_depth}. The delegation tree is capped at max_spawn_depth={max_depth}. {note}",
            s("SUBAGENT_ORCHESTRATOR_BLOCK")
        ));
    }
    parts.join("\n")
}

/// `child_task_message`: context first, then the goal.
pub fn child_task_message(goal: &str, context: Option<&str>) -> String {
    match context.map(str::trim).filter(|c| !c.is_empty()) {
        Some(_) => format!("CONTEXT:\n{}\n\nTASK:\n{goal}", context.unwrap()),
        None => goal.to_string(),
    }
}

/// `_build_tool_trace`.
fn tool_trace(messages: &[hermes_llm::Message]) -> Vec<Value> {
    let mut trace: Vec<Value> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for m in messages {
        if m.role == "assistant" {
            for tc in m.tool_calls.iter().flatten() {
                let args = tc["function"]["arguments"].as_str().unwrap_or("");
                let summary: String = args.chars().take(120).collect();
                trace.push(json!({"tool": tc["function"]["name"].as_str().unwrap_or("unknown"), "args_bytes": args.len(), "input_summary": summary}));
                if let Some(id) = tc["id"].as_str() {
                    by_id.insert(id.to_string(), trace.len() - 1);
                }
            }
        } else if m.role == "tool" {
            let content = m.text();
            let status =
                if content.trim_start().starts_with("{\"error\"") || content.starts_with("Error") {
                    "error"
                } else {
                    "ok"
                };
            let idx = m
                .tool_call_id
                .as_ref()
                .and_then(|id| by_id.get(id).copied())
                .or(trace.len().checked_sub(1));
            if let Some(i) = idx {
                trace[i]["result_bytes"] = content.len().into();
                trace[i]["status"] = status.into();
            }
        }
    }
    trace
}

/// Everything a spawn needs from the parent (captured when the hook is built).
#[derive(Clone)]
struct Parent {
    opts: AgentOptions,
    runtime: hermes_llm::resolve::Runtime,
    control: Arc<Control>,
    events: Arc<Mutex<Option<EventSink>>>,
    subagents: Arc<Subagents>,
    session_id: String,
}

impl Parent {
    fn emit(&self, e: Event) {
        if let Some(tx) = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = tx.send(e);
        }
    }

    fn child_opts(&self, role: &str) -> AgentOptions {
        let mut o = self.opts.clone();
        let depth = o.delegate_depth + 1;
        let max_depth = max_spawn_depth(&o.config);
        o.session_id = None;
        o.parent_session_id = Some(self.session_id.clone());
        o.platform = "subagent".into();
        o.delegate_depth = depth;
        o.runtime = Some(self.runtime.clone());
        o.skip_context_files = true;
        o.load_soul_identity = false;
        o.skip_memory = true;
        o.skip_background_review = true;
        o.interactive = false;
        o.clarify = None;
        o.unattended = Some("subagent");
        o.max_iterations = Some(crate::budget::resolve_turn_limit(
            knob(&o.config, "max_iterations"),
            crate::budget::TURN_LIMIT_UNLIMITED,
        ));
        let orchestrator = role == "orchestrator"
            && depth < max_depth
            && knob(&o.config, "orchestrator_enabled").is_none_or(hermes_core::config::truthy);
        let role = if orchestrator { "orchestrator" } else { "leaf" };
        o.ephemeral_system_prompt = Some(child_system_prompt(Some(&o.cwd), role, max_depth, depth));
        o.blocked_tools = DELEGATE_BLOCKED_TOOLS
            .iter()
            .filter(|t| !(orchestrator && **t == "delegate_task"))
            .map(|t| t.to_string())
            .collect();
        o.system_message = None;
        // Subagents deny dangerous commands unless delegation.subagent_auto_approve.
        let auto =
            knob(&o.config, "subagent_auto_approve").is_some_and(hermes_core::config::truthy);
        o.approval_prompt = Some(Arc::new(move |_| {
            Box::pin(async move { if auto { "once".into() } else { "deny".into() } })
        }));
        o
    }

    fn payload(
        &self,
        goal: &str,
        idx: usize,
        count: usize,
        sid: &str,
        child_session: &str,
    ) -> SubagentPayload {
        SubagentPayload {
            goal: goal.to_string(),
            task_count: count as u32,
            task_index: idx as u32,
            subagent_id: Some(sid.to_string()),
            parent_id: Some(self.session_id.clone()),
            child_session_id: Some(child_session.to_string()),
            depth: Some(self.opts.delegate_depth + 1),
            model: Some(self.runtime.model.clone()),
            ..Default::default()
        }
    }

    /// Run one child to completion → its result entry.
    async fn run_child(
        &self,
        idx: usize,
        count: usize,
        goal: String,
        context: Option<String>,
        role: String,
    ) -> Value {
        let started = Instant::now();
        let sid = format!(
            "sa-{}",
            self.subagents.next.fetch_add(1, Ordering::Relaxed) + 1
        );
        let mut agent = match Agent::new(self.child_opts(&role)).await {
            Ok(a) => a,
            Err(e) => {
                return json!({"task_index": idx, "status": "failed", "summary": "", "error": e.to_string(), "api_calls": 0, "duration_seconds": 0.0, "exit_reason": "error", "subagent_id": sid});
            }
        };
        let control = agent.control();
        self.control.add_child(control.clone());
        let child_session = agent.session_id().to_string();
        self.subagents
            .children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                sid.clone(),
                Child {
                    goal: goal.clone(),
                    model: agent.model().to_string(),
                    status: "running".into(),
                    control: control.clone(),
                    started,
                    agent: None,
                },
            );
        let mut p = self.payload(&goal, idx, count, &sid, &child_session);
        self.emit(Event::SubagentStart(p.clone()));
        if agent.hooks.has("subagent_start") {
            let mut kw = Map::new();
            kw.insert("parent_session_id".into(), self.session_id.clone().into());
            kw.insert("parent_turn_id".into(), "".into());
            kw.insert("parent_subagent_id".into(), Value::Null);
            kw.insert("child_session_id".into(), child_session.clone().into());
            kw.insert("child_subagent_id".into(), sid.clone().into());
            kw.insert("child_role".into(), role.clone().into());
            kw.insert("child_goal".into(), goal.clone().into());
            agent.hooks.fire_boxed("subagent_start", kw).await;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let fwd = {
            let me = self.clone();
            let base = p.clone();
            tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    match ev {
                        Event::ToolStart { name, preview, .. } => {
                            me.emit(Event::SubagentTool(SubagentPayload {
                                tool_name: Some(name),
                                text: preview,
                                ..base.clone()
                            }))
                        }
                        Event::ReasoningDelta { text } => {
                            me.emit(Event::SubagentThinking(SubagentPayload {
                                text: Some(text),
                                ..base.clone()
                            }))
                        }
                        _ => {}
                    }
                }
            })
        };
        let result = agent
            .run_turn(child_task_message(&goal, context.as_deref()).into(), tx)
            .await;
        let _ = fwd.await;
        self.control.remove_child(&control);
        let summary = result.final_response.clone().unwrap_or_default();
        let (status, exit_reason) = if result.interrupted {
            ("interrupted", "interrupted")
        } else if result.failed || result.error.is_some() {
            ("failed", "error")
        } else if result.completed {
            (
                if summary.trim().is_empty() || summary.trim() == "(empty)" {
                    "failed"
                } else {
                    "completed"
                },
                "completed",
            )
        } else {
            (
                if summary.trim().is_empty() {
                    "failed"
                } else {
                    "completed"
                },
                "max_iterations",
            )
        };
        let duration = (started.elapsed().as_secs_f64() * 100.0).round() / 100.0;
        let usage = agent.usage().clone();
        let entry = json!({
            "task_index": idx,
            "status": status,
            "summary": summary,
            "api_calls": result.api_calls,
            "duration_seconds": duration,
            "model": agent.model(),
            "exit_reason": exit_reason,
            "truncated": exit_reason == "max_iterations",
            "tokens": {"input": usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens, "output": usage.output_tokens},
            "tool_trace": tool_trace(agent.messages()),
            "subagent_id": sid,
        });
        p.status = Some(status.into());
        p.summary = Some(summary.chars().take(500).collect());
        p.duration_seconds = Some(duration);
        p.api_calls = Some(result.api_calls);
        self.emit(Event::SubagentComplete(p));
        if agent.hooks.has("subagent_stop") {
            let mut kw = Map::new();
            kw.insert("parent_session_id".into(), self.session_id.clone().into());
            kw.insert("parent_turn_id".into(), "".into());
            kw.insert("child_session_id".into(), child_session.into());
            kw.insert("child_role".into(), role.into());
            kw.insert("child_summary".into(), entry["summary"].clone());
            kw.insert("child_status".into(), status.into());
            kw.insert("tool_call_history".into(), entry["tool_trace"].clone());
            kw.insert("duration_ms".into(), ((duration * 1000.0) as u64).into());
            agent.hooks.fire_boxed("subagent_stop", kw).await;
        }
        if let Some(c) = self
            .subagents
            .children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&sid)
        {
            c.status = status.into();
            c.agent = Some(Arc::new(tokio::sync::Mutex::new(agent)));
        }
        entry
    }

    async fn spawn(&self, ctx: &ToolCtx, args: &Map<String, Value>) -> ToolResult {
        let depth = ctx.delegate_depth;
        let max_depth = max_spawn_depth(&self.opts.config);
        if depth >= max_depth {
            return Ok(tool_error(&format!(
                "Delegation depth limit reached (depth={depth}, max_spawn_depth={max_depth}). Raise delegation.max_spawn_depth in config.yaml if deeper nesting is required (no hard ceiling, but each level multiplies API cost)."
            )));
        }
        let top_role = args
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("leaf")
            .to_string();
        let top_context = args
            .get("context")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut tasks: Vec<(String, Option<String>, String)> = Vec::new();
        match args.get("tasks") {
            Some(Value::Array(list)) if !list.is_empty() => {
                let max = max_children(&self.opts.config);
                if list.len() > max {
                    return Ok(tool_error(&format!(
                        "Too many tasks: {} provided, but max_concurrent_children is {max}. Either reduce the task count, split into multiple delegate_task calls, or increase delegation.max_concurrent_children in config.yaml.",
                        list.len()
                    )));
                }
                for (i, t) in list.iter().enumerate() {
                    let Some(o) = t.as_object() else {
                        return Ok(tool_error(&format!(
                            "Task {i} must be an object, got {}.",
                            hermes_tools::pyjson::py_type_name(t)
                        )));
                    };
                    let Some(goal) = o
                        .get("goal")
                        .and_then(Value::as_str)
                        .filter(|g| !g.trim().is_empty())
                    else {
                        return Ok(tool_error(&format!("Task {i} is missing a 'goal'.")));
                    };
                    tasks.push((
                        goal.to_string(),
                        o.get("context")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or(top_context.clone()),
                        o.get("role")
                            .and_then(Value::as_str)
                            .unwrap_or(&top_role)
                            .to_string(),
                    ));
                }
            }
            _ => match args
                .get("goal")
                .and_then(Value::as_str)
                .filter(|g| !g.trim().is_empty())
            {
                Some(goal) => tasks.push((goal.to_string(), top_context.clone(), top_role.clone())),
                None => {
                    return Ok(tool_error(
                        "Provide either 'goal' or a non-empty 'tasks' list.",
                    ));
                }
            },
        }
        let count = tasks.len();
        for (i, (goal, _, _)) in tasks.iter().enumerate() {
            self.emit(Event::SubagentSpawnRequested(SubagentPayload {
                goal: goal.clone(),
                task_count: count as u32,
                task_index: i as u32,
                depth: Some(depth + 1),
                ..Default::default()
            }));
        }
        let background = args
            .get("background")
            .is_some_and(hermes_core::config::truthy);
        let started = Instant::now();
        let me = self.clone();
        let run = async move {
            let futs = tasks
                .into_iter()
                .enumerate()
                .map(|(i, (g, c, r))| me.run_child(i, count, g, c, r));
            let results = futures::future::join_all(futs).await;
            json!({"results": results, "total_duration_seconds": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0})
        };
        if background {
            let id = format!("deleg_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            let me = self.clone();
            let did = id.clone();
            tokio::spawn(async move {
                let combined = run.await;
                let text = format!(
                    "[ASYNC DELEGATION COMPLETE — {did}]\nA background subagent you dispatched earlier has finished. You may have moved on since dispatching it; the full task source is below so you can act on the result or re-dispatch if things have changed.\n--- RESULT ---\n{}",
                    serde_json::to_string(&combined).unwrap_or_default()
                );
                // Delivered as an out-of-band user message at the next delivery boundary (or
                // handed back as the next user turn).
                // ponytail: no durable delegation ledger / restart recovery of background units.
                me.control.steer(&text);
            });
            return Ok(json!({"status": "dispatched", "delegation_id": id, "tasks": count, "note": "Running in the background; the result arrives as a completion message — do not wait or poll."}).to_string());
        }
        Ok(run.await.to_string())
    }

    fn list(&self) -> ToolResult {
        let children = self
            .subagents
            .children
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entries: Vec<Value> = children
            .iter()
            .filter(|(_, c)| c.status == "running")
            .map(|(id, c)| {
                json!({"subagent_id": id, "parent_id": self.session_id, "goal": c.goal, "model": c.model, "status": c.status,
                       "running_seconds": (c.started.elapsed().as_secs_f64() * 10.0).round() / 10.0, "accepting_steer": true, "live_transcript": Value::Null})
            })
            .collect();
        let mut out = json!({"action": "list", "count": entries.len(), "subagents": entries});
        if out["count"] == 0 {
            out["note"] = "No live subagents right now. Children that already finished have delivered (or will deliver) their results as normal completion messages.".into();
        }
        Ok(out.to_string())
    }

    async fn control_action(&self, action: &str, sid: &str, message: Option<&str>) -> ToolResult {
        if sid.is_empty() {
            return Ok(tool_error(&format!(
                "action='{action}' requires subagent_id (from the spawn dispatch response or action='list')."
            )));
        }
        let (control, running, agent) = {
            let children = self
                .subagents
                .children
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match children.get(sid) {
                Some(c) => (c.control.clone(), c.status == "running", c.agent.clone()),
                None => {
                    return Ok(tool_error(&format!(
                        "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children."
                    )));
                }
            }
        };
        match action {
            "continue" => {
                let Some(agent) = agent.filter(|_| !running) else {
                    return Ok(tool_error(&format!(
                        "Subagent '{sid}' is still running; use action='steer' to redirect it."
                    )));
                };
                let Some(msg) = message.filter(|m| !m.trim().is_empty()) else {
                    return Ok(tool_error(
                        "action='continue' requires a non-empty 'message' with the child's next instruction.",
                    ));
                };
                let mut a = agent.lock().await;
                let started = Instant::now();
                let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
                self.control.add_child(control.clone());
                let r = a.run_turn(msg.into(), tx).await;
                self.control.remove_child(&control);
                Ok(json!({"results": [{"task_index": 0, "subagent_id": sid, "status": r.status(), "summary": r.final_response.unwrap_or_default(),
                    "api_calls": r.api_calls, "duration_seconds": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0}]}).to_string())
            }
            _ if !running => Ok(tool_error(&format!(
                "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children."
            ))),
            "stop" => {
                control.interrupt(None, true, None);
                Ok(json!({"action": "stop", "subagent_id": sid, "status": "interrupt_requested",
                    "note": "The subagent stops at its next iteration boundary (in-flight tool calls are asked to cancel). Its partial result still re-enters the conversation as a completion message — do not wait or poll."}).to_string())
            }
            _ => {
                let Some(msg) = message.filter(|m| !m.trim().is_empty()) else {
                    return Ok(tool_error(
                        "action='steer' requires a non-empty 'message' describing the course correction.",
                    ));
                };
                if control.steer(msg) {
                    Ok(json!({"action": "steer", "subagent_id": sid, "status": "queued",
                        "note": "Steering text queued. The subagent sees it as a user message after its current tool calls, which are never cut. If the child finishes before a delivery boundary remains, the text is reported back as missed_steer in its completion entry."}).to_string())
                } else {
                    Ok(tool_error(&format!(
                        "Subagent '{sid}' is no longer accepting steering (finishing or already finished). Its result arrives as a normal completion message; once it has, action='continue' with this subagent_id gives it a follow-up."
                    )))
                }
            }
        }
    }

    async fn handle(self, ctx: ToolCtx, args: Value) -> ToolResult {
        let args = args.as_object().cloned().unwrap_or_default();
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let sid = args
            .get("subagent_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let message = args.get("message").and_then(Value::as_str);
        match action.as_str() {
            "" | "spawn" => self.spawn(&ctx, &args).await,
            "list" => self.list(),
            "steer" | "stop" | "continue" => self.control_action(&action, &sid, message).await,
            other => Ok(tool_error(&format!(
                "Unknown action '{other}'. Use spawn (default), list, steer, stop, or continue."
            ))),
        }
    }
}

/// The `ctx.delegate` hook of `agent`.
pub fn delegate_hook(agent: &Agent) -> JsonHook {
    let parent = Parent {
        opts: agent.opts.clone(),
        runtime: agent.provider.active.runtime.clone(),
        control: agent.control.clone(),
        events: agent.events.clone(),
        subagents: agent.subagents.clone(),
        session_id: agent.session_id.clone(),
    };
    Arc::new(move |ctx, args| Box::pin(parent.clone().handle(ctx, args)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_prompt_roles() {
        let leaf = child_system_prompt(None, "leaf", 2, 1);
        assert!(
            leaf.starts_with("You are a focused subagent working on a specific delegated task.\n")
        );
        assert!(leaf.ends_with(s("SUBAGENT_COMPLETION_INSTRUCTIONS")));
        let orch = child_system_prompt(None, "orchestrator", 2, 1);
        assert!(orch.contains("NOTE: You are at depth 1. The delegation tree is capped at max_spawn_depth=2. Your own children MUST be leaves"));
        let nested = child_system_prompt(None, "orchestrator", 3, 1);
        assert!(nested.contains(s("SUBAGENT_NESTED_CHILDREN_NOTE")));
    }

    #[test]
    fn task_message_puts_context_first() {
        assert_eq!(
            child_task_message("do x", Some("ctx")),
            "CONTEXT:\nctx\n\nTASK:\ndo x"
        );
        assert_eq!(child_task_message("do x", Some("  ")), "do x");
    }
}
