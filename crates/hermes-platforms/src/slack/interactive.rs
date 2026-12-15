//! Slack slash commands and Block Kit interactions (`adapter.py`: `_handle_slash_command`,
//! `_send_slash_reply`, `_send_exec_approval_prompt`, `send_slash_confirm`, `send_clarify`,
//! `_handle_*_action`; `adapter_slash_payload.py`; `adapter_slash_lane.py`).
//!
//! Envelopes are acked by the socket (`socket.rs`, incl. the ephemeral "Running /cmd…" ack).
//!
//! ponytail: differences from upstream (upgrade path in brackets):
//! - A pending slash reply is matched on `(channel, thread)` from the reply metadata instead of a
//!   `(team, channel, user)` ContextVar: the gateway's send carries no slash user [thread the slash
//!   user id through the reply metadata].
//! - The `/hermes <sub>` map is the synced gateway command names plus `compact` → `/compress`
//!   (no aliases, plugin or retired names: the gateway registry carries none).
//! - "Other…" on a clarify card asks the gateway to await typed text; the gateway's
//!   session-keyed text intercept answers it (upstream `mark_awaiting_text`). Cards are not
//!   retired when a clarify ends without a click (no `retire_clarify_card` hook in the gateway).

use super::{Inner, MAX_MESSAGE_LENGTH, blocks, char_len, chars_prefix, format, py_truthy};
use super::{str_any, sv, ts_key};
use crate::util::{Lanes, interact};
use hermes_gateway::platform::{
    ExecApprovalPrompt, Inbound, Interaction, MessageEvent, MessageType, Metadata, SendResult,
    truncate_message,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

/// `_SLASH_CTX_TTL`: response_url lives 30 min; a short TTL keeps late replies public.
const SLASH_CTX_TTL: Duration = Duration::from_secs(120);
/// `_SLASH_CTX_MAX`.
const SLASH_CTX_MAX: usize = 1000;
/// Slack accepts at most 5 POSTs per response_url.
const SLASH_MAX_POSTS: usize = 5;
/// `_APPROVAL_RESOLVED_MAX` / `_CLARIFY_RESOLVED_MAX`.
const RESOLVED_MAX: usize = 1000;
/// Section text cap: a longer one → `invalid_blocks` → no buttons at all.
const SECTION_CAP: usize = 3000;
/// Commands that interrupt, unblock or pause a running turn (`busy_policy ==
/// "interrupt_then_dispatch"` or approve/deny/pause): no lane, no name lookups.
const CONTROL_COMMANDS: [&str; 6] = ["new", "reset", "stop", "approve", "deny", "pause"];

struct SlashCtx {
    response_url: String,
    user_id: String,
    at: Instant,
}

/// Interaction state kept in [`super::State::ix`].
pub(super) struct InteractiveState {
    /// Unresolved approval card ts → (approval request id, the card's deadline line). Removing
    /// the entry is the double-click guard (`_approval_resolved` + `_approval_request_ids`).
    approvals: HashMap<String, (Option<String>, String)>,
    /// Unresolved clarify card ts → its choices (`_clarify_resolved`).
    clarify: HashMap<String, Vec<String>>,
    /// `(channel, thread)` → pending slash reply (`_slash_command_contexts`).
    slash: HashMap<(String, String), SlashCtx>,
    /// Per-session handoff order for slash commands (`SlashHandoffLanes`).
    lanes: Arc<Lanes<String>>,
}

impl Default for InteractiveState {
    fn default() -> Self {
        InteractiveState {
            approvals: HashMap::new(),
            clarify: HashMap::new(),
            slash: HashMap::new(),
            lanes: Lanes::new(),
        }
    }
}

/// `_trim_oldest_dict_entries` for ts-keyed maps.
fn trim_oldest<V>(m: &mut HashMap<String, V>, cap: usize) {
    if m.len() <= cap {
        return;
    }
    let mut keys: Vec<String> = m.keys().cloned().collect();
    keys.sort_by_key(|k| ts_key(k));
    for k in keys.into_iter().take(m.len() - cap) {
        m.remove(&k);
    }
}

fn purge_stale(slash: &mut HashMap<(String, String), SlashCtx>) {
    slash.retain(|_, c| c.at.elapsed() <= SLASH_CTX_TTL);
}

/// `slash_thread_id`: thread anchor of a slash payload (`thread_ts` over `message_ts`, top-level
/// or nested `message`/`container`).
fn slash_thread_id(cmd: &Value) -> Option<String> {
    let candidates: Vec<&Value> = std::iter::once(cmd)
        .chain(
            ["message", "container"]
                .iter()
                .filter_map(|k| cmd.get(*k).filter(|v| v.is_object())),
        )
        .collect();
    ["thread_ts", "message_ts"].iter().find_map(|k| {
        candidates
            .iter()
            .find_map(|p| p.get(*k).filter(|v| py_truthy(v)))
            .map(|v| str_any(Some(v)))
    })
}

/// `_button`: `style`/`emoji` only when set.
fn button(text: &str, action_id: &str, value: &str, style: &str, emoji: bool) -> Value {
    let mut text_obj = json!({"type": "plain_text", "text": text});
    if emoji {
        text_obj["emoji"] = json!(true);
    }
    let mut b = json!({"type": "button", "text": text_obj});
    if !style.is_empty() {
        b["style"] = json!(style);
    }
    b["action_id"] = json!(action_id);
    b["value"] = json!(value);
    b
}

/// `_section_text`: the first section block's text, cut to `limit` chars.
fn section_text(message: &Value, limit: Option<usize>) -> String {
    let text = message
        .get("blocks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|b| sv(b, "type") == "section")
        .and_then(|b| b.pointer("/text/text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match limit {
        Some(n) => chars_prefix(text, n).to_string(),
        None => text.to_string(),
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `display_width`: East-Asian wide / full-width chars count as two columns.
fn display_width(s: &str) -> usize {
    use unicode_width::UnicodeWidthChar;
    s.chars()
        .map(|c| if c.width() == Some(2) { 2 } else { 1 })
        .sum()
}

fn slice(c: &[char], from: usize, to: usize) -> String {
    c[from.min(c.len())..to.min(c.len()).max(from.min(c.len()))]
        .iter()
        .collect()
}

/// `_shorten_choice`.
fn shorten_choice(text: &str, each: usize, anchor: usize) -> String {
    let c: Vec<char> = text.chars().collect();
    let n = c.len();
    if n <= each {
        return text.to_string();
    }
    let (head, tail) = (each.div_ceil(2), each / 2);
    if anchor < head || anchor >= n - tail {
        return format!(
            "{}…{}",
            slice(&c, 0, head).trim_end(),
            slice(&c, n - tail, n).trim_start()
        );
    }
    let (head, tail) = (each / 4, each / 4);
    let width = each - head - tail;
    let start = (anchor as i64 - (width / 2) as i64)
        .max(head as i64 + 1)
        .min(n as i64 - tail as i64 - width as i64 - 1);
    if start <= head as i64 {
        return format!(
            "{}…{}",
            slice(&c, 0, each.div_ceil(2)).trim_end(),
            slice(&c, n - each / 2, n).trim_start()
        );
    }
    let start = start as usize;
    format!(
        "{}…{}…{}",
        slice(&c, 0, head).trim_end(),
        slice(&c, start, start + width).trim(),
        slice(&c, n - tail, n).trim_start()
    )
}

/// `_distinct_shortenings`.
fn distinct_shortenings(texts: &[String], each: usize, prefix: &[Vec<usize>]) -> Vec<String> {
    let mut out: Vec<String> = texts
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let anchor = prefix[i]
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, p)| *p)
                .max()
                .unwrap_or(0);
            shorten_choice(t, each, anchor)
        })
        .collect();
    for _ in texts {
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, line) in out.iter().enumerate() {
            match groups.iter_mut().find(|g| &g.0 == line) {
                Some(g) => g.1.push(i),
                None => groups.push((line.clone(), vec![i])),
            }
        }
        let clashes: Vec<Vec<usize>> = groups
            .into_iter()
            .map(|g| g.1)
            .filter(|g| g.len() > 1 && g.iter().any(|&i| texts[i] != texts[g[0]]))
            .collect();
        if clashes.is_empty() {
            break;
        }
        for group in clashes {
            let shared = group
                .iter()
                .flat_map(|&a| group.iter().map(move |&b| (a, b)))
                .filter(|&(a, b)| texts[a] != texts[b])
                .map(|(a, b)| prefix[a][b])
                .min()
                .unwrap_or(0);
            for &i in &group {
                out[i] = shorten_choice(&texts[i], each, shared);
            }
        }
    }
    out
}

/// `numbered_clarify_choices` with the Slack escape.
fn numbered_choices(choices: &[String], max_label_cols: usize, max_chars: usize) -> Option<String> {
    let texts: Vec<String> = choices.iter().map(|c| c.trim().to_string()).collect();
    if texts.iter().all(|t| display_width(t) <= max_label_cols) {
        return None;
    }
    let render = |items: &[String]| -> String {
        items
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{}. {}", i + 1, esc(t)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let prefix: Vec<Vec<usize>> = texts
        .iter()
        .map(|a| {
            texts
                .iter()
                .map(|b| a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count())
                .collect()
        })
        .collect();
    let mut out = render(&texts);
    let mut each = texts.iter().map(|t| char_len(t)).max().unwrap_or(0);
    while char_len(&out) > max_chars && each > 1 {
        each = (each - 1).min(each * 4 / 5).max(1);
        out = render(&distinct_shortenings(&texts, each, &prefix));
    }
    Some(out)
}

/// `_clip_text`.
fn clip_text(text: &str, limit: usize) -> String {
    if char_len(text) <= limit {
        return text.to_string();
    }
    format!("{}…", chars_prefix(text, limit.saturating_sub(1)))
}

/// `clarify_text_with_choices` → `(body, numbered)`.
fn clarify_text(
    head: &str,
    choices: &[String],
    limit: usize,
    max_label_cols: usize,
) -> (String, bool) {
    if numbered_choices(choices, max_label_cols, usize::MAX).is_none() {
        return (clip_text(head, limit), false);
    }
    let room = (limit as i64 - 2 - char_len(head) as i64).max((limit / 2) as i64) as usize;
    let listed = numbered_choices(choices, 0, room).unwrap_or_default();
    let head = clip_text(
        head,
        (limit as i64 - 2 - char_len(&listed) as i64).max(0) as usize,
    );
    (format!("{head}\n\n{listed}"), true)
}

/// One unpacked, authorized button click (`_begin_interaction`).
struct Click {
    action_id: String,
    value: String,
    message: Value,
    msg_ts: String,
    channel: String,
    user_name: String,
    user_id: String,
}

impl Inner {
    // ---- slash commands ------------------------------------------------------------------------

    /// `slash_command_text`: native slashes keep Slack's raw argument text; `/hermes <sub>` maps
    /// through the command names, other text is a question, empty → `/help`.
    fn slash_text(&self, cmd: &Value) -> String {
        let name = sv(cmd, "command").trim_start_matches('/').trim();
        let raw = sv(cmd, "text");
        if !name.is_empty() && name != "hermes" {
            return if raw.is_empty() {
                format!("/{name}")
            } else {
                format!("/{name} {raw}")
            };
        }
        let legacy = raw.trim();
        let first = legacy.split_whitespace().next().unwrap_or_default();
        let mapped = if first == "compact" {
            Some("/compress".to_string())
        } else if !first.is_empty() && self.st.lock().unwrap().commands.contains(first) {
            Some(format!("/{first}"))
        } else {
            None
        };
        match mapped {
            Some(m) => match legacy[first.len()..].trim() {
                "" => m,
                rest => format!("{m} {rest}"),
            },
            None if legacy.is_empty() => "/help".into(),
            None => legacy.into(),
        }
    }

    /// The gateway event for a slash payload and whether its sender was early-rejected; `None` =
    /// gated or dropped.
    fn slash_event(&self, payload: &Value) -> Option<(MessageEvent, bool)> {
        let user = sv(payload, "user_id");
        let channel = sv(payload, "channel_id");
        let team = sv(payload, "team_id");
        let text = self.slash_text(payload);
        let thread = slash_thread_id(payload);
        if self.slash_channel_gated(channel) {
            debug!("[Slack] Ignoring slash command in ignored/non-allowed channel: {channel}");
            return None;
        }
        let is_dm = channel.starts_with('D');
        if is_dm && self.disable_dms() {
            info!(
                "[Slack] Ignoring slash command from DM because Slack DMs are disabled: channel={channel} user={user}"
            );
            return None;
        }
        // A sender the gateway rejects costs no lookups; a DM still reaches it (pairing).
        let rejected = self.early_reject(user, channel, is_dm, thread.as_deref(), false);
        if rejected && !is_dm {
            return None;
        }
        let mut source = self.source(
            channel,
            if is_dm { "dm" } else { "group" },
            user,
            thread.as_deref(),
        );
        if !team.is_empty() {
            source.scope_id = Some(team.to_string());
        }
        let ev = MessageEvent {
            message_type: if text.starts_with('/') {
                MessageType::Command
            } else {
                MessageType::Text
            },
            channel_prompt: self.channel_prompt_with_identity(channel),
            auto_skill: self.channel_skills(channel),
            text,
            source,
            ..Default::default()
        };
        Some((ev, rejected))
    }

    /// A `slash_commands` envelope payload (already acked): `_handle_slash_command`.
    pub(super) async fn on_slash(self: &Arc<Self>, payload: Value) {
        let Some((ev, rejected)) = self.slash_event(&payload) else {
            return;
        };
        let controls_running_turn = ev
            .command()
            .is_some_and(|c| CONTROL_COMMANDS.contains(&c.as_str()));
        if rejected || controls_running_turn {
            return self
                .slash_handoff(ev, sv(&payload, "response_url"), false)
                .await;
        }
        // One lane per session: a slow name lookup must not let a later slash overtake.
        let lane = hermes_gateway::session::build_session_key(
            &ev.source,
            self.s.gw.group_sessions_per_user,
            self.s.gw.thread_sessions_per_user,
            None,
        );
        let lanes = self.st.lock().unwrap().ix.lanes.clone();
        let me = self.clone();
        lanes.push(lane, payload, move |payload| {
            let me = me.clone();
            async move {
                if let Some((ev, _)) = me.slash_event(&payload) {
                    me.slash_handoff(ev, sv(&payload, "response_url"), true)
                        .await;
                }
            }
        });
    }

    /// Names (lane path only), stash the response_url for COMMAND events, hand to the gateway.
    async fn slash_handoff(&self, mut ev: MessageEvent, response_url: &str, lookups: bool) {
        let (channel, user) = (
            ev.source.chat_id.clone(),
            ev.source.user_id.clone().unwrap_or_default(),
        );
        if lookups {
            ev.source.chat_name = Some(self.channel_name(&channel).await);
            ev.source.user_name = Some(self.user_info(&user).await.0).filter(|n| !n.is_empty());
        }
        if !response_url.is_empty()
            && !user.is_empty()
            && !channel.is_empty()
            && ev.text.starts_with('/')
        {
            let key = (channel, ev.source.thread_id.clone().unwrap_or_default());
            let mut st = self.st.lock().unwrap();
            st.ix.slash.insert(
                key,
                SlashCtx {
                    response_url: response_url.to_string(),
                    user_id: user,
                    at: Instant::now(),
                },
            );
            if st.ix.slash.len() > SLASH_CTX_MAX {
                purge_stale(&mut st.ix.slash);
                if st.ix.slash.len() > SLASH_CTX_MAX {
                    let mut by_age: Vec<((String, String), Instant)> =
                        st.ix.slash.iter().map(|(k, v)| (k.clone(), v.at)).collect();
                    by_age.sort_by_key(|e| e.1);
                    let excess = st.ix.slash.len() - SLASH_CTX_MAX / 2;
                    for (k, _) in by_age.into_iter().take(excess) {
                        st.ix.slash.remove(&k);
                    }
                }
            }
        }
        if let Some(sink) = self.sink() {
            let _ = sink.send(Inbound::Message(ev));
        }
    }

    /// `_format_chunks`.
    fn format_chunks(content: &str) -> Vec<String> {
        let formatted = format::format_message(content);
        let chunks = truncate_message(&formatted, MAX_MESSAGE_LENGTH, None);
        if chunks.is_empty() {
            vec![formatted]
        } else {
            chunks
        }
    }

    /// `_send_slash_ephemeral`: the first chunk replaces the ack, at most 5 POSTs.
    async fn slash_ephemeral(&self, ctx: &SlashCtx, content: &str) -> SendResult {
        let mut chunks = Self::format_chunks(content);
        if chunks.len() > SLASH_MAX_POSTS {
            let dropped = (chunks.len() - SLASH_MAX_POSTS).to_string();
            chunks.truncate(SLASH_MAX_POSTS);
            let last = chunks.last_mut().expect("5 chunks");
            *last = format!(
                "{}{}",
                last.trim_end(),
                self.t(
                    "platform.slack.slash.reply_truncated",
                    &[("count", &dropped)]
                )
            );
        }
        for (i, chunk) in chunks.iter().enumerate() {
            let payload =
                json!({"response_type": "ephemeral", "replace_original": i == 0, "text": chunk});
            let res = self
                .dl
                .post(&ctx.response_url)
                .json(&payload)
                .timeout(Duration::from_secs(10))
                .send()
                .await;
            match res {
                Ok(r) if r.status().as_u16() == 200 => {}
                Ok(r) => {
                    let status = r.status().as_u16();
                    let body = r.text().await.unwrap_or_default();
                    warn!(
                        "[Slack] response_url POST returned {status}: {}",
                        chars_prefix(&body, 200)
                    );
                    return SendResult::err(format!("response_url POST returned {status}"));
                }
                Err(e) => {
                    let e = e.without_url();
                    warn!("[Slack] response_url POST failed: {e}");
                    return SendResult::err(e.to_string());
                }
            }
        }
        SendResult::ok(None)
    }

    /// `_post_ephemeral_fallback`: chat.postEphemeral, never a public post.
    async fn post_ephemeral_fallback(
        &self,
        chat_id: &str,
        ctx: &SlashCtx,
        content: &str,
    ) -> SendResult {
        if ctx.user_id.is_empty() {
            return SendResult::err("no user_id in slash context for postEphemeral");
        }
        for chunk in Self::format_chunks(content) {
            if let Err(e) = self
                .call(
                    "chat.postEphemeral",
                    json!({"channel": chat_id, "user": ctx.user_id, "text": chunk}),
                )
                .await
            {
                return SendResult::err(format!("chat.postEphemeral failed: {}", e.error));
            }
        }
        SendResult::ok(None)
    }

    /// `send()` hook: the ephemeral reply to a pending slash command (`_pop_slash_context` +
    /// `_send_slash_reply`); `None` = no pending context, post normally.
    pub(super) async fn slash_reply(
        &self,
        chat_id: &str,
        content: &str,
        meta: &Metadata,
    ) -> Option<SendResult> {
        let thread = ["thread_id", "thread_ts"]
            .iter()
            .find_map(|k| meta.get(*k).filter(|v| py_truthy(v)))
            .map(|v| str_any(Some(v)))
            .unwrap_or_default();
        let ctx = {
            let mut st = self.st.lock().unwrap();
            purge_stale(&mut st.ix.slash);
            st.ix.slash.remove(&(chat_id.to_string(), thread))?
        };
        let r = self.slash_ephemeral(&ctx, content).await;
        if r.success {
            self.stop_typing(chat_id, meta).await;
            return Some(r);
        }
        warn!(
            "[Slack] response_url slash reply failed ({}); retrying via chat.postEphemeral",
            r.error.as_deref().unwrap_or_default()
        );
        let r = self.post_ephemeral_fallback(chat_id, &ctx, content).await;
        if r.success {
            self.stop_typing(chat_id, meta).await;
        } else {
            error!(
                "[Slack] Ephemeral slash reply failed on both response_url and chat.postEphemeral ({}); dropping rather than posting publicly",
                r.error.as_deref().unwrap_or_default()
            );
        }
        Some(r)
    }

    // ---- button cards --------------------------------------------------------------------------

    /// Slack's exec-approval markup (`_EA_*`).
    fn approval_style(&self) -> crate::approval::ApprovalStyle {
        let line = self.t("gateway.exec_approval.smart_deny_line", &[]);
        let smart = match line.split_once(':') {
            Some((label, rest)) => format!("\n*{label}:*{rest}"),
            None => format!("\n{line}"),
        };
        crate::approval::ApprovalStyle {
            header: format!(
                ":warning: *{}*\n",
                self.t("gateway.exec_approval.header", &[])
            ),
            code_open: "```\n".into(),
            code_close: "\n```\n".into(),
            reason_label: format!("{}: ", self.t("gateway.exec_approval.reason_label", &[])),
            smart_deny_line: smart,
            escape: |s| s.to_string(),
            measure: char_len,
            len: char_len,
            reason_budget: 500,
            card_cap: SECTION_CAP,
        }
    }

    /// `_send_interactive_prompt` + `_post_interactive_blocks` → (result, posted ts).
    async fn post_prompt(
        &self,
        chat_id: &str,
        meta: &Metadata,
        text: &str,
        blocks: Vec<Value>,
        sanitize: bool,
        label: &str,
    ) -> SendResult {
        if !self.connected.load(Ordering::SeqCst) {
            return SendResult::err("Not connected");
        }
        let chat = self.dm_target(chat_id).await;
        let blocks = if sanitize {
            blocks::sanitize_blocks(blocks)
        } else {
            blocks
        };
        let mut p = json!({"channel": chat, "text": text, "blocks": blocks});
        if let Some(t) = self.resolve_thread_ts(None, meta) {
            p["thread_ts"] = json!(t);
        }
        match self.call("chat.postMessage", p).await {
            Ok(r) => SendResult::ok(Some(sv(&r, "ts").to_string()).filter(|t| !t.is_empty())),
            Err(e) => {
                error!("[Slack] {label} failed: {e}");
                SendResult::err(e.to_string())
            }
        }
    }

    pub(super) async fn send_exec_approval(&self, p: &ExecApprovalPrompt) -> SendResult {
        let card = self.approval_style().render(&self.home, &self.lang, p);
        let actions: Vec<Value> = p
            .actions
            .iter()
            .map(|(label, choice, style)| {
                let id = match choice.as_str() {
                    "once" => "hermes_approve_once",
                    "session" => "hermes_approve_session",
                    "always" => "hermes_approve_always",
                    _ => "hermes_deny",
                };
                button(label, id, &p.session_key, style, false)
            })
            .collect();
        let blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": card}}),
            json!({"type": "actions", "elements": actions}),
        ];
        let text = self.t(
            "platform.slack.approval.fallback_text",
            &[("command", chars_prefix(&p.command, 100))],
        );
        let r = self
            .post_prompt(
                &p.chat_id,
                &p.metadata,
                &text,
                blocks,
                true,
                "send_exec_approval",
            )
            .await;
        if let Some(ts) = r.message_id.clone() {
            let deadline = format!(
                "\n\n{}",
                self.t(
                    "gateway.exec_approval.deadline",
                    &[(
                        "window",
                        &crate::approval::format_window(&self.home, &self.lang, p.timeout_secs)
                    )]
                )
            );
            let mut st = self.st.lock().unwrap();
            st.ix.approvals.insert(ts, (p.request_id.clone(), deadline));
            trim_oldest(&mut st.ix.approvals, RESOLVED_MAX);
        }
        r
    }

    pub(super) async fn send_confirm(
        &self,
        chat_id: &str,
        title: &str,
        message: &str,
        session_key: &str,
        confirm_id: &str,
        meta: &Metadata,
    ) -> SendResult {
        let title = if title.is_empty() {
            self.t("platform.slack.confirm.default_title", &[])
        } else {
            title.to_string()
        };
        let title = chars_prefix(&title, 150).to_string();
        let budget =
            SECTION_CAP.saturating_sub(char_len(&format!("*{title}*\n\n")) + char_len("..."));
        let body = if char_len(message) > budget {
            format!("{}...", chars_prefix(message, budget))
        } else {
            message.to_string()
        };
        let value = format!("{session_key}|{confirm_id}");
        let b = |key: &str, id: &str, style: &str| {
            button(
                chars_prefix(&self.t(key, &[]), 75),
                id,
                &value,
                style,
                false,
            )
        };
        let blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": format!("*{title}*\n\n{body}")}}),
            json!({"type": "actions", "elements": [
                b("platform.slack.confirm.approve_once", "hermes_confirm_once", "primary"),
                b("platform.slack.confirm.always_approve", "hermes_confirm_always", ""),
                b("platform.slack.confirm.cancel", "hermes_confirm_cancel", "danger"),
            ]}),
        ];
        let text = format!("{title}: {}", chars_prefix(&body, 100));
        self.post_prompt(chat_id, meta, &text, blocks, true, "send_slash_confirm")
            .await
    }

    pub(super) async fn send_clarify_card(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        clarify_id: &str,
        meta: &Metadata,
    ) -> SendResult {
        if choices.is_empty() {
            return SendResult::unsupported();
        }
        let (body, numbered) =
            clarify_text(&format!("❓ {}", esc(question)), choices, SECTION_CAP, 48);
        let mut elements: Vec<Value> = choices
            .iter()
            .enumerate()
            .map(|(idx, c)| {
                let label = if numbered {
                    (idx + 1).to_string()
                } else if c.trim().is_empty() {
                    self.t(
                        "platform.slack.clarify.option_n",
                        &[("n", &(idx + 1).to_string())],
                    )
                } else {
                    c.trim().to_string()
                };
                button(
                    chars_prefix(&label, 75),
                    &format!("hermes_clarify_choice_{idx}"),
                    &format!("{clarify_id}|{idx}"),
                    "",
                    true,
                )
            })
            .collect();
        elements.push(button(
            chars_prefix(&self.t("platform.slack.clarify.other", &[]), 75),
            "hermes_clarify_other",
            &format!("{clarify_id}|other"),
            "",
            true,
        ));
        let mut blocks = vec![json!({"type": "section", "text": {"type": "mrkdwn", "text": body}})];
        blocks.extend(
            elements
                .chunks(5)
                .map(|c| json!({"type": "actions", "elements": c})),
        );
        let r = self
            .post_prompt(chat_id, meta, &body, blocks, false, "send_clarify")
            .await;
        if let Some(ts) = r.message_id.clone() {
            let mut st = self.st.lock().unwrap();
            st.ix.clarify.insert(ts, choices.to_vec());
            trim_oldest(&mut st.ix.clarify, RESOLVED_MAX);
        }
        r
    }

    // ---- clicks --------------------------------------------------------------------------------

    /// An `interactive` envelope payload (already acked): Bolt's action routing.
    pub(super) async fn on_interactive(self: &Arc<Self>, payload: Value) {
        if sv(&payload, "type") != "block_actions" {
            debug!(
                "[Slack] Ignoring interactive payload type={}",
                sv(&payload, "type")
            );
            return;
        }
        let Some(action) = payload
            .get("actions")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return;
        };
        let action_id = sv(action, "action_id");
        match action_id {
            "hermes_feedback" => {
                let at = |p: &str| {
                    payload
                        .pointer(p)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                };
                let (user, channel, ts) = (at("/user/id"), at("/channel/id"), at("/message/ts"));
                let value = str_any(action.get("value"));
                info!(
                    "[Slack] Feedback button clicked: value={value} user={user} channel={channel} ts={ts}"
                );
            }
            "hermes_approve_once"
            | "hermes_approve_session"
            | "hermes_approve_always"
            | "hermes_deny" => {
                if let Some(c) = self.begin(&payload, action, "approval") {
                    self.on_approval(c).await;
                }
            }
            "hermes_confirm_once" | "hermes_confirm_always" | "hermes_confirm_cancel" => {
                if let Some(c) = self.begin(&payload, action, "slash-confirm") {
                    self.on_confirm(c).await;
                }
            }
            id if id == "hermes_clarify_other" || id.starts_with("hermes_clarify_choice_") => {
                if let Some(c) = self.begin(&payload, action, "clarify") {
                    self.on_clarify(c).await;
                }
            }
            other => debug!("[Slack] Ignoring block action {other}"),
        }
    }

    /// `_begin_interaction`: unpack and authorize the clicker (`_is_interactive_user_authorized`).
    fn begin(&self, body: &Value, action: &Value, kind: &str) -> Option<Click> {
        let message = body.get("message").cloned().unwrap_or(json!({}));
        let c = Click {
            action_id: sv(action, "action_id").to_string(),
            value: str_any(action.get("value")),
            msg_ts: sv(&message, "ts").to_string(),
            message,
            channel: body
                .pointer("/channel/id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            user_name: body
                .pointer("/user/name")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            user_id: body
                .pointer("/user/id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        };
        let uid = c.user_id.trim();
        let authorized = !uid.is_empty() && {
            let chat = if c.channel.is_empty() {
                uid
            } else {
                &c.channel
            };
            let chat_type = if c.channel.starts_with('D') {
                "dm"
            } else {
                "group"
            };
            let mut src = self.source(chat, chat_type, uid, None);
            src.user_name = Some(c.user_name.trim().to_string()).filter(|n| !n.is_empty());
            let team = self.event_team_id(&json!({}), body);
            if !team.is_empty() {
                src.scope_id = Some(team);
            }
            self.is_authorized(&src)
        };
        if !authorized {
            warn!(
                "[Slack] Unauthorized {kind} click by {} - ignoring",
                c.user_id
            );
            return None;
        }
        Some(c)
    }

    /// `_refuse_other_requester`: tell only the clicker (the prompt stays pending).
    async fn refuse(&self, c: &Click, text: &str) {
        let mut p = json!({"channel": c.channel, "user": c.user_id, "text": text});
        if let Some(t) = c.message.get("thread_ts").filter(|v| py_truthy(v)) {
            p["thread_ts"] = t.clone();
        }
        if let Err(e) = self.call("chat.postEphemeral", p).await {
            warn!("[Slack] Failed to post refusal: {e}");
        }
    }

    /// `_finalize_interactive_message`: outcome in a context block, buttons dropped.
    async fn finalize(
        &self,
        c: &Click,
        original: &str,
        decision: &str,
        placeholder: &str,
        label: &str,
        sanitize: bool,
    ) {
        let original = if original.is_empty() {
            placeholder
        } else {
            original
        };
        let blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": original}}),
            json!({"type": "context", "elements": [{"type": "mrkdwn", "text": decision}]}),
        ];
        let blocks = if sanitize {
            blocks::sanitize_blocks(blocks)
        } else {
            blocks
        };
        if let Err(e) = self
            .call(
                "chat.update",
                json!({"channel": c.channel, "ts": c.msg_ts, "text": decision, "blocks": blocks}),
            )
            .await
        {
            warn!("[Slack] Failed to update {label} message: {e}");
        }
    }

    /// `_handle_approval_action`.
    async fn on_approval(&self, c: Click) {
        let choice = match c.action_id.as_str() {
            "hermes_approve_once" => "once",
            "hermes_approve_session" => "session",
            "hermes_approve_always" => "always",
            _ => "deny",
        };
        // Double-click guard: the entry is taken before resolving.
        let Some(entry) = self.st.lock().unwrap().ix.approvals.remove(&c.msg_ts) else {
            return;
        };
        let reply = interact(
            self.sink(),
            Interaction::Approval {
                request_id: entry.0.clone(),
                session_key: c.value.clone(),
                choice: choice.to_string(),
                actor_id: c.user_id.clone(),
                user_name: c.user_name.clone(),
            },
        )
        .await;
        if let Some(r) = reply.refusal {
            self.st
                .lock()
                .unwrap()
                .ix
                .approvals
                .insert(c.msg_ts.clone(), entry);
            return self.refuse(&c, &r).await;
        }
        info!(
            "Slack button resolved {} approval(s) for session {} (choice={choice}, user={})",
            reply.resolved, c.value, c.user_id
        );
        let decision = if reply.resolved > 0 {
            self.t(
                &format!("platform.slack.approval.resolved_{choice}"),
                &[("user", &c.user_name)],
            )
        } else {
            self.t("platform.shared.approval_expired", &[])
        };
        let original = section_text(&c.message, Some(SECTION_CAP)).replace(&entry.1, "");
        self.finalize(
            &c,
            &original,
            &decision,
            "Command approval request",
            "approval",
            true,
        )
        .await;
    }

    /// `_handle_slash_confirm_action`.
    async fn on_confirm(&self, c: Click) {
        let Some((session_key, confirm_id)) = c.value.split_once('|') else {
            warn!("[Slack] Malformed slash-confirm value: {}", c.value);
            return;
        };
        let (choice, key) = match c.action_id.as_str() {
            "hermes_confirm_once" => ("once", "platform.slack.approval.resolved_once"),
            "hermes_confirm_always" => ("always", "platform.slack.confirm.resolved_always"),
            _ => ("cancel", "platform.slack.confirm.resolved_cancel"),
        };
        let reply = interact(
            self.sink(),
            Interaction::SlashConfirm {
                confirm_id: confirm_id.to_string(),
                choice: choice.to_string(),
                actor_id: c.user_id.clone(),
                user_name: c.user_name.clone(),
            },
        )
        .await;
        if let Some(r) = reply.refusal {
            return self.refuse(&c, &r).await;
        }
        let decision = self.t(key, &[("user", &c.user_name)]);
        self.finalize(
            &c,
            &section_text(&c.message, Some(SECTION_CAP)),
            &decision,
            "Confirmation prompt",
            "slash-confirm",
            true,
        )
        .await;
        if let Some(text) = reply.text.filter(|t| !t.is_empty()) {
            let thread = c
                .message
                .get("thread_ts")
                .filter(|v| py_truthy(v))
                .map(|v| str_any(Some(v)))
                .unwrap_or_else(|| c.msg_ts.clone());
            let mut p = json!({"channel": c.channel, "text": text});
            if !thread.is_empty() {
                p["thread_ts"] = json!(thread);
            }
            if let Err(e) = self.call("chat.postMessage", p).await {
                error!("Failed to resolve slash-confirm from Slack button: {e}");
                return;
            }
        }
        info!(
            "Slack button resolved slash-confirm for session {session_key} (choice={choice}, user={})",
            c.user_id
        );
    }

    /// `_handle_clarify_action`: a choice resolves; "Other" switches the prompt to typed text.
    async fn on_clarify(&self, c: Click) {
        let Some((clarify_id, token)) = c.value.split_once('|') else {
            warn!("[Slack] Malformed clarify value: {}", c.value);
            return;
        };
        let Some(choices) = self.st.lock().unwrap().ix.clarify.remove(&c.msg_ts) else {
            return;
        };
        let original = section_text(&c.message, None);
        let expired = self.t("platform.slack.clarify.expired", &[("user", &c.user_name)]);
        let other = c.action_id == "hermes_clarify_other" || token == "other";
        let index = if other {
            None
        } else {
            match token.parse::<usize>() {
                Ok(i) => Some(i),
                Err(_) => {
                    warn!("[Slack] Invalid clarify choice token: {token}");
                    return;
                }
            }
        };
        let reply = interact(
            self.sink(),
            Interaction::Clarify {
                clarify_id: clarify_id.to_string(),
                response: None,
                index,
                actor_id: c.user_id.clone(),
                user_name: c.user_name.clone(),
            },
        )
        .await;
        if let Some(r) = reply.refusal {
            self.st
                .lock()
                .unwrap()
                .ix
                .clarify
                .insert(c.msg_ts.clone(), choices);
            return self.refuse(&c, &r).await;
        }
        let decision = match index {
            _ if reply.resolved == 0 => {
                if index.is_some() {
                    warn!(
                        "[Slack] clarify resolve returned False (id={clarify_id}) — expired/reset"
                    );
                }
                expired
            }
            None => self.t("platform.slack.clarify.awaiting", &[("user", &c.user_name)]),
            Some(i) => {
                info!(
                    "Slack button resolved clarify (id={clarify_id}, choice_index={i}, user={})",
                    c.user_id
                );
                let choice = reply
                    .text
                    .or_else(|| choices.get(i).cloned())
                    .unwrap_or_else(|| {
                        self.t(
                            "platform.slack.clarify.choice_n",
                            &[("n", &(i + 1).to_string())],
                        )
                    });
                self.t(
                    "platform.slack.clarify.resolved",
                    &[("user", &c.user_name), ("choice", &choice)],
                )
            }
        };
        self.finalize(&c, &original, &decision, "Clarification", "clarify", false)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_thread_prefers_thread_ts_over_message_ts_at_any_depth() {
        assert_eq!(slash_thread_id(&json!({"channel_id": "C1"})), None);
        assert_eq!(
            slash_thread_id(&json!({"message_ts": "1.0", "container": {"thread_ts": "2.0"}}))
                .as_deref(),
            Some("2.0")
        );
        assert_eq!(
            slash_thread_id(&json!({"message": {"message_ts": "3.0"}})).as_deref(),
            Some("3.0")
        );
    }

    #[test]
    fn long_clarify_choices_are_numbered_and_short_ones_are_not() {
        let short = vec!["yes".to_string(), "no".to_string()];
        assert_eq!(
            clarify_text("❓ q", &short, 3000, 48),
            ("❓ q".into(), false)
        );
        let long = vec![
            format!("{} alpha", "x".repeat(60)),
            format!("{} beta", "x".repeat(60)),
        ];
        let (body, numbered) = clarify_text("❓ q", &long, 3000, 48);
        assert!(numbered);
        assert_eq!(body, format!("❓ q\n\n1. {}\n2. {}", long[0], long[1]));
        // Squeezed lists keep the options distinguishable.
        let (body, _) = clarify_text("❓ q", &long, 60, 48);
        let lines: Vec<&str> = body.lines().skip(2).collect();
        assert_eq!(lines.len(), 2);
        assert_ne!(lines[0], lines[1]);
        assert!(char_len(&body) <= 60, "{body}");
    }
}
