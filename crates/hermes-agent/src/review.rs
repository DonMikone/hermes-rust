//! Background memory/skill review (`agent/background_review.py`): after a turn whose memory or
//! skill nudge fired, a fork of the agent replays the conversation with the review prompt under a
//! dispatch whitelist, then the successful writes are summarised as `review.summary`.

use crate::agent::Agent;
use crate::event::Event;
use crate::strings::s;
use hermes_llm::Message;
use serde_json::Value;
use std::collections::HashSet;

/// `_REVIEW_MAX_ITERATIONS`.
pub const REVIEW_MAX_ITERATIONS: u64 = 16;

/// `_digest_history`: keep the recent `tail` verbatim (never starting on a tool row) and collapse
/// older turns into one synthetic user digest.
pub fn digest_history(msgs: &[Message], mut tail: usize) -> Vec<Message> {
    while msgs.len() > tail {
        if msgs[msgs.len() - tail].role != "tool" {
            break;
        }
        tail += 1;
    }
    if msgs.len() <= tail {
        return msgs.to_vec();
    }
    let keep = &msgs[msgs.len() - tail..];
    let mut lines: Vec<String> = Vec::new();
    for m in &msgs[..msgs.len() - tail] {
        let text = m.text().trim().replace('\n', " ");
        match m.role.as_str() {
            "user" if !text.is_empty() => lines.push(format!(
                "USER: {}",
                text.chars().take(300).collect::<String>()
            )),
            "assistant" => {
                if let Some(tcs) = m.tool_calls.as_ref().filter(|t| !t.is_empty()) {
                    let names: Vec<&str> = tcs
                        .iter()
                        .map(|t| t["function"]["name"].as_str().unwrap_or("?"))
                        .collect();
                    lines.push(format!("ASSISTANT[tools: {}]", names.join(", ")));
                }
                if !text.is_empty() {
                    lines.push(format!(
                        "ASSISTANT: {}",
                        text.chars().take(200).collect::<String>()
                    ));
                }
            }
            _ => {}
        }
    }
    let digest = format!(
        "[Earlier conversation digest — older turns summarised to bound the review's cold-write cost on the routed aux model. Recent turns follow verbatim below.]\n{}",
        lines.join("\n")
    );
    let mut out = vec![Message {
        role: "user".into(),
        content: Some(Value::String(digest)),
        ..Default::default()
    }];
    out.extend_from_slice(keep);
    out
}

/// `summarize_background_review_actions` (notification mode `on`): successful memory / skill
/// writes made by the fork, skipping results already in the snapshot.
pub fn summarize_actions(review: &[Message], prior: &[Message]) -> Vec<String> {
    let prior_ids: HashSet<&str> = prior
        .iter()
        .filter_map(|m| m.tool_call_id.as_deref())
        .collect();
    let mut tool_of: std::collections::HashMap<&str, (String, Value)> = Default::default();
    for m in review.iter().filter(|m| m.role == "assistant") {
        for tc in m.tool_calls.iter().flatten() {
            let args = tc["function"]["arguments"]
                .as_str()
                .and_then(|a| serde_json::from_str(a).ok())
                .unwrap_or(Value::Null);
            if let Some(id) = tc["id"].as_str() {
                tool_of.insert(
                    id,
                    (
                        tc["function"]["name"].as_str().unwrap_or("").to_string(),
                        args,
                    ),
                );
            }
        }
    }
    let mut out: Vec<String> = Vec::new();
    for m in review.iter().filter(|m| m.role == "tool") {
        let id = m.tool_call_id.as_deref().unwrap_or("");
        if prior_ids.contains(id) {
            continue;
        }
        let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&m.text()) else {
            continue;
        };
        if !data.get("success").is_some_and(hermes_core::config::truthy) {
            continue;
        }
        let (tool, args) = tool_of.get(id).cloned().unwrap_or_default();
        if data.get("staged").is_some_and(hermes_core::config::truthy) {
            if data
                .get("proposal_staged")
                .is_some_and(hermes_core::config::truthy)
                && let Some(msg) = data.get("message").and_then(Value::as_str)
            {
                out.push(msg.to_string());
            }
            continue;
        }
        let message = data
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let lower = message.to_lowercase();
        let is_skill = tool == "skill_manage";
        let target = data
            .get("target")
            .and_then(Value::as_str)
            .or_else(|| args.get("target").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        if lower.contains("created")
            || lower.contains("updated")
            || (is_skill
                && ["patched", "deleted", "written"]
                    .iter()
                    .any(|w| lower.contains(w)))
        {
            out.push(message);
            continue;
        }
        if !is_skill && target.is_empty() {
            continue;
        }
        let label = if is_skill {
            "Skill".to_string()
        } else {
            match target.as_str() {
                "memory" => "Memory".into(),
                "user" => "User profile".into(),
                t => t.to_string(),
            }
        };
        if ["added", "replaced", "removed", "applied"]
            .iter()
            .any(|k| lower.contains(k))
            || (!target.is_empty() && lower.contains("add"))
        {
            out.push(format!("{label} updated"));
        }
    }
    let mut seen = HashSet::new();
    out.retain(|a| seen.insert(a.clone()));
    out
}

/// `spawn_background_review_thread`: fork the agent and review in the background.
pub fn spawn(agent: &Agent, review_memory: bool, review_skills: bool) {
    let config = agent.opts.config.clone();
    if agent.opts.skip_background_review
        || agent.opts.delegate_depth > 0
        || !config
            .get("auxiliary.background_review.enabled")
            .is_none_or(hermes_core::config::truthy)
    {
        return;
    }
    let prompt = match (review_memory, review_skills) {
        (true, true) => s("COMBINED_REVIEW_PROMPT"),
        (true, false) => s("MEMORY_REVIEW_PROMPT"),
        _ => s("SKILL_REVIEW_PROMPT"),
    };
    // Routed to a different model → digest (cold cache anyway); same model → full snapshot.
    let routed = ["provider", "model"].iter().any(|k| {
        config
            .get(&format!("auxiliary.background_review.{k}"))
            .and_then(Value::as_str)
            .is_some_and(|v| !v.is_empty() && v != "auto")
    });
    let snapshot: Vec<Message> = agent.messages.clone();
    let history = if routed {
        digest_history(&snapshot, 24)
    } else {
        snapshot.clone()
    };
    let mut opts = agent.opts.clone();
    opts.session_id = Some(agent.session_id.clone());
    opts.persist = false;
    opts.store = None;
    opts.background_review = true;
    opts.skip_background_review = true;
    opts.max_iterations = Some(REVIEW_MAX_ITERATIONS);
    opts.runtime = Some(agent.provider.active.runtime.clone());
    opts.interactive = false;
    opts.clarify = None;
    opts.approval_prompt = Some(std::sync::Arc::new(|_| {
        Box::pin(async { "deny".to_string() })
    }));
    let memory_on =
        (agent.memory_cfg.memory_enabled || agent.memory_cfg.user_profile_enabled) && review_memory;
    let mut whitelist: HashSet<String> = [
        "skill_view",
        "skills_list",
        "skill_manage",
        "read_file",
        "search_files",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if memory_on {
        whitelist.insert("memory".into());
    }
    if let Some(Value::Array(extra)) = config.get("auxiliary.background_review.extra_tools") {
        whitelist.extend(
            extra
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        );
    }
    let memory_phrase_deny = if memory_on {
        " and memory for notes (add only)"
    } else {
        ""
    };
    let deny = format!(
        "Background review denied non-whitelisted tool: {{tool_name}}. Allowed here: skill_view/skills_list/read_file/search_files to read, skill_manage(action='patch'|...) to change skills{memory_phrase_deny}. Do not retry {{tool_name}}."
    );
    opts.tool_whitelist = Some((whitelist, deny));
    let memory_phrase = if memory_on {
        "memory and skill "
    } else {
        "skill "
    };
    let user_prompt = format!(
        "{prompt}\n\nYou can only call {memory_phrase}management tools. Other tools will be denied at runtime — do not attempt them."
    );
    let events = agent
        .events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let parent_store = agent.store.clone();
    let parent_session = agent.session_id.clone();
    let system_prompt = agent.system_prompt.clone();
    let system_static = agent.system_static.clone();
    tokio::spawn(async move {
        let mut fork = match Agent::new(opts).await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("Background memory/skill review failed: {e}");
                return;
            }
        };
        // It must see everything since the last review: a question and an answer per turn.
        let reviewed = 2 * fork.memory_nudge_interval as usize + 2;
        fork.context_messages = fork.context_messages.map(|n| n.max(reviewed));
        fork.messages = history;
        fork.flushed = fork.messages.len();
        fork.system_prompt = system_prompt;
        fork.system_static = system_static;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = fork.run_turn(user_prompt.into(), tx).await;
        // Usage is attributed to the parent session under task `background_review`.
        if let Some(store) = parent_store {
            let u = fork.usage().clone();
            let tu = hermes_state::TokenUsage {
                input_tokens: u.input_tokens as i64,
                output_tokens: u.output_tokens as i64,
                cache_read_tokens: u.cache_read_tokens as i64,
                cache_write_tokens: u.cache_write_tokens as i64,
                reasoning_tokens: u.reasoning_tokens as i64,
                model: Some(fork.model().to_string()),
                estimated_cost_usd: u.cost_usd,
                api_call_count: u.api_calls as i64,
                task: "background_review".into(),
                ..Default::default()
            };
            let _ = crate::persist::blocking(&store, move |s| {
                s.record_auxiliary_usage(&parent_session, "background_review", &tu)
            })
            .await;
        }
        let actions = summarize_actions(fork.messages(), &snapshot);
        if !actions.is_empty() {
            let summary = actions.join(" · ");
            tracing::info!("  💾 Self-improvement review: {summary}");
            if let Some(tx) = events {
                let _ = tx.send(Event::ReviewSummary {
                    text: format!("💾 Self-improvement review: {summary}"),
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(role: &str, text: &str) -> Message {
        Message {
            role: role.into(),
            content: Some(Value::String(text.into())),
            ..Default::default()
        }
    }

    #[test]
    fn digest_keeps_tail_and_never_starts_on_tool() {
        let mut msgs: Vec<Message> = (0..30)
            .map(|i| {
                m(
                    if i % 2 == 0 { "user" } else { "assistant" },
                    &format!("t{i}"),
                )
            })
            .collect();
        msgs[6].role = "tool".into();
        let d = digest_history(&msgs, 24);
        assert_eq!(d.len(), 26, "tail extended past the tool row");
        assert!(d[0].text().starts_with("[Earlier conversation digest"));
        assert!(d[0].text().contains("USER: t0"));
        assert_eq!(digest_history(&msgs[..10], 24).len(), 10);
    }

    #[test]
    fn actions_skip_prior_and_label_memory() {
        let mut call = m("assistant", "");
        call.tool_calls = Some(vec![
            serde_json::json!({"id": "a", "function": {"name": "memory", "arguments": "{\"target\":\"user\"}"}}),
        ]);
        let mut res = m("tool", r#"{"success": true, "message": "Entry added."}"#);
        res.tool_call_id = Some("a".into());
        let actions = summarize_actions(&[call.clone(), res.clone()], &[]);
        assert_eq!(actions, vec!["User profile updated".to_string()]);
        assert!(summarize_actions(&[call, res.clone()], &[res]).is_empty());
    }
}
