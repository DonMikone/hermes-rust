//! Telegram Bot API adapter (`plugins/platforms/telegram/adapter.py`): long polling or a webhook
//! server, MarkdownV2 replies with plain fallback, split + entity carry, edits for streaming,
//! drafts in DMs, media in/out, inline-keyboard approval/confirm/clarify cards, forum topics,
//! command menu, update receipts.
//!
//! ponytail: not ported (each is a self-contained upstream module, upgrade path = port it):
//! Bot API 10.1 rich messages (opt-in `extra.rich_messages`, default off), Hermes DM-topic lanes
//! (`dm_topics`), observe-unmentioned group context, album/text burst debounce (base batching is
//! the gateway's), sticker vision (animated/static stickers become the upstream placeholder
//! text), vault codes, gmail triage, model/choice pickers, polling stall watchdog/heartbeat,
//! fallback IPs / DoH, status indicator, reconnect hold-queue.

pub mod api;
pub mod chunking;
pub mod latex;
pub mod markdown;

use crate::format::py_strip;
use crate::util::{Settings, SleepFn, Stop, now_secs, py_float, tokio_sleep};
use api::{BotApi, TgError, bot_api_urls};
use chunking::{
    separate_chunk_indicator_from_fence, split_formatted_mdv2, split_raw_carrying_emphasis,
};
use hermes_gateway::config::GatewayConfig;
use hermes_gateway::platform::{
    BoxFut, ExecApprovalPrompt, Inbound, InboundSink, Interaction, InteractionReply, MediaKind,
    MessageEvent, MessageType, Metadata, PlatformAdapter, ProcessingOutcome, SendResult,
    SessionSource, truncate_message, utf16_len,
};
use markdown::{strip_mdv2, to_markdown_v2};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

pub const MAX_MESSAGE_LENGTH: usize = 4096;
/// A reply needing more messages goes out as one `.md` file instead.
pub const MAX_SPLIT_MESSAGES: usize = 8;
pub const REPLY_FILE_MAX_BYTES: usize = 45 * 1024 * 1024;
const CAPTION_LIMIT: usize = 1024;
const TOAST_LIMIT: usize = 200;
const BOT_COMMAND_DESCRIPTION_LIMIT: usize = 256;
const FLOOD_INLINE_WAIT_CAP: f64 = 5.0;
const FLOOD_WINDOW_MAX: f64 = 900.0;
const CHAT_OUTBOUND_BUDGET: Duration = Duration::from_secs(1);
const TEXT_SEND_DEADLINE: Duration = Duration::from_secs(30);
const MEDIA_SEND_DEADLINE: Duration = Duration::from_secs(300);
const GENERAL_TOPIC_THREAD_ID: &str = "1";
const RECEIPT_TTL_SECONDS: f64 = 24.0 * 60.0 * 60.0;
const SEEN_CAP: usize = 4096;
const DEFAULT_MAX_CONCURRENT_UPDATES: usize = 32;
const POLL_TIMEOUT_SECS: u64 = 30;
/// PTB `Update.ALL_TYPES` (22.x).
const ALL_UPDATE_TYPES: &[&str] = &[
    "message",
    "edited_message",
    "channel_post",
    "edited_channel_post",
    "business_connection",
    "business_message",
    "edited_business_message",
    "deleted_business_messages",
    "message_reaction",
    "message_reaction_count",
    "inline_query",
    "chosen_inline_result",
    "callback_query",
    "shipping_query",
    "pre_checkout_query",
    "purchased_paid_media",
    "poll",
    "poll_answer",
    "my_chat_member",
    "chat_member",
    "chat_join_request",
    "chat_boost",
    "removed_chat_boost",
];
const IMAGE_EXTS: &[&str] = &[".jpg", ".jpeg", ".png", ".webp", ".gif"];
const VIDEO_EXTS: &[&str] = &[".mp4", ".mov", ".avi", ".mkv", ".webm", ".3gp"];
const VOICE_EXTS: &[&str] = &[".ogg", ".opus"];
const SEND_AUDIO_EXTS: &[&str] = &[".mp3", ".m4a"];
const TEXT_INJECT_EXTS: &[&str] = &[
    ".txt", ".md", ".csv", ".json", ".log", ".yaml", ".yml", ".xml", ".ini", ".toml", ".py", ".js",
    ".ts", ".sh",
];
const MAX_TEXT_INJECT_BYTES: usize = 100 * 1024;

/// Test seams; production uses the defaults.
#[derive(Clone)]
pub struct TelegramOptions {
    pub sleep: SleepFn,
    /// Override the Bot API root (tests point it at a fake server).
    pub base_url: Option<String>,
}

impl Default for TelegramOptions {
    fn default() -> Self {
        TelegramOptions {
            sleep: tokio_sleep(),
            base_url: None,
        }
    }
}

#[derive(Default)]
struct State {
    bot_id: i64,
    bot_username: String,
    next_prompt_id: u64,
    /// approval id → (session_key, request_id, sent HTML).
    approvals: HashMap<u64, (String, Option<String>)>,
    slash_confirm: HashMap<String, String>,
    clarify: HashMap<String, (String, Option<i64>)>,
    /// message id → HTML body of a card we sent (for `edit_keeping_prompt`).
    card_html: HashMap<i64, String>,
    flood_until: HashMap<String, Instant>,
    slot_until: HashMap<String, Instant>,
    last_overflow_preview: HashMap<(String, String), String>,
    seen: HashMap<String, f64>,
    seen_order: VecDeque<String>,
    inflight: HashSet<String>,
    menu: Vec<(String, String)>,
    forum_registered: HashSet<i64>,
    webhook_mode: bool,
    lock_held: bool,
}

pub struct TelegramAdapter {
    inner: Arc<Inner>,
}

struct Inner {
    home: PathBuf,
    lang: String,
    s: Settings,
    token: String,
    api: BotApi,
    sleep: SleepFn,
    reply_to_mode: String,
    disable_link_previews: bool,
    notifications_all: bool,
    typing_indicator: bool,
    anchor_multipart_replies: bool,
    max_doc_bytes: u64,
    st: Mutex<State>,
    stop: Stop,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    sink: Mutex<Option<InboundSink>>,
    connected: AtomicBool,
    chat_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    lanes: Mutex<HashMap<(i64, Option<String>), tokio::sync::mpsc::UnboundedSender<Value>>>,
    workers: Arc<tokio::sync::Semaphore>,
}

/// `(message_thread_id)` for a send: General (`1`) and none omit it.
fn message_thread_id_for_send(thread_id: Option<&str>) -> Option<i64> {
    match thread_id {
        None | Some("") | Some(GENERAL_TOPIC_THREAD_ID) => None,
        Some(t) => t.parse().ok(),
    }
}

fn metadata_thread_id(meta: &Metadata) -> Option<String> {
    meta.get("thread_id")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| meta.get("message_thread_id").filter(|v| !v.is_null()))
        .map(crate::util::scalar_str)
}

/// Numeric chat ids as numbers, `@username` as a string (`normalize_telegram_chat_id`).
fn chat_id_value(chat_id: &str) -> Value {
    let t = chat_id.trim();
    t.parse::<i64>()
        .map_or_else(|_| Value::String(t.to_string()), Value::from)
}

fn flood_cap_result(wait: f64) -> SendResult {
    SendResult {
        success: false,
        error: Some(format!("flood_control:{}", py_float(wait))),
        retry_after: Some(wait),
        error_kind: Some("rate_limited"),
        ..Default::default()
    }
}

/// `is_visually_empty`: no glyph besides whitespace and invisible code points.
fn is_visually_empty(text: &str) -> bool {
    !text.chars().any(|c| {
        !crate::format::py_isspace(c)
            && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2064}' | '\u{feff}' | '\u{00ad}' | '\u{180e}')
    })
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Text of a UTF-16 entity span (`_telegram_entity_text`).
fn entity_text(source: &str, offset: i64, length: i64) -> Option<String> {
    if offset < 0 || length <= 0 {
        return None;
    }
    let units: Vec<u16> = source.encode_utf16().collect();
    let (s, e) = (offset as usize, (offset + length) as usize);
    units
        .get(s..e.min(units.len()))
        .and_then(|u| String::from_utf16(u).ok())
}

fn ext_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

impl TelegramAdapter {
    /// Adapter for `platforms.telegram`; `None` without a token.
    pub fn new(
        home: &Path,
        lang: &str,
        gw: Arc<GatewayConfig>,
        opts: TelegramOptions,
    ) -> Option<Self> {
        let pc = gw.platforms.get("telegram")?.clone();
        let token = pc
            .token
            .clone()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())?;
        let s = Settings { gw, pc };
        let extra = s.extra().clone();
        let base = opts.base_url.clone().or_else(|| {
            extra
                .get("base_url")
                .and_then(Value::as_str)
                .map(String::from)
        });
        let (base_url, file_url) = bot_api_urls(
            base.as_deref(),
            extra.get("base_file_url").and_then(Value::as_str),
        );
        let http = reqwest::Client::builder().build().ok()?;
        let api = BotApi::new(
            http,
            &base_url,
            &file_url,
            &token,
            s.flag("local_mode", "", false),
        );
        let notifications = s
            .env("HERMES_TELEGRAM_NOTIFICATIONS")
            .unwrap_or_else(|| {
                s.extra()
                    .get("notifications")
                    .map(crate::util::scalar_str)
                    .unwrap_or_default()
            })
            .trim()
            .to_lowercase();
        let max_concurrent = extra
            .get("max_concurrent_updates")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .filter(|n| *n >= 1)
            .map_or(DEFAULT_MAX_CONCURRENT_UPDATES, |n| n as usize);
        let reply_to_mode = match s.pc.reply_to_mode.trim().to_lowercase().as_str() {
            "" => "first".to_string(),
            m => m.to_string(),
        };
        Some(TelegramAdapter {
            inner: Arc::new(Inner {
                home: home.to_path_buf(),
                lang: lang.to_string(),
                reply_to_mode,
                disable_link_previews: s.flag("disable_link_previews", "", false),
                notifications_all: notifications == "all",
                typing_indicator: s.pc.typing_indicator,
                anchor_multipart_replies: s.flag("anchor_multipart_replies", "", true),
                max_doc_bytes: if base.is_some() {
                    2 * 1024 * 1024 * 1024
                } else {
                    20 * 1024 * 1024
                },
                token,
                api,
                sleep: opts.sleep,
                s,
                st: Mutex::new(State {
                    next_prompt_id: seed_prompt_id(),
                    ..Default::default()
                }),
                stop: Stop::new(),
                tasks: Mutex::new(Vec::new()),
                sink: Mutex::new(None),
                connected: AtomicBool::new(false),
                chat_locks: Mutex::new(HashMap::new()),
                lanes: Mutex::new(HashMap::new()),
                workers: Arc::new(tokio::sync::Semaphore::new(max_concurrent)),
            }),
        })
    }
}

/// Prompt ids start at a random point so a card left from before a restart never answers a new one.
fn seed_prompt_id() -> u64 {
    let b = uuid::Uuid::new_v4();
    let n = u64::from_le_bytes(b.as_bytes()[..8].try_into().unwrap());
    n % 1_000_000_000_000 + 1
}

impl Inner {
    fn t(&self, key: &str, args: &[(&str, &str)]) -> String {
        hermes_core::i18n::t(&self.home, &self.lang, key, args)
    }

    fn sink(&self) -> Option<InboundSink> {
        self.sink.lock().unwrap().clone()
    }

    fn link_preview(&self, p: &mut Map<String, Value>) {
        if self.disable_link_previews {
            p.insert("link_preview_options".into(), json!({"is_disabled": true}));
        }
    }

    /// "important" mode silences everything but final replies and approval prompts.
    fn notification(&self, meta: &Metadata, p: &mut Map<String, Value>) {
        let loud = meta.get("notify").is_some_and(crate::util::truthy_value)
            || meta
                .get("is_approval_prompt")
                .is_some_and(crate::util::truthy_value);
        if !self.notifications_all && !loud {
            p.insert("disable_notification".into(), Value::Bool(true));
        }
    }

    fn chat_lock(&self, chat_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let key = chat_id_value(chat_id).to_string();
        self.chat_locks
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .clone()
    }

    fn flood_remaining(&self, chat_id: &str) -> Option<f64> {
        let key = chat_id_value(chat_id).to_string();
        let mut st = self.st.lock().unwrap();
        let until = *st.flood_until.get(&key)?;
        let now = Instant::now();
        if until > now {
            return Some((until - now).as_secs_f64());
        }
        st.flood_until.remove(&key);
        None
    }

    fn record_flood(&self, chat_id: &str, wait: f64) -> SendResult {
        let key = chat_id_value(chat_id).to_string();
        let window = Duration::from_secs_f64(wait.clamp(1.0, FLOOD_WINDOW_MAX));
        self.st
            .lock()
            .unwrap()
            .flood_until
            .insert(key, Instant::now() + window);
        flood_cap_result(wait)
    }

    fn slot_remaining(&self, chat_id: &str) -> Duration {
        let key = chat_id_value(chat_id).to_string();
        let mut st = self.st.lock().unwrap();
        match st.slot_until.get(&key).copied() {
            Some(u) if u > Instant::now() => u - Instant::now(),
            Some(_) => {
                st.slot_until.remove(&key);
                Duration::ZERO
            }
            None => Duration::ZERO,
        }
    }

    fn hold_slot(&self, chat_id: &str) {
        let key = chat_id_value(chat_id).to_string();
        self.st
            .lock()
            .unwrap()
            .slot_until
            .insert(key, Instant::now() + CHAT_OUTBOUND_BUDGET);
    }

    fn should_thread_reply(&self, reply_to: Option<&str>, index: usize) -> bool {
        match (reply_to, self.reply_to_mode.as_str()) {
            (None, _) | (_, "off") => false,
            (_, "all") => true,
            _ => index == 0,
        }
    }

    /// One `sendMessage` chunk: MarkdownV2, plain on a parse refusal; thread-not-found retries
    /// once on the same thread then without it; a deleted reply anchor is dropped; short flood
    /// waits retry inline (3 attempts), long ones fail closed into the per-chat window.
    async fn send_chunk(
        &self,
        chat_id: &str,
        chunk: &str,
        reply_to_id: Option<i64>,
        thread_id: &mut Option<i64>,
        meta: &Metadata,
    ) -> Result<Value, Result<SendResult, TgError>> {
        let mut reply_to_id = reply_to_id;
        let mut retried_thread = false;
        let mut attempt = 0;
        loop {
            let mut base = Map::new();
            base.insert("chat_id".into(), chat_id_value(chat_id));
            if let Some(r) = reply_to_id {
                base.insert("reply_to_message_id".into(), r.into());
            }
            if let Some(t) = *thread_id {
                base.insert("message_thread_id".into(), t.into());
            }
            if let Some(d) = meta
                .get("direct_messages_topic_id")
                .filter(|v| !v.is_null())
            {
                base.insert("direct_messages_topic_id".into(), d.clone());
            }
            self.link_preview(&mut base);
            self.notification(meta, &mut base);
            let mut p = base.clone();
            p.insert("text".into(), chunk.into());
            p.insert("parse_mode".into(), "MarkdownV2".into());
            let mut res = self
                .api
                .call("sendMessage", &Value::Object(p), TEXT_SEND_DEADLINE)
                .await;
            if let Err(e) = &res {
                if e.is_entity_parse() {
                    warn!("[Telegram] MarkdownV2 parse failed, falling back to plain text: {e}");
                    let mut p = base;
                    p.insert("text".into(), strip_mdv2(chunk).into());
                    res = self
                        .api
                        .call("sendMessage", &Value::Object(p), TEXT_SEND_DEADLINE)
                        .await;
                }
            }
            let err = match res {
                Ok(v) => return Ok(v),
                Err(e) => e,
            };
            let lower = err.lower();
            if err.is_bad_request() {
                if lower.contains("thread not found") && thread_id.is_some() {
                    if !retried_thread {
                        retried_thread = true;
                        warn!(
                            "[Telegram] Thread {:?} not found, retrying once with same thread_id",
                            thread_id
                        );
                        continue;
                    }
                    warn!(
                        "[Telegram] Thread {:?} not found, retrying without message_thread_id",
                        thread_id
                    );
                    *thread_id = None;
                    continue;
                }
                if reply_to_id.is_some()
                    && (lower.contains("message to be replied not found")
                        || lower.contains("message to reply not found")
                        || lower.contains("replied message not found"))
                {
                    warn!("[Telegram] Reply target deleted, retrying without reply_to: {err}");
                    reply_to_id = None;
                    continue;
                }
                return Err(Err(err));
            }
            if err.is_flood() {
                let wait = err.retry_after().unwrap_or(1.0);
                if wait > FLOOD_INLINE_WAIT_CAP || attempt >= 2 {
                    return Err(Ok(self.record_flood(chat_id, wait)));
                }
                warn!(
                    "[Telegram] Telegram flood control on send (attempt {}/3), retrying in {wait:.1}s",
                    attempt + 1
                );
                (self.sleep)(Duration::from_secs_f64(wait)).await;
                attempt += 1;
                continue;
            }
            if matches!(err, TgError::Network(_)) && attempt < 2 {
                let wait = 1u64 << attempt;
                warn!(
                    "[Telegram] Network error on send (attempt {}/3), retrying in {wait}s: {err}",
                    attempt + 1
                );
                (self.sleep)(Duration::from_secs(wait)).await;
                attempt += 1;
                continue;
            }
            return Err(Err(err));
        }
    }

    fn classify(err: &TgError) -> SendResult {
        let mut r = SendResult::err(err.to_string());
        // A request that left with no answer may be in the chat: never resend it.
        r.retryable = matches!(err, TgError::Network(_));
        r
    }

    async fn send_text(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        meta: &Metadata,
    ) -> SendResult {
        if !self.connected.load(Ordering::SeqCst) {
            return SendResult {
                success: false,
                error: Some("Not connected".into()),
                retryable: true,
                ..Default::default()
            };
        }
        if is_visually_empty(content) {
            return SendResult::ok(None);
        }
        let lock = self.chat_lock(chat_id);
        let _g = lock.lock().await;
        if let Some(c) = self.flood_remaining(chat_id) {
            warn!(
                "[Telegram] flood control still active for chat {chat_id} ({c:.0}s left); refusing locally"
            );
            return flood_cap_result(c);
        }
        let wait = self.slot_remaining(chat_id);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        self.hold_slot(chat_id);
        let formatted = to_markdown_v2(content);
        let chunks = split_formatted_mdv2(&formatted, MAX_MESSAGE_LENGTH, utf16_len);
        if chunks.len() > MAX_SPLIT_MESSAGES {
            return self.send_reply_file(chat_id, content, reply_to, meta).await;
        }
        let mut thread_id = message_thread_id_for_send(metadata_thread_id(meta).as_deref());
        let reply_to = if !self.anchor_multipart_replies && chunks.len() > 1 {
            None
        } else {
            reply_to
        };
        let anchor = reply_to.and_then(|r| r.parse::<i64>().ok());
        let mut delivered: Vec<String> = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let r = if self.should_thread_reply(reply_to, i) {
                anchor
            } else {
                None
            };
            match self
                .send_chunk(chat_id, chunk, r, &mut thread_id, meta)
                .await
            {
                Ok(msg) => delivered.push(
                    msg.get("message_id")
                        .map(crate::util::scalar_str)
                        .unwrap_or_default(),
                ),
                Err(res) => {
                    let mut out = match res {
                        Ok(r) => r,
                        Err(e) => Self::classify(&e),
                    };
                    if !delivered.is_empty() {
                        out.partial_overflow = true;
                        out.continuation_message_ids = delivered[1..].to_vec();
                        out.message_id = delivered.last().cloned();
                    }
                    return out;
                }
            }
        }
        SendResult {
            success: true,
            message_id: delivered.first().cloned(),
            continuation_message_ids: delivered.get(1..).unwrap_or_default().to_vec(),
            ..Default::default()
        }
    }

    /// A reply past `MAX_SPLIT_MESSAGES` goes out as one `.md` document (`hand_off_split`).
    async fn send_reply_file(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        meta: &Metadata,
    ) -> SendResult {
        let bytes = content.as_bytes();
        if bytes.len() > REPLY_FILE_MAX_BYTES {
            return SendResult::err("reply too large for a document");
        }
        self.upload(
            chat_id,
            "sendDocument",
            "document",
            bytes.to_vec(),
            "reply.md".into(),
            None,
            reply_to,
            meta,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload(
        &self,
        chat_id: &str,
        method: &str,
        field: &str,
        bytes: Vec<u8>,
        name: String,
        caption: Option<&str>,
        reply_to: Option<&str>,
        meta: &Metadata,
    ) -> SendResult {
        let mut thread_id = message_thread_id_for_send(metadata_thread_id(meta).as_deref());
        let mut attempt = 0;
        loop {
            // Parts are not Clone: the form is rebuilt per attempt.
            let mut form = reqwest::multipart::Form::new()
                .text("chat_id", chat_id.trim().to_string())
                .part(
                    field.to_string(),
                    reqwest::multipart::Part::bytes(bytes.clone()).file_name(name.clone()),
                );
            if let Some(c) = caption.filter(|c| !c.is_empty()) {
                form = form.text("caption", truncate_chars(c, CAPTION_LIMIT));
            }
            if let Some(t) = thread_id {
                form = form.text("message_thread_id", t.to_string());
            }
            if let Some(r) = reply_to.filter(|_| self.reply_to_mode != "off") {
                form = form.text("reply_to_message_id", r.to_string());
            }
            if !self.notifications_all && !meta.get("notify").is_some_and(crate::util::truthy_value)
            {
                form = form.text("disable_notification", "true");
            }
            match self.api.call_form(method, form, MEDIA_SEND_DEADLINE).await {
                Ok(msg) => {
                    return SendResult::ok(msg.get("message_id").map(crate::util::scalar_str));
                }
                Err(e)
                    if e.is_bad_request()
                        && e.lower().contains("thread not found")
                        && thread_id.is_some() =>
                {
                    thread_id = None;
                }
                Err(e) if e.is_flood() => {
                    let wait = e.retry_after().unwrap_or(1.0);
                    if wait > FLOOD_INLINE_WAIT_CAP || attempt >= 2 {
                        return self.record_flood(chat_id, wait);
                    }
                    (self.sleep)(Duration::from_secs_f64(wait)).await;
                    attempt += 1;
                }
                Err(e) => return Self::classify(&e),
            }
        }
    }

    async fn edit_text(
        &self,
        chat_id: &str,
        message_id: &str,
        text: &str,
        markdown: bool,
    ) -> Result<(), TgError> {
        let mut p = Map::new();
        p.insert("chat_id".into(), chat_id_value(chat_id));
        p.insert(
            "message_id".into(),
            message_id
                .parse::<i64>()
                .map_or_else(|_| Value::from(message_id), Value::from),
        );
        p.insert("text".into(), text.into());
        if markdown {
            p.insert("parse_mode".into(), "MarkdownV2".into());
        }
        self.link_preview(&mut p);
        self.api
            .call("editMessageText", &Value::Object(p), TEXT_SEND_DEADLINE)
            .await
            .map(|_| ())
    }

    /// MarkdownV2 edit, plain fallback on a parse error; a flood is not a formatting problem.
    async fn edit_md_or_plain(
        &self,
        chat_id: &str,
        message_id: &str,
        formatted: &str,
        plain: &str,
    ) -> Result<(), TgError> {
        match self.edit_text(chat_id, message_id, formatted, true).await {
            Ok(()) => Ok(()),
            Err(e) if e.lower().contains("not modified") => Ok(()),
            Err(e) if e.is_flood() => Err(e),
            Err(e) => {
                warn!("[Telegram] MarkdownV2 edit failed, falling back to plain text: {e}");
                self.edit_text(chat_id, message_id, plain, false).await
            }
        }
    }

    fn truncate_preview(content: &str) -> String {
        truncate_message(content, MAX_MESSAGE_LENGTH, Some(utf16_len))
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    async fn edit(
        &self,
        chat_id: &str,
        message_id: &str,
        content: &str,
        finalize: bool,
    ) -> SendResult {
        if !self.connected.load(Ordering::SeqCst) {
            return SendResult::err("Not connected");
        }
        if !finalize
            && utf16_len(content) <= MAX_MESSAGE_LENGTH
            && !self.slot_remaining(chat_id).is_zero()
        {
            return SendResult::ok(Some(message_id.to_string()));
        }
        self.hold_slot(chat_id);
        let key = (chat_id.to_string(), message_id.to_string());
        let mut content = content.to_string();
        let mut saturated = false;
        if finalize {
            self.st.lock().unwrap().last_overflow_preview.remove(&key);
        }
        if utf16_len(&content) > MAX_MESSAGE_LENGTH {
            if finalize {
                return self
                    .edit_overflow_split(chat_id, message_id, &content, true)
                    .await;
            }
            content = Self::truncate_preview(&content);
            saturated = true;
            if self.st.lock().unwrap().last_overflow_preview.get(&key) == Some(&content) {
                return SendResult::ok(Some(message_id.to_string()));
            }
        } else if !finalize {
            self.st.lock().unwrap().last_overflow_preview.remove(&key);
        }
        let formatted = to_markdown_v2(&content);
        let plain = if finalize {
            strip_mdv2(&content)
        } else {
            content.clone()
        };
        let after = |inner: &Inner| {
            if saturated {
                inner
                    .st
                    .lock()
                    .unwrap()
                    .last_overflow_preview
                    .insert(key.clone(), content.clone());
            }
        };
        match self
            .edit_md_or_plain(chat_id, message_id, &formatted, &plain)
            .await
        {
            Ok(()) => {
                after(self);
                SendResult::ok(Some(message_id.to_string()))
            }
            Err(e) => {
                let l = e.lower();
                if l.contains("not modified") {
                    return SendResult::ok(Some(message_id.to_string()));
                }
                if l.contains("message_too_long") || l.contains("too long") {
                    if finalize {
                        return self
                            .edit_overflow_split(chat_id, message_id, &content, true)
                            .await;
                    }
                    let truncated = Self::truncate_preview(&content);
                    if self.st.lock().unwrap().last_overflow_preview.get(&key) == Some(&truncated) {
                        return SendResult::ok(Some(message_id.to_string()));
                    }
                    if let Err(e) = self.edit_text(chat_id, message_id, &truncated, false).await {
                        return SendResult::err(e.to_string());
                    }
                    self.st
                        .lock()
                        .unwrap()
                        .last_overflow_preview
                        .insert(key, truncated);
                    return SendResult::ok(Some(message_id.to_string()));
                }
                if e.is_flood() {
                    let wait = e.retry_after().unwrap_or(1.0);
                    if wait > FLOOD_INLINE_WAIT_CAP {
                        warn!(
                            "[Telegram] Telegram flood control, refusing edit (retry_after {wait:.1}s > 5s inline cap)"
                        );
                        return flood_cap_result(wait);
                    }
                    (self.sleep)(Duration::from_secs_f64(wait)).await;
                    return match self
                        .edit_md_or_plain(chat_id, message_id, &formatted, &plain)
                        .await
                    {
                        Ok(()) => {
                            after(self);
                            SendResult::ok(Some(message_id.to_string()))
                        }
                        Err(re) if re.is_flood() => {
                            flood_cap_result(re.retry_after().unwrap_or(wait))
                        }
                        Err(re) => SendResult {
                            success: false,
                            error: Some(re.to_string()),
                            ..Default::default()
                        },
                    };
                }
                let transient = [
                    "connecterror",
                    "connect error",
                    "connection error",
                    "networkerror",
                    "network error",
                    "timed out",
                    "readtimeout",
                    "writetimeout",
                    "server disconnected",
                    "temporarily unavailable",
                    "temporary failure",
                ];
                if transient.iter().any(|m| l.contains(m)) {
                    return SendResult {
                        success: false,
                        error: Some(e.to_string()),
                        retryable: true,
                        ..Default::default()
                    };
                }
                SendResult {
                    success: false,
                    error: Some(e.to_string()),
                    ..Default::default()
                }
            }
        }
    }

    /// Oversized final edit: chunk 1 into `message_id`, the rest as replies to the previous chunk.
    async fn edit_overflow_split(
        &self,
        chat_id: &str,
        message_id: &str,
        content: &str,
        finalize: bool,
    ) -> SendResult {
        let fmt_len = |c: &str| utf16_len(&to_markdown_v2(c));
        let (_raw, mut chunks) = split_raw_carrying_emphasis(
            content,
            MAX_MESSAGE_LENGTH,
            utf16_len,
            if finalize {
                Some(&fmt_len as &dyn Fn(&str) -> usize)
            } else {
                None
            },
        );
        if chunks.len() <= 1 {
            chunks = vec![content.to_string()];
        }
        let first = &chunks[0];
        let res = if finalize {
            self.edit_md_or_plain(
                chat_id,
                message_id,
                &separate_chunk_indicator_from_fence(&to_markdown_v2(first)),
                &strip_mdv2(first),
            )
            .await
        } else {
            self.edit_text(chat_id, message_id, first, false).await
        };
        if let Err(e) = res {
            if !e.lower().contains("not modified") {
                return SendResult::err(e.to_string());
            }
        }
        let empty = Metadata::new();
        let mut thread_id = None;
        let mut prev = message_id.to_string();
        let mut continuation = Vec::new();
        for chunk in &chunks[1..] {
            let text = if finalize {
                separate_chunk_indicator_from_fence(&to_markdown_v2(chunk))
            } else {
                chunk.clone()
            };
            match self
                .send_chunk(chat_id, &text, prev.parse().ok(), &mut thread_id, &empty)
                .await
            {
                Ok(msg) => {
                    prev = msg
                        .get("message_id")
                        .map(crate::util::scalar_str)
                        .unwrap_or(prev);
                    continuation.push(prev.clone());
                }
                Err(r) => {
                    let flood = r.as_ref().ok().cloned();
                    return SendResult {
                        success: false,
                        message_id: Some(prev),
                        retryable: true,
                        retry_after: flood.as_ref().and_then(|f| f.retry_after),
                        error: Some(
                            flood
                                .and_then(|f| f.error)
                                .unwrap_or_else(|| "overflow_continuation_failed".into()),
                        ),
                        partial_overflow: true,
                        continuation_message_ids: continuation,
                        ..Default::default()
                    };
                }
            }
        }
        SendResult {
            success: true,
            message_id: Some(
                continuation
                    .last()
                    .cloned()
                    .unwrap_or_else(|| message_id.to_string()),
            ),
            continuation_message_ids: continuation,
            ..Default::default()
        }
    }

    fn next_prompt_id(&self) -> u64 {
        let mut st = self.st.lock().unwrap();
        st.next_prompt_id += 1;
        st.next_prompt_id
    }

    /// Control-style message (prompt/card) with topic routing and a dead-thread retry.
    async fn send_control(
        &self,
        chat_id: &str,
        text: &str,
        parse_mode: &str,
        keyboard: Option<Value>,
        meta: &Metadata,
    ) -> Result<Value, TgError> {
        let mut p = Map::new();
        p.insert("chat_id".into(), chat_id_value(chat_id));
        p.insert("text".into(), text.into());
        p.insert("parse_mode".into(), parse_mode.into());
        if let Some(k) = keyboard {
            p.insert("reply_markup".into(), k);
        }
        self.link_preview(&mut p);
        let thread = message_thread_id_for_send(metadata_thread_id(meta).as_deref());
        if let Some(t) = thread {
            p.insert("message_thread_id".into(), t.into());
        }
        match self
            .api
            .call("sendMessage", &Value::Object(p.clone()), TEXT_SEND_DEADLINE)
            .await
        {
            Err(e)
                if thread.is_some()
                    && e.is_bad_request()
                    && e.lower().contains("thread not found") =>
            {
                warn!(
                    "[Telegram] Thread {thread:?} not found for control message, retrying without message_thread_id"
                );
                p.remove("message_thread_id");
                self.api
                    .call("sendMessage", &Value::Object(p), TEXT_SEND_DEADLINE)
                    .await
            }
            other => other,
        }
    }

    async fn answer_callback(&self, query_id: &str, text: Option<&str>, alert: bool) {
        let mut p = json!({"callback_query_id": query_id});
        if let Some(t) = text {
            p["text"] = truncate_chars(t, TOAST_LIMIT).into();
            if alert {
                p["show_alert"] = true.into();
            }
        }
        if let Err(e) = self
            .api
            .call("answerCallbackQuery", &p, TEXT_SEND_DEADLINE)
            .await
        {
            debug!("[Telegram] callback answer refused: {e}");
        }
    }

    async fn edit_html(&self, chat_id: i64, message_id: i64, html: &str) {
        let p = json!({"chat_id": chat_id, "message_id": message_id, "text": html, "parse_mode": "HTML", "reply_markup": {"inline_keyboard": []}});
        if let Err(e) = self
            .api
            .call("editMessageText", &p, TEXT_SEND_DEADLINE)
            .await
        {
            debug!("[Telegram] card edit failed: {e}");
        }
    }

    /// Append the decision to the card and drop its buttons (`edit_keeping_prompt`).
    async fn edit_keeping_prompt(&self, chat_id: i64, message_id: i64, decision: &str) {
        let body = self.st.lock().unwrap().card_html.remove(&message_id);
        if let Some(body) = body.filter(|b| !b.is_empty()) {
            let p = json!({"chat_id": chat_id, "message_id": message_id, "text": format!("{body}\n\n— {}", html_escape(decision)), "parse_mode": "HTML", "reply_markup": {"inline_keyboard": []}});
            match self
                .api
                .call("editMessageText", &p, TEXT_SEND_DEADLINE)
                .await
            {
                Ok(_) => return,
                Err(TgError::Api { code: 400, .. }) => {}
                Err(_) => return,
            }
        }
        let p = json!({"chat_id": chat_id, "message_id": message_id, "text": to_markdown_v2(decision), "parse_mode": "MarkdownV2", "reply_markup": {"inline_keyboard": []}});
        let _ = self
            .api
            .call("editMessageText", &p, TEXT_SEND_DEADLINE)
            .await;
    }

    /// Hand an interaction to the gateway and wait for its verdict (dropped sender = 0).
    async fn interact(&self, i: Interaction) -> InteractionReply {
        let Some(sink) = self.sink() else {
            return InteractionReply::default();
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        if sink.send(Inbound::Interaction(i, tx)).is_err() {
            return InteractionReply::default();
        }
        rx.await.unwrap_or_default()
    }

    async fn handle_callback(&self, q: &Value) {
        let id = q
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let data = q.get("data").and_then(Value::as_str).unwrap_or_default();
        let from = q.get("from").cloned().unwrap_or(Value::Null);
        let user_id = from
            .get("id")
            .map(crate::util::scalar_str)
            .unwrap_or_default();
        let user_display = from
            .get("first_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| self.t("platform.telegram.user_fallback", &[]));
        let message = q.get("message");
        let chat_id = message
            .and_then(|m| m.pointer("/chat/id"))
            .and_then(Value::as_i64);
        let message_id = message
            .and_then(|m| m.get("message_id"))
            .and_then(Value::as_i64);
        // Callback auth gate: the tapper must pass the same allowlist as a message.
        if let Some(m) = message {
            let mut src = self.source_for(m, Some(&from));
            src.user_id = Some(user_id.clone());
            if !hermes_gateway::authz::is_user_authorized(&self.home, &self.s.gw, &src) {
                let notice = self.t(
                    "gateway.unauthorized.action_notice",
                    &[("platform", "telegram")],
                );
                self.answer_callback(&id, Some(&notice), false).await;
                return;
            }
        }
        let (Some(chat_id), Some(message_id)) = (chat_id, message_id) else {
            self.answer_callback(
                &id,
                Some(&self.t("platform.telegram.slash_confirm.already_resolved", &[])),
                false,
            )
            .await;
            return;
        };
        let parts: Vec<&str> = data.splitn(3, ':').collect();
        match parts.as_slice() {
            ["ea", choice, raw_id] => {
                let Ok(approval_id) = raw_id.parse::<u64>() else {
                    self.answer_callback(
                        &id,
                        Some(&self.t("platform.telegram.approval.toast_invalid_data", &[])),
                        false,
                    )
                    .await;
                    return;
                };
                let resolved_toast =
                    self.t("platform.telegram.approval.toast_already_resolved", &[]);
                let Some((session_key, request_id)) =
                    self.st.lock().unwrap().approvals.get(&approval_id).cloned()
                else {
                    self.answer_callback(&id, Some(&resolved_toast), false)
                        .await;
                    return;
                };
                let reply = self
                    .interact(Interaction::Approval {
                        request_id,
                        session_key,
                        choice: choice.to_string(),
                        actor_id: user_id.clone(),
                        user_name: user_display.clone(),
                    })
                    .await;
                if let Some(refusal) = reply.refusal {
                    self.answer_callback(&id, Some(&refusal), true).await;
                    return;
                }
                if self
                    .st
                    .lock()
                    .unwrap()
                    .approvals
                    .remove(&approval_id)
                    .is_none()
                {
                    self.answer_callback(&id, Some(&resolved_toast), false)
                        .await;
                    return;
                }
                let (label, edit) = if reply.resolved > 0 {
                    let key = match *choice {
                        "once" => "resolved_once",
                        "session" => "resolved_session",
                        "always" => "resolved_always",
                        "deny" => "resolved_deny",
                        _ => "resolved_generic",
                    };
                    let label = self.t(&format!("platform.telegram.approval.{key}"), &[]);
                    let edit = self.t(
                        "platform.telegram.approval.resolved_by_user",
                        &[("label", &label), ("user", &user_display)],
                    );
                    (label, edit)
                } else {
                    let label = self.t("platform.telegram.approval.expired", &[]);
                    let edit = self.t(
                        "platform.telegram.approval.expired_detail",
                        &[("label", &label)],
                    );
                    (label, edit)
                };
                self.answer_callback(&id, Some(&label), false).await;
                self.edit_keeping_prompt(chat_id, message_id, &edit).await;
            }
            ["sc", choice, confirm_id] => {
                let resolved_toast =
                    self.t("platform.telegram.slash_confirm.already_resolved", &[]);
                if !self
                    .st
                    .lock()
                    .unwrap()
                    .slash_confirm
                    .contains_key(*confirm_id)
                {
                    self.answer_callback(&id, Some(&resolved_toast), false)
                        .await;
                    return;
                }
                let reply = self
                    .interact(Interaction::SlashConfirm {
                        confirm_id: confirm_id.to_string(),
                        choice: choice.to_string(),
                        actor_id: user_id.clone(),
                        user_name: user_display.clone(),
                    })
                    .await;
                if let Some(refusal) = reply.refusal {
                    self.answer_callback(&id, Some(&refusal), true).await;
                    return;
                }
                if self
                    .st
                    .lock()
                    .unwrap()
                    .slash_confirm
                    .remove(*confirm_id)
                    .is_none()
                {
                    self.answer_callback(&id, Some(&resolved_toast), false)
                        .await;
                    return;
                }
                let key = match *choice {
                    "once" => "slash_confirm.resolved_once",
                    "always" => "slash_confirm.resolved_always",
                    "cancel" => "slash_confirm.resolved_cancel",
                    _ => "approval.resolved_generic",
                };
                let label = self.t(&format!("platform.telegram.{key}"), &[]);
                self.answer_callback(&id, Some(&label), false).await;
                let decided = self.t(
                    "platform.telegram.approval.resolved_by_user",
                    &[("label", &label), ("user", &user_display)],
                );
                self.edit_keeping_prompt(chat_id, message_id, &decided)
                    .await;
                if let Some(text) = reply.text.filter(|t| !t.is_empty()) {
                    let mut meta = Metadata::new();
                    if let Some(t) = message.and_then(|m| m.get("message_thread_id")) {
                        meta.insert(
                            "thread_id".into(),
                            Value::String(crate::util::scalar_str(t)),
                        );
                    }
                    let _ = self
                        .send_control(
                            &chat_id.to_string(),
                            &to_markdown_v2(&text),
                            "MarkdownV2",
                            None,
                            &meta,
                        )
                        .await;
                }
            }
            ["cl", clarify_id, token] => {
                let resolved_toast =
                    self.t("platform.telegram.slash_confirm.already_resolved", &[]);
                let bound = self.st.lock().unwrap().clarify.get(*clarify_id).cloned();
                let Some((_session, bound_msg)) = bound else {
                    self.answer_callback(&id, Some(&resolved_toast), false)
                        .await;
                    return;
                };
                if bound_msg.is_some_and(|m| m != message_id) {
                    self.answer_callback(
                        &id,
                        Some(&self.t("platform.telegram.prompt.invalid_choice", &[])),
                        false,
                    )
                    .await;
                    return;
                }
                let card_text = message
                    .and_then(|m| m.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if *token == "other" {
                    let reply = self
                        .interact(Interaction::Clarify {
                            clarify_id: clarify_id.to_string(),
                            response: None,
                            index: None,
                            actor_id: user_id.clone(),
                            user_name: user_display.clone(),
                        })
                        .await;
                    if let Some(refusal) = reply.refusal {
                        self.answer_callback(&id, Some(&refusal), true).await;
                        return;
                    }
                    if reply.resolved == 0 {
                        self.st.lock().unwrap().clarify.remove(*clarify_id);
                        self.answer_callback(
                            &id,
                            Some(&self.t("platform.telegram.prompt.expired_toast", &[])),
                            false,
                        )
                        .await;
                        self.edit_html(
                            chat_id,
                            message_id,
                            &html_escape(&self.t("platform.telegram.prompt.expired_body", &[])),
                        )
                        .await;
                        return;
                    }
                    self.answer_callback(
                        &id,
                        Some(&self.t("platform.telegram.prompt.type_answer", &[])),
                        false,
                    )
                    .await;
                    let awaiting = self.t(
                        "platform.telegram.prompt.awaiting_typed",
                        &[("user", &user_display)],
                    );
                    self.edit_html(
                        chat_id,
                        message_id,
                        &format!("❓ {card_text}\n\n<i>{}</i>", html_escape(&awaiting)),
                    )
                    .await;
                    return;
                }
                let Ok(idx) = token.parse::<usize>() else {
                    self.answer_callback(
                        &id,
                        Some(&self.t("platform.telegram.prompt.invalid_choice", &[])),
                        false,
                    )
                    .await;
                    return;
                };
                let reply = self
                    .interact(Interaction::Clarify {
                        clarify_id: clarify_id.to_string(),
                        response: None,
                        index: Some(idx),
                        actor_id: user_id.clone(),
                        user_name: user_display.clone(),
                    })
                    .await;
                if let Some(refusal) = reply.refusal {
                    self.answer_callback(&id, Some(&refusal), true).await;
                    return;
                }
                self.st.lock().unwrap().clarify.remove(*clarify_id);
                if reply.resolved == 0 {
                    self.answer_callback(
                        &id,
                        Some(&self.t("platform.telegram.prompt.expired_toast", &[])),
                        false,
                    )
                    .await;
                    self.edit_html(
                        chat_id,
                        message_id,
                        &html_escape(&self.t("platform.telegram.prompt.expired_body", &[])),
                    )
                    .await;
                    return;
                }
                let shown = reply.text.unwrap_or_else(|| format!("choice {}", idx + 1));
                self.answer_callback(
                    &id,
                    Some(&format!("✓ {}", truncate_chars(&shown, 60))),
                    false,
                )
                .await;
                self.edit_html(
                    chat_id,
                    message_id,
                    &format!(
                        "❓ {}\n\n<b>{}:</b> {}",
                        html_escape(&card_text),
                        html_escape(&user_display),
                        html_escape(&shown)
                    ),
                )
                .await;
            }
            _ => {
                debug!(
                    "[Telegram] unhandled callback query (data={:?})",
                    truncate_chars(data, 64)
                );
                self.answer_callback(&id, None, false).await;
            }
        }
    }

    // ---- inbound ------------------------------------------------------------------------

    fn bot_id(&self) -> i64 {
        self.st.lock().unwrap().bot_id
    }

    fn bot_username(&self) -> String {
        self.st.lock().unwrap().bot_username.clone()
    }

    fn chat_type_str(msg: &Value) -> String {
        msg.pointer("/chat/type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase()
    }

    fn is_group_chat(msg: &Value) -> bool {
        matches!(
            Self::chat_type_str(msg).as_str(),
            "group" | "supergroup" | "channel"
        )
    }

    /// Routable thread id (`_effective_message_thread_id`): forum General → `1`, reply anchors dropped.
    fn effective_thread_id(msg: &Value) -> Option<String> {
        let chat_type = Self::chat_type_str(msg);
        let raw = msg.get("message_thread_id").filter(|v| !v.is_null());
        let is_topic = msg
            .get("is_topic_message")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_group = chat_type == "group" || chat_type == "supergroup";
        let is_forum =
            is_group && msg.pointer("/chat/is_forum").and_then(Value::as_bool) == Some(true);
        match raw {
            Some(r)
                if is_forum || (is_group && is_topic) || (chat_type == "private" && is_topic) =>
            {
                Some(crate::util::scalar_str(r))
            }
            Some(_) => None,
            None => is_forum.then(|| GENERAL_TOPIC_THREAD_ID.to_string()),
        }
    }

    fn gateway_chat_type(msg: &Value) -> String {
        match Self::chat_type_str(msg).as_str() {
            "group" | "supergroup" => "group".into(),
            "channel" => "channel".into(),
            _ => "dm".into(),
        }
    }

    fn full_name(u: &Value) -> Option<String> {
        let first = u
            .get("first_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let last = u
            .get("last_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = if last.is_empty() {
            first.to_string()
        } else {
            format!("{first} {last}")
        };
        (!name.is_empty()).then_some(name)
    }

    fn source_for(&self, msg: &Value, from_override: Option<&Value>) -> SessionSource {
        let chat = msg.get("chat").cloned().unwrap_or(Value::Null);
        let user = from_override
            .or_else(|| msg.get("from"))
            .filter(|u| !u.is_null());
        let chat_type = Self::gateway_chat_type(msg);
        let chat_id = chat
            .get("id")
            .map(crate::util::scalar_str)
            .unwrap_or_default();
        let user_name = match user {
            Some(u) => Self::full_name(u),
            None if chat_type == "dm" => Self::full_name(&chat),
            None if chat_type == "channel" => {
                chat.get("title").and_then(Value::as_str).map(String::from)
            }
            None => None,
        };
        let user_id = match user {
            Some(u) => u.get("id").map(crate::util::scalar_str),
            None if chat_type == "dm" || chat_type == "channel" => Some(chat_id.clone()),
            None => None,
        };
        SessionSource {
            platform: "telegram".into(),
            chat_id,
            chat_name: chat
                .get("title")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| Self::full_name(&chat)),
            chat_type,
            user_id,
            user_name,
            thread_id: Self::effective_thread_id(msg),
            message_id: msg.get("message_id").map(crate::util::scalar_str),
            is_bot: user
                .and_then(|u| u.get("is_bot"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ..Default::default()
        }
    }

    fn entity_sources(msg: &Value) -> Vec<(String, Vec<Value>)> {
        let mut out = Vec::new();
        for (t, e) in [("text", "entities"), ("caption", "caption_entities")] {
            if let Some(text) = msg.get(t).and_then(Value::as_str) {
                out.push((
                    text.to_string(),
                    msg.get(e)
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                ));
            }
        }
        out
    }

    fn foreign_bot_handle(h: &str) -> bool {
        let n = h.len();
        (5..=32).contains(&n)
            && h.to_lowercase().ends_with("bot")
            && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    }

    fn mentions_bot(&self, msg: &Value) -> bool {
        let username = self.bot_username();
        let expected = (!username.is_empty()).then(|| format!("@{username}"));
        let bot_id = self.bot_id();
        for (text, entities) in Self::entity_sources(msg) {
            for e in &entities {
                let kind = e.get("type").and_then(Value::as_str).unwrap_or_default();
                let span = entity_text(
                    &text,
                    e.get("offset").and_then(Value::as_i64).unwrap_or(-1),
                    e.get("length").and_then(Value::as_i64).unwrap_or(0),
                );
                match kind {
                    "mention" => {
                        if let (Some(s), Some(x)) = (&span, &expected) {
                            if s.trim().to_lowercase() == *x {
                                return true;
                            }
                        }
                    }
                    "text_mention" => {
                        if e.pointer("/user/id").and_then(Value::as_i64) == Some(bot_id) {
                            return true;
                        }
                    }
                    "bot_command" => {
                        if let (Some(s), Some(x)) = (&span, &expected) {
                            if let Some(at) = s.find('@') {
                                if s[at..].trim().to_lowercase() == *x {
                                    return true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if entities.is_empty() && !username.is_empty() {
                static RAW: std::sync::LazyLock<fancy_regex::Regex> =
                    std::sync::LazyLock::new(|| {
                        fancy_regex::Regex::new(r"(?i)(?<![A-Za-z0-9_`/])@([A-Za-z0-9_]{2,31})\b")
                            .unwrap()
                    });
                for c in RAW.captures_iter(text.as_str()).flatten() {
                    if c[1].to_lowercase() == username {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Leading `@handles` addressed to other bots while naming us nowhere (`exclusive_bot_mentions`).
    fn addressed_to_other_bots(&self, msg: &Value) -> bool {
        let me = self.bot_username();
        if me.is_empty() {
            return false;
        }
        for (text, _) in Self::entity_sources(msg) {
            let mut handles = Vec::new();
            for word in text.split_whitespace() {
                let w = word.trim_end_matches([',', ':', '-']);
                match w.strip_prefix('@') {
                    Some(h) if !h.is_empty() => handles.push(h.to_lowercase()),
                    _ => break,
                }
            }
            if !handles.is_empty()
                && handles
                    .iter()
                    .all(|h| *h != me && Self::foreign_bot_handle(h))
                && !self.mentions_bot(msg)
            {
                return true;
            }
        }
        false
    }

    fn is_reply_to_bot(&self, msg: &Value) -> bool {
        let Some(replied) = msg.get("reply_to_message") else {
            return false;
        };
        let thread = msg.get("message_thread_id").and_then(Value::as_i64);
        if replied.get("forum_topic_created").is_some()
            && thread.is_some()
            && replied.get("message_id").and_then(Value::as_i64) == thread
        {
            return false;
        }
        replied.pointer("/from/id").and_then(Value::as_i64) == Some(self.bot_id())
    }

    fn mention_patterns(&self) -> Vec<regex::Regex> {
        let raw: Option<Value> = match self
            .s
            .env("TELEGRAM_MENTION_PATTERNS")
            .filter(|v| !v.trim().is_empty())
        {
            Some(env) => Some(serde_json::from_str(&env).unwrap_or_else(|_| {
                let lines: Vec<Value> = env
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(Value::from)
                    .collect();
                if lines.len() > 1 {
                    Value::Array(lines)
                } else {
                    Value::Array(
                        env.split(',')
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .map(Value::from)
                            .collect(),
                    )
                }
            })),
            None => self.s.extra().get("mention_patterns").cloned(),
        };
        let list = match raw {
            Some(Value::Array(a)) => a,
            Some(Value::String(s)) => vec![Value::String(s)],
            _ => Vec::new(),
        };
        list.iter()
            .filter_map(Value::as_str)
            .filter_map(|p| {
                regex::RegexBuilder::new(p)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| warn!("[telegram] Invalid mention pattern {p:?}: {e}"))
                    .ok()
            })
            .collect()
    }

    /// Group trigger rules (`_should_process_message`).
    fn should_process(&self, msg: &Value) -> bool {
        if !Self::is_group_chat(msg) {
            return true;
        }
        let thread = Self::effective_thread_id(msg);
        let topic = thread
            .clone()
            .unwrap_or_else(|| GENERAL_TOPIC_THREAD_ID.to_string());
        let allowed_topics = self.s.str_set("allowed_topics", "TELEGRAM_ALLOWED_TOPICS");
        if !allowed_topics.is_empty()
            && Self::chat_type_str(msg) != "channel"
            && !allowed_topics.contains(&topic)
        {
            return false;
        }
        let ignored: HashSet<i64> = self
            .s
            .str_set("ignored_threads", "TELEGRAM_IGNORED_THREADS")
            .iter()
            .filter_map(|t| t.parse().ok())
            .collect();
        if let Some(t) = msg.get("message_thread_id").and_then(Value::as_i64) {
            if ignored.contains(&t) {
                return false;
            }
        }
        let chat_id = msg
            .pointer("/chat/id")
            .map(crate::util::scalar_str)
            .unwrap_or_default();
        if self.s.flag(
            "exclusive_bot_mentions",
            "TELEGRAM_EXCLUSIVE_BOT_MENTIONS",
            true,
        ) && self.addressed_to_other_bots(msg)
        {
            return false;
        }
        let guest = Self::chat_type_str(msg) != "channel"
            && self.s.flag("guest_mode", "TELEGRAM_GUEST_MODE", false)
            && self.mentions_bot(msg);
        let allowed = self.s.str_set("allowed_chats", "TELEGRAM_ALLOWED_CHATS");
        if (!allowed.is_empty() && !allowed.contains(&chat_id)) || guest {
            return guest;
        }
        let sender_is_other_bot = msg.pointer("/from/is_bot").and_then(Value::as_bool)
            == Some(true)
            && msg.pointer("/from/id").and_then(Value::as_i64) != Some(self.bot_id());
        if self.s.flag(
            "bots_require_mention",
            "TELEGRAM_BOTS_REQUIRE_MENTION",
            false,
        ) && sender_is_other_bot
            && !self.mentions_bot(msg)
        {
            return false;
        }
        if self
            .s
            .str_set("free_response_chats", "TELEGRAM_FREE_RESPONSE_CHATS")
            .contains(&chat_id)
            || self
                .s
                .str_set("free_response_topics", "TELEGRAM_FREE_RESPONSE_TOPICS")
                .contains(&format!("{chat_id}:{topic}"))
        {
            return true;
        }
        if !self
            .s
            .flag("require_mention", "TELEGRAM_REQUIRE_MENTION", false)
            || self.is_reply_to_bot(msg)
        {
            return true;
        }
        if self.mentions_bot(msg) {
            return true;
        }
        let text = msg
            .get("text")
            .or_else(|| msg.get("caption"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        !text.is_empty() && self.mention_patterns().iter().any(|p| p.is_match(text))
    }

    /// Drop our own `@handle` from trigger text (`clean_bot_trigger_text`).
    fn clean_trigger_text(&self, text: &str) -> String {
        let me = self.bot_username();
        if text.is_empty() || me.is_empty() {
            return text.to_string();
        }
        let h = regex::escape(&me);
        let cmd = regex::Regex::new(&format!(r"(?i)^\s*(/[A-Za-z0-9_]+)@{h}\b[,:\-]*\s*")).unwrap();
        let mention = regex::Regex::new(&format!(r"(?i)@{h}\b[,:\-]*\s*")).unwrap();
        if let Some(c) = cmd.captures(text) {
            let rest = mention.replace_all(&text[c.get(0).unwrap().end()..], "");
            let rest = py_strip(&rest);
            return if rest.is_empty() {
                c[1].to_string()
            } else {
                format!("{} {rest}", &c[1])
            };
        }
        let cleaned = mention.replace_all(text, "");
        let cleaned = py_strip(&cleaned);
        if cleaned.is_empty() {
            text.to_string()
        } else {
            cleaned.to_string()
        }
    }

    fn authorized(&self, src: &SessionSource) -> bool {
        hermes_gateway::authz::is_user_authorized(&self.home, &self.s.gw, src)
            || (src.chat_type == "dm"
                && hermes_gateway::authz::should_pass_unauthorized_dm_for_pairing(&self.s.gw, src))
    }

    async fn ensure_forum_commands(&self, msg: &Value) {
        if msg.pointer("/chat/is_forum").and_then(Value::as_bool) != Some(true) {
            return;
        }
        let Some(chat_id) = msg.pointer("/chat/id").and_then(Value::as_i64) else {
            return;
        };
        let commands = {
            let st = self.st.lock().unwrap();
            if st.menu.is_empty() || st.forum_registered.contains(&chat_id) {
                return;
            }
            st.menu.clone()
        };
        let p = json!({"commands": bot_commands(&commands), "scope": {"type": "chat", "chat_id": chat_id}});
        match self.api.call("setMyCommands", &p, TEXT_SEND_DEADLINE).await {
            Ok(_) => {
                self.st.lock().unwrap().forum_registered.insert(chat_id);
            }
            Err(e) => warn!("[Telegram] Forum command lazy-registration failed: {e}"),
        }
    }

    fn reply_context(msg: &Value) -> (Option<String>, Option<String>) {
        let Some(r) = msg.get("reply_to_message") else {
            return (None, None);
        };
        let id = r.get("message_id").map(crate::util::scalar_str);
        let quote = msg
            .pointer("/quote/text")
            .and_then(Value::as_str)
            .filter(|q| !q.is_empty());
        let text = quote
            .or_else(|| {
                r.get("text")
                    .or_else(|| r.get("caption"))
                    .and_then(Value::as_str)
            })
            .filter(|t| !t.is_empty())
            .map(String::from);
        (id, text)
    }

    async fn fetch(&self, file_id: &str) -> Result<(String, Vec<u8>), TgError> {
        let mut delays = [1u64, 3].into_iter();
        loop {
            match self.api.download_file(file_id).await {
                Ok(x) => return Ok(x),
                Err(e @ TgError::Network(_)) | Err(e @ TgError::Timeout) => match delays.next() {
                    Some(d) => {
                        warn!("[Telegram] file fetch failed ({e}), retrying in {d}s");
                        (self.sleep)(Duration::from_secs(d)).await;
                    }
                    None => return Err(e),
                },
                Err(e) => return Err(e),
            }
        }
    }

    fn note(event: &mut MessageEvent, note: &str) {
        if event.text.is_empty() {
            event.text = note.to_string();
        } else {
            event.text = format!("{}\n\n{note}", event.text);
        }
    }

    fn media_failure_note(
        &self,
        event: &mut MessageEvent,
        kind_key: &str,
        name: Option<&str>,
        err: &str,
    ) {
        let kind = self.t(&format!("platform.telegram.media.kind_{kind_key}"), &[]);
        let suffix = name
            .map(|n| self.t("platform.telegram.media.named_suffix", &[("name", n)]))
            .unwrap_or_default();
        let note = self.t(
            "platform.telegram.media.download_failed",
            &[("kind", &kind), ("name", &suffix), ("error", err)],
        );
        Self::note(event, &note);
    }

    /// Download one attachment into the media cache (`_cache_inbound_av` / `_cache_inbound_document`).
    async fn cache_media(&self, msg: &Value, event: &mut MessageEvent) {
        let home = self.home.clone();
        let too_large = |label: &str, size: u64, max: u64| {
            format!(
                "{label} is too large ({:.1} MB). Maximum: {} MB.",
                size as f64 / 1_048_576.0,
                max / 1_048_576
            )
        };
        if let Some(photos) = msg.get("photo").and_then(Value::as_array) {
            let Some(largest) = photos.last() else { return };
            let fid = largest
                .get("file_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match self.fetch(fid).await {
                Ok((path, bytes)) => {
                    let ext = [".png", ".webp", ".gif", ".jpeg", ".jpg"]
                        .into_iter()
                        .find(|e| path.to_lowercase().ends_with(e))
                        .unwrap_or(".jpg");
                    match hermes_gateway::media::cache_image_from_bytes(&home, &bytes, ext) {
                        Ok(p) => {
                            event.media_urls = vec![p.to_string_lossy().into_owned()];
                            event.media_types =
                                vec![format!("image/{}", ext.trim_start_matches('.'))];
                        }
                        Err(e) => self.media_failure_note(event, "photo", None, &e.to_string()),
                    }
                }
                Err(e) => self.media_failure_note(event, "photo", None, &e.to_string()),
            }
            return;
        }
        let av: Option<(&Value, &str, &str, &str, &str)> = if let Some(v) = msg.get("voice") {
            Some((v, "voice", "voice", ".ogg", "audio/ogg"))
        } else if let Some(v) = msg.get("audio") {
            Some((v, "audio", "audio", ".mp3", "audio/mp3"))
        } else if let Some(v) = msg.get("video").or_else(|| msg.get("video_note")) {
            Some((v, "video", "video", ".mp4", "video/mp4"))
        } else {
            None
        };
        if let Some((src, kind_key, kind, ext, mime)) = av {
            let size = src.get("file_size").and_then(Value::as_u64).unwrap_or(0);
            let name = src.get("file_name").and_then(Value::as_str);
            if size > self.max_doc_bytes {
                let label = self.t(&format!("platform.telegram.media.kind_{kind_key}"), &[]);
                Self::note(event, &too_large(&label, size, self.max_doc_bytes));
                return;
            }
            let fid = src
                .get("file_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match self.fetch(fid).await {
                Ok((path, bytes)) => {
                    let res = if kind == "video" {
                        let e = VIDEO_EXTS
                            .iter()
                            .find(|e| path.to_lowercase().ends_with(*e))
                            .copied()
                            .unwrap_or(ext);
                        hermes_gateway::media::cache_video_from_bytes(&home, &bytes, e)
                    } else {
                        hermes_gateway::media::cache_audio_from_bytes(&home, &bytes, ext)
                    };
                    match res {
                        Ok(p) => {
                            event.media_urls = vec![p.to_string_lossy().into_owned()];
                            event.media_types = vec![mime.to_string()];
                        }
                        Err(e) => self.media_failure_note(event, kind_key, name, &e.to_string()),
                    }
                }
                Err(e) => self.media_failure_note(event, kind_key, name, &e.to_string()),
            }
            return;
        }
        let Some(doc) = msg.get("document") else {
            return;
        };
        let filename = doc
            .get("file_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mime = doc
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase();
        let ext = ext_of(&filename);
        let display = if !filename.is_empty() {
            filename.clone()
        } else if !mime.is_empty() {
            mime.clone()
        } else {
            "unknown".into()
        };
        let size = doc.get("file_size").and_then(Value::as_u64).unwrap_or(0);
        if size == 0 || size > self.max_doc_bytes {
            Self::note(
                event,
                &format!(
                    "Document '{display}' is too large or its size could not be verified. Maximum: {} MB.",
                    self.max_doc_bytes / (1024 * 1024)
                ),
            );
            return;
        }
        let fid = doc
            .get("file_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let bytes = match self.fetch(fid).await {
            Ok((_, b)) => b,
            Err(e) => {
                self.media_failure_note(
                    event,
                    "attachment",
                    (!filename.is_empty()).then_some(filename.as_str()),
                    &e.to_string(),
                );
                return;
            }
        };
        if mime.starts_with("image/") || IMAGE_EXTS.contains(&ext.as_str()) {
            let image_ext = if IMAGE_EXTS.contains(&ext.as_str()) {
                ext.clone()
            } else {
                format!(
                    ".{}",
                    mime.trim_start_matches("image/").replace("jpeg", "jpg")
                )
            };
            match hermes_gateway::media::cache_image_from_bytes(&home, &bytes, &image_ext) {
                Ok(p) => {
                    event.media_urls = vec![p.to_string_lossy().into_owned()];
                    event.media_types = vec![if mime.starts_with("image/") {
                        mime
                    } else {
                        "image/jpeg".into()
                    }];
                    event.message_type = MessageType::Photo;
                }
                Err(_) => Self::note(
                    event,
                    &format!("Image document '{display}' could not be read as an image."),
                ),
            }
            return;
        }
        if VIDEO_EXTS.contains(&ext.as_str()) || mime.starts_with("video/") {
            let vext = if ext.is_empty() {
                ".mp4".to_string()
            } else {
                ext.clone()
            };
            if let Ok(p) = hermes_gateway::media::cache_video_from_bytes(&home, &bytes, &vext) {
                event.media_urls = vec![p.to_string_lossy().into_owned()];
                event.media_types = vec![if mime.is_empty() {
                    "video/mp4".into()
                } else {
                    mime
                }];
                event.message_type = MessageType::Video;
            }
            return;
        }
        let name = if filename.is_empty() {
            format!("document{}", if ext.is_empty() { ".bin" } else { &ext })
        } else {
            filename.clone()
        };
        match hermes_gateway::media::cache_media_bytes(&home, &bytes, &name, &mime, None) {
            Ok(Some(cached)) => {
                event.media_urls = vec![cached.path.to_string_lossy().into_owned()];
                event.media_types = vec![cached.media_type.clone()];
                if cached.kind == "audio" {
                    event.message_type = MessageType::Audio;
                }
                let is_text = (TEXT_INJECT_EXTS.contains(&ext.as_str())
                    || mime.starts_with("text/"))
                    && !event.text.trim_start().starts_with('/');
                if is_text && bytes.len() <= MAX_TEXT_INJECT_BYTES {
                    if let Ok(text) = String::from_utf8(bytes) {
                        let safe: String = name
                            .chars()
                            .map(|c| {
                                if c.is_alphanumeric() || "_.- ".contains(c) {
                                    c
                                } else {
                                    '_'
                                }
                            })
                            .collect();
                        Self::note(event, &format!("[Content of {safe}]:\n{text}"));
                    }
                }
            }
            _ => Self::note(event, &format!("Document '{display}' could not be cached.")),
        }
    }

    async fn handle_message(&self, msg: &Value, update_id: i64, edited: bool) {
        let bot_id = self.bot_id();
        if msg.pointer("/from/id").and_then(Value::as_i64) == Some(bot_id) && bot_id != 0 {
            return;
        }
        if !self.s.flag("allow_bots", "TELEGRAM_ALLOW_BOTS", false)
            && msg.pointer("/from/is_bot").and_then(Value::as_bool) == Some(true)
            && !self.s.flag(
                "bots_require_mention",
                "TELEGRAM_BOTS_REQUIRE_MENTION",
                false,
            )
        {
            debug!("[Telegram] Ignoring message from bot user");
            return;
        }
        let text = msg.get("text").and_then(Value::as_str).unwrap_or_default();
        let caption = msg
            .get("caption")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let is_command = text.starts_with('/')
            && msg
                .get("entities")
                .and_then(Value::as_array)
                .is_some_and(|es| {
                    es.iter().any(|e| {
                        e.get("type").and_then(Value::as_str) == Some("bot_command")
                            && e.get("offset").and_then(Value::as_i64) == Some(0)
                    })
                });
        let location = msg
            .get("venue")
            .and_then(|v| v.get("location"))
            .or_else(|| msg.get("location"))
            .cloned();
        let media_type = if msg.get("photo").is_some() {
            Some(MessageType::Photo)
        } else if msg.get("voice").is_some() {
            Some(MessageType::Voice)
        } else if msg.get("audio").is_some() {
            Some(MessageType::Audio)
        } else if msg.get("video").is_some() || msg.get("video_note").is_some() {
            Some(MessageType::Video)
        } else if msg.get("document").is_some() {
            Some(MessageType::Document)
        } else if msg.get("sticker").is_some() {
            Some(MessageType::Sticker)
        } else {
            None
        };
        let msg_type = if is_command {
            MessageType::Command
        } else if let Some(m) = media_type {
            m
        } else if location.is_some() {
            MessageType::Location
        } else if !text.is_empty() {
            MessageType::Text
        } else {
            return;
        };
        let source = self.source_for(msg, None);
        if !self.authorized(&source) {
            info!(
                "[Telegram] Blocked unauthorized user {:?} in chat {}",
                source.user_id, source.chat_id
            );
            return;
        }
        if !self.should_process(msg) {
            return;
        }
        self.ensure_forum_commands(msg).await;
        let (reply_to_message_id, reply_to_text) = Self::reply_context(msg);
        let chat_id = source.chat_id.clone();
        let mut event = MessageEvent {
            text: String::new(),
            message_type: msg_type,
            message_id: msg.get("message_id").map(crate::util::scalar_str),
            platform_update_id: Some(update_id),
            reply_to_message_id,
            reply_to_text,
            reply_to_is_own_message: self.is_reply_to_bot(msg),
            channel_prompt: channel_prompt(self.s.extra(), source.thread_id.as_deref(), &chat_id),
            edit_revision: edited.then(|| format!("u{update_id}")),
            source,
            ..Default::default()
        };
        let group = Self::is_group_chat(msg);
        let clean = |t: &str| {
            if group || t.contains('@') {
                self.clean_trigger_text(t)
            } else {
                t.to_string()
            }
        };
        match msg_type {
            MessageType::Location => {
                let loc = location.unwrap_or(Value::Null);
                let (lat, lon) = (
                    loc.get("latitude").cloned().unwrap_or(Value::Null),
                    loc.get("longitude").cloned().unwrap_or(Value::Null),
                );
                if lat.is_null() || lon.is_null() {
                    return;
                }
                let mut parts = vec!["[The user shared a location pin.]".to_string()];
                if let Some(v) = msg.get("venue") {
                    if let Some(t) = v.get("title").and_then(Value::as_str) {
                        parts.push(format!("venue: {t}"));
                    }
                    if let Some(a) = v.get("address").and_then(Value::as_str) {
                        parts.push(format!("address: {a}"));
                    }
                }
                parts.push(format!("latitude: {lat}"));
                parts.push(format!("longitude: {lon}"));
                parts.push(format!(
                    "Map: https://www.google.com/maps/search/?api=1&query={lat},{lon}"
                ));
                parts.push("Ask what they'd like to find nearby (restaurants, cafes, etc.) and any preferences.".into());
                event.text = parts.join("\n");
            }
            MessageType::Text | MessageType::Command => event.text = clean(text),
            MessageType::Sticker => {
                let st = &msg["sticker"];
                let emoji = st.get("emoji").and_then(Value::as_str).unwrap_or_default();
                // ponytail: sticker vision (vision_analyze) is out of scope; every sticker gets the
                // animated-sticker placeholder, which names the emoji.
                event.text = if emoji.is_empty() {
                    "[The user sent an animated sticker~ I can't see animated ones yet]".into()
                } else {
                    format!(
                        "[The user sent an animated sticker {emoji}~ I can't see animated ones yet, but the emoji suggests: {emoji}]"
                    )
                };
            }
            _ => {
                event.text = clean(caption);
                self.cache_media(msg, &mut event).await;
            }
        }
        if let Some(sink) = self.sink() {
            let _ = sink.send(Inbound::Message(event));
        }
    }

    async fn process_update(self: &Arc<Self>, update: Value) {
        let update_id = update.get("update_id").and_then(Value::as_i64).unwrap_or(0);
        let key = format!("{}:{update_id}", self.bot_id());
        {
            let mut st = self.st.lock().unwrap();
            if st.seen.contains_key(&key) || !st.inflight.insert(key.clone()) {
                return;
            }
        }
        if let Some(q) = update.get("callback_query") {
            self.handle_callback(q).await;
        } else if let Some(m) = update.get("message").or_else(|| update.get("channel_post")) {
            self.handle_message(m, update_id, false).await;
        } else if let Some(m) = update
            .get("edited_message")
            .or_else(|| update.get("edited_channel_post"))
        {
            self.handle_message(m, update_id, true).await;
        }
        let mut st = self.st.lock().unwrap();
        st.inflight.remove(&key);
        st.seen.insert(key.clone(), now_secs());
        st.seen_order.push_back(key);
        while st.seen_order.len() > SEEN_CAP {
            if let Some(old) = st.seen_order.pop_front() {
                st.seen.remove(&old);
            }
        }
    }

    fn receipt_path(&self) -> PathBuf {
        self.home
            .join(format!("telegram_update_receipts_{}.json", self.bot_id()))
    }

    /// Seed completed update ids from the per-bot receipt file (24 h TTL).
    fn load_receipts(&self) {
        let Ok(raw) = std::fs::read_to_string(self.receipt_path()) else {
            return;
        };
        let Ok(Value::Object(payload)) =
            serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
        else {
            warn!("[Telegram] Ignoring unreadable update receipts");
            return;
        };
        let Some(Value::Object(ids)) = payload.get("update_ids") else {
            return;
        };
        let cutoff = now_secs() - RECEIPT_TTL_SECONDS;
        let mut fresh: Vec<(f64, String)> = ids
            .iter()
            .filter_map(|(uid, ts)| Some((ts.as_f64()?, uid.clone())))
            .filter(|(ts, uid)| {
                *ts > cutoff
                    && uid
                        .trim_start_matches('-')
                        .chars()
                        .all(|c| c.is_ascii_digit())
                    && !uid.is_empty()
            })
            .collect();
        fresh.sort_by(|a, b| a.0.total_cmp(&b.0));
        let bot = self.bot_id();
        let mut st = self.st.lock().unwrap();
        for (ts, uid) in fresh {
            let key = format!("{bot}:{uid}");
            if st.seen.insert(key.clone(), ts).is_none() {
                st.seen_order.push_back(key);
            }
        }
        while st.seen_order.len() > SEEN_CAP {
            if let Some(old) = st.seen_order.pop_front() {
                st.seen.remove(&old);
            }
        }
    }

    fn flush_receipts(&self) {
        let prefix = format!("{}:", self.bot_id());
        let cutoff = now_secs() - RECEIPT_TTL_SECONDS;
        let ids: Map<String, Value> = {
            let st = self.st.lock().unwrap();
            st.seen_order
                .iter()
                .filter_map(|k| Some((k.strip_prefix(&prefix)?.to_string(), *st.seen.get(k)?)))
                .filter(|(_, ts)| *ts > cutoff)
                .map(|(k, ts)| (k, Value::from(ts)))
                .collect()
        };
        let body = json!({"update_ids": ids}).to_string();
        if let Err(e) = hermes_core::fsutil::atomic_write(
            &self.receipt_path(),
            body.as_bytes(),
            hermes_core::fsutil::Mode::Preserve,
        ) {
            warn!("[Telegram] Failed to persist update receipts: {e}");
        }
    }

    /// Route an update to its `(chat, topic)` FIFO lane; lanes run concurrently up to the cap.
    fn dispatch(self: &Arc<Self>, update: Value) {
        let msg = update
            .get("message")
            .or_else(|| update.get("edited_message"))
            .or_else(|| update.get("channel_post"))
            .or_else(|| update.get("edited_channel_post"))
            .or_else(|| update.pointer("/callback_query/message"));
        let Some(chat) = msg
            .and_then(|m| m.pointer("/chat/id"))
            .and_then(Value::as_i64)
        else {
            let me = self.clone();
            tokio::spawn(async move { me.process_update(update).await });
            return;
        };
        let topic = msg
            .filter(|m| {
                m.get("is_topic_message").and_then(Value::as_bool) == Some(true)
                    && m.get("forum_topic_created").is_none()
            })
            .and_then(|m| m.get("message_thread_id"))
            .map(crate::util::scalar_str);
        let lane = (chat, topic);
        let mut lanes = self.lanes.lock().unwrap();
        if let Some(tx) = lanes.get(&lane) {
            if tx.send(update.clone()).is_ok() {
                return;
            }
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let _ = tx.send(update);
        lanes.insert(lane.clone(), tx);
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let next = match rx.try_recv() {
                    Ok(u) => u,
                    Err(_) => {
                        // Idle: retire the lane unless a sender raced a new update in.
                        let mut lanes = me.lanes.lock().unwrap();
                        match rx.try_recv() {
                            Ok(u) => {
                                drop(lanes);
                                u
                            }
                            Err(_) => {
                                lanes.remove(&lane);
                                return;
                            }
                        }
                    }
                };
                let _permit = me.workers.clone().acquire_owned().await;
                me.process_update(next).await;
            }
        });
    }

    async fn poll_loop(self: Arc<Self>) {
        let mut offset: i64 = 0;
        let mut backoff = 1u64;
        while !self.stop.is_set() {
            let params = json!({"offset": offset, "timeout": POLL_TIMEOUT_SECS, "allowed_updates": ALL_UPDATE_TYPES});
            let res = tokio::select! {
                r = self.api.call("getUpdates", &params, Duration::from_secs(POLL_TIMEOUT_SECS + 15)) => r,
                _ = self.stop.wait() => return,
            };
            match res {
                Ok(Value::Array(updates)) => {
                    backoff = 1;
                    let empty = updates.is_empty();
                    for u in updates {
                        if let Some(id) = u.get("update_id").and_then(Value::as_i64) {
                            offset = offset.max(id + 1);
                        }
                        self.dispatch(u);
                    }
                    if !empty {
                        self.flush_receipts();
                    } else {
                        // Real long polls hold the request open; an instant empty page must not spin.
                        tokio::select! { _ = tokio::time::sleep(Duration::from_millis(250)) => {}, _ = self.stop.wait() => return }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    if e.code() == Some(409) {
                        warn!(
                            "[Telegram] Polling conflict (another getUpdates consumer for this token): {e}"
                        );
                    } else if e.code() == Some(401) || e.code() == Some(404) {
                        warn!(
                            "[Telegram] Telegram bot token rejected: {e}. The token is invalid or was revoked — generate a new one with @BotFather and update TELEGRAM_BOT_TOKEN."
                        );
                        self.connected.store(false, Ordering::SeqCst);
                        return;
                    } else {
                        warn!("[Telegram] Telegram network error, retrying in {backoff}s: {e}");
                    }
                    let wait = e.retry_after().map_or(backoff, |r| r.ceil() as u64);
                    tokio::select! { _ = (self.sleep)(Duration::from_secs(wait)) => {}, _ = self.stop.wait() => return }
                    backoff = (backoff * 2).min(30);
                }
            }
        }
    }

    async fn start_webhook(self: &Arc<Self>, url: &str, drop_pending: bool) -> anyhow::Result<()> {
        let secret = self
            .s
            .env("TELEGRAM_WEBHOOK_SECRET")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if secret.is_empty() {
            anyhow::bail!(
                "TELEGRAM_WEBHOOK_SECRET is required when TELEGRAM_WEBHOOK_URL is set. Without it, the webhook endpoint accepts forged updates from anyone who can reach it — see https://github.com/NousResearch/hermes-agent/security/advisories/GHSA-3vpc-7q5r-276h.\n\nGenerate a secret and set it in your .env:\n  export TELEGRAM_WEBHOOK_SECRET=\"$(openssl rand -hex 32)\"\n\nThen register it with Telegram when setting the webhook via setWebhook's secret_token parameter."
            );
        }
        let port: u16 = self
            .s
            .env("TELEGRAM_WEBHOOK_PORT")
            .and_then(|p| p.trim().parse().ok())
            .unwrap_or(8443);
        let host = self
            .s
            .env("TELEGRAM_WEBHOOK_HOST")
            .filter(|h| !h.trim().is_empty())
            .or_else(|| {
                self.s
                    .extra()
                    .get("webhook_host")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .unwrap_or_default();
        let path = url.split_once("://").map_or(url, |x| x.1);
        let path = path
            .find('/')
            .map(|i| path[i..].split(['?', '#']).next().unwrap_or("").to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "/telegram".into());
        let bind = if host.trim().is_empty() {
            format!("[::]:{port}")
        } else if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let listener = tokio::net::TcpListener::bind(&bind).await?;
        let me = self.clone();
        let secret_c = secret.clone();
        let app = axum::Router::new().route(
            &path,
            axum::routing::post(
                move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                    let me = me.clone();
                    let secret = secret_c.clone();
                    async move {
                        let got = headers
                            .get("X-Telegram-Bot-Api-Secret-Token")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if !crate::util::secrets_match(got, &secret) {
                            return axum::http::StatusCode::FORBIDDEN;
                        }
                        if let Ok(update) = serde_json::from_slice::<Value>(&body) {
                            me.dispatch(update);
                            me.flush_receipts();
                        }
                        axum::http::StatusCode::OK
                    }
                },
            ),
        );
        let stop = self.stop.clone();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.wait().await })
                .await;
        });
        self.tasks.lock().unwrap().push(server);
        let p = json!({"url": url, "secret_token": secret, "allowed_updates": ALL_UPDATE_TYPES, "drop_pending_updates": drop_pending});
        self.api
            .call("setWebhook", &p, TEXT_SEND_DEADLINE)
            .await
            .map_err(|e| anyhow::anyhow!("setWebhook failed: {e}"))?;
        self.st.lock().unwrap().webhook_mode = true;
        info!("[Telegram] Webhook server listening on {bind}{path}");
        Ok(())
    }

    async fn connect(self: &Arc<Self>, is_reconnect: bool) -> anyhow::Result<()> {
        let meta = json!({"platform": "telegram"});
        match hermes_gateway::status::acquire_scoped_lock(
            "telegram-bot-token",
            &self.token,
            Some(meta),
        ) {
            Ok((true, _)) => self.st.lock().unwrap().lock_held = true,
            Ok((false, existing)) => anyhow::bail!(
                "Telegram bot token already in use by another gateway{}. Stop it or use a different token.",
                existing
                    .as_ref()
                    .and_then(|e| e.get("pid"))
                    .map(|p| format!(" (PID {p})"))
                    .unwrap_or_default()
            ),
            Err(e) => anyhow::bail!("Telegram bot token lock cannot be taken: {e}"),
        }
        let me = match self.api.call("getMe", &json!({}), TEXT_SEND_DEADLINE).await {
            Ok(v) => v,
            Err(e) => {
                self.release_lock();
                if matches!(e.code(), Some(401) | Some(404)) {
                    anyhow::bail!(
                        "Telegram bot token rejected: {e}. The token is invalid or was revoked — generate a new one with @BotFather and update TELEGRAM_BOT_TOKEN."
                    );
                }
                anyhow::bail!("Telegram startup failed: {e}");
            }
        };
        {
            let mut st = self.st.lock().unwrap();
            st.bot_id = me.get("id").and_then(Value::as_i64).unwrap_or(0);
            st.bot_username = me
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim_start_matches('@')
                .to_lowercase();
        }
        self.load_receipts();
        self.stop.reset();
        let drop_pending = !is_reconnect && self.s.flag("drop_pending_on_cold_boot", "", false);
        let webhook_url = self
            .s
            .env("TELEGRAM_WEBHOOK_URL")
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());
        if let Some(url) = webhook_url {
            if let Err(e) = self.start_webhook(&url, drop_pending).await {
                self.release_lock();
                return Err(e);
            }
        } else {
            let p = json!({"drop_pending_updates": drop_pending});
            if let Err(e) = self.api.call("deleteWebhook", &p, TEXT_SEND_DEADLINE).await {
                warn!("[Telegram] deleteWebhook failed: {e}");
            }
            let handle = tokio::spawn(self.clone().poll_loop());
            self.tasks.lock().unwrap().push(handle);
        }
        self.connected.store(true, Ordering::SeqCst);
        warn!(
            "[Telegram] Connected to Telegram ({} mode)",
            if self.st.lock().unwrap().webhook_mode {
                "webhook"
            } else {
                "polling"
            }
        );
        Ok(())
    }

    fn release_lock(&self) {
        let held = std::mem::take(&mut self.st.lock().unwrap().lock_held);
        if held {
            hermes_gateway::status::release_scoped_lock("telegram-bot-token", &self.token);
        }
    }

    async fn disconnect(&self) {
        self.stop.fire();
        self.connected.store(false, Ordering::SeqCst);
        let tasks: Vec<_> = std::mem::take(&mut *self.tasks.lock().unwrap());
        for t in tasks {
            let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
        }
        self.flush_receipts();
        self.release_lock();
        *self.sink.lock().unwrap() = None;
    }

    async fn send_media(
        &self,
        chat_id: &str,
        kind: MediaKind,
        path_or_url: &str,
        caption: Option<&str>,
        meta: &Metadata,
    ) -> SendResult {
        if !self.connected.load(Ordering::SeqCst) {
            return SendResult {
                success: false,
                error: Some("Not connected".into()),
                retryable: true,
                ..Default::default()
            };
        }
        let ext = ext_of(path_or_url);
        let (method, field) = match kind {
            MediaKind::Image if !IMAGE_EXTS.contains(&ext.as_str()) && !ext.is_empty() => {
                ("sendDocument", "document")
            }
            MediaKind::Image => ("sendPhoto", "photo"),
            MediaKind::Animation => ("sendAnimation", "animation"),
            MediaKind::Video => ("sendVideo", "video"),
            MediaKind::Voice if VOICE_EXTS.contains(&ext.as_str()) => ("sendVoice", "voice"),
            MediaKind::Voice | MediaKind::Audio if SEND_AUDIO_EXTS.contains(&ext.as_str()) => {
                ("sendAudio", "audio")
            }
            MediaKind::Audio if VOICE_EXTS.contains(&ext.as_str()) => ("sendVoice", "voice"),
            _ => ("sendDocument", "document"),
        };
        let lock = self.chat_lock(chat_id);
        let _g = lock.lock().await;
        if let Some(c) = self.flood_remaining(chat_id) {
            return flood_cap_result(c);
        }
        let reply_to = meta.get("reply_to").and_then(Value::as_str);
        if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            let mut p = Map::new();
            p.insert("chat_id".into(), chat_id_value(chat_id));
            p.insert(field.into(), path_or_url.into());
            if let Some(c) = caption.filter(|c| !c.is_empty()) {
                p.insert("caption".into(), truncate_chars(c, CAPTION_LIMIT).into());
            }
            if let Some(t) = message_thread_id_for_send(metadata_thread_id(meta).as_deref()) {
                p.insert("message_thread_id".into(), t.into());
            }
            return match self
                .api
                .call(method, &Value::Object(p), MEDIA_SEND_DEADLINE)
                .await
            {
                Ok(m) => SendResult::ok(m.get("message_id").map(crate::util::scalar_str)),
                // A refused URL goes out as a link.
                Err(e) => {
                    warn!("[Telegram] {method} by URL failed ({e}); sending the link as text");
                    drop(_g);
                    let text = match caption {
                        Some(c) if !c.is_empty() => format!("{c}\n{path_or_url}"),
                        _ => path_or_url.to_string(),
                    };
                    let mut r = self.send_text(chat_id, &text, reply_to, meta).await;
                    r.error = r.error.or(Some(e.to_string()));
                    r
                }
            };
        }
        let bytes = match tokio::fs::read(path_or_url).await {
            Ok(b) => b,
            Err(e) => return SendResult::err(format!("File not found: {path_or_url} ({e})")),
        };
        let name = Path::new(path_or_url)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let caption = if matches!(method, "sendVoice" | "sendAudio") {
            None
        } else {
            caption
        };
        self.upload(chat_id, method, field, bytes, name, caption, reply_to, meta)
            .await
    }
}

/// `BotCommand` rows; descriptions capped at 256 chars, at most 100 commands.
fn bot_commands(cmds: &[(String, String)]) -> Value {
    Value::Array(
        cmds.iter()
            .take(100)
            .map(|(n, d)| json!({"command": n, "description": truncate_chars(d, BOT_COMMAND_DESCRIPTION_LIMIT)}))
            .collect(),
    )
}

/// Per-channel/topic ephemeral prompt (`resolve_channel_prompt`): `extra.channel_prompts`.
fn channel_prompt(
    extra: &Map<String, Value>,
    thread_id: Option<&str>,
    chat_id: &str,
) -> Option<String> {
    let prompts = extra.get("channel_prompts")?.as_object()?;
    let pick = |k: &str| {
        prompts
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    match thread_id {
        Some(t) => pick(t).or_else(|| pick(chat_id)),
        None => pick(chat_id),
    }
}

impl PlatformAdapter for TelegramAdapter {
    fn name(&self) -> &'static str {
        "telegram"
    }
    fn max_message_length(&self) -> usize {
        MAX_MESSAGE_LENGTH
    }
    fn len_fn(&self) -> fn(&str) -> usize {
        utf16_len
    }
    fn connect(&self, sink: InboundSink, is_reconnect: bool) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            *self.inner.sink.lock().unwrap() = Some(sink);
            self.inner.connect(is_reconnect).await
        })
    }
    fn disconnect(&self) -> BoxFut<'_, ()> {
        Box::pin(self.inner.disconnect())
    }
    fn send<'a>(
        &'a self,
        chat_id: &'a str,
        content: &'a str,
        reply_to: Option<&'a str>,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(self.inner.send_text(chat_id, content, reply_to, meta))
    }
    fn send_media<'a>(
        &'a self,
        chat_id: &'a str,
        kind: MediaKind,
        path_or_url: &'a str,
        caption: Option<&'a str>,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(
            self.inner
                .send_media(chat_id, kind, path_or_url, caption, meta),
        )
    }
    fn edit_message<'a>(
        &'a self,
        chat_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        finalize: bool,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(self.inner.edit(chat_id, message_id, content, finalize))
    }
    fn delete_message<'a>(&'a self, chat_id: &'a str, message_id: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let p = json!({"chat_id": chat_id_value(chat_id), "message_id": message_id.parse::<i64>().unwrap_or(0)});
            self.inner
                .api
                .call("deleteMessage", &p, TEXT_SEND_DEADLINE)
                .await
                .is_ok()
        })
    }
    fn send_typing<'a>(&'a self, chat_id: &'a str, meta: &'a Metadata) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if !self.inner.typing_indicator || !self.inner.connected.load(Ordering::SeqCst) {
                return;
            }
            let mut p = json!({"chat_id": chat_id_value(chat_id), "action": "typing"});
            // sendChatAction NEEDS thread 1 to place the bubble in General (asymmetric with sends).
            if let Some(t) = metadata_thread_id(meta).and_then(|t| t.parse::<i64>().ok()) {
                p["message_thread_id"] = t.into();
            }
            if let Err(e) = self
                .inner
                .api
                .call("sendChatAction", &p, Duration::from_secs(10))
                .await
            {
                debug!("[Telegram] Failed to send Telegram typing indicator: {e}");
            }
        })
    }
    fn send_exec_approval_prompt<'a>(
        &'a self,
        prompt: &'a ExecApprovalPrompt,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let i = &self.inner;
            let id = i.next_prompt_id();
            let text = i.approval_style().render(&i.home, &i.lang, prompt);
            let buttons: Vec<Value> = prompt
                .actions
                .iter()
                .map(|(_, choice, _)| {
                    let label = i.t(&format!("platform.telegram.approval.action_{choice}"), &[]);
                    json!({"text": label, "callback_data": format!("ea:{choice}:{id}")})
                })
                .collect();
            let rows: Vec<Value> = buttons
                .chunks(2)
                .map(|c| Value::Array(c.to_vec()))
                .collect();
            let mut meta = prompt.metadata.clone();
            meta.insert("is_approval_prompt".into(), true.into());
            match i
                .send_control(
                    &prompt.chat_id,
                    &text,
                    "HTML",
                    Some(json!({"inline_keyboard": rows})),
                    &meta,
                )
                .await
            {
                Ok(msg) => {
                    let mid = msg.get("message_id").and_then(Value::as_i64);
                    let mut st = i.st.lock().unwrap();
                    st.approvals
                        .insert(id, (prompt.session_key.clone(), prompt.request_id.clone()));
                    if let Some(m) = mid {
                        st.card_html.insert(m, text.clone());
                    }
                    SendResult::ok(mid.map(|m| m.to_string()))
                }
                Err(e) => {
                    warn!("[Telegram] send_exec_approval failed: {e}");
                    SendResult::err(e.to_string())
                }
            }
        })
    }
    fn send_slash_confirm<'a>(
        &'a self,
        chat_id: &'a str,
        _title: &'a str,
        message: &'a str,
        session_key: &'a str,
        confirm_id: &'a str,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let i = &self.inner;
            let kb = json!({"inline_keyboard": [
                [{"text": i.t("platform.telegram.slash_confirm.approve_once", &[]), "callback_data": format!("sc:once:{confirm_id}")},
                 {"text": i.t("platform.telegram.slash_confirm.always_approve", &[]), "callback_data": format!("sc:always:{confirm_id}")}],
                [{"text": i.t("platform.telegram.slash_confirm.cancel", &[]), "callback_data": format!("sc:cancel:{confirm_id}")}],
            ]});
            let budget = MAX_MESSAGE_LENGTH - utf16_len(&to_markdown_v2("..."));
            let preview = to_markdown_v2(&hermes_gateway::platform::fit_prefix(
                message,
                budget,
                |s| utf16_len(&to_markdown_v2(s)),
                "...",
            ));
            match i
                .send_control(chat_id, &preview, "MarkdownV2", Some(kb), meta)
                .await
            {
                Ok(msg) => {
                    i.st.lock()
                        .unwrap()
                        .slash_confirm
                        .insert(confirm_id.to_string(), session_key.to_string());
                    SendResult::ok(msg.get("message_id").map(crate::util::scalar_str))
                }
                Err(e) => SendResult::err(e.to_string()),
            }
        })
    }
    fn send_clarify<'a>(
        &'a self,
        chat_id: &'a str,
        question: &'a str,
        choices: &'a [String],
        clarify_id: &'a str,
        session_key: &'a str,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let i = &self.inner;
            let mut text = format!("❓ {}", html_escape(question));
            let mut kb = None;
            if !choices.is_empty() {
                let lines: Vec<String> = choices
                    .iter()
                    .enumerate()
                    .map(|(n, c)| format!("{}. {}", n + 1, html_escape(c)))
                    .collect();
                text.push_str("\n\n");
                text.push_str(&lines.join("\n"));
                let mut rows: Vec<Value> = (0..choices.len())
                    .map(|n| json!([{"text": (n + 1).to_string(), "callback_data": format!("cl:{clarify_id}:{n}")}]))
                    .collect();
                rows.push(json!([{"text": i.t("platform.telegram.prompt.other", &[]), "callback_data": format!("cl:{clarify_id}:other")}]));
                kb = Some(json!({"inline_keyboard": rows}));
            }
            match i.send_control(chat_id, &text, "HTML", kb, meta).await {
                Ok(msg) => {
                    let mid = msg.get("message_id").and_then(Value::as_i64);
                    i.st.lock()
                        .unwrap()
                        .clarify
                        .insert(clarify_id.to_string(), (session_key.to_string(), mid));
                    SendResult::ok(mid.map(|m| m.to_string()))
                }
                Err(e) => SendResult::err(e.to_string()),
            }
        })
    }
    fn supports_draft_streaming(&self, chat_type: &str) -> bool {
        matches!(chat_type.to_lowercase().as_str(), "dm" | "private")
    }
    fn send_draft<'a>(
        &'a self,
        chat_id: &'a str,
        draft_id: i64,
        content: &'a str,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let i = &self.inner;
            let text = Inner::truncate_preview(content);
            let mut p = json!({"chat_id": chat_id_value(chat_id), "draft_id": draft_id, "text": to_markdown_v2(&text), "parse_mode": "MarkdownV2"});
            if let Some(t) = message_thread_id_for_send(metadata_thread_id(meta).as_deref()) {
                p["message_thread_id"] = t.into();
            }
            match i.api.call("sendMessageDraft", &p, TEXT_SEND_DEADLINE).await {
                Ok(_) => SendResult::ok(None),
                Err(e) if e.is_entity_parse() => {
                    p["text"] = text.into();
                    p.as_object_mut().unwrap().remove("parse_mode");
                    match i.api.call("sendMessageDraft", &p, TEXT_SEND_DEADLINE).await {
                        Ok(_) => SendResult::ok(None),
                        Err(e) => SendResult::err(e.to_string()),
                    }
                }
                Err(e) if e.is_flood() => flood_cap_result(e.retry_after().unwrap_or(1.0)),
                Err(e) => SendResult::err(e.to_string()),
            }
        })
    }
    fn sync_commands<'a>(
        &'a self,
        cmds: &'a [(String, String, String)],
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let i = &self.inner;
            let cmds: Vec<(String, String)> = cmds
                .iter()
                .map(|(n, d, _)| (n.clone(), d.clone()))
                .collect();
            let cmds = cmds.as_slice();
            {
                let mut st = i.st.lock().unwrap();
                if st.menu.as_slice() != cmds {
                    st.forum_registered.clear();
                    st.menu = cmds.to_vec();
                }
            }
            let commands = bot_commands(cmds);
            for scope in ["default", "all_private_chats", "all_group_chats"] {
                let p = json!({"commands": commands, "scope": {"type": scope}});
                match i.api.call("setMyCommands", &p, TEXT_SEND_DEADLINE).await {
                    Ok(_) => info!(
                        "[Telegram] set_my_commands OK for scope {scope} ({} cmds)",
                        cmds.len().min(100)
                    ),
                    Err(e) => warn!("[Telegram] set_my_commands FAILED for scope {scope}: {e}"),
                }
            }
            Ok(())
        })
    }
    fn on_processing_start<'a>(&'a self, ev: &'a MessageEvent) -> BoxFut<'a, ()> {
        Box::pin(async move { self.inner.react(ev, Some("👀")).await })
    }
    fn on_processing_complete<'a>(
        &'a self,
        ev: &'a MessageEvent,
        outcome: ProcessingOutcome,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let emoji = match outcome {
                ProcessingOutcome::Success => Some("👍"),
                ProcessingOutcome::Failure => Some("👎"),
                ProcessingOutcome::Cancelled => None,
            };
            self.inner.react(ev, emoji).await
        })
    }
}

fn html_len(s: &str) -> usize {
    utf16_len(&html_escape(s))
}

/// HTML-bold the `Label:` prefix of a translated line (`_bold_label_html`).
fn bold_label_html(line: &str) -> String {
    match line.split_once(':') {
        Some((label, rest)) => format!("<b>{}:</b>{}", html_escape(label), html_escape(rest)),
        None => format!("<b>{}</b>", html_escape(line)),
    }
}

impl Inner {
    fn approval_style(&self) -> crate::approval::ApprovalStyle {
        crate::approval::ApprovalStyle {
            header: format!(
                "⚠️ <b>{}</b>\n\n",
                html_escape(&self.t("gateway.exec_approval.header", &[]))
            ),
            code_open: "<pre>".into(),
            code_close: "</pre>\n\n".into(),
            reason_label: format!(
                "{}: ",
                html_escape(&self.t("gateway.exec_approval.reason_label", &[]))
            ),
            smart_deny_line: format!(
                "\n\n{}",
                bold_label_html(&self.t("gateway.exec_approval.smart_deny_line", &[]))
            ),
            escape: html_escape,
            measure: html_len,
            len: utf16_len,
            reason_budget: 500,
            card_cap: MAX_MESSAGE_LENGTH,
        }
    }

    /// Reactions: env `TELEGRAM_REACTIONS` beats `extra.reactions`; off by default.
    async fn react(&self, ev: &MessageEvent, emoji: Option<&str>) {
        let enabled = match self.s.raw("reactions", "TELEGRAM_REACTIONS") {
            None => false,
            Some(Value::Bool(b)) => b,
            Some(v) => !matches!(
                crate::util::scalar_str(&v).to_lowercase().as_str(),
                "false" | "0" | "no"
            ),
        };
        let Some(mid) = ev.message_id.as_deref().and_then(|m| m.parse::<i64>().ok()) else {
            return;
        };
        if !enabled || ev.source.chat_id.is_empty() {
            return;
        }
        let reaction = emoji.map_or_else(|| json!([]), |e| json!([{"type": "emoji", "emoji": e}]));
        let p = json!({"chat_id": chat_id_value(&ev.source.chat_id), "message_id": mid, "reaction": reaction});
        if let Err(e) = self
            .api
            .call("setMessageReaction", &p, TEXT_SEND_DEADLINE)
            .await
        {
            debug!("[Telegram] set_message_reaction failed ({emoji:?}): {e}");
        }
    }
}
