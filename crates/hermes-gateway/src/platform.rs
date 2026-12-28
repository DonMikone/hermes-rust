//! Platform adapter boundary (upstream `gateway/platforms/base.py`): the wire types an adapter
//! hands the gateway and the one trait `hermes-platforms` implements per chat platform.
//!
//! The gateway never speaks a platform protocol; an adapter never touches sessions, the store or
//! the agent. Adapters are built by `hermes_platforms::build_adapters` and passed by value to
//! [`crate::runner::run_gateway`], so there is no dependency cycle.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::pin::Pin;

pub use crate::chunking::{char_len, custom_unit_to_cp, fit_prefix, truncate_message, utf16_len};
pub use crate::media::{extract_images, extract_local_files, extract_media};
pub use crate::session::SessionSource;

/// Boxed `Send` future (adapters live behind `Arc<dyn PlatformAdapter>`).
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Upstream metadata dict (`thread_id`, `notify`, reply anchors, …).
pub type Metadata = Map<String, Value>;

/// Upstream `MessageType` (`gateway/platforms/base.py`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageType {
    #[default]
    Text,
    Location,
    Photo,
    Video,
    Audio,
    Voice,
    Document,
    Sticker,
    Command,
}

/// One inbound message (upstream `MessageEvent`).
#[derive(Clone, Debug, Default)]
pub struct MessageEvent {
    pub text: String,
    pub message_type: MessageType,
    pub source: SessionSource,
    pub message_id: Option<String>,
    pub platform_update_id: Option<i64>,
    /// Local cached paths (or URLs) of attached media.
    pub media_urls: Vec<String>,
    pub media_types: Vec<String>,
    pub reply_to_message_id: Option<String>,
    pub reply_to_text: Option<String>,
    pub reply_to_author_id: Option<String>,
    pub reply_to_author_name: Option<String>,
    pub reply_to_is_own_message: bool,
    pub channel_prompt: Option<String>,
    pub auto_skill: Vec<String>,
    /// Synthetic event raised by Hermes itself (bypasses authorization).
    pub internal: bool,
    pub reply_expected: Option<bool>,
    pub edit_revision: Option<String>,
    pub metadata: Metadata,
}

impl MessageEvent {
    /// `/cmd args` → `Some("cmd")` (lowercased, bot suffix `@name` stripped), upstream `get_command`.
    pub fn command(&self) -> Option<String> {
        let t = self.text.trim_start();
        let rest = t.strip_prefix('/')?;
        let word = rest.split_whitespace().next()?;
        let word = word.split('@').next().unwrap_or(word);
        if word.is_empty() || word.contains('/') {
            return None;
        }
        Some(word.to_lowercase())
    }

    /// Text after the command word (upstream `get_command_args`).
    pub fn command_args(&self) -> String {
        if self.command().is_none() {
            return self.text.clone();
        }
        let t = self.text.trim_start();
        match t.find(char::is_whitespace) {
            Some(i) => t[i..].trim().to_string(),
            None => String::new(),
        }
    }
}

/// Upstream `SendResult`.
#[derive(Clone, Debug, Default)]
pub struct SendResult {
    pub success: bool,
    pub message_id: Option<String>,
    pub error: Option<String>,
    pub retryable: bool,
    pub retry_after: Option<f64>,
    pub continuation_message_ids: Vec<String>,
    /// One of [`SEND_ERROR_KINDS`].
    pub error_kind: Option<&'static str>,
    pub partial_overflow: bool,
}

impl SendResult {
    /// Successful send of `message_id`.
    pub fn ok(message_id: Option<String>) -> Self {
        SendResult {
            success: true,
            message_id,
            ..Default::default()
        }
    }

    /// Failed send; the error kind is classified from the text.
    pub fn err(error: impl Into<String>) -> Self {
        let error = error.into();
        let kind = classify_send_error(&error);
        SendResult {
            success: false,
            retryable: kind == "transient" || kind == "rate_limited",
            error_kind: Some(kind),
            error: Some(error),
            ..Default::default()
        }
    }

    /// The optional capability is not implemented by this adapter.
    pub fn unsupported() -> Self {
        SendResult {
            success: false,
            error: Some("not supported".into()),
            ..Default::default()
        }
    }
}

/// Upstream `SEND_ERROR_KINDS`.
pub const SEND_ERROR_KINDS: &[&str] = &[
    "too_long",
    "bad_format",
    "forbidden",
    "not_found",
    "rate_limited",
    "transient",
    "unknown",
];

/// Upstream `_RETRYABLE_ERROR_PATTERNS` (`base.py`).
const RETRYABLE_ERROR_PATTERNS: &[&str] = &[
    "connecterror",
    "connectionerror",
    "connectionreset",
    "connectionrefused",
    "connecttimeout",
    "network",
    "broken pipe",
    "remotedisconnected",
    "eoferror",
];
const CHAT_LEVEL_NOT_FOUND: &[&str] = &["chat not found"];
const SUBCHAT_NOT_FOUND: &[&str] = &[
    "message to edit not found",
    "message to reply not found",
    "thread not found",
    "topic_deleted",
    "message_id_invalid",
];

fn any_in(blob: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| blob.contains(n))
}

/// Map a send error string to a [`SEND_ERROR_KINDS`] value (upstream `classify_send_error`,
/// first match wins; unrecognized → `unknown`).
pub fn classify_send_error(error_text: &str) -> &'static str {
    let b = error_text.to_lowercase();
    if any_in(&b, &["message_too_long", "too long", "message is too long"]) {
        return "too_long";
    }
    if any_in(
        &b,
        &[
            "can't parse entities",
            "cant parse entities",
            "can't find end",
            "unsupported start tag",
        ],
    ) || (b.contains("entity") && b.contains("parse"))
        || (b.contains("bad request") && b.contains("entit"))
    {
        return "bad_format";
    }
    if any_in(
        &b,
        &[
            "forbidden",
            "bot was blocked",
            "blocked by the user",
            "user is deactivated",
            "not enough rights",
            "have no rights",
            "not a member",
        ],
    ) {
        return "forbidden";
    }
    if any_in(&b, CHAT_LEVEL_NOT_FOUND) || any_in(&b, SUBCHAT_NOT_FOUND) {
        return "not_found";
    }
    if any_in(
        &b,
        &["flood", "too many requests", "retry after", "rate limit"],
    ) {
        return "rate_limited";
    }
    if any_in(&b, RETRYABLE_ERROR_PATTERNS) {
        return "transient";
    }
    "unknown"
}

/// A `not_found` failure that means the whole chat is gone (sub-chat markers win).
pub fn is_chat_level_not_found(error_text: &str) -> bool {
    let b = error_text.to_lowercase();
    !any_in(&b, SUBCHAT_NOT_FOUND) && any_in(&b, CHAT_LEVEL_NOT_FOUND)
}

/// Upstream `ExecApprovalPrompt`: one approval card.
#[derive(Clone, Debug, Default)]
pub struct ExecApprovalPrompt {
    pub chat_id: String,
    pub session_key: String,
    /// Rendered card text (header, command, reason).
    pub text: String,
    /// `(label, choice, style)`; choice ∈ `once|session|always|deny`.
    pub actions: Vec<(String, String, String)>,
    pub command: String,
    pub description: String,
    pub smart_denied: bool,
    pub request_id: Option<String>,
    /// Seconds until the approval times out (`approvals.timeout`).
    pub timeout_secs: u64,
    pub metadata: Metadata,
}

impl ExecApprovalPrompt {
    /// The choice values of the card's buttons.
    pub fn choices(&self) -> Vec<String> {
        self.actions.iter().map(|a| a.1.clone()).collect()
    }
}

/// Outgoing media kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Voice,
    Audio,
    Document,
    Animation,
}

/// Button presses and component interactions, routed back to the gateway.
#[derive(Clone, Debug)]
pub enum Interaction {
    /// `ea:{choice}:{id}`.
    Approval {
        request_id: Option<String>,
        session_key: String,
        choice: String,
        actor_id: String,
        user_name: String,
    },
    /// `sc:{choice}:{id}`.
    SlashConfirm {
        confirm_id: String,
        choice: String,
        actor_id: String,
        user_name: String,
    },
    /// `cl:{id}:{idx|other|…}`; `response: None` with no index = "Other" (await typed text).
    Clarify {
        clarify_id: String,
        response: Option<String>,
        index: Option<usize>,
        actor_id: String,
        user_name: String,
    },
}

/// The gateway's answer to an [`Interaction`].
#[derive(Debug, Default, Clone)]
pub struct InteractionReply {
    /// Resolved prompt count (approval card) or 1 when a clarify/slash confirm was accepted;
    /// 0 renders "expired".
    pub resolved: usize,
    /// Refusal text when the tapper may not decide (approvers allowlist).
    pub refusal: Option<String>,
    /// Slash-confirm handler result to send as a follow-up.
    pub text: Option<String>,
}

/// What an adapter feeds into the gateway. A dropped reply sender counts as `resolved: 0`.
#[derive(Debug)]
// Messages dominate the channel; boxing them would add an allocation per inbound message.
#[allow(clippy::large_enum_variant)]
pub enum Inbound {
    Message(MessageEvent),
    Interaction(Interaction, tokio::sync::oneshot::Sender<InteractionReply>),
}

/// Channel the adapter's receive loop pushes into.
pub type InboundSink = tokio::sync::mpsc::UnboundedSender<Inbound>;

/// Upstream `ProcessingOutcome` (reaction lifecycle).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessingOutcome {
    Success,
    Failure,
    Cancelled,
}

/// One chat platform. Only identity, connect/disconnect, `send` and `send_media` are required;
/// every other capability defaults to "not supported" / no-op, as upstream's base class.
pub trait PlatformAdapter: Send + Sync + 'static {
    /// `telegram` | `discord` | `webhook`.
    fn name(&self) -> &'static str;
    /// Per-message limit in [`PlatformAdapter::len_fn`] units.
    fn max_message_length(&self) -> usize;
    /// Length measure for limits (Telegram: UTF-16 units).
    fn len_fn(&self) -> fn(&str) -> usize {
        char_len
    }
    /// Acquire token locks and spawn the receive loop feeding `sink`.
    fn connect(&self, sink: InboundSink, is_reconnect: bool) -> BoxFut<'_, anyhow::Result<()>>;
    fn disconnect(&self) -> BoxFut<'_, ()>;
    /// Send text (formats and splits internally like upstream).
    fn send<'a>(
        &'a self,
        chat_id: &'a str,
        content: &'a str,
        reply_to: Option<&'a str>,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult>;
    fn send_media<'a>(
        &'a self,
        chat_id: &'a str,
        kind: MediaKind,
        path_or_url: &'a str,
        caption: Option<&'a str>,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult>;
    fn edit_message<'a>(
        &'a self,
        _chat_id: &'a str,
        _message_id: &'a str,
        _content: &'a str,
        _finalize: bool,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async { SendResult::unsupported() })
    }
    fn delete_message<'a>(&'a self, _chat_id: &'a str, _message_id: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }
    fn send_typing<'a>(&'a self, _chat_id: &'a str, _meta: &'a Metadata) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
    /// Button card; unsupported → the gateway sends the text prompt instead.
    fn send_exec_approval_prompt<'a>(
        &'a self,
        _p: &'a ExecApprovalPrompt,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async { SendResult::unsupported() })
    }
    #[allow(clippy::too_many_arguments)]
    fn send_slash_confirm<'a>(
        &'a self,
        _chat_id: &'a str,
        _title: &'a str,
        _message: &'a str,
        _session_key: &'a str,
        _confirm_id: &'a str,
        _meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async { SendResult::unsupported() })
    }
    /// Clarify cards of this platform can also be answered by a typed message.
    fn clarify_takes_text(&self) -> bool {
        false
    }
    #[allow(clippy::too_many_arguments)]
    fn send_clarify<'a>(
        &'a self,
        _chat_id: &'a str,
        _question: &'a str,
        _choices: &'a [String],
        _clarify_id: &'a str,
        _session_key: &'a str,
        _meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async { SendResult::unsupported() })
    }
    fn supports_draft_streaming(&self, _chat_type: &str) -> bool {
        false
    }
    fn send_draft<'a>(
        &'a self,
        _chat_id: &'a str,
        _draft_id: i64,
        _content: &'a str,
        _meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async { SendResult::unsupported() })
    }
    fn create_handoff_thread<'a>(
        &'a self,
        _parent_chat_id: &'a str,
        _name: &'a str,
    ) -> BoxFut<'a, Option<String>> {
        Box::pin(async { None })
    }
    /// `(name, description, args_hint)`; an empty hint = no argument.
    fn sync_commands<'a>(
        &'a self,
        _cmds: &'a [(String, String, String)],
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn on_processing_start<'a>(&'a self, _ev: &'a MessageEvent) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
    /// A turn stops to wait for an answer to a prompt (`false`) or goes on (`true`).
    fn on_working<'a>(&'a self, _ev: &'a MessageEvent, _working: bool) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
    fn on_processing_complete<'a>(
        &'a self,
        _ev: &'a MessageEvent,
        _outcome: ProcessingOutcome,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_send_error_first_match_wins() {
        assert_eq!(
            classify_send_error("Bad Request: message is too long"),
            "too_long"
        );
        assert_eq!(
            classify_send_error("Bad Request: can't parse entities: x"),
            "bad_format"
        );
        assert_eq!(
            classify_send_error("Forbidden: bot was blocked by the user"),
            "forbidden"
        );
        assert_eq!(
            classify_send_error("Bad Request: chat not found"),
            "not_found"
        );
        assert_eq!(
            classify_send_error("Too Many Requests: retry after 5"),
            "rate_limited"
        );
        assert_eq!(classify_send_error("ConnectError: boom"), "transient");
        assert_eq!(classify_send_error("weird"), "unknown");
    }

    #[test]
    fn chat_level_not_found_loses_to_subchat_marker() {
        assert!(is_chat_level_not_found("Bad Request: chat not found"));
        assert!(!is_chat_level_not_found(
            "chat not found; message thread not found"
        ));
        assert!(!is_chat_level_not_found(
            "Bad Request: message to edit not found"
        ));
    }

    #[test]
    fn command_parsing_strips_bot_suffix() {
        let ev = MessageEvent {
            text: "/Approve@hermes_bot session".into(),
            ..Default::default()
        };
        assert_eq!(ev.command().as_deref(), Some("approve"));
        assert_eq!(ev.command_args(), "session");
        let ev = MessageEvent {
            text: "/tmp/file.txt".into(),
            ..Default::default()
        };
        assert_eq!(ev.command(), None);
    }
}
