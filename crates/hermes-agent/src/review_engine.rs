//! `/review` (upstream `agent/review_engine.py`): an independent, full-privilege subagent reviews
//! what the recent conversation presented; its result re-enters the session as an async-delegation
//! completion.

use crate::agent::Agent;
use futures::future::BoxFuture;
use hermes_llm::Message;
use serde_json::{Map, Value, json};

/// Recent user/assistant messages the reviewer gets.
pub const DEFAULT_CONTEXT_MESSAGES: usize = 10;
const MESSAGE_CHAR_CAP: usize = 12_000;
const REVIEW_TEXT_CAP: usize = 4000;

const REVIEW_GOAL: &str = "Act as an independent senior reviewer. Thoroughly review the work presented in the conversation excerpt provided in your context: investigate any code, pull request, branch, commit, documentation, design, or other artifact it references (open the PR, read the diff, run the code or tests where feasible) rather than judging from the excerpt alone. Produce a full, structured review: what the work does, whether it is correct and complete, concrete defects or risks found (with file/line references where possible), what was verified vs. only read, and a clear final verdict with recommended next steps.";

/// `_message_text`: text parts joined, non-text parts noted.
fn message_text(m: &Message) -> String {
    match &m.content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|p| p.is_object())
            .map(|p| {
                if p["type"] == "text" {
                    p["text"].as_str().unwrap_or("").to_string()
                } else {
                    format!("[{}]", p["type"].as_str().unwrap_or("attachment"))
                }
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// `snapshot_recent_messages`: the last `limit` user/assistant messages with text, oldest first.
pub fn snapshot_recent_messages(messages: &[Message], limit: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for m in messages.iter().rev() {
        if m.role != "user" && m.role != "assistant" {
            continue;
        }
        let mut text = message_text(m).trim().to_string();
        if text.is_empty() {
            continue;
        }
        if text.chars().count() > MESSAGE_CHAR_CAP {
            text = format!(
                "{}\n[... truncated ...]",
                text.chars().take(MESSAGE_CHAR_CAP).collect::<String>()
            );
        }
        out.push((m.role.clone(), text));
        if out.len() >= limit {
            break;
        }
    }
    out.reverse();
    out
}

/// `collect_parent_loaded_skills`: launch-preloaded skills, then whole-skill `skill_view` loads.
pub fn collect_parent_loaded_skills(
    ephemeral_prompt: &str,
    messages: &[Message],
    limit: usize,
) -> Vec<String> {
    static PRELOADED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"with the "([^"]+)" skill\s+preloaded"#).unwrap()
    });
    let mut candidates: Vec<String> = PRELOADED
        .captures_iter(ephemeral_prompt)
        .map(|c| c[1].to_string())
        .collect();
    for m in messages.iter().filter(|m| m.role == "assistant") {
        for tc in m.tool_calls.iter().flatten() {
            let f = &tc["function"];
            if f["name"] != "skill_view" {
                continue;
            }
            let Ok(Value::Object(args)) =
                serde_json::from_str::<Value>(f["arguments"].as_str().unwrap_or("{}"))
            else {
                continue;
            };
            if args
                .get("file_path")
                .is_none_or(|v| !hermes_core::config::truthy(v))
            {
                candidates.push(
                    args.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                );
            }
        }
    }
    let mut names: Vec<String> = Vec::new();
    for c in candidates {
        let c = c.trim().to_string();
        if !c.is_empty() && !names.contains(&c) {
            names.push(c);
        }
    }
    names.truncate(limit);
    names
}

/// `build_review_task`: `(goal, context)`.
pub fn build_review_task(
    snapshot: &[(String, String)],
    user_prompt: &str,
    loaded_skills: &[String],
) -> (String, String) {
    let focus = user_prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut goal = if focus.is_empty() {
        "Review recent work".to_string()
    } else {
        format!("Review: {focus}")
    };
    if goal.chars().count() > 80 {
        goal = format!("{}…", goal.chars().take(79).collect::<String>().trim_end());
    }
    let mut lines = vec![
        REVIEW_GOAL.to_string(),
        String::new(),
        "You were spawned by the /review command. The following is an excerpt of the most recent conversation between the user and their primary agent. It is your starting evidence — the work to review is referenced in it.".into(),
        String::new(),
        "--- Recent conversation (oldest first) ---".into(),
    ];
    for (role, text) in snapshot {
        lines.push(format!(
            "[{}]",
            if role == "user" {
                "USER"
            } else {
                "PRIMARY AGENT"
            }
        ));
        lines.push(text.clone());
        lines.push(String::new());
    }
    lines.push("--- End of conversation excerpt ---".into());
    if !loaded_skills.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "The primary agent was operating under these loaded skills: {}. Before reviewing, load each with skill_view(name=...) and treat their conventions, invariants, and review standards as binding for your assessment — the work was produced under them and must be judged against them.",
            loaded_skills.join(", ")
        ));
    }
    if !user_prompt.trim().is_empty() {
        lines.push(String::new());
        lines.push("Additional review instructions from the user:".into());
        lines.push(user_prompt.trim().into());
    }
    lines.push(String::new());
    lines.push("Your review is delivered back into that conversation, addressed to the primary agent and its user. Be direct and specific; do not soften findings.".into());
    (goal, lines.join("\n"))
}

fn stop_note(entry: &Map<String, Value>, has_text: bool) -> String {
    let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
    let reason = if let Some(e) = entry
        .get("error")
        .filter(|e| hermes_core::config::truthy(e))
    {
        hermes_core::config::py_display(e)
    } else if !status.is_empty() && status != "completed" {
        format!("reviewer ended with status '{status}'")
    } else if entry
        .get("truncated")
        .is_some_and(hermes_core::config::truthy)
    {
        return "⚠ Reviewer hit its iteration budget; this review may be incomplete.".into();
    } else {
        return String::new();
    };
    if has_text {
        format!("⚠ Review stopped early: {reason}")
    } else {
        format!("Error: {reason}")
    }
}

/// `_extract_review_text`: the reviewer's summary text (bounded), stop reasons after it.
pub fn extract_review_text(result: &Value) -> String {
    let res = result
        .get("results")
        .filter(|v| !v.is_null())
        .unwrap_or(result);
    match res {
        Value::Array(entries) => {
            let (mut texts, mut notes) = (Vec::new(), Vec::new());
            for e in entries.iter().filter_map(Value::as_object) {
                let summary = e
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !summary.is_empty() {
                    texts.push(summary.to_string());
                }
                let n = stop_note(e, !summary.is_empty());
                if !n.is_empty() {
                    notes.push(n);
                }
            }
            let tail: String = notes
                .join("\n\n")
                .chars()
                .take(REVIEW_TEXT_CAP / 2)
                .collect();
            let mut body = texts.join("\n\n");
            let budget = REVIEW_TEXT_CAP
                - if tail.is_empty() {
                    0
                } else {
                    tail.chars().count() + 2
                };
            if body.chars().count() > budget {
                body = format!(
                    "{}…",
                    body.chars().take(budget - 1).collect::<String>().trim_end()
                );
            }
            let joined = [body, tail]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if joined.is_empty() {
                "(no reviewer output)".into()
            } else {
                joined
            }
        }
        Value::Object(m) => match m.get("summary").and_then(Value::as_str).map(str::trim) {
            Some(s) if !s.is_empty() => s.chars().take(REVIEW_TEXT_CAP).collect(),
            _ => res.to_string().chars().take(REVIEW_TEXT_CAP).collect(),
        },
        Value::String(s) => s.chars().take(REVIEW_TEXT_CAP).collect(),
        other => other.to_string().chars().take(REVIEW_TEXT_CAP).collect(),
    }
}

/// `format_dispatch_note`.
pub fn format_dispatch_note(result: &Value, user_prompt: &str) -> String {
    if result["status"] == "dispatched" {
        return "Review started. Results will return here.".into();
    }
    let model = result["review_model"].as_str().unwrap_or("").trim();
    let model_note = if model.is_empty() {
        String::new()
    } else {
        format!(" on {model}")
    };
    let focus = if user_prompt.trim().is_empty() {
        String::new()
    } else {
        format!(" (focus: {})", user_prompt.trim())
    };
    let stopped = result["results"].as_array().is_some_and(|a| {
        a.iter()
            .filter_map(Value::as_object)
            .any(|e| !stop_note(e, true).is_empty())
    });
    format!(
        "⚖ Review {} synchronously{model_note}{focus} — results:\n{}",
        if stopped {
            "stopped early"
        } else {
            "completed"
        },
        extract_review_text(result)
    )
}

/// `_load_review_credentials_cfg` + `_resolve_delegation_credentials`: the reviewer's route from
/// `auxiliary.review` — `None` (inherit the parent's) when provider is unset/`auto` and neither
/// model nor base_url is set. A `base_url` is a direct endpoint (the parent's key unless
/// `api_key` is given; a named provider without a key resolves its own); a `provider` resolves
/// like startup; a lone `model` keeps the parent's route with that model.
pub fn review_runtime(agent: &Agent) -> Result<Option<hermes_llm::resolve::Runtime>, String> {
    let config = &agent.opts.config;
    let get = |k: &str| crate::runtime::task_setting(config, "review", k);
    let mut provider = get("provider");
    if provider.eq_ignore_ascii_case("auto") {
        provider.clear();
    }
    let (model, base_url, api_key, api_mode) = (
        get("model"),
        get("base_url"),
        get("api_key"),
        get("api_mode"),
    );
    if provider.is_empty() && model.is_empty() && base_url.is_empty() {
        return Ok(None);
    }
    let parent = agent.provider.active.runtime.clone();
    let resolve = |requested: &str, key: &str, url: &str, m: &str| {
        crate::runtime::resolve_route(
            config,
            &agent.secrets,
            &agent.opts.home,
            &hermes_llm::resolve::Request {
                requested: requested.into(),
                explicit_api_key: key.into(),
                explicit_base_url: url.into(),
                target_model: m.into(),
            },
        )
        .map_err(|e| e.to_string())
    };
    let named = !matches!(provider.to_lowercase().as_str(), "" | "custom" | "auto");
    let mut rt = if !base_url.is_empty() {
        if named && api_key.is_empty() {
            resolve(&provider, "", &base_url, &model)?
        } else {
            let key = if api_key.is_empty() {
                &parent.api_key
            } else {
                &api_key
            };
            let m = if model.is_empty() {
                &parent.model
            } else {
                &model
            };
            resolve("custom", key, &base_url, m)?
        }
    } else if !provider.is_empty() {
        resolve(&provider, &api_key, "", &model)?
    } else {
        let mut p = parent;
        p.model = model;
        p
    };
    if !api_mode.is_empty() {
        rt.api_mode = api_mode.to_lowercase();
    }
    Ok(Some(rt))
}

/// `start_review`: dispatch the reviewer subagent on the async rail (routed through
/// `auxiliary.review` when configured). Returns the dispatch result
/// (`{"status": "dispatched", "delegation_id"}`) and the future that runs it to its completion text
/// (`[ASYNC DELEGATION COMPLETE — …]`), which the caller delivers back into the session.
pub fn start_review(
    agent: &Agent,
    user_prompt: &str,
) -> Result<(Value, BoxFuture<'static, String>), String> {
    let messages = agent.messages();
    let snapshot = snapshot_recent_messages(messages, DEFAULT_CONTEXT_MESSAGES);
    if snapshot.is_empty() {
        return Err("Nothing to review yet — the conversation is empty.".into());
    }
    let skills = collect_parent_loaded_skills(
        agent.opts.ephemeral_system_prompt.as_deref().unwrap_or(""),
        messages,
        8,
    );
    let (goal, context) = build_review_task(&snapshot, user_prompt, &skills);
    let route = review_runtime(agent)?;
    let review_model = crate::runtime::task_setting(&agent.opts.config, "review", "model");
    let hook = crate::subagent::delegate_hook_routed(agent, route);
    let ctx = agent.tool_ctx(true);
    let id = format!("deleg_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let did = id.clone();
    let run: BoxFuture<'static, String> = Box::pin(async move {
        let raw = hook(ctx, json!({"goal": goal, "context": context}))
            .await
            .unwrap_or_else(|e| json!({"error": e.to_string()}).to_string());
        let combined: Value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
        format!(
            "[ASYNC DELEGATION COMPLETE — {did}]\nA background subagent you dispatched earlier has finished. You may have moved on since dispatching it; the full task source is below so you can act on the result or re-dispatch if things have changed.\n--- RESULT ---\n{}",
            serde_json::to_string(&combined).unwrap_or_default()
        )
    });
    Ok((
        json!({"status": "dispatched", "delegation_id": id, "tasks": 1, "review_model": review_model}),
        run,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: Value) -> Message {
        Message {
            role: role.into(),
            content: Some(content),
            ..Default::default()
        }
    }

    #[test]
    fn snapshot_keeps_recent_text_turns_only() {
        let ms = vec![
            msg("system", json!("sys")),
            msg("user", json!("q")),
            Message {
                role: "assistant".into(),
                tool_calls: Some(vec![
                    json!({"function": {"name": "skill_view", "arguments": "{\"name\": \"rust\"}"}}),
                ]),
                ..Default::default()
            },
            msg("tool", json!("out")),
            msg(
                "assistant",
                json!([{"type": "text", "text": "a"}, {"type": "image_url"}]),
            ),
        ];
        assert_eq!(
            snapshot_recent_messages(&ms, 10),
            [
                ("user".into(), "q".into()),
                ("assistant".into(), "a\n[image_url]".into())
            ]
        );
        assert_eq!(snapshot_recent_messages(&ms, 1).len(), 1);
        let skills = collect_parent_loaded_skills("with the \"review\" skill preloaded", &ms, 8);
        assert_eq!(skills, ["review", "rust"]);
    }

    #[test]
    fn review_task_layout() {
        let (goal, ctx) = build_review_task(
            &[("user".into(), "ship it".into())],
            "  focus   on auth ",
            &["rust".into()],
        );
        assert_eq!(goal, "Review: focus on auth");
        assert!(ctx.starts_with(REVIEW_GOAL));
        assert!(ctx.contains("--- Recent conversation (oldest first) ---\n[USER]\nship it\n\n--- End of conversation excerpt ---"));
        assert!(ctx.contains("these loaded skills: rust."));
        assert!(ctx.ends_with("Be direct and specific; do not soften findings."));
        let long = "x".repeat(200);
        assert_eq!(build_review_task(&[], &long, &[]).0.chars().count(), 80);
    }

    #[test]
    fn dispatch_note_and_review_text() {
        assert_eq!(
            format_dispatch_note(&json!({"status": "dispatched"}), ""),
            "Review started. Results will return here."
        );
        let r = json!({"results": [{"summary": "LGTM", "status": "interrupted"}]});
        assert_eq!(
            extract_review_text(&r),
            "LGTM\n\n⚠ Review stopped early: reviewer ended with status 'interrupted'"
        );
        assert_eq!(
            extract_review_text(&json!({"results": []})),
            "(no reviewer output)"
        );
    }
}
