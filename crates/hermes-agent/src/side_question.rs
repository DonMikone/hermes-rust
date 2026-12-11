//! Context-aware side questions — `/btw` (upstream `agent/side_question.py`): answer a question
//! ABOUT the conversation without touching it. Preferred path: a detached fork of the live agent
//! replays its snapshot (tools denied at dispatch, nothing persisted, usage attributed to the
//! parent). Fallback: a rendered transcript through one auxiliary call (`side_question` task).

use crate::agent::Agent;
use futures::future::BoxFuture;
use hermes_core::Config;
use hermes_llm::Message;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

pub const SIDE_QUESTION_TASK: &str = "side_question";
const FORK_MAX_ITERATIONS: u64 = 3;
const PER_MESSAGE_CHAR_CAP: usize = 2000;
const TRANSCRIPT_CHAR_BUDGET: usize = 24000;

const FORK_PROMPT: &str = "The user asked a quick SIDE question with /btw while the main work continues in the original session.\nRules:\n- Answer ONLY the side question, using the conversation above as context. Do not continue, redo, or critique the main task.\n- Do NOT call any tools — they are disabled for this side question. Answer directly in text.\n- If the conversation does not contain enough information to answer, say so plainly instead of guessing.\n- Be concise and direct.";

const ONESHOT_INSTRUCTIONS: &str = "You are the same AI assistant that is currently working inside the conversation transcribed below. The user has asked a quick SIDE question with /btw while the main work continues.\nRules:\n- Answer ONLY the side question. Do not continue, redo, or critique the main task.\n- Use the transcript as your primary context; it is a snapshot and may not include the very latest activity.\n- If the transcript does not contain enough information to answer, say so plainly instead of guessing.\n- Be concise and direct.";

/// `trim_snapshot_for_fork`: drop the tail until it ends with a completed assistant text.
pub fn trim_snapshot_for_fork(history: &[Message]) -> Vec<Message> {
    let mut msgs = history.to_vec();
    while let Some(last) = msgs.last() {
        if last.role == "assistant" && last.tool_calls.as_ref().is_none_or(Vec::is_empty) {
            break;
        }
        msgs.pop();
    }
    msgs
}

/// `render_history_for_side_question`: newest-biased plain transcript within `char_budget`.
pub fn render_history_for_side_question(history: &[Message], char_budget: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for m in history {
        let text = m.text();
        if m.role == "assistant"
            && let Some(tcs) = m.tool_calls.as_ref().filter(|t| !t.is_empty())
        {
            let names: Vec<&str> = tcs
                .iter()
                .map(|tc| tc["function"]["name"].as_str().unwrap_or("?"))
                .collect();
            lines.push(format!("ASSISTANT [called tools: {}]", names.join(", ")));
        }
        let label = match m.role.as_str() {
            "user" => "USER",
            "assistant" => "ASSISTANT",
            "tool" => "TOOL RESULT",
            _ => continue,
        };
        if !text.is_empty() {
            let t: String = text.chars().take(PER_MESSAGE_CHAR_CAP).collect();
            lines.push(format!("{label}: {t}"));
        }
    }
    let mut kept: Vec<&String> = Vec::new();
    let mut used = 0;
    for line in lines.iter().rev() {
        let n = line.chars().count() + 1;
        if used + n > char_budget && !kept.is_empty() {
            break;
        }
        kept.push(line);
        used += n;
    }
    if kept.is_empty() {
        return "(no prior conversation)".into();
    }
    let prefix = if kept.len() < lines.len() {
        "[...older conversation omitted...]\n"
    } else {
        ""
    };
    kept.reverse();
    format!(
        "{prefix}{}",
        kept.iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// `_answer_via_oneshot`: one auxiliary call over the rendered transcript.
pub async fn answer_via_oneshot(
    config: Arc<Config>,
    home: PathBuf,
    main: Option<hermes_llm::resolve::Runtime>,
    history: &[Message],
    question: &str,
) -> Result<String, String> {
    let user_input = format!(
        "Conversation transcript (snapshot):\n-----\n{}\n-----\n\nSide question: {question}",
        render_history_for_side_question(history, TRANSCRIPT_CHAR_BUDGET)
    );
    let secrets = crate::runtime::Secrets::load(&home);
    let main = main.or_else(|| {
        crate::runtime::ProviderRuntime::resolve(&config, &secrets, &home, None, None)
            .ok()
            .map(|(p, _)| p.active.runtime)
    });
    let messages = [
        ("system", ONESHOT_INSTRUCTIONS.to_string()),
        ("user", user_input),
    ]
    .into_iter()
    .filter_map(|(r, c)| serde_json::from_value(json!({"role": r, "content": c})).ok())
    .collect();
    let req = hermes_llm::auxiliary::AuxRequest {
        messages,
        temperature: Some(0.3),
        max_tokens: Some(2048),
        timeout: Some(180.0),
        ..Default::default()
    };
    let r = crate::runtime::aux_call(
        &config,
        &secrets,
        &home.display().to_string(),
        SIDE_QUESTION_TASK,
        &Default::default(),
        main.as_ref(),
        &req,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(
        hermes_llm::auxiliary::extract_content_or_reasoning(&r.message, None)
            .trim()
            .to_string(),
    )
}

/// `_resolve_review_runtime` for the side-question task: the parent's route unless
/// `auxiliary.side_question.{provider,model}` names a different concrete model (`routed`); a route
/// that cannot be resolved falls back to the parent's with a warning.
pub fn side_route(agent: &Agent) -> (hermes_llm::resolve::Runtime, bool) {
    let config = &agent.opts.config;
    let get = |k: &str| crate::runtime::task_setting(config, SIDE_QUESTION_TASK, k);
    let (provider, model) = (get("provider"), get("model"));
    let parent = agent.provider.active.runtime.clone();
    if provider.is_empty()
        || provider == "auto"
        || model.is_empty()
        || (provider == agent.provider_name() && model == agent.model())
    {
        return (parent, false);
    }
    let req = hermes_llm::resolve::Request {
        requested: provider.clone(),
        explicit_api_key: get("api_key"),
        explicit_base_url: get("base_url"),
        target_model: model.clone(),
    };
    match crate::runtime::resolve_route(config, &agent.secrets, &agent.opts.home, &req) {
        Ok(rt) => (rt, true),
        Err(e) => {
            tracing::warn!(
                "auxiliary.side_question route {provider}/{model} could not be resolved ({e}); /btw runs on the main model"
            );
            (parent, false)
        }
    }
}

/// `answer_side_question` over a live agent: the fork (tools denied, nothing persisted) on the
/// `auxiliary.side_question` route — a routed fork replays a digest and builds its own system
/// prompt — falling back to the one-shot transcript call (`call_llm(task="side_question")`) when
/// it fails or answers empty. The future is detached from `agent`.
pub fn answer_side_question(
    agent: &Agent,
    question: &str,
) -> BoxFuture<'static, Result<String, String>> {
    let question = question.trim().to_string();
    let snapshot = agent.messages.clone();
    let mut opts = agent.opts.clone();
    opts.session_id = Some(agent.session_id.clone());
    opts.persist = false;
    opts.store = None;
    opts.skip_background_review = true;
    opts.max_iterations = Some(FORK_MAX_ITERATIONS);
    let (route, routed) = side_route(agent);
    opts.runtime = Some(route);
    opts.interactive = false;
    opts.clarify = None;
    opts.tool_whitelist = Some((
        HashSet::new(),
        "Side question (/btw) denied tool call: {tool_name}. Tools are disabled here — answer directly from the conversation context.".into(),
    ));
    let (system_prompt, system_static) = if routed {
        (None, None)
    } else {
        (agent.system_prompt.clone(), agent.system_static.clone())
    };
    let (config, home) = (agent.opts.config.clone(), agent.opts.home.clone());
    let main = agent.provider.active.runtime.clone();
    let parent_store = agent.store.clone();
    let parent_session = agent.session_id.clone();
    Box::pin(async move {
        if question.is_empty() {
            return Err("answer_side_question requires a non-empty question".into());
        }
        let forked = async {
            let mut fork = Agent::new(opts).await.map_err(|e| e.to_string())?;
            let trimmed = trim_snapshot_for_fork(&snapshot);
            fork.messages = if routed {
                crate::review::digest_history(&trimmed, 24)
            } else {
                trimmed
            };
            fork.flushed = fork.messages.len();
            fork.system_prompt = system_prompt;
            fork.system_static = system_static;
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let r = fork
                .run_turn(
                    format!("{FORK_PROMPT}\n\nSide question: {question}").into(),
                    tx,
                )
                .await;
            if let Some(store) = &parent_store {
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
                    task: SIDE_QUESTION_TASK.into(),
                    ..Default::default()
                };
                let sid = parent_session.clone();
                let _ = crate::persist::blocking(store, move |s| {
                    s.record_auxiliary_usage(&sid, SIDE_QUESTION_TASK, &tu)
                })
                .await;
            }
            let answer = r.final_response.clone().unwrap_or_default();
            if answer.is_empty()
                && let Some(e) = r.error
            {
                return Err(e);
            }
            Ok::<_, String>(answer.trim().to_string())
        };
        match forked.await {
            Ok(a) if !a.is_empty() => return Ok(a),
            Ok(_) => tracing::warn!("/btw fork returned an empty answer; falling back to one-shot"),
            Err(e) => {
                tracing::warn!("/btw cache-parity fork failed ({e}); falling back to one-shot")
            }
        }
        answer_via_oneshot(config, home, Some(main), &snapshot, &question).await
    })
}

/// The transcript rows of a stored session as messages (the no-live-agent `/btw` path).
pub fn history_from_rows(rows: Vec<hermes_state::Record>) -> Vec<Message> {
    rows.into_iter()
        .filter_map(|r| serde_json::from_value(Value::Object(r)).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(role: &str, text: &str) -> Message {
        Message {
            role: role.into(),
            content: Some(json!(text)),
            ..Default::default()
        }
    }

    #[test]
    fn fork_snapshot_ends_on_a_finished_assistant_turn() {
        let call = Message {
            role: "assistant".into(),
            tool_calls: Some(vec![json!({"function": {"name": "terminal"}})]),
            ..Default::default()
        };
        let h = vec![
            m("user", "a"),
            m("assistant", "b"),
            m("user", "c"),
            call.clone(),
            m("tool", "x"),
        ];
        assert_eq!(trim_snapshot_for_fork(&h), h[..2].to_vec());
        let r = render_history_for_side_question(&h, 24000);
        assert_eq!(
            r,
            "USER: a\nASSISTANT: b\nUSER: c\nASSISTANT [called tools: terminal]\nTOOL RESULT: x"
        );
        assert_eq!(
            render_history_for_side_question(&h, 20),
            "[...older conversation omitted...]\nTOOL RESULT: x"
        );
        assert_eq!(
            render_history_for_side_question(&[], 10),
            "(no prior conversation)"
        );
    }
}
