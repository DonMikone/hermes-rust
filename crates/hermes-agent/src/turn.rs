//! One user turn (`agent/conversation_loop.py::_run_conversation_turn` and its `turn_*` phases):
//! turn setup → iterations (budget, steer, request, retry/fallback/recovery, response intake,
//! truncation, tool round or text finish) → finalization.

use crate::agent::Agent;
use crate::agent::HooksExt;
use crate::budget::{IterationBudget, normalize_budget_warning_ratio};
use crate::event::Event;
use crate::guards;
use crate::persist;
use crate::reasoning::{has_visible_content, inline_reasoning, strip_think_blocks};
use crate::strings::{format_steer_marker, s};
use crate::tools_exec::{Call, Exec};
use crate::{EventSink, UsagePayload};
use futures::StreamExt;
use hermes_llm::error::{ClassifiedError, ClassifyCtx, FailoverReason, classify_llm};
use hermes_llm::think::ThinkScrubber;
use hermes_llm::{ChatRequest, LlmError, Message, StreamEvent};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashSet};
use std::time::{Duration, Instant};

const INTERRUPTED_PLACEHOLDER: &str = "[interrupt: no assistant output for this turn]";
const INTERRUPT_SCAFFOLD_MARKER: &str = "[This response was interrupted by a user correction.]";
const LADDER_BASE_DELAY_S: f64 = 15.0;
const LADDER_CAP_S: f64 = 60.0;
const LADDER_RETRY_AFTER_CAP_S: f64 = 120.0;
pub(crate) const UNTITLED_PLATFORMS: &[&str] = &[
    "cron",
    "subagent",
    "tool",
    "batch",
    "curator",
    "gateway_hygiene",
];

/// One user turn's input.
#[derive(Debug, Clone, Default)]
pub struct TurnInput {
    /// What the model receives: a string or OpenAI content parts.
    pub content: Value,
    /// Clean text stored instead (`persist_user_message`); the model-facing form rides `api_content`.
    pub persist_content: Option<String>,
    pub display_kind: Option<String>,
    pub display_metadata: Option<Value>,
    pub platform_message_id: Option<String>,
    /// Text the titler sees (`""` suppresses titling for this turn).
    pub title_text: Option<String>,
}

impl From<String> for TurnInput {
    fn from(s: String) -> Self {
        TurnInput {
            content: Value::String(s),
            ..Default::default()
        }
    }
}

impl From<&str> for TurnInput {
    fn from(s: &str) -> Self {
        TurnInput::from(s.to_string())
    }
}

/// The turn result (`finalize_turn` dict).
#[derive(Debug, Clone, Default)]
pub struct TurnResult {
    pub final_response: Option<String>,
    pub last_reasoning: Option<String>,
    pub api_calls: u64,
    pub completed: bool,
    pub turn_exit_reason: String,
    pub failed: bool,
    pub partial: bool,
    pub interrupted: bool,
    pub error: Option<String>,
    pub failure_reason: Option<String>,
    pub interrupt_message: Option<String>,
    /// A steer that arrived after the last tool batch: send it as the next user turn.
    pub pending_steer: Option<String>,
    pub user_intervened: bool,
    pub compression_exhausted: bool,
    pub session_id: String,
    pub model: String,
    pub provider: String,
    pub base_url: String,
    pub usage: UsagePayload,
}

impl TurnResult {
    /// `prompt_turn._result_status`: `complete` | `error` | `interrupted`.
    pub fn status(&self) -> &'static str {
        if self.interrupted {
            "interrupted"
        } else if self.failed || self.error.is_some() {
            "error"
        } else {
            "complete"
        }
    }
}

/// Per-turn loop state (`_LoopState` + the agent's per-turn counters).
#[derive(Default)]
struct Loop {
    turn_id: String,
    user_idx: usize,
    user_text: String,
    api_calls: u64,
    final_response: Option<String>,
    exit_reason: String,
    interrupted: bool,
    failed: bool,
    partial: bool,
    error: Option<String>,
    failure_reason: Option<String>,
    compression_exhausted: bool,
    ack_continuations: u32,
    truncated_parts: Vec<(String, bool)>,
    length_retries: u32,
    truncated_tool_retries: u32,
    invalid_json_retries: u32,
    invalid_tool_retries: u32,
    empty_retries: u32,
    thinking_prefill_retries: u32,
    post_tool_empty_retried: bool,
    dropped_toolcall_retries: u32,
    empty_hint: Option<&'static str>,
    max_tokens_override: Option<u64>,
    budget_warning_injected: bool,
    run_budget_notice_injected: bool,
    run_started: Option<Instant>,
    restart_count: u64,
    recovery_cycles_used: u32,
    verify_nudges: u32,
    edited_paths: Vec<String>,
    streamed_any: bool,
    compression_attempts: u32,
    last_reasoning: Option<String>,
}

/// One model call's outcome.
struct Reply {
    message: Message,
    finish_reason: String,
    usage: Option<Value>,
    streamed: String,
    reasoning_streamed: bool,
}

enum CallErr {
    Interrupted { streamed: String, elapsed: f64 },
    Llm { err: LlmError, streamed: String },
}

enum Flow {
    Continue,
    Break,
}

/// The length-continuation trail (`_length_continuation_fragment` / `_nudge`).
pub(crate) fn is_continuation_trail(m: &Message) -> bool {
    m.extra.contains_key("_length_continuation_fragment")
        || m.extra.contains_key("_length_continuation_nudge")
}

/// The newest `todo_list` tool result's todos and revision (`_hydrate_todo_store`).
pub(crate) fn todo_snapshot(m: &Message) -> Option<(Vec<Value>, Value)> {
    if m.role != "tool" || m.extra.get("tool_name").and_then(Value::as_str) != Some("todo_list") {
        return None;
    }
    let v: Value = serde_json::from_str(m.content.as_ref()?.as_str()?).ok()?;
    Some((
        v.get("todos")?.as_array()?.clone(),
        v.get("revision").cloned().unwrap_or(Value::Null),
    ))
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn flag(m: &mut Message, key: &str) {
    m.extra.insert(key.into(), Value::Bool(true));
}

fn user(content: impl Into<String>) -> Message {
    Message {
        role: "user".into(),
        content: Some(Value::String(content.into())),
        ..Default::default()
    }
}

fn assistant(content: impl Into<String>) -> Message {
    Message {
        role: "assistant".into(),
        content: Some(Value::String(content.into())),
        ..Default::default()
    }
}

fn hidden_placeholder() -> Message {
    let mut m = assistant("");
    m.extra.insert("display_kind".into(), "hidden".into());
    m.extra
        .insert("api_content".into(), INTERRUPTED_PLACEHOLDER.into());
    m
}

/// `close_interrupted_tool_sequence`.
fn close_interrupted_tool_sequence(
    messages: &mut Vec<Message>,
    final_response: Option<&str>,
    stopped: bool,
) {
    if messages.last().is_none_or(|m| m.role != "tool") {
        return;
    }
    let text = final_response.unwrap_or("").trim();
    let mut row = if text.is_empty() || text == INTERRUPTED_PLACEHOLDER {
        hidden_placeholder()
    } else {
        assistant(text)
    };
    if stopped {
        row.extra
            .insert("finish_reason".into(), "interrupted".into());
        row.extra
            .insert("display_metadata".into(), json!({"interrupted": true}));
    }
    messages.push(row);
}

/// `_join_truncated_parts`.
fn join_truncated_parts(parts: &[(String, bool)]) -> String {
    let mut joined = String::new();
    for (part, _) in parts {
        if !joined.is_empty()
            && !joined.ends_with(char::is_whitespace)
            && !part.is_empty()
            && !part.starts_with(char::is_whitespace)
        {
            joined.push('\n');
        }
        joined.push_str(part);
    }
    joined
}

/// `boosted_output_cap`: `base·2ⁿ`, never below the failed cap, at most `max(32768, 2×cap)`.
fn boosted_output_cap(max_tokens: Option<u64>, requested: Option<u64>, n: u32) -> u64 {
    let base = max_tokens.or(requested).unwrap_or(4096);
    let anchor = requested.unwrap_or(base);
    let boost = base
        .saturating_mul(1u64 << n.min(20))
        .max(requested.unwrap_or(0));
    boost.min(32_768u64.max(anchor * 2))
}

/// The wire copy of a history row (`build_api_messages` per-row cleanup).
fn api_row(m: &Message) -> Message {
    let mut out = m.clone();
    let api_content = out.extra.remove("api_content");
    if let Some(Value::String(s)) = api_content
        && !s.is_empty()
        && (m.role == "user" || m.role == "assistant")
    {
        out.content = Some(Value::String(s));
    }
    out.extra.retain(|k, _| {
        !k.starts_with('_')
            && !matches!(
                k.as_str(),
                "timestamp" | "display_kind" | "display_metadata" | "message_uid" | "finish_reason"
            )
    });
    out
}

impl Agent {
    fn turn_kwargs(&self, turn_id: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("session_id".into(), self.session_id.clone().into());
        m.insert("task_id".into(), self.session_id.clone().into());
        m.insert("turn_id".into(), turn_id.into());
        m.insert("model".into(), self.provider.model().into());
        m.insert("platform".into(), self.opts.platform.clone().into());
        m
    }

    fn scaled(&self, secs: f64) -> Duration {
        Duration::from_secs_f64((secs * self.opts.retry_wait_scale).max(0.0))
    }

    /// Sleep unless interrupted; `true` when the wait completed.
    async fn interruptible_sleep(&self, secs: f64) -> bool {
        let d = self.scaled(secs);
        tokio::select! {
            _ = tokio::time::sleep(d) => true,
            _ = self.control.cancelled() => false,
        }
    }

    /// Run one user turn. Events stream to `events`; the transcript and session row are updated.
    /// Boxed so the future is checked `Send` at concrete lifetimes (rust-lang/rust#102211).
    pub fn run_turn(
        &mut self,
        input: TurnInput,
        events: EventSink,
    ) -> futures::future::BoxFuture<'_, TurnResult> {
        Box::pin(self.run_turn_inner(input, events))
    }

    /// [`Agent::run_turn`] handing each event to `on_event` as it streams; returns once the turn
    /// ended and every event it queued was handed over. The agent keeps its event sink after the
    /// turn (post-turn review summaries, titles), so a consumer must not wait for the channel to
    /// close.
    pub async fn run_turn_streaming(
        &mut self,
        input: TurnInput,
        mut on_event: impl FnMut(Event) + Send,
    ) -> TurnResult {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut turn = self.run_turn(input, tx);
        let r = loop {
            tokio::select! {
                r = &mut turn => break r,
                Some(ev) = rx.recv() => on_event(ev),
            }
        };
        while let Ok(ev) = rx.try_recv() {
            on_event(ev);
        }
        r
    }

    async fn run_turn_inner(&mut self, input: TurnInput, events: EventSink) -> TurnResult {
        *self.events.lock().unwrap_or_else(|e| e.into_inner()) = Some(events);
        self.warmer.cancel();
        self.checkpoints.new_turn();
        let mut st = Loop {
            turn_id: uuid::Uuid::new_v4().simple().to_string(),
            exit_reason: "unknown".into(),
            ..Default::default()
        };
        self.emit(Event::MessageStart {
            turn_id: Some(st.turn_id.clone()),
        });

        // ── turn setup (`build_turn_context`) ──
        if let Some(n) = self.provider.restore_primary() {
            self.status(hermes_llm::fallback::FALLBACK_STATUS_KIND, n);
            self.refresh_compressor();
        }
        if let Some(n) = self.pending_notice.take() {
            self.status(hermes_llm::fallback::FALLBACK_STATUS_KIND, n);
        }
        if let Some(m) = &self.memory {
            m.lock()
                .unwrap_or_else(|e| e.into_inner())
                .memory
                .reset_consolidation_failures();
        }
        let is_first_turn = self.messages.is_empty();
        let mut user_msg = Message {
            role: "user".into(),
            content: Some(input.content.clone()),
            ..Default::default()
        };
        if let Some(clean) = &input.persist_content {
            if let Value::String(model_text) = &input.content
                && model_text != clean
            {
                user_msg
                    .extra
                    .insert("api_content".into(), model_text.clone().into());
            }
            user_msg.content = Some(Value::String(clean.clone()));
        }
        if let Some(k) = &input.display_kind {
            user_msg
                .extra
                .insert("display_kind".into(), k.clone().into());
        }
        if let Some(md) = &input.display_metadata {
            user_msg.extra.insert("display_metadata".into(), md.clone());
        }
        if let Some(id) = &input.platform_message_id {
            user_msg
                .extra
                .insert("platform_message_id".into(), id.clone().into());
        }
        st.user_text = input
            .persist_content
            .clone()
            .unwrap_or_else(|| text_of(&input.content));
        self.messages.push(user_msg);
        st.user_idx = self.messages.len() - 1;
        self.move_window();
        self.user_turn_count += 1;
        let should_review_memory = self.tick_memory_nudge();

        if self.system_prompt.is_none() {
            for w in self.build_system_prompt() {
                self.status("lifecycle", w);
            }
            self.ensure_session_row().await;
            if let (Some(store), Some(p)) = (self.store.clone(), self.system_prompt.clone())
                && let Err(e) = persist::save_system_prompt(&store, &self.session_id, p).await
            {
                tracing::warn!("system prompt persist failed: {e}");
            }
            if is_first_turn && self.hooks.has("on_session_start") {
                let mut kw = Map::new();
                kw.insert("session_id".into(), self.session_id.clone().into());
                kw.insert("model".into(), self.provider.model().into());
                kw.insert("platform".into(), self.opts.platform.clone().into());
                self.hooks.fire_boxed("on_session_start", kw).await;
            }
        }
        self.ensure_session_row().await;

        // pre_llm_call: context rides the user message (`api_content`); a block ends the turn.
        let mut block_message: Option<String> = None;
        if self.hooks.has("pre_llm_call") {
            let mut kw = self.turn_kwargs(&st.turn_id);
            kw.insert("user_message".into(), Value::String(st.user_text.clone()));
            kw.insert(
                "conversation_history".into(),
                serde_json::to_value(&self.messages).unwrap_or(Value::Null),
            );
            kw.insert("is_first_turn".into(), is_first_turn.into());
            kw.insert(
                "parent_session_id".into(),
                self.opts
                    .parent_session_id
                    .clone()
                    .unwrap_or_default()
                    .into(),
            );
            kw.insert("sender_id".into(), "".into());
            let pre = self.hooks.pre_llm_call(kw).await;
            if let Some(b) = pre.blocks.into_iter().next() {
                let typed = st.user_text.clone();
                let row = &mut self.messages[st.user_idx];
                row.content = Some(Value::String(s("PRE_LLM_BLOCK_WITHHELD_PROMPT").into()));
                row.extra.remove("api_content");
                let mut md = row
                    .extra
                    .get("display_metadata")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                md.insert("withheld_prompt".into(), typed.into());
                row.extra
                    .insert("display_metadata".into(), Value::Object(md));
                block_message = Some(b);
            } else if !pre.context.is_empty() {
                let row = &mut self.messages[st.user_idx];
                if let Some(Value::String(c)) = &row.content {
                    let base = row
                        .extra
                        .get("api_content")
                        .and_then(Value::as_str)
                        .unwrap_or(c)
                        .to_string();
                    row.extra.insert(
                        "api_content".into(),
                        format!("{base}\n\n{}", pre.context).into(),
                    );
                }
            }
        }

        if block_message.is_none() {
            if self.preflight_compress_tokens().await {
                st.user_idx = self.reanchor_user(&st.user_text);
            }
            self.maybe_title(&input, &st.user_text);
        }
        self.flush().await;

        let mut budget = IterationBudget::new(self.max_iterations);
        if self.run_budget_seconds().is_some() {
            st.run_started = Some(Instant::now());
        }

        if let Some(b) = block_message {
            st.final_response = Some(b);
            st.exit_reason = "blocked_by_plugin_pre_llm_call".into();
            return self.finalize(st, budget, should_review_memory, true).await;
        }

        // ── iterations ──
        while st.api_calls < self.max_iterations && budget.remaining() > 0 {
            if let Flow::Break = self.iterate(&mut st, &mut budget).await {
                break;
            }
        }
        self.finalize(st, budget, should_review_memory, false).await
    }

    fn run_budget_seconds(&self) -> Option<f64> {
        self.opts
            .config
            .get("agent.run_budget_seconds")
            .and_then(Value::as_f64)
            .filter(|v| *v > 0.0)
    }

    /// `_tick_memory_nudge`.
    fn tick_memory_nudge(&mut self) -> bool {
        if self.memory_nudge_interval > 0
            && self.valid_tools.contains("memory")
            && self.memory.is_some()
        {
            self.turns_since_memory += 1;
            if self.turns_since_memory >= self.memory_nudge_interval {
                self.turns_since_memory = 0;
                return true;
            }
        }
        false
    }

    /// Append `notice` to the newest tool row when it is the live, unflushed tail.
    fn append_to_tool_tail(&mut self, notice: &str) -> bool {
        if self.messages.len() <= self.flushed {
            return false;
        }
        let Some(last) = self.messages.last_mut().filter(|m| m.role == "tool") else {
            return false;
        };
        match &mut last.content {
            Some(Value::String(c)) => c.push_str(&format!("\n\n{notice}")),
            Some(Value::Array(parts)) => parts.push(json!({"type": "text", "text": notice})),
            c @ None => *c = Some(json!([{"type": "text", "text": notice}])),
            _ => return false,
        }
        true
    }

    /// `_maybe_inject_iteration_budget_warning` + `_maybe_inject_run_budget_wrapup`.
    fn inject_budget_notices(&mut self, st: &mut Loop, budget: &IterationBudget) {
        if let (Some(started), Some(total)) = (st.run_started, self.run_budget_seconds())
            && !st.run_budget_notice_injected
            && started.elapsed().as_secs_f64() >= 0.8 * total
            && self.append_to_tool_tail(s("RUN_BUDGET_WRAPUP_NOTICE"))
        {
            st.run_budget_notice_injected = true;
        }
        if self.control.is_interrupted() || st.budget_warning_injected {
            return;
        }
        let Some(ratio) =
            normalize_budget_warning_ratio(self.opts.config.get("agent.budget_warning_ratio"))
        else {
            return;
        };
        let max = budget.max_total;
        if max <= 1
            || max >= crate::budget::TURN_LIMIT_UNLIMITED
            || (budget.used() as f64) < (ratio * max as f64).min((max - 1) as f64)
        {
            return;
        }
        let notice = s("ITERATION_BUDGET_WARNING_TEMPLATE")
            .replace("{used}", &budget.used().to_string())
            .replace("{maximum}", &max.to_string());
        if self.append_to_tool_tail(&notice) {
            st.budget_warning_injected = true;
        }
    }

    /// Steer as its own user row, only when a tool result is the live tail.
    fn deliver_steer_at_tool_tail(&mut self) -> bool {
        if self.messages.last().is_none_or(|m| m.role != "tool") {
            return false;
        }
        let Some(text) = self.control.drain_steer() else {
            return false;
        };
        let mut row = user(format_steer_marker(&text).trim_start().to_string());
        row.extra.insert("display_kind".into(), "steer".into());
        self.messages.push(row);
        true
    }

    /// `_apply_active_turn_redirect`.
    fn apply_redirect(&mut self, text: &str, streamed: &str) {
        let visible = strip_think_blocks(streamed).trim().to_string();
        let mut checkpoint = vec![INTERRUPT_SCAFFOLD_MARKER.to_string()];
        if !visible.is_empty() {
            checkpoint.push("Visible response before the interruption:".into());
            checkpoint.push(visible.clone());
        }
        let correction = format!(
            "[Context from the interrupted assistant response]\n{}\n\n{text}",
            checkpoint.join("\n\n")
        );
        if self.messages.last().is_none_or(|m| m.role != "assistant") {
            self.messages.push(if visible.is_empty() {
                hidden_placeholder()
            } else {
                assistant(visible)
            });
        }
        let mut row = user(text);
        row.extra.insert("api_content".into(), correction.into());
        self.messages.push(row);
    }

    /// One outer-loop iteration.
    async fn iterate(&mut self, st: &mut Loop, budget: &mut IterationBudget) -> Flow {
        // begin_iteration
        if let Some(r) = self.control.drain_redirect() {
            self.deliver_steer_at_tool_tail();
            self.apply_redirect(&r, "");
            st.user_text = format!("{}\n\nUser correction during the turn: {r}", st.user_text);
            self.flush().await;
        }
        if self.control.is_interrupted() {
            return self.interrupted_at_boundary(st);
        }
        st.api_calls += 1;
        if !budget.consume() {
            st.exit_reason = "budget_exhausted".into();
            return Flow::Break;
        }

        // prepare_iteration
        if self.skill_nudge_interval > 0 && self.valid_tools.contains("skill_manage") {
            self.iters_since_skill += 1;
        }
        self.deliver_steer_at_tool_tail();
        self.inject_budget_notices(st, budget);

        // request + retry loop
        let mut retry_count: u32 = 0;
        let max_retries = self
            .opts
            .config
            .get("agent.api_max_retries")
            .and_then(Value::as_u64)
            .unwrap_or(3)
            .max(1) as u32;
        let reply = loop {
            let req = self.build_request(st, true);
            if self.hooks.has("pre_api_request") {
                let mut kw = self.turn_kwargs(&st.turn_id);
                kw.insert(
                    "api_request_id".into(),
                    format!("{}:api:{}", st.turn_id, st.api_calls).into(),
                );
                kw.insert("provider".into(), self.provider.provider().into());
                kw.insert("base_url".into(), self.provider.base_url().into());
                kw.insert("api_mode".into(), self.provider.api_mode().into());
                kw.insert("api_call_count".into(), st.api_calls.into());
                kw.insert("retry_count".into(), retry_count.into());
                kw.insert("message_count".into(), req.messages.len().into());
                kw.insert("tool_count".into(), req.tools.len().into());
                self.hooks.fire_boxed("pre_api_request", kw).await;
            }
            let started = Instant::now();
            match self.call_model(&req, st).await {
                Ok(r) => {
                    if self.hooks.has("post_api_request") {
                        let mut kw = self.turn_kwargs(&st.turn_id);
                        kw.insert("api_call_count".into(), st.api_calls.into());
                        kw.insert(
                            "api_duration".into(),
                            started.elapsed().as_secs_f64().into(),
                        );
                        kw.insert("finish_reason".into(), r.finish_reason.clone().into());
                        kw.insert("usage".into(), r.usage.clone().unwrap_or(Value::Null));
                        kw.insert(
                            "assistant_content_chars".into(),
                            r.message.text().chars().count().into(),
                        );
                        kw.insert(
                            "assistant_tool_call_count".into(),
                            r.message.tool_calls.as_ref().map_or(0, Vec::len).into(),
                        );
                        self.hooks.fire_boxed("post_api_request", kw).await;
                    }
                    break r;
                }
                Err(CallErr::Interrupted { streamed, elapsed }) => {
                    if self.control.has_redirect() && self.control.clear_interrupt(true) {
                        // the correction is applied by the next begin_iteration
                        let text = self.control.drain_redirect().unwrap_or_default();
                        self.apply_redirect(&text, &streamed);
                        st.user_text = format!(
                            "{}\n\nUser correction during the turn: {text}",
                            st.user_text
                        );
                        st.restart_count += 1;
                        if st.restart_count > max_retries as u64 {
                            st.exit_reason = "redirect_restart_limit_exceeded".into();
                            return Flow::Break;
                        }
                        st.api_calls -= 1;
                        budget.refund();
                        return Flow::Continue;
                    }
                    st.interrupted = true;
                    st.exit_reason = match self.control.issuer() {
                        Some(i) => format!("interrupted_during_api_call({i})"),
                        None => "interrupted_during_api_call".into(),
                    };
                    let partial = strip_think_blocks(&streamed).trim().to_string();
                    if partial.is_empty() {
                        st.final_response = Some(format!(
                            "{}{elapsed:.1}s elapsed).",
                            s("INTERRUPT_WAITING_FOR_MODEL_PREFIX")
                        ));
                    } else {
                        let mut row = assistant(partial.clone());
                        row.extra
                            .insert("finish_reason".into(), "interrupted".into());
                        row.extra
                            .insert("display_metadata".into(), json!({"interrupted": true}));
                        self.messages.push(row);
                        st.final_response = Some(partial);
                    }
                    return Flow::Break;
                }
                Err(CallErr::Llm { err, streamed }) => {
                    retry_count += 1;
                    match self
                        .handle_api_error(
                            st,
                            budget,
                            &err,
                            &req,
                            &mut retry_count,
                            max_retries,
                            &streamed,
                        )
                        .await
                    {
                        Some(flow) => return flow,
                        None => continue,
                    }
                }
            }
        };
        st.restart_count = 0;
        self.account_usage(reply.usage.clone()).await;
        self.handle_reply(st, budget, reply).await
    }

    /// The request for the current transcript (`build_api_messages` + `build_api_request`).
    fn build_request(&self, st: &Loop, with_tools: bool) -> ChatRequest {
        let mut req = crate::runtime::base_request(
            &self.opts.config,
            &self.opts.platform,
            &self.session_id,
            &self.cache_scope(),
            &self.provider.active,
        );
        let mut system = self.system_prompt.clone().unwrap_or_default();
        if self
            .compressor
            .as_ref()
            .is_some_and(|c| c.compression_count > 0)
            && !system.contains(crate::compress::COMPRESSION_NOTE)
        {
            system = format!("{system}\n\n{}", crate::compress::COMPRESSION_NOTE)
                .trim()
                .to_string();
        }
        // `ephemeral_system_prompt`: API-only, never persisted.
        let api_system = match self
            .opts
            .ephemeral_system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            Some(e) if system.is_empty() => e.to_string(),
            Some(e) => format!("{system}\n\n{e}"),
            None => system.clone(),
        };
        let mut msgs = Vec::with_capacity(self.window().len() + 1);
        if !api_system.is_empty() {
            msgs.push(Message {
                role: "system".into(),
                content: Some(Value::String(api_system)),
                ..Default::default()
            });
        }
        msgs.extend(self.window().iter().map(api_row));
        if let Some(hint) = st.empty_hint
            && let Some(last) = msgs
                .last_mut()
                .filter(|m| m.role == "user" || m.role == "tool")
        {
            match &mut last.content {
                Some(Value::Array(p)) => {
                    p.push(json!({"type": "text", "text": format!("\n\n{hint}")}))
                }
                Some(Value::String(c)) => c.push_str(&format!("\n\n{hint}")),
                c => *c = Some(Value::String(format!("\n\n{hint}"))),
            }
        }
        req.messages = msgs;
        if with_tools {
            req.tools = self.tool_defs.clone();
        }
        if let Some(m) = st.max_tokens_override {
            req.max_tokens = Some(m);
        }
        req.session_system_prompt = Some(system);
        req.static_system_prefix = self.system_static.clone();
        req.context_length = self.context_length;
        req
    }

    /// The last request of the turn again (for the cache keep-alive replay).
    pub(crate) fn build_request_for_replay(&self) -> ChatRequest {
        let mut req = self.build_request(&Loop::default(), true);
        if req.messages.last().is_some_and(|m| m.role == "assistant") {
            req.messages.pop();
        }
        req
    }

    /// Compression-lineage root, the rotation-stable cache scope.
    fn cache_scope(&self) -> String {
        self.store
            .as_ref()
            .and_then(|s| s.get_conversation_root(&self.session_id).ok())
            .unwrap_or_else(|| self.session_id.clone())
    }

    /// Stream one completion: visible text through the think scrubber, reasoning deltas, tool-call
    /// generation notices; aborts on interrupt.
    async fn call_model(&mut self, req: &ChatRequest, st: &mut Loop) -> Result<Reply, CallErr> {
        let started = Instant::now();
        self.control.set_model_request_active(true);
        let control = self.control.clone();
        let transport = self.provider.active.transport;
        let mut scrubber = ThinkScrubber::new();
        let mut streamed = String::new();
        let mut reasoning_streamed = false;
        let mut usage: Option<Value> = None;
        let mut seen_tools: HashSet<usize> = HashSet::new();
        let mut boundary_pending = st.streamed_any;
        let events = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let emit = |e: Event| {
            if let Some(tx) = &events {
                let _ = tx.send(e);
            }
        };
        let emit_text = |text: String, boundary: &mut bool, streamed: &mut String| {
            if text.is_empty() {
                return;
            }
            if std::mem::take(boundary) {
                emit(Event::MessageDelta {
                    text: None,
                    turn_id: None,
                    segment: None,
                    offset: None,
                });
            }
            streamed.push_str(&text);
            emit(Event::MessageDelta {
                text: Some(text),
                turn_id: None,
                segment: None,
                offset: None,
            });
        };
        let run = async {
            let mut stream = transport.stream(req).await?;
            while let Some(ev) = stream.next().await {
                match ev? {
                    StreamEvent::TextDelta(t) => {
                        let (vis, hid) = scrubber.feed(&t);
                        if !hid.is_empty() {
                            reasoning_streamed = true;
                            emit(Event::ReasoningDelta { text: hid });
                        }
                        emit_text(vis, &mut boundary_pending, &mut streamed);
                    }
                    StreamEvent::ReasoningDelta(t) => {
                        reasoning_streamed = true;
                        emit(Event::ReasoningDelta { text: t });
                    }
                    StreamEvent::ToolCallDelta {
                        index,
                        name: Some(n),
                        ..
                    } if !n.is_empty() => {
                        if seen_tools.insert(index) {
                            emit(Event::ToolGenerating { name: n });
                        }
                    }
                    StreamEvent::ToolCallDelta { .. } => {}
                    StreamEvent::Usage(u) => usage = Some(u),
                    StreamEvent::Done {
                        message,
                        finish_reason,
                    } => {
                        let tail = scrubber.flush();
                        emit_text(tail, &mut boundary_pending, &mut streamed);
                        return Ok((*message, finish_reason));
                    }
                }
            }
            Err(LlmError::EmptyStream(
                "stream ended without a final message".into(),
            ))
        };
        let out = tokio::select! {
            r = run => Some(r),
            _ = control.cancelled() => None,
        };
        self.control.set_model_request_active(false);
        if !streamed.is_empty() {
            st.streamed_any = true;
        }
        match out {
            None => Err(CallErr::Interrupted {
                streamed,
                elapsed: started.elapsed().as_secs_f64(),
            }),
            Some(Err(err)) => Err(CallErr::Llm { err, streamed }),
            Some(Ok((message, finish_reason))) => Ok(Reply {
                finish_reason: finish_reason
                    .map(|f| hermes_llm::stream::normalize_finish_reason(&f))
                    .unwrap_or_else(|| "stop".into()),
                message,
                usage,
                streamed,
                reasoning_streamed,
            }),
        }
    }

    fn classify(&self, err: &LlmError) -> ClassifiedError {
        let approx = crate::compress::estimate_messages_tokens(self.window()) as u64;
        classify_llm(
            err,
            &ClassifyCtx {
                provider: self.provider.provider(),
                model: self.provider.model(),
                base_url: self.provider.base_url(),
                approx_tokens: approx,
                context_length: self.context_length.unwrap_or(200_000),
                num_messages: self.window().len(),
            },
        )
    }

    /// Re-issue after a fallback switch: new route, compressor window, refunded iteration.
    fn after_fallback_switch(
        &mut self,
        st: &mut Loop,
        budget: &mut IterationBudget,
        sw: hermes_llm::fallback::Switch,
    ) {
        self.status(hermes_llm::fallback::FALLBACK_STATUS_KIND, sw.notice);
        self.refresh_compressor();
        self.warmer.route_changed();
        st.api_calls -= 1;
        budget.refund();
    }

    fn try_fallback(&mut self, c: &ClassifiedError) -> Option<hermes_llm::fallback::Switch> {
        self.provider.try_activate_fallback(
            &self.opts.config,
            &self.secrets,
            &self.opts.home,
            Some(c.reason),
            c.error_context.get("reset_at"),
        )
    }

    /// `handle_api_error`: `None` = retry the same request; `Some(flow)` leaves the retry loop.
    /// Boxed at one concrete lifetime to keep the turn future `Send` (rust-lang/rust#102211).
    #[allow(clippy::too_many_arguments)]
    fn handle_api_error<'a>(
        &'a mut self,
        st: &'a mut Loop,
        budget: &'a mut IterationBudget,
        err: &'a LlmError,
        req: &'a ChatRequest,
        retry_count: &'a mut u32,
        max_retries: u32,
        streamed: &'a str,
    ) -> futures::future::BoxFuture<'a, Option<Flow>> {
        Box::pin(self.handle_api_error_inner(
            st,
            budget,
            err,
            req,
            retry_count,
            max_retries,
            streamed,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_api_error_inner(
        &mut self,
        st: &mut Loop,
        budget: &mut IterationBudget,
        err: &LlmError,
        req: &ChatRequest,
        retry_count: &mut u32,
        max_retries: u32,
        streamed: &str,
    ) -> Option<Flow> {
        let c = self.classify(err);
        self.provider
            .fallback
            .record_trigger(c.reason, &err.to_string(), &[req.api_key.as_str()]);
        if self.hooks.has("api_request_error") {
            let mut kw = self.turn_kwargs(&st.turn_id);
            kw.insert("api_call_count".into(), st.api_calls.into());
            kw.insert("error_message".into(), err.to_string().into());
            kw.insert(
                "status_code".into(),
                c.status_code.map(Value::from).unwrap_or(Value::Null),
            );
            kw.insert("retry_count".into(), (*retry_count).into());
            kw.insert("max_retries".into(), max_retries.into());
            kw.insert("retryable".into(), c.retryable.into());
            kw.insert("reason".into(), c.reason.as_str().into());
            self.hooks.fire_boxed("api_request_error", kw).await;
        }
        tracing::warn!(
            "API call #{} failed (attempt {}/{max_retries}, {}): {err}",
            st.api_calls,
            *retry_count,
            c.reason.as_str()
        );
        if self.control.is_interrupted() {
            if self.control.clear_interrupt(true) {
                let text = self.control.drain_redirect().unwrap_or_default();
                self.apply_redirect(&text, streamed);
                st.api_calls -= 1;
                budget.refund();
                return Some(Flow::Continue);
            }
            st.interrupted = true;
            st.exit_reason = "interrupted_during_api_call".into();
            let text = format!("Operation interrupted: handling API error ({}).", c.message);
            close_interrupted_tool_sequence(&mut self.messages, Some(&text), true);
            st.final_response = Some(text);
            return Some(Flow::Break);
        }

        // Context overflow → compress and retry (bounded by compression.max_attempts).
        if c.should_compress && st.compression_attempts < self.max_compression_attempts() {
            st.compression_attempts += 1;
            if self.compress_now(None, "overflow").await {
                st.api_calls -= 1;
                budget.refund();
                return Some(Flow::Continue);
            }
        }

        let headers = match err {
            LlmError::Http { headers, .. } => headers.clone(),
            _ => vec![],
        };
        let body: Option<Value> = match err {
            LlmError::Http { body, .. } => serde_json::from_str(body).ok(),
            _ => None,
        };
        let retry_after = hermes_llm::retry::provider_retry_after_seconds(&headers, body.as_ref());

        // Eager fallback: rate limits / billing switch now; transport failures after 2 tries.
        if hermes_llm::fallback::should_eager_fallback(&c, *retry_count, false)
            && self.provider.has_pending_fallback()
        {
            self.status("lifecycle", hermes_llm::fallback::eager_status(&c));
            if let Some(sw) = self.try_fallback(&c) {
                self.after_fallback_switch(st, budget, sw);
                return Some(Flow::Continue);
            }
        }
        if c.is_auth() && c.should_fallback && self.provider.has_pending_fallback() {
            self.status("lifecycle", hermes_llm::fallback::AUTH_FALLBACK_STATUS);
            if let Some(sw) = self.try_fallback(&c) {
                self.after_fallback_switch(st, budget, sw);
                return Some(Flow::Continue);
            }
        }

        let client_error = !c.retryable && !c.should_compress && !c.reason.is_retryable_client();
        if client_error {
            if c.should_fallback && self.provider.has_pending_fallback() {
                let label = hermes_llm::fallback::reason_label(Some(c.reason));
                self.status(
                    "lifecycle",
                    hermes_llm::fallback::non_retryable_status(&label),
                );
                if let Some(sw) = self.try_fallback(&c) {
                    self.after_fallback_switch(st, budget, sw);
                    return Some(Flow::Continue);
                }
            }
            self.fail_turn(st, &c, err);
            return Some(Flow::Break);
        }

        if *retry_count >= max_retries {
            if self.provider.has_pending_fallback() {
                self.status(
                    "lifecycle",
                    hermes_llm::fallback::retries_exhausted_status(max_retries),
                );
                if let Some(sw) = self.try_fallback(&c) {
                    self.after_fallback_switch(st, budget, sw);
                    return Some(Flow::Continue);
                }
            }
            // Bounded auto-recovery ladder for transient outages before any text reached the user.
            let cycles = self
                .opts
                .config
                .get("agent.auto_recovery_cycles")
                .and_then(Value::as_u64)
                .unwrap_or(5) as u32;
            if cycles > 0 && c.reason.is_transient() && !has_visible_content(streamed) {
                if st.recovery_cycles_used < cycles {
                    st.recovery_cycles_used += 1;
                    let cycle = st.recovery_cycles_used;
                    let wait = retry_after
                        .map(|r| r.min(LADDER_RETRY_AFTER_CAP_S))
                        .unwrap_or_else(|| {
                            hermes_llm::retry::jittered_backoff(
                                cycle,
                                LADDER_BASE_DELAY_S,
                                LADDER_CAP_S,
                                0.2,
                            )
                        });
                    let hint = match self.opts.platform.as_str() {
                        "cli" | "tui" | "desktop" => "press Esc to stop",
                        "api_server" => "cancel the request to stop",
                        "cron" => "",
                        _ => "send /stop to cancel",
                    };
                    let mut notice = format!(
                        "⏳ Provider temporarily unavailable — retrying automatically in {wait:.0}s (cycle {cycle}/{cycles})"
                    );
                    if !hint.is_empty() {
                        notice.push_str(&format!("; {hint}"));
                    }
                    self.status("lifecycle", notice);
                    if !self.interruptible_sleep(wait).await {
                        return self.interrupted_during_wait(st, &format!("Operation interrupted: waiting for the provider to recover (cycle {cycle}/{cycles})."));
                    }
                    *retry_count = 0;
                    return None;
                }
                self.status("lifecycle", format!("⏳ Automatic recovery gave up after {cycles} cycles — the provider is still unavailable."));
            }
            self.fail_turn(st, &c, err);
            return Some(Flow::Break);
        }

        // Backoff: provider Retry-After wins, else jittered 2 s·2ⁿ capped at 60 s.
        let rate_limited = matches!(
            c.reason,
            FailoverReason::RateLimit | FailoverReason::Billing | FailoverReason::UpstreamRateLimit
        );
        let mut wait = retry_after
            .map(|r| r.min(hermes_llm::retry::RETRY_AFTER_CAP_S))
            .unwrap_or_else(|| hermes_llm::retry::jittered_backoff(*retry_count, 2.0, 60.0, 0.5));
        if rate_limited && retry_after.is_none() {
            wait = hermes_llm::retry::adaptive_rate_limit_backoff(
                *retry_count,
                c.status_code,
                self.provider.base_url(),
                self.provider.model(),
                &c.message,
                wait,
            )
            .0;
        }
        tracing::info!(
            "⏳ Retrying in {wait:.1}s (attempt {}/{max_retries})...",
            *retry_count
        );
        if !self.interruptible_sleep(wait).await {
            if self.control.has_redirect() && self.control.clear_interrupt(true) {
                let text = self.control.drain_redirect().unwrap_or_default();
                self.apply_redirect(&text, streamed);
                st.api_calls -= 1;
                budget.refund();
                return Some(Flow::Continue);
            }
            return self.interrupted_during_wait(st, &format!("Operation interrupted: retrying API call after error (retry {}/{max_retries}).", *retry_count));
        }
        None
    }

    fn interrupted_during_wait(&mut self, st: &mut Loop, text: &str) -> Option<Flow> {
        st.interrupted = true;
        st.exit_reason = "interrupted_during_api_call".into();
        close_interrupted_tool_sequence(&mut self.messages, Some(text), true);
        st.final_response = Some(text.to_string());
        Some(Flow::Break)
    }

    /// Terminal API failure for this turn.
    fn fail_turn(&mut self, st: &mut Loop, c: &ClassifiedError, err: &LlmError) {
        let label = hermes_llm::fallback::reason_label(Some(c.reason));
        let detail = hermes_llm::fallback::redact(&c.message, &[]);
        let msg = if detail.is_empty() {
            format!("API call failed: {label}")
        } else {
            format!("API call failed: {label}: {detail}")
        };
        tracing::error!("{msg} ({err})");
        st.failed = true;
        st.error = Some(msg.clone());
        st.failure_reason = Some(c.reason.as_str().to_string());
        st.exit_reason = format!("api_error({})", c.reason.as_str());
        close_interrupted_tool_sequence(&mut self.messages, Some(&msg), false);
        st.final_response = Some(msg);
    }

    fn max_compression_attempts(&self) -> u32 {
        self.opts
            .config
            .get("compression.max_attempts")
            .and_then(Value::as_u64)
            .unwrap_or(3)
            .clamp(1, 10) as u32
    }

    /// Fold one call's usage into the session totals, the store and a `session.usage` tick.
    async fn account_usage(&mut self, usage: Option<Value>) {
        self.usage.api_calls += 1;
        let Some(raw) = usage.as_ref() else {
            self.emit(Event::SessionUsage(self.usage_payload()));
            return;
        };
        let cu = hermes_llm::usage::normalize_usage(
            raw,
            self.provider.provider(),
            self.provider.api_mode(),
        );
        self.usage.input_tokens += cu.input_tokens;
        self.usage.output_tokens += cu.output_tokens;
        self.usage.cache_read_tokens += cu.cache_read_tokens;
        self.usage.cache_write_tokens += cu.cache_write_tokens;
        self.usage.reasoning_tokens += cu.reasoning_tokens;
        self.usage.last_prompt_tokens = cu.prompt_tokens();
        let cost = hermes_llm::usage::estimate_usage_cost(
            self.provider.model(),
            &cu,
            self.provider.provider(),
            self.provider.base_url(),
            None,
        );
        if let Some(a) = cost.amount_usd {
            *self.usage.cost_usd.get_or_insert(0.0) += a.as_f64();
        }
        self.usage.cost_status = Some(cost.status.to_string());
        if let Some(c) = self.compressor.as_mut() {
            c.update_from_usage(cu.prompt_tokens());
        }
        self.warmer.note_reply(
            self.provider.model(),
            cu.cache_read_tokens,
            cu.prompt_tokens(),
        );
        if let Some(store) = self.store.clone() {
            self.ensure_session_row().await;
            let tu = hermes_state::TokenUsage {
                input_tokens: cu.input_tokens as i64,
                output_tokens: cu.output_tokens as i64,
                cache_read_tokens: cu.cache_read_tokens as i64,
                cache_write_tokens: cu.cache_write_tokens as i64,
                reasoning_tokens: cu.reasoning_tokens as i64,
                model: Some(self.provider.model().to_string()),
                estimated_cost_usd: cost.amount_usd.map(|a| a.as_f64()),
                cost_status: Some(cost.status.to_string()),
                cost_source: Some(cost.source.to_string()),
                pricing_version: cost.pricing_version.clone(),
                billing_provider: Some(self.provider.provider().to_string()),
                billing_base_url: Some(self.provider.base_url().to_string()),
                api_call_count: 1,
                ..Default::default()
            };
            if let Err(e) =
                persist::add_usage(&store, &self.session_id, &self.opts.platform, tu).await
            {
                tracing::warn!("usage persist failed: {e}");
            }
        }
        self.emit(Event::SessionUsage(self.usage_payload()));
    }

    pub(crate) fn usage_payload(&self) -> UsagePayload {
        let mut p = self.usage.payload(
            self.provider.model(),
            self.provider.provider(),
            self.context_length,
            self.compressor
                .as_ref()
                .map_or(0, |c| u64::from(c.compression_count)),
        );
        p.active_subagents = Some(self.subagents.active_count() as u64);
        if self.provider.fallback.is_active() {
            p.fallback_model = Some(self.provider.model().to_string());
        }
        p
    }

    /// `_build_assistant_message`.
    fn assistant_row(&self, r: &Reply, finish_reason: &str) -> Message {
        let mut m = r.message.clone();
        m.role = "assistant".into();
        if m.reasoning.is_none() {
            m.reasoning = m
                .content
                .as_ref()
                .map(text_of)
                .and_then(|t| inline_reasoning(&t));
        }
        if m.reasoning_content.is_none()
            && let Some(rt) = m.reasoning.clone().filter(|r| !r.is_empty())
        {
            m.reasoning_content = Some(rt);
        }
        if matches!(&m.content, Some(Value::String(s)) if s.is_empty())
            && m.tool_calls.as_ref().is_some_and(|t| !t.is_empty())
        {
            m.content = None;
        }
        m.extra.insert("finish_reason".into(), finish_reason.into());
        m
    }

    /// `normalize_model_response` → truncation / tool round / text finish.
    async fn handle_reply(
        &mut self,
        st: &mut Loop,
        budget: &mut IterationBudget,
        r: Reply,
    ) -> Flow {
        st.empty_hint = None;
        let reasoning = r
            .message
            .reasoning
            .clone()
            .or_else(|| r.message.reasoning_content.clone());
        if let Some(rt) = reasoning.filter(|t| !t.trim().is_empty()) {
            if !r.reasoning_streamed {
                self.emit(Event::ReasoningAvailable { text: rt.clone() });
            }
            st.last_reasoning = Some(rt);
        }
        let has_tools = r.message.tool_calls.as_ref().is_some_and(|t| !t.is_empty());
        if r.finish_reason == "length" {
            return self.handle_truncation(st, r, has_tools);
        }
        st.max_tokens_override = None;
        if has_tools {
            self.tool_round(st, budget, r).await
        } else {
            self.finish_text(st, budget, r).await
        }
    }

    /// `recover_from_truncation` (text continuation up to 4 / truncated tool-call retry up to 4).
    fn handle_truncation(&mut self, st: &mut Loop, r: Reply, has_tools: bool) -> Flow {
        let requested = self.build_request(st, false).max_tokens;
        if has_tools {
            if st.truncated_tool_retries < 4 {
                st.truncated_tool_retries += 1;
                st.max_tokens_override = Some(boosted_output_cap(
                    requested,
                    st.max_tokens_override.or(requested),
                    st.truncated_tool_retries,
                ));
                tracing::warn!(
                    "⚠️  Truncated tool call detected — retrying API call ({}/4)...",
                    st.truncated_tool_retries
                );
                return Flow::Continue;
            }
            let fin = s("TRUNCATED_FINAL").to_string();
            close_interrupted_tool_sequence(&mut self.messages, Some(&fin), false);
            st.final_response = Some(fin.clone());
            st.failed = true;
            st.error = Some(fin);
            st.failure_reason = Some("truncated".into());
            st.exit_reason = "truncated_tool_call".into();
            return Flow::Break;
        }
        st.length_retries += 1;
        let n = st.length_retries;
        let content = r.message.text();
        if !content.is_empty() {
            let mut frag = self.assistant_row(&r, "length");
            flag(&mut frag, "_length_continuation_fragment");
            self.messages.push(frag);
            st.truncated_parts.push((content, false));
        }
        if n < 4 {
            let mut nudge = user(s("LENGTH_CONTINUATION_OUTPUT_LIMIT"));
            flag(&mut nudge, "_length_continuation_nudge");
            self.messages.push(nudge);
            st.max_tokens_override = Some(boosted_output_cap(
                requested,
                st.max_tokens_override.or(requested),
                n,
            ));
            tracing::info!("↻ Requesting continuation ({n}/4)...");
            return Flow::Continue;
        }
        // Ceiling: drop the trail, keep the stitched partial.
        let start = st.user_idx + 1;
        let mut i = 0;
        self.messages.retain(|m| {
            i += 1;
            i <= start || !is_continuation_trail(m)
        });
        self.flushed = self.flushed.min(self.messages.len());
        let partial = strip_think_blocks(&join_truncated_parts(&st.truncated_parts))
            .trim()
            .to_string();
        if !partial.is_empty() {
            let mut row = assistant(partial.clone());
            row.extra.insert("finish_reason".into(), "length".into());
            self.messages.push(row);
        }
        st.final_response = Some(if partial.is_empty() {
            s("CEILING_NO_TEXT").to_string()
        } else {
            partial
        });
        st.error = Some("Response remained truncated after 4 continuation attempts".into());
        st.exit_reason = "length_continuation_exhausted".into();
        Flow::Break
    }

    /// `run_tool_round`.
    async fn tool_round(&mut self, st: &mut Loop, budget: &mut IterationBudget, r: Reply) -> Flow {
        st.truncated_tool_retries = 0;
        let mut msg = self.assistant_row(&r, &r.finish_reason);
        // `turn_tool_validation`: repair same-name misspellings, then refuse names outside this
        // session's tool surface; they never dispatch.
        for tc in msg.tool_calls.iter_mut().flatten() {
            let name = tc["function"]["name"].as_str().unwrap_or_default();
            if !self.valid_tools.contains(name)
                && let Some(fixed) = crate::tool_names::repair(name, &self.valid_tools)
            {
                tracing::warn!("🔧 Auto-repaired tool name: '{name}' -> '{fixed}'");
                tc["function"]["name"] = fixed.into();
            }
        }
        let mut calls: Vec<Call> = msg
            .tool_calls
            .iter()
            .flatten()
            .map(Call::from_value)
            .collect();
        let n_bad = calls
            .iter()
            .filter(|c| !self.valid_tools.contains(&c.name))
            .count();
        let mixed = n_bad > 0 && n_bad < calls.len();
        if n_bad > 0 && !mixed {
            st.invalid_tool_retries += 1;
            let preview = crate::tool_names::preview(&calls[0].name);
            tracing::warn!(
                "⚠️  Unknown tool '{preview}' — sending error to model for agent-correction ({}/3)",
                st.invalid_tool_retries
            );
            if st.invalid_tool_retries >= 3 {
                st.invalid_tool_retries = 0;
                let fin = format!("Model generated invalid tool call: {preview}");
                close_interrupted_tool_sequence(&mut self.messages, Some(&fin), false);
                st.final_response = Some(fin.clone());
                st.partial = true;
                st.error = Some(fin);
                st.failure_reason = Some("truncated".into());
                st.exit_reason = "invalid_tool_call".into();
                return Flow::Break;
            }
            let registered: BTreeSet<String> = self.registry.all_tool_names().into_iter().collect();
            self.messages.push(msg);
            for c in &calls {
                let text =
                    crate::tool_names::invalid_name_error(&c.name, &self.valid_tools, &registered);
                self.messages
                    .push(crate::tools_exec::tool_message(&c.name, text, &c.id));
            }
            return Flow::Continue;
        }
        st.invalid_tool_retries = 0;
        // Unparseable arguments retry the call twice without touching the transcript, then answer
        // every call with a recovery error row. A mixed batch's invalid-name call never runs, so
        // its arguments do not count.
        let invalid: Vec<(String, String)> = calls
            .iter()
            .filter(|c| !c.arguments.trim().is_empty() && self.valid_tools.contains(&c.name))
            .filter_map(|c| {
                serde_json::from_str::<Value>(&c.arguments)
                    .err()
                    .map(|e| (c.name.clone(), e.to_string()))
            })
            .collect();
        if !invalid.is_empty() {
            st.invalid_json_retries += 1;
            tracing::warn!(
                "⚠️  Invalid JSON in tool call arguments for '{}': {}",
                invalid[0].0,
                invalid[0].1
            );
            if st.invalid_json_retries < 3 {
                return Flow::Continue;
            }
            st.invalid_json_retries = 0;
            self.messages.push(msg);
            for c in &calls {
                let text = match invalid.iter().find(|(n, _)| *n == c.name) {
                    Some((_, err)) => format!(
                        "Error: Invalid JSON arguments. {err}. For tools with no required parameters, use an empty object: {{}}. Please retry with valid JSON."
                    ),
                    None => {
                        "Skipped: other tool call in this response had invalid JSON.".to_string()
                    }
                };
                self.messages
                    .push(crate::tools_exec::tool_message(&c.name, text, &c.id));
            }
            return Flow::Continue;
        }
        st.invalid_json_retries = 0;
        let visible = strip_think_blocks(&msg.text()).trim().to_string();
        if !visible.is_empty() {
            self.emit(Event::MessageInterim {
                text: visible,
                already_streamed: !r.streamed.trim().is_empty(),
                turn_id: Some(st.turn_id.clone()),
            });
        }
        for c in &calls {
            if matches!(c.name.as_str(), "write_file" | "patch")
                && let Ok(Value::Object(a)) = serde_json::from_str::<Value>(&c.arguments)
            {
                st.edited_paths
                    .extend(crate::planner::file_mutation_targets(&c.name, &a));
            }
        }
        self.messages.push(msg);
        if mixed {
            tracing::warn!(
                "⚠️  Unknown tool in batch — erroring that call, executing {} valid call(s)",
                calls.len() - n_bad
            );
            let registered: BTreeSet<String> = self.registry.all_tool_names().into_iter().collect();
            for c in calls.iter().filter(|c| !self.valid_tools.contains(&c.name)) {
                let text =
                    crate::tool_names::invalid_name_error(&c.name, &self.valid_tools, &registered);
                self.messages
                    .push(crate::tools_exec::tool_message(&c.name, text, &c.id));
            }
            calls.retain(|c| self.valid_tools.contains(&c.name));
        }
        let ctx = self.tool_ctx(true);
        let events = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(events) = events else {
            return Flow::Break;
        };
        let api_request_id = format!("{}:api:{}", st.turn_id, st.api_calls);
        let conversation_id = self.cache_scope();
        let exec = Exec {
            registry: &self.registry,
            ctx,
            hooks: &self.hooks,
            events: &events,
            control: &self.control,
            turn_id: &st.turn_id,
            api_request_id: &api_request_id,
            conversation_id: &conversation_id,
            mcp: self.opts.mcp.as_deref(),
            whitelist: self.opts.tool_whitelist.as_ref(),
            context_length: self.context_length,
            batch_timeout: crate::tools_exec::concurrent_batch_timeout(&self.opts.config),
            image_parallel_limit: self
                .opts
                .config
                .get("image_gen.max_parallel_requests")
                .and_then(Value::as_u64)
                .unwrap_or(4) as usize,
        };
        let report = exec
            .run_batch(&calls, &self.opts.cwd, &mut self.messages)
            .await;
        if report.used_memory {
            self.turns_since_memory = 0;
        }
        if report.used_skill_manage {
            self.iters_since_skill = 0;
        }
        // Post-batch steer as its own user row, then the budget notices on the tool tail.
        self.inject_budget_notices(st, budget);
        if !self.control.is_interrupted() {
            self.deliver_steer_at_tool_tail();
        }
        if !self.flush().await {
            st.failed = true;
            st.exit_reason = "session_persistence_failed".into();
            st.failure_reason = Some("session_persistence_failed:unknown".into());
            return Flow::Break;
        }
        // Post-tool compression gate.
        if self.compressor.is_some() {
            let est = crate::compress::estimate_request_tokens(
                self.system_prompt.as_deref().unwrap_or(""),
                self.window(),
                &self.tool_defs,
            );
            let est = est.max(self.usage.last_prompt_tokens as usize);
            let attempts_left = st.compression_attempts < self.max_compression_attempts();
            if attempts_left
                && self
                    .compressor
                    .as_mut()
                    .is_some_and(|c| c.should_compress(Some(est)))
            {
                st.compression_attempts += 1;
                if self.compress_now(None, "threshold").await {
                    st.user_idx = self.reanchor_user(&st.user_text);
                }
            }
        }
        if self.control.is_interrupted() {
            return self.interrupted_at_boundary(st);
        }
        Flow::Continue
    }

    /// An interrupt seen at an iteration boundary ends the turn.
    fn interrupted_at_boundary(&self, st: &mut Loop) -> Flow {
        st.interrupted = true;
        st.exit_reason = match self.control.issuer() {
            Some(i) => format!("interrupted_by_system({i})"),
            None => "interrupted_by_user".into(),
        };
        Flow::Break
    }

    /// `finish_text_response`.
    async fn finish_text(&mut self, st: &mut Loop, budget: &mut IterationBudget, r: Reply) -> Flow {
        let content = r.message.text();
        let has_structured = r.message.reasoning.is_some()
            || r.message.reasoning_content.is_some()
            || r.message.reasoning_details.is_some();
        if !has_visible_content(&content) {
            return self
                .recover_empty(st, budget, &r, &content, has_structured)
                .await;
        }
        st.empty_retries = 0;
        st.thinking_prefill_retries = 0;
        let stall_text = strip_think_blocks(&content);
        let stall_guards = self
            .opts
            .config
            .get("agent.stall_guards")
            .is_none_or(hermes_core::config::truthy);
        let ack_mode = guards::intent_ack_mode(
            self.opts.config.get("agent.intent_ack_continuation"),
            self.provider.model(),
            self.provider.api_mode(),
        );
        let tool_rows = guards::tool_results_this_turn(&self.messages);
        let kind = if st.ack_continuations < 2 {
            if stall_guards
                && !self.valid_tools.is_empty()
                && guards::trailing_continue_intent(&stall_text)
            {
                Some("stall")
            } else if stall_guards
                && ack_mode != "off"
                && tool_rows > 0
                && guards::looks_like_degenerate_final(&stall_text, &st.user_text)
            {
                Some("degenerate")
            } else if ack_mode != "off"
                && !self.valid_tools.is_empty()
                && guards::looks_like_intermediate_ack(
                    &st.user_text,
                    &content,
                    tool_rows,
                    ack_mode == "codex_only",
                )
            {
                Some("ack")
            } else {
                None
            }
        } else {
            None
        };
        if let Some(kind) = kind {
            st.ack_continuations += 1;
            let interim = self.assistant_row(&r, "incomplete");
            self.emit(Event::MessageInterim {
                text: stall_text.trim().to_string(),
                already_streamed: !r.streamed.trim().is_empty(),
                turn_id: Some(st.turn_id.clone()),
            });
            self.messages.push(interim);
            self.messages.push(user(if kind == "degenerate" {
                s("DEGENERATE_FINAL_NUDGE")
            } else {
                s("CODEX_ACK_CONTINUATION_NUDGE")
            }));
            return Flow::Continue;
        }
        st.ack_continuations = 0;
        let mut final_text = content.clone();
        if !st.truncated_parts.is_empty() {
            for m in self.messages.iter_mut() {
                m.extra.remove("_length_continuation_fragment");
                m.extra.remove("_length_continuation_nudge");
            }
            let mut parts = std::mem::take(&mut st.truncated_parts);
            parts.push((final_text, false));
            final_text = join_truncated_parts(&parts);
            st.length_retries = 0;
        }
        let final_text = strip_think_blocks(&final_text).trim().to_string();
        let mut final_msg = self.assistant_row(&r, &r.finish_reason);

        // Dropped tool-call recovery: finish_reason=tool_calls without calls (max 3 in a row).
        if r.finish_reason == "tool_calls" && st.dropped_toolcall_retries < 3 {
            st.dropped_toolcall_retries += 1;
            self.status(
                "lifecycle",
                format!(
                    "↻ Model signaled a tool call but sent none — re-prompting ({}/3)",
                    st.dropped_toolcall_retries
                ),
            );
            flag(&mut final_msg, "_dropped_toolcall_nudge");
            self.messages.push(final_msg);
            let mut nudge = user(s("DROPPED_TOOLCALL_NUDGE_CONTENT"));
            flag(&mut nudge, "_dropped_toolcall_nudge");
            self.messages.push(nudge);
            return Flow::Continue;
        }
        st.dropped_toolcall_retries = 0;
        while self.messages.last().is_some_and(persist::is_ephemeral) {
            self.messages.pop();
        }

        // pre_verify stop gate: a hook may send the model back once files were edited.
        let max_nudges = self
            .opts
            .config
            .get("agent.max_verify_nudges")
            .and_then(Value::as_u64)
            .unwrap_or(3) as u32;
        if !st.edited_paths.is_empty()
            && st.verify_nudges < max_nudges
            && self.hooks.has("pre_verify")
        {
            let mut kw = Map::new();
            kw.insert("session_id".into(), self.session_id.clone().into());
            kw.insert("platform".into(), self.opts.platform.clone().into());
            kw.insert("model".into(), self.provider.model().into());
            kw.insert("coding".into(), false.into());
            kw.insert("attempt".into(), (st.verify_nudges + 1).into());
            kw.insert("final_response".into(), final_text.clone().into());
            kw.insert("changed_paths".into(), json!(st.edited_paths));
            if let Some(msg) = self.hooks.pre_verify(kw).await {
                st.verify_nudges += 1;
                self.messages.push(final_msg);
                let mut nudge = user(msg);
                flag(&mut nudge, "_pre_verify_synthetic");
                self.messages.push(nudge);
                return Flow::Continue;
            }
        }

        self.messages.push(final_msg);
        self.flush().await;
        st.final_response = Some(final_text);
        st.exit_reason = format!("text_response(finish_reason={})", r.finish_reason);
        Flow::Break
    }

    /// `recover_empty_response`.
    async fn recover_empty(
        &mut self,
        st: &mut Loop,
        budget: &mut IterationBudget,
        r: &Reply,
        content: &str,
        has_structured: bool,
    ) -> Flow {
        let inline_thinking =
            inline_reasoning(content).is_some() || content.to_lowercase().contains("<think");
        let prior_was_tool = self.messages.iter().rev().take(5).any(|m| m.role == "tool");
        if prior_was_tool && !st.post_tool_empty_retried && !inline_thinking {
            st.post_tool_empty_retried = true;
            tracing::info!(
                "Empty response after tool calls — nudging model to continue processing"
            );
            st.empty_hint = Some(s("EMPTY_TOOL_RESPONSE_NUDGE"));
            return Flow::Continue;
        }
        let structured = has_structured || inline_thinking;
        if structured && st.thinking_prefill_retries < 2 {
            st.thinking_prefill_retries += 1;
            self.status(
                "lifecycle",
                format!(
                    "↻ Thinking-only response — requesting completion ({}/2)",
                    st.thinking_prefill_retries
                ),
            );
            st.empty_hint = Some(s("CODEX_INCOMPLETE_NUDGE"));
            return Flow::Continue;
        }
        let truly_empty = !has_visible_content(content);
        let candidate = truly_empty && (!structured || st.thinking_prefill_retries >= 2);
        let guard = self
            .opts
            .config
            .get("agent.empty_response_guard.enabled")
            .is_none_or(hermes_core::config::truthy);
        let budget_n = if guard {
            let threshold = self
                .opts
                .config
                .get("agent.empty_response_guard.cost_threshold_usd")
                .and_then(Value::as_f64)
                .unwrap_or(0.25);
            let attempt = r.usage.as_ref().map(|u| {
                let cu = hermes_llm::usage::normalize_usage(
                    u,
                    self.provider.provider(),
                    self.provider.api_mode(),
                );
                hermes_llm::usage::estimate_usage_cost(
                    self.provider.model(),
                    &cu,
                    self.provider.provider(),
                    self.provider.base_url(),
                    None,
                )
                .amount_usd
                .map(|a| a.as_f64())
            });
            if attempt.flatten().is_some_and(|c| c >= threshold) {
                1
            } else {
                3
            }
        } else {
            3
        };
        if candidate && st.empty_retries < budget_n {
            st.empty_retries += 1;
            let n = st.empty_retries;
            let wait = hermes_llm::retry::jittered_backoff(n, 5.0, 60.0, 0.5);
            tracing::warn!(
                "Empty response — retry {n}/{budget_n} in {wait:.1}s (model={})",
                self.provider.model()
            );
            if !self.interruptible_sleep(wait).await {
                return self.interrupted_during_wait(st, &format!("Operation interrupted: retrying empty response from model (retry {n}/{budget_n}).")).unwrap_or(Flow::Break);
            }
            return Flow::Continue;
        }
        if truly_empty && self.provider.has_pending_fallback() {
            self.status(
                "lifecycle",
                "⚠️ Model returning empty responses — switching to fallback provider...",
            );
            let c = ClassifiedError {
                reason: FailoverReason::Unknown,
                status_code: None,
                provider: String::new(),
                model: String::new(),
                message: String::new(),
                error_context: Default::default(),
                retryable: true,
                should_compress: false,
                should_rotate_credential: false,
                should_fallback: true,
            };
            if let Some(sw) = self.try_fallback(&c) {
                st.empty_retries = 0;
                self.after_fallback_switch(st, budget, sw);
                return Flow::Continue;
            }
        }
        self.status(
            "lifecycle",
            if self.provider.fallback.chain.is_empty() {
                "❌ Model returned no content after all retries. No fallback providers configured."
            } else {
                "❌ Model returned no content after all retries and fallback attempts."
            },
        );
        st.exit_reason = "empty_response_exhausted".into();
        st.final_response = Some("(empty)".into());
        Flow::Break
    }

    /// `_handle_max_iterations`: one tool-less summary call (one retry on empty).
    async fn max_iterations_summary(&mut self, st: &mut Loop) -> String {
        self.status(
            "lifecycle",
            format!(
                "⚠️ Iteration budget exhausted ({}/{}) — asking model to summarise",
                st.api_calls, self.max_iterations
            ),
        );
        self.messages
            .push(user(s("MAX_ITERATIONS_SUMMARY_REQUEST")));
        for _ in 0..2 {
            let req = self.build_request(st, false);
            match self.call_model(&req, st).await {
                Ok(r) => {
                    Box::pin(self.account_usage(r.usage.clone())).await;
                    let text = r.message.text();
                    if text.trim().is_empty() {
                        continue;
                    }
                    let text = strip_think_blocks(&text).trim().to_string();
                    if text.is_empty() {
                        return s("EMPTY_SUMMARY_RESPONSE").into();
                    }
                    self.messages.push(assistant(text.clone()));
                    return text;
                }
                Err(CallErr::Interrupted { elapsed, .. }) => {
                    if self.messages.last().is_some_and(|m| m.role == "user") {
                        self.messages.pop();
                    }
                    st.interrupted = true;
                    st.exit_reason = "interrupted_during_api_call".into();
                    return format!(
                        "{}{elapsed:.1}s elapsed).",
                        s("INTERRUPT_WAITING_FOR_MODEL_PREFIX")
                    );
                }
                Err(CallErr::Llm { err, .. }) => {
                    tracing::warn!("Failed to get summary response: {err}");
                    return s("MAX_ITERATIONS_NO_SUMMARY")
                        .replace("{limit}", &self.max_iterations.to_string());
                }
            }
        }
        s("EMPTY_SUMMARY_RESPONSE").into()
    }

    /// `finalize_turn`.
    async fn finalize(
        &mut self,
        mut st: Loop,
        budget: IterationBudget,
        review_memory: bool,
        vetoed: bool,
    ) -> TurnResult {
        let exhausted = st.api_calls >= self.max_iterations || budget.remaining() == 0;
        if st.final_response.is_none()
            && exhausted
            && !st.interrupted
            && !st.failed
            && (st.exit_reason == "unknown" || st.exit_reason == "budget_exhausted")
        {
            st.exit_reason = format!(
                "max_iterations_reached({}/{})",
                st.api_calls, self.max_iterations
            );
            let text = self.max_iterations_summary(&mut st).await;
            st.final_response = Some(text);
        }
        if st.final_response.is_none()
            && !st.interrupted
            && self.messages.last().is_some_and(|m| m.role == "tool")
            && !st.streamed_any
        {
            st.exit_reason = "pending_tool_result".into();
            st.failed = true;
            st.final_response = Some(s("PENDING_TOOL_RESULT_FINAL").into());
        }
        while self.messages.last().is_some_and(persist::is_ephemeral) {
            self.messages.pop();
        }
        if st.interrupted {
            close_interrupted_tool_sequence(&mut self.messages, st.final_response.as_deref(), true);
        }
        if let Some(fin) = st.final_response.clone().filter(|f| !f.is_empty())
            && !st.interrupted
        {
            match self.messages.last_mut() {
                Some(t) if t.role == "assistant" => {
                    if t.text() != fin && !has_visible_content(&t.text()) && t.tool_calls.is_some()
                    {
                        t.content = Some(Value::String(fin));
                    }
                }
                _ => self.messages.push(assistant(fin)),
            }
        }
        let persisted = self.flush().await;
        if !persisted && !st.failed {
            st.failed = true;
            st.exit_reason = "session_persistence_failed".into();
            st.failure_reason = Some("session_persistence_failed:unknown".into());
            st.error = Some("session storage could not be written — check the state database health (`hermes-rs doctor`), then send your message again".to_string());
        }
        let completed = st.final_response.is_some()
            && !st.failed
            && !st.interrupted
            && (st.api_calls < self.max_iterations || st.exit_reason.starts_with("text_response("));

        let review_skills = self.skill_nudge_interval > 0
            && self.iters_since_skill >= self.skill_nudge_interval
            && self.valid_tools.contains("skill_manage");
        let platform = self.opts.platform.clone();
        if let Some(fin) = st
            .final_response
            .clone()
            .filter(|_| !st.interrupted && !vetoed)
            && self.hooks.has("post_llm_call")
        {
            let mut kw = self.turn_kwargs(&st.turn_id);
            kw.insert("user_message".into(), st.user_text.clone().into());
            kw.insert("assistant_response".into(), fin.into());
            kw.insert(
                "review_signals".into(),
                json!({"memory": review_memory, "skills": review_skills}),
            );
            self.hooks.fire_boxed("post_llm_call", kw).await;
        }
        let interrupt_message = if st.interrupted {
            self.control.interrupt_message()
        } else {
            None
        };
        let pending_steer = self.control.settle_turn_end();
        let user_intervened = self.control.take_user_intervened();
        if review_skills {
            self.iters_since_skill = 0;
        }
        if !vetoed
            && st.final_response.is_some()
            && !st.interrupted
            && (review_memory || review_skills)
        {
            crate::review::spawn(self, review_memory, review_skills);
        }
        if self.hooks.has("on_session_end") {
            let mut kw = Map::new();
            kw.insert("session_id".into(), self.session_id.clone().into());
            kw.insert("task_id".into(), self.session_id.clone().into());
            kw.insert("turn_id".into(), st.turn_id.clone().into());
            kw.insert("completed".into(), completed.into());
            kw.insert("failed".into(), st.failed.into());
            kw.insert("interrupted".into(), st.interrupted.into());
            kw.insert("turn_exit_reason".into(), st.exit_reason.clone().into());
            kw.insert("model".into(), self.provider.model().into());
            kw.insert("platform".into(), platform.into());
            self.hooks.fire_boxed("on_session_end", kw).await;
        }
        let usage = self.usage_payload();
        let result = TurnResult {
            final_response: st.final_response.clone(),
            last_reasoning: st.last_reasoning.clone(),
            api_calls: st.api_calls,
            completed,
            turn_exit_reason: st.exit_reason.clone(),
            failed: st.failed,
            partial: st.partial,
            interrupted: st.interrupted,
            error: st.error.clone(),
            failure_reason: st.failure_reason.clone(),
            interrupt_message,
            pending_steer,
            user_intervened,
            compression_exhausted: st.compression_exhausted,
            session_id: self.session_id.clone(),
            model: self.provider.model().to_string(),
            provider: self.provider.provider().to_string(),
            base_url: self.provider.base_url().to_string(),
            usage: usage.clone(),
        };
        self.emit(Event::MessageComplete {
            text: result.final_response.clone().unwrap_or_default(),
            usage: Some(usage),
            status: Some(result.status().to_string()),
            reasoning: result.last_reasoning.clone(),
            error: result.error.clone(),
            failure_reason: result.failure_reason.clone(),
            partial: result.partial.then_some(true),
        });
        if completed {
            self.arm_keepalive();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_fragments_with_newline_only_between_words() {
        let p = |v: &[&str]| v.iter().map(|s| (s.to_string(), false)).collect::<Vec<_>>();
        assert_eq!(
            join_truncated_parts(&p(&["part one", " and two"])),
            "part one and two"
        );
        assert_eq!(join_truncated_parts(&p(&["abc", "def"])), "abc\ndef");
    }

    #[test]
    fn output_cap_ladder() {
        assert_eq!(boosted_output_cap(None, None, 1), 8192);
        assert_eq!(boosted_output_cap(Some(4096), Some(4096), 3), 32_768);
        assert_eq!(boosted_output_cap(Some(20_000), Some(20_000), 2), 40_000);
    }

    #[test]
    fn api_row_substitutes_sidecar_and_strips_bookkeeping() {
        let mut m = user("clean");
        m.extra.insert("api_content".into(), "clean\n\nctx".into());
        m.extra.insert("display_kind".into(), "steer".into());
        m.extra.insert("_row_id".into(), 3.into());
        m.extra.insert("finish_reason".into(), "stop".into());
        let a = api_row(&m);
        assert_eq!(a.content, Some(Value::String("clean\n\nctx".into())));
        assert!(a.extra.is_empty());
    }

    #[test]
    fn close_tool_sequence_with_hidden_placeholder() {
        let mut msgs = vec![Message {
            role: "tool".into(),
            ..Default::default()
        }];
        close_interrupted_tool_sequence(&mut msgs, None, true);
        let last = msgs.last().unwrap();
        assert_eq!(last.extra["display_kind"], "hidden");
        assert_eq!(last.extra["api_content"], INTERRUPTED_PLACEHOLDER);
        assert_eq!(last.extra["finish_reason"], "interrupted");
    }
}
