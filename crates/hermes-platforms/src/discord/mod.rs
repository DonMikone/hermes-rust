//! Discord adapter (`plugins/platforms/discord/adapter.py`) on raw Gateway v10 WebSocket + REST v10:
//! IDENTIFY/RESUME/heartbeat, MESSAGE_CREATE ingress gates, auto-threads, attachments, native and
//! registry slash commands with safe sync, approval/confirm/clarify button cards, edits for
//! streaming, typing, reactions, forum channels.
//!
//! ponytail: not ported (upgrade path = port the named upstream module): voice channels and
//! `/voice` (TTS/opus/DAVE, out of scope), history backfill (`_fetch_channel_context`), missed-
//! message recovery (`recovery.py`), `/skill` autocomplete group, model/choice pickers, semantic
//! thread renames, websocket liveness probe beyond heartbeat-ACK zombie detection, username →
//! ID allowlist resolution (needs the members intent), `dm_role_auth_guild`.

pub mod rest;

use crate::util::{Settings, SleepFn, Stop, csv_set, tokio_sleep};
use futures::{SinkExt, StreamExt};
use hermes_gateway::config::GatewayConfig;
use hermes_gateway::platform::{
    BoxFut, ExecApprovalPrompt, Inbound, InboundSink, Interaction, InteractionReply, MediaKind,
    MessageEvent, MessageType, Metadata, PlatformAdapter, ProcessingOutcome, SendResult,
    SessionSource, char_len, truncate_message,
};
use rest::{DiscordError, Rest};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};

pub const MAX_MESSAGE_LENGTH: usize = 2000;
pub const DEFAULT_API_BASE: &str = "https://discord.com/api/v10";
pub const DEFAULT_GATEWAY_URL: &str = "wss://gateway.discord.gg/?encoding=json&v=10";
/// `Intents.default()` + message_content + dm_messages + guild_messages + voice_states.
pub const INTENTS: u64 = 53_608_189;
/// GUILD_MEMBERS (privileged): only when allowlists carry usernames to resolve.
const INTENT_GUILD_MEMBERS: u64 = 2;
const APP_COMMAND_TEXT_LIMIT: usize = 100;
const MAX_APP_COMMANDS: usize = 100;
const EMBED_TITLE_LIMIT: usize = 256;
const BUTTON_LABEL_LIMIT: usize = 80;
const COMMAND_SYNC_MUTATION_INTERVAL: Duration = Duration::from_millis(4500);
const COMMAND_SYNC_STATE: &str = "gateway/discord_command_sync_state.json";
const THREADS_FILE: &str = "discord_threads.json";
const THREADS_MAX: usize = 500;
const DEDUP_CAP: usize = 2000;
const VALID_AUTO_ARCHIVE: [i64; 4] = [60, 1440, 4320, 10080];
const NO_TEXT_PLACEHOLDER: &str = "(The user sent a message with no text content)";
/// Discord close codes that never heal by reconnecting.
const FATAL_CLOSE_CODES: [u16; 6] = [4004, 4010, 4011, 4012, 4013, 4014];

/// Native slash commands registered before the registry ones (`_NATIVE_SLASH_COMMAND_SPECS`):
/// `(name, description key, args, template, follow-up key)`; args `(name, kind, required, desc key, choices)`.
type NativeArg = (
    &'static str,
    &'static str,
    bool,
    &'static str,
    &'static [(&'static str, &'static str)],
);
const REASONING_CHOICES: &[(&str, &str)] = &[
    ("platform.discord.command.reasoning.choice_none", "none"),
    ("minimal", "minimal"),
    ("low", "low"),
    ("medium", "medium"),
    ("high", "high"),
    ("xhigh", "xhigh"),
    ("max", "max"),
    ("platform.discord.command.reasoning.choice_ultra", "ultra"),
    ("platform.discord.command.reasoning.choice_reset", "reset"),
    ("platform.discord.command.reasoning.choice_show", "show"),
    ("platform.discord.command.reasoning.choice_hide", "hide"),
];
const RELOAD_CHOICES: &[(&str, &str)] = &[
    ("slash.reload_mcp.description", "mcp"),
    (
        "platform.discord.command.reload_skills.description",
        "skills",
    ),
];
#[rustfmt::skip]
const NATIVE: &[(&str, &str, &[NativeArg], Option<&str>, Option<&str>)] = &[
    ("new", "platform.discord.command.new.description", &[], Some("/reset"), Some("platform.discord.command.new.followup")),
    ("reset", "platform.discord.command.reset.description", &[], Some("/reset"), Some("platform.discord.command.reset.followup")),
    ("model", "platform.discord.command.model.description", &[("name", "str", false, "platform.discord.command.model.arg_name", &[])], Some("/model {name}"), None),
    ("reasoning", "platform.discord.command.reasoning.description", &[("effort", "str", false, "platform.discord.command.reasoning.arg_effort", REASONING_CHOICES)], Some("/reasoning {effort}"), None),
    ("personality", "platform.discord.command.personality.description", &[("name", "str", false, "platform.discord.command.personality.arg_name", &[])], Some("/personality {name}"), None),
    ("retry", "platform.discord.command.retry.description", &[], Some("/retry"), Some("platform.discord.command.retry.followup")),
    ("undo", "platform.discord.command.undo.description", &[], Some("/undo"), None),
    ("status", "platform.discord.command.status.description", &[], Some("/status"), Some("platform.discord.command.status.followup")),
    ("sethome", "slash.sethome.description", &[], Some("/sethome"), None),
    ("stop", "platform.discord.command.stop.description", &[], Some("/stop"), Some("platform.discord.command.stop.followup")),
    ("steer", "platform.discord.command.steer.description", &[("prompt", "str", true, "platform.discord.command.steer.arg_prompt", &[])], Some("/steer {prompt}"), None),
    ("plan", "platform.discord.command.plan.description", &[("task", "str", false, "platform.discord.command.plan.arg_task", &[])], Some("/plan {task}"), None),
    ("compress", "platform.discord.command.compress.description", &[], Some("/compress"), None),
    ("title", "platform.discord.command.title.description", &[("name", "str", false, "platform.discord.command.title.arg_name", &[])], Some("/title {name}"), None),
    ("resume", "slash.resume.description", &[("name", "str", false, "platform.discord.command.resume.arg_name", &[])], Some("/resume {name}"), None),
    ("usage", "platform.discord.command.usage.description", &[], Some("/usage"), None),
    ("help", "platform.discord.command.help.description", &[], Some("/help"), None),
    ("insights", "slash.insights.description", &[("days", "int", false, "platform.discord.command.insights.arg_days", &[])], Some("/insights {days}"), None),
    ("reload", "slash.reload.description", &[("target", "str", false, "platform.discord.command.reload.arg_target", RELOAD_CHOICES)], Some("/reload {target}"), None),
    ("update", "slash.update.description", &[], Some("/update"), Some("platform.discord.command.update.followup")),
    ("restart", "platform.discord.command.restart.description", &[], Some("/restart"), Some("platform.discord.command.restart.followup")),
    ("approve", "slash.approve.description", &[("scope", "str", false, "platform.discord.command.approve.arg_scope", &[])], Some("/approve {scope}"), None),
    ("deny", "platform.discord.command.deny.description", &[("scope", "str", false, "platform.discord.command.deny.arg_scope", &[])], Some("/deny {scope}"), None),
    ("thread", "platform.discord.command.thread.description", &[], None, None),
    ("queue", "platform.discord.command.queue.description", &[("prompt", "str", true, "platform.discord.command.queue.arg_prompt", &[])], Some("/queue {prompt}"), Some("platform.discord.command.queue.followup")),
    ("bg", "slash.bg.description", &[("prompt", "str", true, "platform.discord.command.bg.arg_prompt", &[])], Some("/bg {prompt}"), Some("platform.discord.command.bg.followup")),
    ("btw", "platform.discord.command.btw.description", &[("question", "str", true, "platform.discord.command.btw.arg_question", &[])], Some("/btw {question}"), Some("platform.discord.command.btw.followup")),
];

/// Test seams; production uses the defaults.
#[derive(Clone)]
pub struct DiscordOptions {
    pub api_base: String,
    pub gateway_url: String,
    pub sleep: SleepFn,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// Pause between slash-command sync mutations (Discord's small command bucket).
    pub sync_interval: Duration,
}

impl Default for DiscordOptions {
    fn default() -> Self {
        DiscordOptions {
            api_base: DEFAULT_API_BASE.into(),
            gateway_url: DEFAULT_GATEWAY_URL.into(),
            sleep: tokio_sleep(),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            sync_interval: COMMAND_SYNC_MUTATION_INTERVAL,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Channel {
    kind: u64,
    name: String,
    parent_id: Option<String>,
    guild_id: Option<String>,
    topic: Option<String>,
}

impl Channel {
    fn is_thread(&self) -> bool {
        matches!(self.kind, 10..=12)
    }
    fn is_forum(&self) -> bool {
        matches!(self.kind, 15 | 16)
    }
    fn is_dm(&self) -> bool {
        matches!(self.kind, 1 | 3)
    }
}

#[derive(Default)]
struct State {
    bot_id: String,
    app_id: String,
    session_id: Option<String>,
    resume_url: Option<String>,
    seq: Option<i64>,
    channels: HashMap<String, Channel>,
    guild_names: HashMap<String, String>,
    next_prompt_id: u64,
    approvals: HashMap<u64, (String, Option<String>)>,
    slash_confirm: HashMap<String, String>,
    clarify: HashMap<String, Vec<String>>,
    typing: HashMap<String, JoinHandle<()>>,
    last_overflow_preview: HashMap<(String, String), String>,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    threads: Vec<String>,
    commands: Option<Vec<(String, String, String)>>,
    lock_held: bool,
    fatal: Option<String>,
}

pub struct DiscordAdapter {
    inner: Arc<Inner>,
}

struct Inner {
    home: PathBuf,
    lang: String,
    s: Settings,
    token: String,
    rest: Rest,
    gateway_url: String,
    backoff: (Duration, Duration),
    sync_interval: Duration,
    reply_to_mode: String,
    st: Mutex<State>,
    stop: Stop,
    ready: tokio::sync::Notify,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Per-channel FIFO lanes so one channel's messages are handled in arrival order.
    lanes: Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<Value>>>,
    sink: Mutex<Option<InboundSink>>,
    connected: AtomicBool,
}

fn truncate_component(text: &str, limit: usize) -> String {
    // Discord counts UTF-16 units; the ellipsis rides inside the cap.
    if hermes_gateway::platform::utf16_len(text) <= limit {
        return text.to_string();
    }
    let keep = hermes_gateway::platform::custom_unit_to_cp(
        text,
        limit - 1,
        hermes_gateway::platform::utf16_len,
    );
    format!("{}…", text.chars().take(keep).collect::<String>())
}

fn str_of(v: Option<&Value>) -> Option<String> {
    v.filter(|v| !v.is_null()).map(crate::util::scalar_str)
}

/// Discord display name: member nick > global name > username (discord.py `display_name`).
fn display_name(msg: &Value) -> String {
    msg.pointer("/member/nick")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            msg.pointer("/author/global_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| msg.pointer("/author/username").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

fn raw_mentioned_ids(content: &str) -> HashSet<String> {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"<@!?(\d+)>").unwrap());
    RE.captures_iter(content)
        .map(|c| c[1].to_string())
        .collect()
}

/// Placeholder thread name with mention syntax stripped (`_derive_auto_thread_name`).
fn derive_thread_name(content: &str, fallback: &str) -> String {
    static M: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"<@[!&]?\d+>|<#\d+>").unwrap());
    static WS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\s+").unwrap());
    let c = M.replace_all(content.trim(), "");
    let c = WS.replace_all(&c, " ").trim().to_string();
    let n = c.chars().count();
    if n == 0 {
        fallback.to_string()
    } else if n > 80 {
        format!("{}...", c.chars().take(77).collect::<String>())
    } else {
        c
    }
}

/// Forum post title from the first line (`_derive_forum_thread_name`).
fn derive_forum_thread_name(message: &str, fallback: &str) -> String {
    let first = message
        .trim()
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches('#')
        .trim();
    let name = derive_thread_name(first, fallback);
    if name.chars().count() > 100 {
        name.chars().take(100).collect()
    } else {
        name
    }
}

/// Upstream `_is_length_overflow_error`.
fn is_length_overflow(e: &DiscordError) -> bool {
    let t = e.to_string().to_lowercase();
    t.contains("error code: 50035")
        && (t.contains("2000 or fewer") || t.contains("fewer in length"))
}

/// Upstream `_is_reply_reference_rejected`.
fn is_reply_reference_rejected(e: &DiscordError) -> bool {
    let t = e.to_string();
    (t.contains("error code: 50035") && t.contains("Cannot reply to a system message"))
        || t.contains("error code: 10008")
}

fn send_failure(e: &DiscordError) -> SendResult {
    if e.is_transport() {
        return SendResult {
            success: false,
            error: Some("send_path_degraded".into()),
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

impl DiscordAdapter {
    /// Adapter for `platforms.discord`; `None` without a token.
    pub fn new(
        home: &Path,
        lang: &str,
        gw: Arc<GatewayConfig>,
        opts: DiscordOptions,
    ) -> Option<Self> {
        let pc = gw.platforms.get("discord")?.clone();
        let token = pc
            .token
            .clone()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())?;
        let s = Settings { gw, pc };
        let reply_to_mode = s
            .env("DISCORD_REPLY_TO_MODE")
            .unwrap_or_else(|| s.pc.reply_to_mode.clone())
            .trim()
            .to_lowercase();
        let threads = std::fs::read_to_string(home.join(THREADS_FILE))
            .ok()
            .and_then(|r| serde_json::from_str::<Vec<Value>>(r.trim_start_matches('\u{feff}')).ok())
            .map(|v| v.iter().map(crate::util::scalar_str).collect())
            .unwrap_or_default();
        let next_prompt_id = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000_000) as u64 + 1;
        Some(DiscordAdapter {
            inner: Arc::new(Inner {
                home: home.to_path_buf(),
                lang: lang.to_string(),
                rest: Rest::new(&opts.api_base, &token, opts.sleep.clone()),
                gateway_url: opts.gateway_url,
                backoff: (opts.backoff_min, opts.backoff_max),
                sync_interval: opts.sync_interval,
                reply_to_mode: if reply_to_mode.is_empty() {
                    "first".into()
                } else {
                    reply_to_mode
                },
                token,
                s,
                st: Mutex::new(State {
                    threads,
                    next_prompt_id,
                    ..Default::default()
                }),
                stop: Stop::new(),
                ready: tokio::sync::Notify::new(),
                tasks: Mutex::new(Vec::new()),
                lanes: Mutex::new(HashMap::new()),
                sink: Mutex::new(None),
                connected: AtomicBool::new(false),
            }),
        })
    }
}

impl Inner {
    fn t(&self, key: &str, args: &[(&str, &str)]) -> String {
        hermes_core::i18n::t(&self.home, &self.lang, key, args)
    }

    fn sink(&self) -> Option<InboundSink> {
        self.sink.lock().unwrap().clone()
    }

    // ---- gates ----------------------------------------------------------------------------

    /// `_gate_raw`: env first (legacy precedence), then `extra`.
    fn gate_set(&self, key: &str, env: &str) -> BTreeSet<String> {
        csv_set(self.s.raw(key, env).as_ref())
    }

    /// `_extra_or_env_flag`.
    fn flag(&self, key: &str, env: &str, default: &str, truthy: bool) -> bool {
        let v = self
            .s
            .raw(key, env)
            .unwrap_or(Value::String(default.into()));
        if let Value::Bool(b) = v {
            return b;
        }
        let t = crate::util::scalar_str(&v).trim().to_lowercase();
        if truthy {
            matches!(t.as_str(), "true" | "1" | "yes" | "on")
        } else {
            !matches!(t.as_str(), "false" | "0" | "no" | "off")
        }
    }

    fn allowed_users(&self) -> BTreeSet<String> {
        self.gate_set("allow_from", "DISCORD_ALLOWED_USERS")
    }

    fn allowed_roles(&self) -> BTreeSet<String> {
        self.gate_set("allowed_roles", "DISCORD_ALLOWED_ROLES")
    }

    fn free_channels(&self) -> BTreeSet<String> {
        match self.s.extra().get("free_response_channels") {
            Some(v) => csv_set(Some(v)),
            None => csv_set(
                self.s
                    .env("DISCORD_FREE_RESPONSE_CHANNELS")
                    .map(Value::String)
                    .as_ref(),
            ),
        }
    }

    fn allow_bots(&self) -> String {
        let raw = self
            .s
            .raw("allow_bots", "DISCORD_ALLOW_BOTS")
            .map(|v| crate::util::scalar_str(&v))
            .unwrap_or_default();
        let r = raw.trim().to_lowercase();
        if r.is_empty() { "none".into() } else { r }
    }

    fn bots_require_inline_mention(&self) -> bool {
        match self.s.extra().get("bots_require_inline_mention") {
            Some(Value::String(s)) => {
                matches!(s.to_lowercase().as_str(), "true" | "1" | "yes" | "on")
            }
            _ => self.flag(
                "bots_require_inline_mention",
                "DISCORD_BOTS_REQUIRE_INLINE_MENTION",
                "true",
                true,
            ),
        }
    }

    fn in_bot_thread(&self, channel_id: &str, is_thread: bool) -> bool {
        is_thread
            && self
                .st
                .lock()
                .unwrap()
                .threads
                .iter()
                .any(|t| t == channel_id)
            && !self.flag(
                "thread_require_mention",
                "DISCORD_THREAD_REQUIRE_MENTION",
                "false",
                true,
            )
    }

    fn mark_thread(&self, thread_id: &str) {
        let snapshot = {
            let mut st = self.st.lock().unwrap();
            if st.threads.iter().any(|t| t == thread_id) {
                return;
            }
            st.threads.push(thread_id.to_string());
            let n = st.threads.len();
            if n > THREADS_MAX {
                st.threads.drain(..n - THREADS_MAX);
            }
            st.threads.clone()
        };
        let body = serde_json::to_string(&snapshot).unwrap_or_default();
        if let Err(e) = hermes_core::fsutil::atomic_write(
            &self.home.join(THREADS_FILE),
            body.as_bytes(),
            hermes_core::fsutil::Mode::Preserve,
        ) {
            debug!("[Discord] thread participation persist failed: {e}");
        }
    }

    fn channel_keys(&self, channel_id: &str, ch: &Channel) -> BTreeSet<String> {
        let mut keys = BTreeSet::from([channel_id.to_string()]);
        if !ch.name.is_empty() {
            keys.insert(ch.name.clone());
            keys.insert(format!("#{}", ch.name));
        }
        if let Some(p) = &ch.parent_id {
            keys.insert(p.clone());
            if let Some(pc) = self.st.lock().unwrap().channels.get(p) {
                if !pc.name.is_empty() {
                    keys.insert(pc.name.clone());
                    keys.insert(format!("#{}", pc.name));
                }
            }
        }
        keys
    }

    /// `_is_allowed_user`: user/role allowlists (OR), pairing grant, allow-all, else a validated
    /// allowed channel when no user/role list exists.
    fn is_allowed_user(
        &self,
        src: &SessionSource,
        member_roles: &[String],
        channel_keys: Option<&BTreeSet<String>>,
    ) -> (bool, bool) {
        if hermes_gateway::authz::is_user_authorized(&self.home, &self.s.gw, src) {
            return (true, false);
        }
        let roles = self.allowed_roles();
        // Role checks are guild-scoped; DMs authorize by user id only.
        if !roles.is_empty()
            && src.scope_id.is_some()
            && member_roles.iter().any(|r| roles.contains(r))
        {
            return (true, true);
        }
        if self.allowed_users().is_empty() && roles.is_empty() {
            let allowed = self.gate_set("allowed_channels", "DISCORD_ALLOWED_CHANNELS");
            if let Some(keys) = channel_keys {
                if !allowed.is_empty()
                    && (allowed.contains("*") || keys.iter().any(|k| allowed.contains(k)))
                {
                    return (true, false);
                }
            }
        }
        (false, false)
    }

    async fn channel(&self, id: &str) -> Option<Channel> {
        if let Some(c) = self.st.lock().unwrap().channels.get(id).cloned() {
            return Some(c);
        }
        let v = self.rest.get(&format!("/channels/{id}")).await.ok()?;
        let c = channel_from(&v);
        self.st
            .lock()
            .unwrap()
            .channels
            .insert(id.to_string(), c.clone());
        Some(c)
    }

    fn remember_channel(&self, v: &Value) {
        if let Some(id) = str_of(v.get("id")) {
            self.st.lock().unwrap().channels.insert(id, channel_from(v));
        }
    }

    // ---- ingress --------------------------------------------------------------------------

    fn dedup(&self, id: &str) -> bool {
        let mut st = self.st.lock().unwrap();
        if !st.seen.insert(id.to_string()) {
            return true;
        }
        st.seen_order.push_back(id.to_string());
        while st.seen_order.len() > DEDUP_CAP {
            if let Some(old) = st.seen_order.pop_front() {
                st.seen.remove(&old);
            }
        }
        false
    }

    async fn on_message(self: &Arc<Self>, msg: Value) {
        let id = str_of(msg.get("id")).unwrap_or_default();
        if id.is_empty() || self.dedup(&id) {
            return;
        }
        let bot_id = self.st.lock().unwrap().bot_id.clone();
        let author_id = str_of(msg.pointer("/author/id")).unwrap_or_default();
        if author_id == bot_id {
            return;
        }
        let kind = msg.get("type").and_then(Value::as_u64).unwrap_or(0);
        if kind != 0 && kind != 19 {
            return;
        }
        let channel_id = str_of(msg.get("channel_id")).unwrap_or_default();
        let guild_id = str_of(msg.get("guild_id"));
        let mut ch = if guild_id.is_none() {
            Channel {
                kind: 1,
                ..Default::default()
            }
        } else {
            self.channel(&channel_id).await.unwrap_or_default()
        };
        if ch.guild_id.is_none() {
            ch.guild_id = guild_id.clone();
        }
        let is_dm = guild_id.is_none() || ch.is_dm();
        let is_thread = ch.is_thread();
        let content = msg
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let mentions: Vec<Value> = msg
            .get("mentions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let raw_ids = raw_mentioned_ids(&content);
        let raw_self = !bot_id.is_empty() && raw_ids.contains(&bot_id);
        let self_mentioned = raw_self
            || mentions
                .iter()
                .any(|m| str_of(m.get("id")).as_deref() == Some(bot_id.as_str()));
        let is_bot_author = msg.pointer("/author/bot").and_then(Value::as_bool) == Some(true)
            || msg.get("webhook_id").is_some_and(|w| !w.is_null());
        let keys = (!is_dm).then(|| self.channel_keys(&channel_id, &ch));
        let mut source = SessionSource {
            platform: "discord".into(),
            chat_id: channel_id.clone(),
            chat_type: if is_dm {
                "dm".into()
            } else if is_thread {
                "thread".into()
            } else {
                "group".into()
            },
            user_id: Some(author_id.clone()),
            user_name: Some(display_name(&msg)),
            is_bot: is_bot_author,
            scope_id: guild_id.clone(),
            message_id: Some(id.clone()),
            ..Default::default()
        };
        // Admission (`_discord_message_admission`).
        if is_bot_author {
            match self.allow_bots().as_str() {
                "none" => return,
                "mentions" if !self_mentioned => return,
                _ => {}
            }
            if self.bots_require_inline_mention() && !raw_self {
                return;
            }
        } else {
            let roles: Vec<String> = msg
                .pointer("/member/roles")
                .and_then(Value::as_array)
                .map(|r| r.iter().map(crate::util::scalar_str).collect())
                .unwrap_or_default();
            let (ok, by_role) = self.is_allowed_user(&source, &roles, keys.as_ref());
            if !ok {
                debug!("[Discord] Ignoring message from unauthorized user {author_id}");
                return;
            }
            source.role_authorized = by_role;
        }
        if !is_dm && (!mentions.is_empty() || self_mentioned) {
            let other_bots = mentions.iter().any(|m| {
                m.get("bot").and_then(Value::as_bool) == Some(true)
                    && str_of(m.get("id")).as_deref() != Some(bot_id.as_str())
            });
            if other_bots && !self_mentioned {
                return;
            }
            let ignore_no_mention = self
                .s
                .env("DISCORD_IGNORE_NO_MENTION")
                .unwrap_or_else(|| "true".into())
                .to_lowercase();
            if matches!(ignore_no_mention.as_str(), "true" | "1" | "yes")
                && !self_mentioned
                && !other_bots
                && !self.in_bot_thread(&channel_id, is_thread)
            {
                let free = self.free_channels();
                if !free.contains("*")
                    && !keys
                        .as_ref()
                        .is_some_and(|k| k.iter().any(|x| free.contains(x)))
                {
                    return;
                }
            }
        }
        // `_handle_message`.
        let mut text = content.clone();
        let mention_prefix = self_mentioned;
        if mention_prefix && !bot_id.is_empty() {
            text = text.replace(&format!("<@{bot_id}>"), "").trim().to_string();
            text = text
                .replace(&format!("<@!{bot_id}>"), "")
                .trim()
                .to_string();
        }
        let mut parent_id = is_thread.then(|| ch.parent_id.clone()).flatten();
        let mut is_free = false;
        if let Some(keys) = &keys {
            let allowed = self.gate_set("allowed_channels", "DISCORD_ALLOWED_CHANNELS");
            if !allowed.is_empty()
                && !allowed.contains("*")
                && !keys.iter().any(|k| allowed.contains(k))
            {
                return;
            }
            let ignored = self.gate_set("ignored_channels", "DISCORD_IGNORED_CHANNELS");
            if ignored.contains("*") || keys.iter().any(|k| ignored.contains(k)) {
                return;
            }
            let free = self.free_channels();
            is_free = free.contains("*") || keys.iter().any(|k| free.contains(k));
            let require_mention =
                self.flag("require_mention", "DISCORD_REQUIRE_MENTION", "true", false);
            if require_mention
                && !is_free
                && !self.in_bot_thread(&channel_id, is_thread)
                && !self_mentioned
            {
                return;
            }
        }
        let mut chat_id = channel_id.clone();
        let mut thread_id = is_thread.then(|| channel_id.clone());
        let mut auto_threaded: Option<String> = None;
        if let Some(keys) = keys.as_ref().filter(|_| !is_thread) {
            let no_thread = self.gate_set("no_thread_channels", "DISCORD_NO_THREAD_CHANNELS");
            let skip = keys.iter().any(|k| no_thread.contains(k))
                || (is_free
                    && !self.flag(
                        "free_response_auto_thread",
                        "DISCORD_FREE_RESPONSE_AUTO_THREAD",
                        "false",
                        true,
                    ));
            let auto_thread = self.flag("auto_thread", "DISCORD_AUTO_THREAD", "true", true);
            if auto_thread && !skip && kind != 19 && !ch.is_forum() {
                let name = derive_thread_name(
                    &content,
                    &self.t("platform.discord.thread.default_name", &[]),
                );
                match self
                    .auto_create_thread(&channel_id, &id, &name, &display_name(&msg))
                    .await
                {
                    Some(tid) => {
                        self.dedup(&tid);
                        parent_id = Some(channel_id.clone());
                        chat_id = tid.clone();
                        thread_id = Some(tid.clone());
                        auto_threaded = Some(name);
                        self.mark_thread(&tid);
                    }
                    None => {
                        let warning = self.t("platform.discord.thread.auto_create_failed", &[]);
                        let _ = self
                            .rest
                            .post(
                                &format!("/channels/{channel_id}/messages"),
                                &json!({"content": warning}),
                            )
                            .await;
                        return;
                    }
                }
            }
        }
        let attachments: Vec<Value> = msg
            .get("attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .chain(
                msg.pointer("/referenced_message/attachments")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            )
            .collect();
        let msg_type = if text.starts_with('/') {
            MessageType::Command
        } else if let Some(a) = attachments.first() {
            attachment_type(a)
        } else {
            MessageType::Text
        };
        let guild_name = guild_id
            .as_ref()
            .and_then(|g| self.st.lock().unwrap().guild_names.get(g).cloned());
        source.chat_id = chat_id.clone();
        source.thread_id = thread_id.clone();
        source.chat_type = if is_dm {
            "dm".into()
        } else if thread_id.is_some() {
            "thread".into()
        } else {
            "group".into()
        };
        source.chat_name = Some(if is_dm {
            msg.pointer("/author/username")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        } else if thread_id.is_some() {
            auto_threaded.clone().unwrap_or_else(|| ch.name.clone())
        } else {
            match &guild_name {
                Some(g) => format!("{g} / #{}", ch.name),
                None => ch.name.clone(),
            }
        });
        source.chat_topic = ch.topic.clone().or_else(|| {
            parent_id.as_ref().and_then(|p| {
                self.st
                    .lock()
                    .unwrap()
                    .channels
                    .get(p)
                    .and_then(|c| c.topic.clone())
            })
        });
        source.parent_chat_id = parent_id.clone();
        source.auto_thread_created = auto_threaded.is_some();
        let (media_urls, media_types, injected) = self.collect_attachments(&attachments).await;
        if !injected.is_empty() {
            text = if text.is_empty() {
                injected.join("\n\n")
            } else {
                format!("{text}\n\n{}", injected.join("\n\n"))
            };
        }
        if text.trim().is_empty() {
            if mention_prefix && media_urls.is_empty() {
                info!("[Discord] Ignoring mention-only message from {author_id} in {channel_id}");
                return;
            }
            text = NO_TEXT_PLACEHOLDER.into();
        }
        let reply_to_message_id = str_of(msg.pointer("/message_reference/message_id"));
        let reply_to_text = msg
            .pointer("/referenced_message/content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let (prompt, skills) = self.channel_bindings(&chat_id, parent_id.as_deref());
        let event = MessageEvent {
            text,
            message_type: msg_type,
            source,
            message_id: Some(id.clone()),
            media_urls,
            media_types,
            reply_to_is_own_message: msg
                .pointer("/referenced_message/author/id")
                .and_then(Value::as_str)
                == Some(bot_id.as_str()),
            reply_to_message_id,
            reply_to_text,
            channel_prompt: prompt,
            auto_skill: skills,
            ..Default::default()
        };
        if let Some(t) = &thread_id {
            self.mark_thread(t);
        }
        if let Some(sink) = self.sink() {
            let _ = sink.send(Inbound::Message(event));
        }
    }

    /// `channel_prompts` / `channel_skill_bindings` (exact channel first, then parent).
    fn channel_bindings(
        &self,
        channel_id: &str,
        parent: Option<&str>,
    ) -> (Option<String>, Vec<String>) {
        let extra = self.s.extra();
        let prompt = extra
            .get("channel_prompts")
            .and_then(Value::as_object)
            .and_then(|p| {
                let pick = |k: &str| {
                    p.get(k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                };
                pick(channel_id).or_else(|| parent.and_then(pick))
            });
        let skills = extra
            .get("channel_skill_bindings")
            .and_then(Value::as_array)
            .and_then(|bs| {
                let find = |cid: &str| {
                    bs.iter()
                        .find(|b| str_of(b.get("id")).as_deref() == Some(cid))
                        .and_then(|b| match b.get("skills").or_else(|| b.get("skill")) {
                            Some(Value::Array(a)) => {
                                Some(a.iter().map(crate::util::scalar_str).collect::<Vec<_>>())
                            }
                            Some(Value::String(s)) => Some(vec![s.clone()]),
                            _ => None,
                        })
                };
                find(channel_id).or_else(|| parent.and_then(find))
            })
            .unwrap_or_default();
        (prompt, skills)
    }

    async fn auto_create_thread(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
        by: &str,
    ) -> Option<String> {
        for attempt in 0..2 {
            let body = json!({"name": name, "auto_archive_duration": 1440});
            match self
                .rest
                .post(
                    &format!("/channels/{channel_id}/messages/{message_id}/threads"),
                    &body,
                )
                .await
            {
                Ok(t) => {
                    self.remember_channel(&t);
                    return str_of(t.get("id"));
                }
                Err(direct) => {
                    let seed = json!({"content": self.t("platform.discord.thread.seed_message", &[("name", name)])});
                    let fallback = async {
                        let m = self
                            .rest
                            .post(&format!("/channels/{channel_id}/messages"), &seed)
                            .await?;
                        let mid = str_of(m.get("id")).unwrap_or_default();
                        self.rest
                            .post(
                                &format!("/channels/{channel_id}/messages/{mid}/threads"),
                                &body,
                            )
                            .await
                    };
                    match fallback.await {
                        Ok(t) => {
                            self.remember_channel(&t);
                            return str_of(t.get("id"));
                        }
                        Err(fb) => {
                            if attempt == 0 {
                                tokio::time::sleep(Duration::from_millis(750)).await;
                                continue;
                            }
                            warn!(
                                "[Discord] Auto-thread creation failed after retry (by {by}). Direct error: {direct}. Fallback error: {fb}"
                            );
                        }
                    }
                }
            }
        }
        None
    }

    fn max_attachment_bytes(&self) -> u64 {
        let raw = self
            .s
            .extra()
            .get("max_attachment_bytes")
            .map(crate::util::scalar_str)
            .or_else(|| self.s.env("DISCORD_MAX_ATTACHMENT_BYTES"));
        match raw.as_deref().map(str::trim) {
            None | Some("") => 32 * 1024 * 1024,
            Some(r) => r.parse().unwrap_or_else(|_| {
                warn!("[Discord] Invalid max_attachment_bytes value {r:?}, falling back to 32 MiB");
                32 * 1024 * 1024
            }),
        }
    }

    /// Download attachments into the media cache; text documents are inlined.
    async fn collect_attachments(&self, atts: &[Value]) -> (Vec<String>, Vec<String>, Vec<String>) {
        let (mut urls, mut types, mut inject) = (Vec::new(), Vec::new(), Vec::new());
        let cap = self.max_attachment_bytes();
        for a in atts {
            let url = a.get("url").and_then(Value::as_str).unwrap_or_default();
            let name = a
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("file")
                .to_string();
            let ctype = a
                .get("content_type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_lowercase();
            let size = a.get("size").and_then(Value::as_u64).unwrap_or(0);
            if cap > 0 && size > cap {
                inject.push(format!(
                    "[Attachment '{name}' is too large ({size} bytes); maximum is {cap} bytes.]"
                ));
                continue;
            }
            let bytes = match self.rest.download(url, cap).await {
                Ok(b) => b,
                Err(e) => {
                    warn!("[Discord] Failed to download attachment {name}: {e}");
                    continue;
                }
            };
            match hermes_gateway::media::cache_media_bytes(&self.home, &bytes, &name, &ctype, None)
            {
                Ok(Some(c)) => {
                    urls.push(c.path.to_string_lossy().into_owned());
                    types.push(c.media_type.clone());
                    let ext = Path::new(&name)
                        .extension()
                        .map(|e| e.to_string_lossy().to_lowercase())
                        .unwrap_or_default();
                    let textual = ctype.starts_with("text/")
                        || matches!(
                            ext.as_str(),
                            "txt"
                                | "md"
                                | "csv"
                                | "json"
                                | "log"
                                | "yaml"
                                | "yml"
                                | "xml"
                                | "toml"
                                | "py"
                                | "js"
                                | "ts"
                                | "sh"
                        );
                    if c.kind == "document" && textual && bytes.len() <= 100 * 1024 {
                        if let Ok(t) = String::from_utf8(bytes) {
                            inject.push(format!("[Content of {}]:\n{t}", c.display_name));
                        }
                    }
                }
                _ => warn!("[Discord] Failed to cache attachment {name}"),
            }
        }
        (urls, types, inject)
    }

    // ---- egress ---------------------------------------------------------------------------

    fn reference(
        &self,
        reply_to: Option<&str>,
        channel_id: &str,
        guild: Option<&str>,
    ) -> Option<Value> {
        let r = reply_to.filter(|_| self.reply_to_mode != "off")?;
        r.parse::<u64>().ok()?;
        let mut v = json!({"message_id": r, "channel_id": channel_id, "fail_if_not_exists": false});
        if let Some(g) = guild {
            v["guild_id"] = g.into();
        }
        Some(v)
    }

    fn allowed_mentions(&self) -> Value {
        let am = self
            .s
            .extra()
            .get("allow_mentions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let b = |name: &str, key: &str, default: bool| -> bool {
            if let Some(v) = self
                .s
                .env(&format!("DISCORD_ALLOW_MENTION_{}", name.to_uppercase()))
            {
                return crate::util::truthy_str(&v);
            }
            match am.get(key) {
                Some(Value::Bool(b)) => *b,
                Some(v) => crate::util::truthy_str(&crate::util::scalar_str(v)),
                None => default,
            }
        };
        let mut parse = Vec::new();
        if b("everyone", "everyone", false) {
            parse.push("everyone");
        }
        if b("roles", "roles", false) {
            parse.push("roles");
        }
        if b("users", "users", true) {
            parse.push("users");
        }
        json!({"parse": parse, "replied_user": b("replied_user", "replied_user", true)})
    }

    async fn post_message(
        &self,
        channel_id: &str,
        content: &str,
        reference: Option<Value>,
    ) -> Result<Value, DiscordError> {
        let mut body = json!({"content": content, "allowed_mentions": self.allowed_mentions()});
        if let Some(r) = reference {
            body["message_reference"] = r;
        }
        self.rest
            .post(&format!("/channels/{channel_id}/messages"), &body)
            .await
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
                error: Some("send_path_degraded".into()),
                retryable: true,
                ..Default::default()
            };
        }
        if content.trim().is_empty() {
            warn!("[Discord] Dropped empty message to chat={chat_id} (caller bug)");
            return SendResult::err("Refusing to send empty message");
        }
        let target = str_of(meta.get("thread_id"))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| chat_id.to_string());
        let Some(channel) = self.channel(&target).await else {
            return SendResult::err(if target != chat_id {
                format!("Thread {target} not found")
            } else {
                format!("Channel {chat_id} not found")
            });
        };
        if channel.is_forum() {
            return self.send_to_forum(&target, content).await;
        }
        let formatted = crate::format::convert_table_to_bullets(content);
        let chunks = truncate_message(&formatted, MAX_MESSAGE_LENGTH, None);
        let mut reference = self.reference(reply_to, &target, channel.guild_id.as_deref());
        let mut ids = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let r = if self.reply_to_mode == "all" || i == 0 {
                reference.clone()
            } else {
                None
            };
            let had_ref = r.is_some();
            let res = match self.post_message(&target, chunk, r).await {
                Err(e) if had_ref && is_reply_reference_rejected(&e) => {
                    warn!(
                        "[Discord] Reply target {reply_to:?} rejected the reply reference; retrying send without reply reference"
                    );
                    reference = None;
                    self.post_message(&target, chunk, None).await
                }
                other => other,
            };
            match res {
                Ok(m) => ids.push(str_of(m.get("id")).unwrap_or_default()),
                Err(e) => {
                    warn!("[Discord] Failed to send Discord message: {e}");
                    let mut r = send_failure(&e);
                    if !ids.is_empty() {
                        r.partial_overflow = true;
                        r.message_id = ids.last().cloned();
                        r.continuation_message_ids = ids[1..].to_vec();
                    }
                    return r;
                }
            }
        }
        SendResult {
            success: true,
            message_id: ids.first().cloned(),
            continuation_message_ids: ids.get(1..).unwrap_or_default().to_vec(),
            ..Default::default()
        }
    }

    async fn send_to_forum(&self, forum_id: &str, content: &str) -> SendResult {
        let formatted = crate::format::convert_table_to_bullets(content);
        let chunks = truncate_message(&formatted, MAX_MESSAGE_LENGTH, None);
        let name = derive_forum_thread_name(
            content,
            &self.t("platform.discord.forum.default_title", &[]),
        );
        let starter = chunks.first().cloned().unwrap_or_else(|| name.clone());
        let body = json!({"name": name, "message": {"content": starter, "allowed_mentions": self.allowed_mentions()}});
        let thread = match self
            .rest
            .post(&format!("/channels/{forum_id}/threads"), &body)
            .await
        {
            Ok(t) => t,
            Err(e) => return SendResult::err(format!("Forum thread creation failed: {e}")),
        };
        let thread_id = str_of(thread.get("id")).unwrap_or_default();
        self.remember_channel(&thread);
        let mut ids =
            vec![str_of(thread.pointer("/message/id")).unwrap_or_else(|| thread_id.clone())];
        for chunk in chunks.iter().skip(1) {
            match self.post_message(&thread_id, chunk, None).await {
                Ok(m) => ids.push(str_of(m.get("id")).unwrap_or_default()),
                Err(e) => warn!(
                    "[Discord] Failed to send follow-up chunk to forum thread {thread_id}: {e}"
                ),
            }
        }
        SendResult {
            success: true,
            message_id: ids.first().cloned(),
            continuation_message_ids: ids[1..].to_vec(),
            ..Default::default()
        }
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
        let path = format!("/channels/{chat_id}/messages/{message_id}");
        let key = (chat_id.to_string(), message_id.to_string());
        let mut formatted = crate::format::convert_table_to_bullets(content);
        let mut saturated = false;
        if finalize {
            self.st.lock().unwrap().last_overflow_preview.remove(&key);
        }
        if char_len(&formatted) > MAX_MESSAGE_LENGTH {
            if finalize {
                return self.edit_overflow_split(chat_id, message_id, content).await;
            }
            formatted = truncate_message(&formatted, MAX_MESSAGE_LENGTH, None)
                .into_iter()
                .next()
                .unwrap_or_default();
            saturated = true;
            if self.st.lock().unwrap().last_overflow_preview.get(&key) == Some(&formatted) {
                return SendResult::ok(Some(message_id.to_string()));
            }
        } else if !finalize {
            self.st.lock().unwrap().last_overflow_preview.remove(&key);
        }
        match self.rest.patch(&path, &json!({"content": formatted})).await {
            Ok(_) => {
                if saturated {
                    self.st
                        .lock()
                        .unwrap()
                        .last_overflow_preview
                        .insert(key, formatted);
                }
                SendResult::ok(Some(message_id.to_string()))
            }
            Err(e) if is_length_overflow(&e) => {
                if finalize {
                    return self.edit_overflow_split(chat_id, message_id, content).await;
                }
                let truncated = truncate_message(&formatted, MAX_MESSAGE_LENGTH, None)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                if self.st.lock().unwrap().last_overflow_preview.get(&key) == Some(&truncated) {
                    return SendResult::ok(Some(message_id.to_string()));
                }
                if let Err(e) = self.rest.patch(&path, &json!({"content": truncated})).await {
                    return SendResult::err(e.to_string());
                }
                self.st
                    .lock()
                    .unwrap()
                    .last_overflow_preview
                    .insert(key, truncated);
                SendResult::ok(Some(message_id.to_string()))
            }
            Err(e) => {
                warn!("[Discord] Failed to edit Discord message {message_id}: {e}");
                SendResult {
                    success: false,
                    error: Some(e.to_string()),
                    ..Default::default()
                }
            }
        }
    }

    async fn edit_overflow_split(
        &self,
        chat_id: &str,
        message_id: &str,
        content: &str,
    ) -> SendResult {
        let formatted = crate::format::convert_table_to_bullets(content);
        let chunks = truncate_message(&formatted, MAX_MESSAGE_LENGTH, None);
        let path = format!("/channels/{chat_id}/messages/{message_id}");
        if let Err(e) = self
            .rest
            .patch(
                &path,
                &json!({"content": chunks.first().cloned().unwrap_or(formatted.clone())}),
            )
            .await
        {
            return SendResult::err(e.to_string());
        }
        if chunks.len() <= 1 {
            return SendResult::ok(Some(message_id.to_string()));
        }
        let mut prev = message_id.to_string();
        let mut cont: Vec<String> = Vec::new();
        for chunk in &chunks[1..] {
            let r = json!({"message_id": prev, "channel_id": chat_id, "fail_if_not_exists": false});
            let res = match self.post_message(chat_id, chunk, Some(r)).await {
                Ok(m) => Ok(m),
                Err(e) => {
                    warn!(
                        "[Discord] Overflow continuation send failed ({e}); retrying without reply reference"
                    );
                    self.post_message(chat_id, chunk, None).await
                }
            };
            match res {
                Ok(m) => {
                    prev = str_of(m.get("id")).unwrap_or(prev);
                    cont.push(prev.clone());
                }
                Err(e) => {
                    warn!(
                        "[Discord] Overflow split: stopped at {}/{} chunks delivered: {e}",
                        1 + cont.len(),
                        chunks.len()
                    );
                    return SendResult {
                        success: true,
                        message_id: Some(prev),
                        continuation_message_ids: cont,
                        partial_overflow: true,
                        ..Default::default()
                    };
                }
            }
        }
        SendResult {
            success: true,
            message_id: Some(prev),
            continuation_message_ids: cont,
            ..Default::default()
        }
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
                error: Some("send_path_degraded".into()),
                retryable: true,
                ..Default::default()
            };
        }
        let target = str_of(meta.get("thread_id"))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| chat_id.to_string());
        if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            let text = match caption {
                Some(c) if !c.is_empty() => format!("{c}\n{path_or_url}"),
                _ => path_or_url.to_string(),
            };
            return self.send_text(&target, &text, None, meta).await;
        }
        let bytes = match tokio::fs::read(path_or_url).await {
            Ok(b) => b,
            Err(e) => return SendResult::err(format!("File not found: {path_or_url} ({e})")),
        };
        let mut name = Path::new(path_or_url)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        if kind == MediaKind::Voice && !name.ends_with(".ogg") {
            name.push_str(".ogg");
        }
        let mut payload = Map::new();
        if let Some(c) = caption.filter(|c| !c.is_empty()) {
            payload.insert(
                "content".into(),
                truncate_message(c, MAX_MESSAGE_LENGTH, None)
                    .into_iter()
                    .next()
                    .unwrap_or_default()
                    .into(),
            );
        }
        payload.insert("allowed_mentions".into(), self.allowed_mentions());
        let forum = self.channel(&target).await.is_some_and(|c| c.is_forum());
        let res = if forum {
            let title = derive_forum_thread_name(
                caption.unwrap_or(&name),
                &self.t("platform.discord.forum.default_title", &[]),
            );
            let mut p = Map::new();
            p.insert("name".into(), title.into());
            p.insert("message".into(), Value::Object(payload));
            self.rest
                .post_files(&format!("/channels/{target}/threads"), &p, &[(name, bytes)])
                .await
        } else {
            self.rest
                .post_files(
                    &format!("/channels/{target}/messages"),
                    &payload,
                    &[(name, bytes)],
                )
                .await
        };
        match res {
            Ok(m) => {
                SendResult::ok(str_of(m.get("id")).or_else(|| str_of(m.pointer("/message/id"))))
            }
            Err(e) => send_failure(&e),
        }
    }

    fn approval_style(&self) -> crate::approval::ApprovalStyle {
        let line = self.t("gateway.exec_approval.smart_deny_line", &[]);
        let smart = match line.split_once(':') {
            Some((label, rest)) => format!("\n\n**{label}:**{rest}"),
            None => format!("\n\n**{line}**"),
        };
        let mention = self.approval_mentions().map_or(0, |m| char_len(&m) + 1);
        crate::approval::ApprovalStyle {
            header: format!(
                "⚠️ **{}**\n\n{}\n\n**{}**\n",
                self.t("gateway.exec_approval.header", &[]),
                self.t("platform.discord.approval.question", &[]),
                self.t("platform.discord.approval.requested_command_label", &[])
            ),
            code_open: "```bash\n".into(),
            code_close: "\n```\n".into(),
            reason_label: format!(
                "**{}:** ",
                self.t("gateway.exec_approval.reason_label", &[])
            ),
            smart_deny_line: smart,
            escape: |s| s.to_string(),
            measure: char_len,
            len: char_len,
            reason_budget: 300,
            card_cap: MAX_MESSAGE_LENGTH - mention,
        }
    }

    fn approval_mentions(&self) -> Option<String> {
        if !self.flag(
            "approval_mentions",
            "DISCORD_APPROVAL_MENTIONS",
            "false",
            true,
        ) {
            return None;
        }
        let ids: Vec<String> = self
            .allowed_users()
            .into_iter()
            .filter(|u| u.chars().all(|c| c.is_ascii_digit()) && !u.is_empty())
            .collect();
        (!ids.is_empty()).then(|| {
            ids.iter()
                .map(|u| format!("<@{u}>"))
                .collect::<Vec<_>>()
                .join(" ")
        })
    }

    fn prompt_target(chat_id: &str, meta: &Metadata) -> String {
        str_of(meta.get("thread_id"))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| chat_id.to_string())
    }

    /// Plain content mirroring an embed's payload (`_self_contained_prompt_content`).
    fn self_contained(&self, header: &str, body: &str, tail: &str) -> String {
        let prefix = format!("{header}\n\n");
        let marker = format!(
            "\n{}",
            self.t("platform.discord.prompt.truncated_marker", &[])
        );
        let budget = MAX_MESSAGE_LENGTH.saturating_sub(char_len(&prefix) + char_len(tail));
        let body = if char_len(body) > budget {
            format!(
                "{}{marker}",
                body.chars()
                    .take(budget.saturating_sub(char_len(&marker)))
                    .collect::<String>()
            )
        } else {
            body.to_string()
        };
        format!("{prefix}{body}{tail}")
    }

    fn next_id(&self) -> u64 {
        let mut st = self.st.lock().unwrap();
        st.next_prompt_id += 1;
        st.next_prompt_id
    }

    // ---- interactions ---------------------------------------------------------------------

    async fn interaction_callback(&self, i: &Value, body: Value) {
        let id = str_of(i.get("id")).unwrap_or_default();
        let token = i.get("token").and_then(Value::as_str).unwrap_or_default();
        if let Err(e) = self
            .rest
            .post(&format!("/interactions/{id}/{token}/callback"), &body)
            .await
        {
            debug!("[Discord] interaction callback failed: {e}");
        }
    }

    async fn ephemeral(&self, i: &Value, text: &str) {
        self.interaction_callback(
            i,
            json!({"type": 4, "data": {"content": text, "flags": 64}}),
        )
        .await;
    }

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

    fn interaction_source(&self, i: &Value, ch: &Channel) -> SessionSource {
        let user = i
            .pointer("/member/user")
            .or_else(|| i.get("user"))
            .cloned()
            .unwrap_or(Value::Null);
        let channel_id = str_of(i.get("channel_id")).unwrap_or_default();
        let is_dm = i.get("guild_id").is_none_or(Value::is_null);
        let name = i
            .pointer("/member/nick")
            .and_then(Value::as_str)
            .or_else(|| user.get("global_name").and_then(Value::as_str))
            .or_else(|| user.get("username").and_then(Value::as_str))
            .unwrap_or_default();
        SessionSource {
            platform: "discord".into(),
            chat_id: channel_id.clone(),
            chat_type: if is_dm {
                "dm".into()
            } else if ch.is_thread() {
                "thread".into()
            } else {
                "group".into()
            },
            chat_name: Some(if is_dm {
                user.get("username")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            } else {
                ch.name.clone()
            }),
            user_id: str_of(user.get("id")),
            user_name: Some(name.to_string()),
            thread_id: ch.is_thread().then(|| channel_id.clone()),
            scope_id: str_of(i.get("guild_id")),
            parent_chat_id: ch.is_thread().then(|| ch.parent_id.clone()).flatten(),
            ..Default::default()
        }
    }

    fn interaction_allowed(&self, i: &Value, src: &mut SessionSource, ch: &Channel) -> bool {
        let roles: Vec<String> = i
            .pointer("/member/roles")
            .and_then(Value::as_array)
            .map(|r| r.iter().map(crate::util::scalar_str).collect())
            .unwrap_or_default();
        let keys = (src.chat_type != "dm").then(|| self.channel_keys(&src.chat_id, ch));
        let (ok, by_role) = self.is_allowed_user(src, &roles, keys.as_ref());
        src.role_authorized = by_role;
        ok
    }

    async fn on_interaction(self: &Arc<Self>, i: Value) {
        let kind = i.get("type").and_then(Value::as_u64).unwrap_or(0);
        let channel_id = str_of(i.get("channel_id")).unwrap_or_default();
        let ch = if let Some(c) = i.get("channel").filter(|c| c.is_object()) {
            self.remember_channel(c);
            channel_from(c)
        } else {
            self.channel(&channel_id).await.unwrap_or_default()
        };
        let mut src = self.interaction_source(&i, &ch);
        if !self.interaction_allowed(&i, &mut src, &ch) {
            let notice = self.t(
                "gateway.unauthorized.action_notice",
                &[("platform", "discord")],
            );
            self.ephemeral(&i, &notice).await;
            return;
        }
        match kind {
            2 => self.on_slash(&i, src).await,
            3 => self.on_component(&i, src).await,
            _ => {}
        }
    }

    async fn on_slash(self: &Arc<Self>, i: &Value, src: SessionSource) {
        let name = i
            .pointer("/data/name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let opts: HashMap<String, Value> = i
            .pointer("/data/options")
            .and_then(Value::as_array)
            .map(|o| {
                o.iter()
                    .filter_map(|x| {
                        Some((
                            x.get("name")?.as_str()?.to_string(),
                            x.get("value")?.clone(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let opt = |k: &str| opts.get(k).map(crate::util::scalar_str).unwrap_or_default();
        info!(
            "[Discord] slash '/{name}' invoked by id={:?} channel={}",
            src.user_id, src.chat_id
        );
        if name == "thread" {
            return self
                .slash_thread(
                    i,
                    src,
                    &opt("name"),
                    &opt("message"),
                    opts.get("auto_archive_duration")
                        .and_then(Value::as_i64)
                        .unwrap_or(1440),
                )
                .await;
        }
        let native = NATIVE.iter().find(|n| n.0 == name);
        let (text, followup) = match native {
            Some((_, _, args, Some(template), followup)) => {
                let mut t = template.to_string();
                for (a, kind, _, _, _) in args.iter() {
                    let v = if *kind == "int" {
                        opts.get(*a)
                            .map(crate::util::scalar_str)
                            .unwrap_or_else(|| "7".into())
                    } else {
                        opt(a)
                    };
                    t = t.replace(&format!("{{{a}}}"), &v);
                }
                (
                    if name == "insights" {
                        t
                    } else {
                        t.trim().to_string()
                    },
                    *followup,
                )
            }
            _ => {
                let registered = self.st.lock().unwrap().commands.clone().unwrap_or_default();
                let real = registered
                    .iter()
                    .find(|c| c.0.to_lowercase().chars().take(32).collect::<String>() == name)
                    .map(|c| c.0.clone())
                    .unwrap_or(name.clone());
                let args = opt("args");
                (
                    if args.is_empty() {
                        format!("/{real}")
                    } else {
                        format!("/{real} {args}").trim().to_string()
                    },
                    None,
                )
            }
        };
        // Ephemeral defer; an expired token still dispatches, skipping follow-ups.
        let id = str_of(i.get("id")).unwrap_or_default();
        let token = i
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let deferred = match self
            .rest
            .post(
                &format!("/interactions/{id}/{token}/callback"),
                &json!({"type": 5, "data": {"flags": 64}}),
            )
            .await
        {
            Ok(_) => true,
            Err(e) if e.is_unknown_interaction() => {
                warn!(
                    "[Discord] slash /{name}: interaction expired before defer. Executing command anyway, skipping interaction followup."
                );
                false
            }
            Err(e) => {
                warn!("[Discord] slash defer failed: {e}");
                false
            }
        };
        let channel_id = src.chat_id.clone();
        let parent = src.parent_chat_id.clone();
        let (prompt, skills) = self.channel_bindings(&channel_id, parent.as_deref());
        let event = MessageEvent {
            message_type: if text.starts_with('/') {
                MessageType::Command
            } else {
                MessageType::Text
            },
            text,
            source: src,
            channel_prompt: prompt,
            auto_skill: skills,
            ..Default::default()
        };
        if let Some(sink) = self.sink() {
            let _ = sink.send(Inbound::Message(event));
        }
        if !deferred {
            return;
        }
        let app = self.st.lock().unwrap().app_id.clone();
        let path = format!("/webhooks/{app}/{token}/messages/@original");
        let res = match followup {
            Some(key) => self
                .rest
                .patch(&path, &json!({"content": self.t(key, &[])}))
                .await
                .map(|_| ()),
            None => self.rest.delete(&path).await.map(|_| ()),
        };
        if let Err(e) = res {
            debug!("[Discord] interaction cleanup failed: {e}");
        }
    }

    async fn slash_thread(
        self: &Arc<Self>,
        i: &Value,
        src: SessionSource,
        name: &str,
        message: &str,
        archive: i64,
    ) {
        let id = str_of(i.get("id")).unwrap_or_default();
        let token = i
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let deferred = self
            .rest
            .post(
                &format!("/interactions/{id}/{token}/callback"),
                &json!({"type": 5, "data": {"flags": 64}}),
            )
            .await
            .is_ok();
        let app = self.st.lock().unwrap().app_id.clone();
        let followup = |text: String| {
            let path = format!("/webhooks/{app}/{token}");
            async move {
                if deferred {
                    let _ = self
                        .rest
                        .post(&path, &json!({"content": text, "flags": 64}))
                        .await;
                }
            }
        };
        let name = name.trim();
        let err = if name.is_empty() {
            Some(self.t("platform.discord.command.thread.error_name_required", &[]))
        } else if !VALID_AUTO_ARCHIVE.contains(&archive) {
            Some(self.t(
                "platform.discord.command.thread.error_invalid_archive",
                &[("allowed", "60, 1440, 4320, 10080")],
            ))
        } else if src.chat_type == "dm" {
            Some(self.t(
                "platform.discord.command.thread.error_dm_not_supported",
                &[],
            ))
        } else {
            None
        };
        if let Some(e) = err {
            return followup(self.t("platform.discord.command.thread.failed", &[("error", &e)]))
                .await;
        }
        let parent = src
            .parent_chat_id
            .clone()
            .unwrap_or_else(|| src.chat_id.clone());
        let by = src
            .user_name
            .clone()
            .unwrap_or_else(|| "unknown user".into());
        let body = json!({"name": name, "auto_archive_duration": archive, "type": 11});
        let created = match self
            .rest
            .post(&format!("/channels/{parent}/threads"), &body)
            .await
        {
            Ok(t) => Ok(t),
            Err(direct) => {
                let seed = if message.trim().is_empty() {
                    self.t("platform.discord.thread.seed_message", &[("name", name)])
                } else {
                    message.trim().to_string()
                };
                match self.post_message(&parent, &seed, None).await {
                    Ok(m) => {
                        let mid = str_of(m.get("id")).unwrap_or_default();
                        self.rest
                            .post(
                                &format!("/channels/{parent}/messages/{mid}/threads"),
                                &json!({"name": name, "auto_archive_duration": archive}),
                            )
                            .await
                            .map_err(|fb| (direct, fb))
                    }
                    Err(fb) => Err((direct, fb)),
                }
            }
        };
        let thread = match created {
            Ok(t) => t,
            Err((d, f)) => {
                let e = self.t(
                    "platform.discord.command.thread.error_both_failed",
                    &[
                        ("direct_error", &d.to_string()),
                        ("fallback_error", &f.to_string()),
                    ],
                );
                return followup(
                    self.t("platform.discord.command.thread.failed", &[("error", &e)]),
                )
                .await;
            }
        };
        info!("[Discord] thread created via /thread by {by}");
        self.remember_channel(&thread);
        let tid = str_of(thread.get("id")).unwrap_or_default();
        followup(self.t(
            "platform.discord.command.thread.created",
            &[("link", &format!("<#{tid}>"))],
        ))
        .await;
        self.mark_thread(&tid);
        let starter = message.trim();
        if !starter.is_empty() && !tid.is_empty() {
            let _ = self.post_message(&tid, starter, None).await;
            let mut s = src.clone();
            s.chat_id = tid.clone();
            s.thread_id = Some(tid.clone());
            s.chat_type = "thread".into();
            s.chat_name = Some(name.to_string());
            s.parent_chat_id = Some(parent);
            if let Some(sink) = self.sink() {
                let _ = sink.send(Inbound::Message(MessageEvent {
                    text: starter.to_string(),
                    source: s,
                    ..Default::default()
                }));
            }
        }
    }

    /// Update the card in place: append the outcome, drop the buttons (callback type 7).
    async fn resolve_card(&self, i: &Value, footer: &str) {
        let old = i
            .pointer("/message/content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let content = truncate_message(&format!("{old}\n\n{footer}"), MAX_MESSAGE_LENGTH, None)
            .into_iter()
            .next()
            .unwrap_or_default();
        self.interaction_callback(
            i,
            json!({"type": 7, "data": {"content": content, "components": []}}),
        )
        .await;
    }

    async fn on_component(self: &Arc<Self>, i: &Value, src: SessionSource) {
        let custom = i
            .pointer("/data/custom_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let actor = src.user_id.clone().unwrap_or_default();
        let user = src.user_name.clone().unwrap_or_default();
        let parts: Vec<&str> = custom.splitn(3, ':').collect();
        match parts.as_slice() {
            ["ea", choice, raw] => {
                let resolved = self.t("platform.discord.approval.already_resolved", &[]);
                let Some((session_key, request_id)) = raw
                    .parse::<u64>()
                    .ok()
                    .and_then(|id| self.st.lock().unwrap().approvals.get(&id).cloned())
                else {
                    return self.ephemeral(i, &resolved).await;
                };
                let reply = self
                    .interact(Interaction::Approval {
                        request_id,
                        session_key,
                        choice: choice.to_string(),
                        actor_id: actor,
                        user_name: user.clone(),
                    })
                    .await;
                if let Some(r) = reply.refusal {
                    return self.ephemeral(i, &r).await;
                }
                if raw
                    .parse::<u64>()
                    .ok()
                    .and_then(|id| self.st.lock().unwrap().approvals.remove(&id))
                    .is_none()
                {
                    return self.ephemeral(i, &resolved).await;
                }
                let footer = if reply.resolved > 0 {
                    let label =
                        self.t(&format!("platform.discord.approval.resolved_{choice}"), &[]);
                    self.t(
                        "platform.discord.approval.by_user",
                        &[("label", &label), ("user", &user)],
                    )
                } else {
                    self.t("platform.discord.approval.expired", &[])
                };
                self.resolve_card(i, &footer).await;
            }
            ["sc", choice, confirm_id] => {
                let resolved = self.t("platform.discord.slash_confirm.already_resolved", &[]);
                if !self
                    .st
                    .lock()
                    .unwrap()
                    .slash_confirm
                    .contains_key(*confirm_id)
                {
                    return self.ephemeral(i, &resolved).await;
                }
                let reply = self
                    .interact(Interaction::SlashConfirm {
                        confirm_id: confirm_id.to_string(),
                        choice: choice.to_string(),
                        actor_id: actor,
                        user_name: user.clone(),
                    })
                    .await;
                if let Some(r) = reply.refusal {
                    return self.ephemeral(i, &r).await;
                }
                if self
                    .st
                    .lock()
                    .unwrap()
                    .slash_confirm
                    .remove(*confirm_id)
                    .is_none()
                {
                    return self.ephemeral(i, &resolved).await;
                }
                let label = self.t(
                    &format!("platform.discord.slash_confirm.resolved_{choice}"),
                    &[],
                );
                self.resolve_card(
                    i,
                    &self.t(
                        "platform.discord.approval.by_user",
                        &[("label", &label), ("user", &user)],
                    ),
                )
                .await;
                if let Some(text) = reply.text.filter(|t| !t.is_empty()) {
                    let _ = self
                        .send_text(&src.chat_id, &text, None, &Metadata::new())
                        .await;
                }
            }
            ["clarify", clarify_id, token] => {
                let answered = self.t("platform.discord.prompt.clarify_already_answered", &[]);
                let Some(choices) = self.st.lock().unwrap().clarify.get(*clarify_id).cloned()
                else {
                    return self.ephemeral(i, &answered).await;
                };
                let index = token.parse::<usize>().ok();
                let reply = self
                    .interact(Interaction::Clarify {
                        clarify_id: clarify_id.to_string(),
                        response: None,
                        index,
                        actor_id: actor,
                        user_name: user.clone(),
                    })
                    .await;
                if let Some(r) = reply.refusal {
                    return self.ephemeral(i, &r).await;
                }
                if reply.resolved == 0 {
                    self.st.lock().unwrap().clarify.remove(*clarify_id);
                    return self.ephemeral(i, &answered).await;
                }
                let footer = match index {
                    Some(n) => {
                        self.st.lock().unwrap().clarify.remove(*clarify_id);
                        let choice = reply
                            .text
                            .or_else(|| choices.get(n).cloned())
                            .unwrap_or_else(|| format!("choice {}", n + 1));
                        self.t(
                            "platform.discord.prompt.answered_by",
                            &[("user", &user), ("choice", &choice)],
                        )
                    }
                    None => self.t("platform.discord.prompt.awaiting_typed", &[("user", &user)]),
                };
                self.resolve_card(i, &footer).await;
            }
            _ => self.interaction_callback(i, json!({"type": 6})).await,
        }
    }

    // ---- slash command sync ---------------------------------------------------------------

    fn desired_commands(&self) -> Vec<Value> {
        let text = |k: &str| truncate_component(&self.t(k, &[]), APP_COMMAND_TEXT_LIMIT);
        let mut out: Vec<Value> = Vec::new();
        for (name, desc, args, template, _) in NATIVE {
            let options: Vec<Value> = if template.is_none() {
                vec![
                    json!({"type": 3, "name": "name", "description": text("platform.discord.command.thread.arg_name"), "required": true}),
                    json!({"type": 3, "name": "message", "description": text("platform.discord.command.thread.arg_message"), "required": false}),
                    json!({"type": 4, "name": "auto_archive_duration", "description": text("platform.discord.command.thread.arg_auto_archive"), "required": false}),
                ]
            } else {
                args.iter()
                    .map(|(a, kind, required, d, choices)| {
                        let mut o = json!({"type": if *kind == "int" { 4 } else { 3 }, "name": a, "description": text(d), "required": required});
                        if !choices.is_empty() {
                            o["choices"] = choices
                                .iter()
                                .map(|(label, value)| json!({"name": if label.contains('.') { text(label) } else { label.to_string() }, "value": value}))
                                .collect();
                        }
                        o
                    })
                    .collect()
            };
            out.push(
                json!({"type": 1, "name": name, "description": text(desc), "options": options}),
            );
        }
        let mut seen: HashSet<String> = NATIVE.iter().map(|n| n.0.to_string()).collect();
        let cap = MAX_APP_COMMANDS - 1;
        let mut dropped = 0;
        for (name, desc, hint) in self.st.lock().unwrap().commands.clone().unwrap_or_default() {
            let dn: String = name.to_lowercase().chars().take(32).collect();
            if seen.contains(&dn) {
                continue;
            }
            if out.len() >= cap {
                dropped += 1;
                continue;
            }
            let description = if desc.is_empty() {
                self.t(
                    "platform.discord.command.auto_description_fallback",
                    &[("name", &name)],
                )
            } else {
                desc
            };
            let mut cmd = json!({"type": 1, "name": dn, "description": truncate_component(&description, APP_COMMAND_TEXT_LIMIT), "options": []});
            if !hint.is_empty() {
                cmd["options"] = json!([{"type": 3, "name": "args", "description": truncate_component(&self.t("platform.discord.command.auto_args_description", &[("args_hint", &hint)]), APP_COMMAND_TEXT_LIMIT), "required": false}]);
            }
            seen.insert(dn);
            out.push(cmd);
        }
        if dropped > 0 {
            warn!(
                "[Discord] Reached Discord's limit of {MAX_APP_COMMANDS} slash commands; skipped {dropped} lower-priority command(s) to keep the command sync working."
            );
        }
        if crate::util::truthy_str(
            &self
                .s
                .env("DISCORD_HIDE_SLASH_COMMANDS")
                .unwrap_or_default(),
        ) {
            for c in &mut out {
                c["default_member_permissions"] = "0".into();
            }
        }
        out
    }

    fn sync_state_path(&self) -> PathBuf {
        self.home.join(COMMAND_SYNC_STATE)
    }

    fn read_sync_state(&self) -> Map<String, Value> {
        std::fs::read_to_string(self.sync_state_path())
            .ok()
            .and_then(|r| serde_json::from_str::<Value>(r.trim_start_matches('\u{feff}')).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    fn write_sync_state(&self, app: &str, entry: Value) {
        let mut state = self.read_sync_state();
        state.insert(
            if app.is_empty() {
                "unknown".into()
            } else {
                app.to_string()
            },
            entry,
        );
        if let Some(dir) = self.sync_state_path().parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let body = Value::Object(state).to_string();
        let _ = hermes_core::fsutil::atomic_write(
            &self.sync_state_path(),
            body.as_bytes(),
            hermes_core::fsutil::Mode::Preserve,
        );
    }

    /// Safe per-command diff sync (`_safe_sync_slash_commands`) behind the fingerprint gate.
    async fn sync_slash_commands(&self) {
        let policy = self
            .s
            .env("DISCORD_COMMAND_SYNC_POLICY")
            .unwrap_or_else(|| "safe".into())
            .trim()
            .to_lowercase();
        let policy = if matches!(policy.as_str(), "safe" | "bulk" | "off") {
            policy
        } else {
            "safe".into()
        };
        if policy == "off" {
            info!("[Discord] Skipping Discord slash command sync (policy=off)");
            return;
        }
        let app = self.st.lock().unwrap().app_id.clone();
        if app.is_empty() {
            return;
        }
        let desired = self.desired_commands();
        if policy == "bulk" {
            match self
                .rest
                .put(
                    &format!("/applications/{app}/commands"),
                    Some(&Value::Array(desired.clone())),
                )
                .await
            {
                Ok(v) => info!(
                    "[Discord] Synced {} slash command(s) via bulk tree sync",
                    v.as_array().map_or(0, Vec::len)
                ),
                Err(e) => warn!("[Discord] Slash command sync failed: {e}"),
            }
            return;
        }
        let mut canonical: Vec<Value> = desired.iter().map(canonical_command).collect();
        canonical.sort_by(|a, b| {
            (a["type"].as_i64(), a["name"].as_str()).cmp(&(b["type"].as_i64(), b["name"].as_str()))
        });
        let payload = json!({"commands": canonical, "language": self.lang});
        let fingerprint = sha256_hex(&sorted_compact(&payload));
        let state = self.read_sync_state();
        let entry = state.get(&app).cloned().unwrap_or(Value::Null);
        let now = crate::util::now_secs();
        if entry
            .get("retry_after_until")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            > now
        {
            info!(
                "[Discord] Skipping Discord slash command sync: Discord asked us to wait before syncing slash commands"
            );
            return;
        }
        let last_success = entry
            .get("last_success_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let last_attempt = entry
            .get("last_attempt_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if entry.get("fingerprint").and_then(Value::as_str) == Some(fingerprint.as_str())
            && last_success > 0.0
            && last_success >= last_attempt
        {
            info!(
                "[Discord] Skipping Discord slash command sync: same slash-command fingerprint already synced"
            );
            return;
        }
        let mut attempt = entry.as_object().cloned().unwrap_or_default();
        attempt.remove("last_success_at");
        attempt.remove("summary");
        attempt.insert("fingerprint".into(), fingerprint.clone().into());
        attempt.insert("last_attempt_at".into(), now.into());
        self.write_sync_state(&app, Value::Object(attempt.clone()));
        match self.safe_sync(&app, &desired).await {
            Ok(summary) => {
                info!(
                    "[Discord] Safely reconciled {} slash command(s): {summary}",
                    summary["total"]
                );
                self.write_sync_state(
                    &app,
                    json!({"fingerprint": fingerprint, "last_attempt_at": crate::util::now_secs(), "last_success_at": crate::util::now_secs(), "summary": summary}),
                );
            }
            Err(e) if e.is_rate_limit() => {
                let wait = e.retry_after.unwrap_or(30.0).max(1.0);
                attempt.insert(
                    "retry_after_until".into(),
                    (crate::util::now_secs() + wait).into(),
                );
                attempt.insert("retry_after".into(), wait.into());
                self.write_sync_state(&app, Value::Object(attempt));
                warn!(
                    "[Discord] Discord rate-limited slash command sync; retrying after {wait:.0}s"
                );
            }
            Err(e) => warn!("[Discord] Slash command sync failed: {e}"),
        }
    }

    async fn safe_sync(&self, app: &str, desired: &[Value]) -> Result<Value, DiscordError> {
        let key = |p: &Value| {
            (
                p.get("type").and_then(Value::as_i64).unwrap_or(1),
                p.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_lowercase(),
            )
        };
        let existing = self
            .rest
            .get(&format!("/applications/{app}/commands"))
            .await?;
        let mut existing: HashMap<(i64, String), Value> = existing
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|c| (key(&c), c))
            .collect();
        let wanted: HashSet<(i64, String)> = desired.iter().map(key).collect();
        let (mut created, mut updated, mut recreated, mut unchanged, mut deleted) = (0, 0, 0, 0, 0);
        let mut mutations = 0;
        let interval = self.sync_interval;
        let pace = |n: usize| async move {
            if n > 0 {
                tokio::time::sleep(interval).await;
            }
        };
        let obsolete: Vec<(i64, String)> = existing
            .keys()
            .filter(|k| !wanted.contains(*k))
            .cloned()
            .collect();
        for k in obsolete {
            let cur = existing.remove(&k).unwrap();
            pace(mutations).await;
            self.rest
                .delete(&format!(
                    "/applications/{app}/commands/{}",
                    str_of(cur.get("id")).unwrap_or_default()
                ))
                .await?;
            mutations += 1;
            deleted += 1;
        }
        for d in desired {
            let Some(cur) = existing.remove(&key(d)) else {
                pace(mutations).await;
                self.rest
                    .post(&format!("/applications/{app}/commands"), d)
                    .await?;
                mutations += 1;
                created += 1;
                continue;
            };
            let want = canonical_command(d);
            let mut have = canonical_command(&cur);
            for f in ["contexts", "integration_types"] {
                if want[f].is_null() {
                    have[f] = Value::Null;
                }
            }
            if have == want {
                unchanged += 1;
                continue;
            }
            let mut patched = have.clone();
            for f in ["name", "description", "options"] {
                patched[f] = want[f].clone();
            }
            pace(mutations).await;
            if patched != want {
                self.rest
                    .post(&format!("/applications/{app}/commands"), d)
                    .await?;
                recreated += 1;
            } else {
                self.rest
                    .patch(
                        &format!(
                            "/applications/{app}/commands/{}",
                            str_of(cur.get("id")).unwrap_or_default()
                        ),
                        d,
                    )
                    .await?;
                updated += 1;
            }
            mutations += 1;
        }
        Ok(
            json!({"total": desired.len(), "unchanged": unchanged, "updated": updated, "recreated": recreated, "created": created, "deleted": deleted}),
        )
    }

    // ---- gateway websocket ----------------------------------------------------------------

    async fn ws_loop(self: Arc<Self>) {
        let mut backoff = self.backoff.0;
        while !self.stop.is_set() {
            let url = self
                .st
                .lock()
                .unwrap()
                .resume_url
                .clone()
                .unwrap_or_else(|| self.gateway_url.clone());
            match self.ws_session(&url).await {
                Ok(()) => backoff = self.backoff.0,
                Err(fatal) if fatal.starts_with("fatal:") => {
                    warn!("[Discord] {}", &fatal[6..]);
                    self.st.lock().unwrap().fatal = Some(fatal[6..].to_string());
                    self.connected.store(false, Ordering::SeqCst);
                    self.ready.notify_waiters();
                    return;
                }
                Err(e) => {
                    warn!("[Discord] gateway connection lost: {e}; reconnecting in {backoff:?}");
                    self.st.lock().unwrap().resume_url = None;
                }
            }
            if self.stop.is_set() {
                return;
            }
            tokio::select! { _ = tokio::time::sleep(backoff) => {}, _ = self.stop.wait() => return }
            backoff = (backoff * 2).min(self.backoff.1);
        }
    }

    /// One gateway connection; `Ok` = reconnect requested (resume if possible).
    async fn ws_session(self: &Arc<Self>, url: &str) -> Result<(), String> {
        let mut req =
            tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(url)
                .map_err(|e| e.to_string())?;
        req.headers_mut().insert(
            "Authorization",
            format!("Bot {}", self.token)
                .parse()
                .map_err(|_| "bad token".to_string())?,
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| e.to_string())?;
        let mut interval: Option<Duration> = None;
        let mut next_beat = tokio::time::Instant::now() + Duration::from_secs(3600);
        let mut acked = true;
        loop {
            let frame = tokio::select! {
                f = ws.next() => f,
                _ = tokio::time::sleep_until(next_beat), if interval.is_some() => {
                    if !acked {
                        let _ = ws.close(None).await;
                        return Err("heartbeat ACK missed (zombie connection)".into());
                    }
                    acked = false;
                    let seq = self.st.lock().unwrap().seq;
                    ws.send(WsMessage::text(json!({"op": 1, "d": seq}).to_string())).await.map_err(|e| e.to_string())?;
                    next_beat = tokio::time::Instant::now() + interval.unwrap();
                    continue;
                }
                _ = self.stop.wait() => {
                    let _ = ws.close(None).await;
                    return Ok(());
                }
            };
            let text = match frame {
                None => return Err("gateway stream ended".into()),
                Some(Err(e)) => return Err(e.to_string()),
                Some(Ok(WsMessage::Text(t))) => t.to_string(),
                Some(Ok(WsMessage::Binary(b))) => String::from_utf8_lossy(&b).into_owned(),
                Some(Ok(WsMessage::Close(c))) => {
                    let code = c.as_ref().map_or(1000, |c| u16::from(c.code));
                    if FATAL_CLOSE_CODES.contains(&code) {
                        let reason = c.map(|c| c.reason.to_string()).unwrap_or_default();
                        return Err(format!(
                            "fatal:Discord gateway closed the connection ({code}: {reason}); not reconnecting"
                        ));
                    }
                    if code == 4007 || code == 4009 || code < 4000 {
                        let mut st = self.st.lock().unwrap();
                        if code != 1001 {
                            st.session_id = None;
                            st.seq = None;
                        }
                    }
                    return Err(format!("gateway closed ({code})"));
                }
                Some(Ok(_)) => continue,
            };
            let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            match payload.get("op").and_then(Value::as_u64).unwrap_or(99) {
                10 => {
                    let ms = payload
                        .pointer("/d/heartbeat_interval")
                        .and_then(Value::as_u64)
                        .unwrap_or(41_250);
                    let iv = Duration::from_millis(ms);
                    interval = Some(iv);
                    let jitter = (uuid::Uuid::new_v4().as_u128() % 1000) as f64 / 1000.0;
                    next_beat = tokio::time::Instant::now() + iv.mul_f64(jitter);
                    let (session, seq) = {
                        let st = self.st.lock().unwrap();
                        (st.session_id.clone(), st.seq)
                    };
                    let hello = match session {
                        Some(sid) => {
                            json!({"op": 6, "d": {"token": self.token, "session_id": sid, "seq": seq}})
                        }
                        None => {
                            json!({"op": 2, "d": {"token": self.token, "intents": self.intents(), "properties": {"os": std::env::consts::OS, "browser": "hermes-rs", "device": "hermes-rs"}}})
                        }
                    };
                    ws.send(WsMessage::text(hello.to_string()))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                11 => acked = true,
                1 => {
                    let seq = self.st.lock().unwrap().seq;
                    ws.send(WsMessage::text(json!({"op": 1, "d": seq}).to_string()))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                7 => {
                    let _ = ws.close(None).await;
                    return Ok(());
                }
                9 => {
                    if payload.get("d").and_then(Value::as_bool) != Some(true) {
                        let mut st = self.st.lock().unwrap();
                        st.session_id = None;
                        st.seq = None;
                        st.resume_url = None;
                    }
                    let _ = ws.close(None).await;
                    return Ok(());
                }
                0 => {
                    if let Some(s) = payload.get("s").and_then(Value::as_i64) {
                        self.st.lock().unwrap().seq = Some(s);
                    }
                    let t = payload
                        .get("t")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let d = payload.get("d").cloned().unwrap_or(Value::Null);
                    self.dispatch(&t, d).await;
                }
                _ => {}
            }
        }
    }

    fn intents(&self) -> u64 {
        let needs_members = self
            .allowed_users()
            .iter()
            .any(|u| u != "*" && !u.chars().all(|c| c.is_ascii_digit()))
            || !self.allowed_roles().is_empty();
        INTENTS
            | if needs_members {
                INTENT_GUILD_MEMBERS
            } else {
                0
            }
    }

    async fn dispatch(self: &Arc<Self>, t: &str, d: Value) {
        match t {
            "READY" => {
                {
                    let mut st = self.st.lock().unwrap();
                    st.bot_id = str_of(d.pointer("/user/id")).unwrap_or_default();
                    st.app_id =
                        str_of(d.pointer("/application/id")).unwrap_or_else(|| st.bot_id.clone());
                    st.session_id = str_of(d.get("session_id"));
                    st.resume_url = d
                        .get("resume_gateway_url")
                        .and_then(Value::as_str)
                        .map(|u| format!("{}/?encoding=json&v=10", u.trim_end_matches('/')));
                }
                info!(
                    "[Discord] Connected as {}",
                    d.pointer("/user/username")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                );
                self.connected.store(true, Ordering::SeqCst);
                self.ready.notify_waiters();
                if self.st.lock().unwrap().commands.is_some() {
                    let me = self.clone();
                    let h = tokio::spawn(async move { me.sync_slash_commands().await });
                    self.tasks.lock().unwrap().push(h);
                }
            }
            "RESUMED" => {
                self.connected.store(true, Ordering::SeqCst);
                self.ready.notify_waiters();
            }
            "GUILD_CREATE" => {
                if let (Some(id), Some(name)) =
                    (str_of(d.get("id")), d.get("name").and_then(Value::as_str))
                {
                    self.st
                        .lock()
                        .unwrap()
                        .guild_names
                        .insert(id.clone(), name.to_string());
                    for list in ["channels", "threads"] {
                        for c in d.get(list).and_then(Value::as_array).into_iter().flatten() {
                            let mut c = c.clone();
                            c["guild_id"] = Value::String(id.clone());
                            self.remember_channel(&c);
                        }
                    }
                }
            }
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "THREAD_CREATE" | "THREAD_UPDATE" => {
                self.remember_channel(&d)
            }
            "THREAD_LIST_SYNC" => {
                for c in d
                    .get("threads")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    self.remember_channel(c);
                }
            }
            "MESSAGE_CREATE" => self.enqueue_message(d),
            "INTERACTION_CREATE" => {
                let me = self.clone();
                tokio::spawn(async move { me.on_interaction(d).await });
            }
            _ => {}
        }
    }

    /// Route a MESSAGE_CREATE to its channel lane; lanes run concurrently, each in order.
    fn enqueue_message(self: &Arc<Self>, msg: Value) {
        let lane = str_of(msg.get("channel_id")).unwrap_or_default();
        let mut lanes = self.lanes.lock().unwrap();
        if let Some(tx) = lanes.get(&lane)
            && tx.send(msg.clone()).is_ok()
        {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let _ = tx.send(msg);
        lanes.insert(lane.clone(), tx);
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let next = match rx.try_recv() {
                    Ok(m) => m,
                    Err(_) => {
                        // Idle: retire the lane unless a sender raced a new message in.
                        let mut lanes = me.lanes.lock().unwrap();
                        match rx.try_recv() {
                            Ok(m) => {
                                drop(lanes);
                                m
                            }
                            Err(_) => {
                                lanes.remove(&lane);
                                return;
                            }
                        }
                    }
                };
                me.on_message(next).await;
            }
        });
    }

    async fn connect(self: &Arc<Self>) -> anyhow::Result<()> {
        match hermes_gateway::status::acquire_scoped_lock(
            "discord-bot-token",
            &self.token,
            Some(json!({"platform": "discord"})),
        ) {
            Ok((true, _)) => self.st.lock().unwrap().lock_held = true,
            Ok((false, existing)) => anyhow::bail!(
                "Discord bot token already in use by another gateway{}. Stop it or use a different token.",
                existing
                    .as_ref()
                    .and_then(|e| e.get("pid"))
                    .map(|p| format!(" (PID {p})"))
                    .unwrap_or_default()
            ),
            Err(e) => anyhow::bail!("Discord bot token lock cannot be taken: {e}"),
        }
        self.stop.reset();
        self.st.lock().unwrap().fatal = None;
        let ready = self.ready.notified();
        tokio::pin!(ready);
        ready.as_mut().enable();
        let h = tokio::spawn(self.clone().ws_loop());
        self.tasks.lock().unwrap().push(h);
        let timeout = self
            .s
            .env("HERMES_DISCORD_READY_TIMEOUT_SECONDS")
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(30.0);
        let waited = if timeout > 0.0 {
            tokio::time::timeout(Duration::from_secs_f64(timeout), ready)
                .await
                .is_ok()
        } else {
            ready.await == ()
        };
        let fatal = self.st.lock().unwrap().fatal.clone();
        if let Some(f) = fatal {
            self.disconnect().await;
            anyhow::bail!(f);
        }
        if !waited {
            self.disconnect().await;
            anyhow::bail!("Timed out waiting for the Discord gateway to become ready");
        }
        Ok(())
    }

    async fn disconnect(&self) {
        self.stop.fire();
        self.connected.store(false, Ordering::SeqCst);
        for (_, t) in self.st.lock().unwrap().typing.drain() {
            t.abort();
        }
        let tasks: Vec<_> = std::mem::take(&mut *self.tasks.lock().unwrap());
        for t in tasks {
            let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
        }
        if std::mem::take(&mut self.st.lock().unwrap().lock_held) {
            hermes_gateway::status::release_scoped_lock("discord-bot-token", &self.token);
        }
    }

    async fn react(&self, ev: &MessageEvent, add: Option<&str>, remove: Option<&str>) {
        if !self.flag("reactions", "DISCORD_REACTIONS", "true", false) {
            return;
        }
        let (Some(mid), chat) = (
            ev.message_id.as_deref(),
            ev.source
                .parent_chat_id
                .as_deref()
                .filter(|_| ev.source.auto_thread_created)
                .unwrap_or(&ev.source.chat_id),
        ) else {
            return;
        };
        let enc = |e: &str| e.bytes().map(|b| format!("%{b:02X}")).collect::<String>();
        if let Some(r) = remove {
            let _ = self
                .rest
                .delete(&format!(
                    "/channels/{chat}/messages/{mid}/reactions/{}/@me",
                    enc(r)
                ))
                .await;
        }
        if let Some(a) = add {
            if let Err(e) = self
                .rest
                .put(
                    &format!("/channels/{chat}/messages/{mid}/reactions/{}/@me", enc(a)),
                    None,
                )
                .await
            {
                debug!("[Discord] add reaction failed: {e}");
            }
        }
    }
}

fn channel_from(v: &Value) -> Channel {
    Channel {
        kind: v.get("type").and_then(Value::as_u64).unwrap_or(0),
        name: v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        parent_id: str_of(v.get("parent_id")),
        guild_id: str_of(v.get("guild_id")),
        topic: v
            .get("topic")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(String::from),
    }
}

fn attachment_type(a: &Value) -> MessageType {
    let ct = a
        .get("content_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let voice = a
        .get("flags")
        .and_then(Value::as_u64)
        .is_some_and(|f| f & (1 << 13) != 0)
        || a.get("waveform").is_some();
    if voice {
        MessageType::Voice
    } else if ct.starts_with("image/") {
        MessageType::Photo
    } else if ct.starts_with("video/") {
        MessageType::Video
    } else if ct.starts_with("audio/") {
        MessageType::Audio
    } else {
        MessageType::Document
    }
}

/// Upstream `_canonicalize_app_command_payload`.
fn canonical_command(p: &Value) -> Value {
    fn opt(o: &Value) -> Value {
        json!({
            "type": o.get("type").and_then(Value::as_i64).unwrap_or(0),
            "name": o.get("name").and_then(Value::as_str).unwrap_or_default(),
            "description": o.get("description").and_then(Value::as_str).unwrap_or_default(),
            "required": o.get("required").and_then(Value::as_bool).unwrap_or(false),
            "autocomplete": o.get("autocomplete").and_then(Value::as_bool).unwrap_or(false),
            "choices": o.get("choices").and_then(Value::as_array).map(|c| c.iter().map(|c| json!({"name": c.get("name").and_then(Value::as_str).unwrap_or_default(), "value": c.get("value").cloned().unwrap_or(Value::Null)})).collect::<Vec<_>>()).unwrap_or_default(),
            "channel_types": o.get("channel_types").cloned().filter(|v| !v.is_null()).unwrap_or(json!([])),
            "min_value": o.get("min_value").cloned().unwrap_or(Value::Null),
            "max_value": o.get("max_value").cloned().unwrap_or(Value::Null),
            "min_length": o.get("min_length").cloned().unwrap_or(Value::Null),
            "max_length": o.get("max_length").cloned().unwrap_or(Value::Null),
            "options": o.get("options").and_then(Value::as_array).map(|x| x.iter().filter(|i| i.is_object()).map(opt).collect::<Vec<_>>()).unwrap_or_default(),
        })
    }
    let sorted = |k: &str| {
        p.get(k)
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| {
                let mut v: Vec<i64> = a.iter().filter_map(Value::as_i64).collect();
                v.sort();
                json!(v)
            })
    };
    json!({
        "type": p.get("type").and_then(Value::as_i64).unwrap_or(1),
        "name": p.get("name").and_then(Value::as_str).unwrap_or_default(),
        "description": p.get("description").and_then(Value::as_str).unwrap_or_default(),
        "default_member_permissions": p.get("default_member_permissions").filter(|v| !v.is_null()).map(crate::util::scalar_str),
        "dm_permission": p.get("dm_permission").and_then(Value::as_bool).unwrap_or(true),
        "nsfw": p.get("nsfw").and_then(Value::as_bool).unwrap_or(false),
        "contexts": sorted("contexts"),
        "integration_types": sorted("integration_types"),
        "options": p.get("options").and_then(Value::as_array).map(|x| x.iter().filter(|i| i.is_object()).map(opt).collect::<Vec<_>>()).unwrap_or_default(),
    })
}

/// `json.dumps(sort_keys=True, separators=(",", ":"))`.
fn sorted_compact(v: &Value) -> String {
    fn sort(v: &Value) -> Value {
        match v {
            Value::Object(o) => {
                let mut keys: Vec<&String> = o.keys().collect();
                keys.sort();
                Value::Object(keys.into_iter().map(|k| (k.clone(), sort(&o[k]))).collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(sort).collect()),
            other => other.clone(),
        }
    }
    sort(v).to_string()
}

fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    crate::util::hex(&Sha256::digest(s.as_bytes()))
}

impl PlatformAdapter for DiscordAdapter {
    fn name(&self) -> &'static str {
        "discord"
    }
    fn max_message_length(&self) -> usize {
        MAX_MESSAGE_LENGTH
    }
    fn connect(&self, sink: InboundSink, _is_reconnect: bool) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            *self.inner.sink.lock().unwrap() = Some(sink);
            self.inner.connect().await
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
            self.inner
                .rest
                .delete(&format!("/channels/{chat_id}/messages/{message_id}"))
                .await
                .is_ok()
        })
    }
    /// Persistent typing loop: POST typing every 12 s until the next send/stop (indicator lasts ~10 s).
    fn send_typing<'a>(&'a self, chat_id: &'a str, _meta: &'a Metadata) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let i = self.inner.clone();
            if !i.s.pc.typing_indicator || i.st.lock().unwrap().typing.contains_key(chat_id) {
                return;
            }
            let chat = chat_id.to_string();
            let me = i.clone();
            let task = tokio::spawn(async move {
                loop {
                    match me
                        .rest
                        .post(&format!("/channels/{chat}/typing"), &json!({}))
                        .await
                    {
                        Ok(_) => tokio::time::sleep(Duration::from_secs(12)).await,
                        Err(e) if e.is_rate_limit() => {
                            tokio::time::sleep(Duration::from_secs_f64(
                                e.retry_after.unwrap_or(1.0),
                            ))
                            .await
                        }
                        Err(e) => {
                            debug!("[Discord] typing indicator failed for {chat}: {e}");
                            break;
                        }
                    }
                }
                me.st.lock().unwrap().typing.remove(&chat);
            });
            i.st.lock()
                .unwrap()
                .typing
                .insert(chat_id.to_string(), task);
        })
    }
    fn send_exec_approval_prompt<'a>(
        &'a self,
        p: &'a ExecApprovalPrompt,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let i = &self.inner;
            let id = i.next_id();
            let mut content = i.approval_style().render(&i.home, &i.lang, p);
            let mention = i.approval_mentions();
            if let Some(m) = &mention {
                content = format!("{m}\n{content}");
            }
            let buttons: Vec<Value> = p
                .actions
                .iter()
                .map(|(_, choice, _)| {
                    let (label, style) = match choice.as_str() {
                        "once" => (i.t("gateway.exec_approval.action_once", &[]), 3),
                        "session" => (i.t("gateway.exec_approval.action_session", &[]), 1),
                        "always" => (i.t("gateway.exec_approval.action_always", &[]), 2),
                        _ => (i.t("gateway.exec_approval.action_deny", &[]), 4),
                    };
                    json!({"type": 2, "style": style, "label": truncate_component(&label, BUTTON_LABEL_LIMIT), "custom_id": format!("ea:{choice}:{id}")})
                })
                .collect();
            let title = truncate_component(
                &format!("⚠️ {}", i.t("gateway.exec_approval.header", &[])),
                EMBED_TITLE_LIMIT,
            );
            let mut body = json!({"content": content, "embeds": [{"title": title, "color": 0xE67E22}], "components": [{"type": 1, "components": buttons}]});
            body["allowed_mentions"] = if mention.is_some() {
                json!({"parse": ["users"], "replied_user": false})
            } else {
                i.allowed_mentions()
            };
            let target = Inner::prompt_target(&p.chat_id, &p.metadata);
            match i
                .rest
                .post(&format!("/channels/{target}/messages"), &body)
                .await
            {
                Ok(m) => {
                    i.st.lock()
                        .unwrap()
                        .approvals
                        .insert(id, (p.session_key.clone(), p.request_id.clone()));
                    SendResult::ok(str_of(m.get("id")))
                }
                Err(e) => SendResult::err(e.to_string()),
            }
        })
    }
    fn send_slash_confirm<'a>(
        &'a self,
        chat_id: &'a str,
        title: &'a str,
        message: &'a str,
        session_key: &'a str,
        confirm_id: &'a str,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let i = &self.inner;
            let header = if title.is_empty() {
                i.t("platform.discord.approval.confirm_title", &[])
            } else {
                title.to_string()
            };
            let content = i.self_contained(&format!("**{header}**"), message, "");
            let b = |label: &str, style: u8, choice: &str| json!({"type": 2, "style": style, "label": truncate_component(&i.t(label, &[]), BUTTON_LABEL_LIMIT), "custom_id": format!("sc:{choice}:{confirm_id}")});
            let body = json!({
                "content": content,
                "embeds": [{"title": truncate_component(&header, EMBED_TITLE_LIMIT), "color": 0xE67E22}],
                "components": [{"type": 1, "components": [b("platform.discord.slash_confirm.approve_once", 3, "once"), b("platform.discord.slash_confirm.always_approve", 1, "always"), b("platform.discord.slash_confirm.cancel", 4, "cancel")]}],
                "allowed_mentions": i.allowed_mentions(),
            });
            match i
                .rest
                .post(
                    &format!("/channels/{}/messages", Inner::prompt_target(chat_id, meta)),
                    &body,
                )
                .await
            {
                Ok(m) => {
                    i.st.lock()
                        .unwrap()
                        .slash_confirm
                        .insert(confirm_id.to_string(), session_key.to_string());
                    SendResult::ok(str_of(m.get("id")))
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
        _session_key: &'a str,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let i = &self.inner;
            let title = i.t("platform.discord.prompt.clarify_title", &[]);
            let clean: Vec<String> = choices
                .iter()
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .take(24)
                .collect();
            let mut body = json!({"embeds": [{"title": truncate_component(&format!("❓ {title}"), EMBED_TITLE_LIMIT), "color": 0xE67E22}], "allowed_mentions": i.allowed_mentions()});
            let hint = if clean.is_empty() {
                i.t("platform.discord.prompt.clarify_hint_text", &[])
            } else {
                let mut hint = i.t("platform.discord.prompt.clarify_hint_buttons", &[]);
                if clean.iter().any(|c| c.chars().count() > 40) {
                    let numbered: Vec<String> = clean
                        .iter()
                        .enumerate()
                        .map(|(n, c)| format!("**{}.** {}", n + 1, c))
                        .collect();
                    let joined: String = numbered.join("\n").chars().take(1000).collect();
                    hint = format!("{joined}\n\n{hint}");
                }
                let mut buttons: Vec<Value> = clean
                    .iter()
                    .enumerate()
                    .map(|(n, c)| {
                        let label = if c.chars().count() > 40 { format!("{}. {}", n + 1, truncate_component(c, 36)) } else { c.clone() };
                        json!({"type": 2, "style": 1, "label": truncate_component(&label, BUTTON_LABEL_LIMIT), "custom_id": format!("clarify:{clarify_id}:{n}")})
                    })
                    .collect();
                buttons.push(json!({"type": 2, "style": 2, "label": truncate_component(&i.t("platform.discord.prompt.other", &[]), BUTTON_LABEL_LIMIT), "custom_id": format!("clarify:{clarify_id}:other")}));
                body["components"] = buttons
                    .chunks(5)
                    .map(|c| json!({"type": 1, "components": c}))
                    .collect();
                hint
            };
            body["content"] = i
                .self_contained(
                    &format!("❓ **{title}**"),
                    question.trim(),
                    &format!("\n\n{hint}"),
                )
                .into();
            match i
                .rest
                .post(
                    &format!("/channels/{}/messages", Inner::prompt_target(chat_id, meta)),
                    &body,
                )
                .await
            {
                Ok(m) => {
                    i.st.lock()
                        .unwrap()
                        .clarify
                        .insert(clarify_id.to_string(), clean);
                    SendResult::ok(str_of(m.get("id")))
                }
                Err(e) => {
                    warn!("[Discord] send_clarify failed: {e}");
                    SendResult::err(e.to_string())
                }
            }
        })
    }
    fn create_handoff_thread<'a>(
        &'a self,
        parent_chat_id: &'a str,
        name: &'a str,
    ) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            let i = &self.inner;
            let ch = i.channel(parent_chat_id).await?;
            if ch.is_dm() || ch.is_thread() || !matches!(ch.kind, 0 | 5) {
                return None;
            }
            let body = json!({"name": derive_thread_name(name, "Hermes"), "auto_archive_duration": 1440, "type": 11});
            let t = i
                .rest
                .post(&format!("/channels/{parent_chat_id}/threads"), &body)
                .await
                .ok()?;
            i.remember_channel(&t);
            let id = str_of(t.get("id"))?;
            i.mark_thread(&id);
            Some(id)
        })
    }
    fn sync_commands<'a>(
        &'a self,
        cmds: &'a [(String, String, String)],
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let i = self.inner.clone();
            i.st.lock().unwrap().commands = Some(cmds.to_vec());
            if i.connected.load(Ordering::SeqCst) {
                i.sync_slash_commands().await;
            }
            Ok(())
        })
    }
    fn on_processing_start<'a>(&'a self, ev: &'a MessageEvent) -> BoxFut<'a, ()> {
        Box::pin(async move { self.inner.react(ev, Some("👀"), None).await })
    }
    fn on_processing_complete<'a>(
        &'a self,
        ev: &'a MessageEvent,
        outcome: ProcessingOutcome,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let i = &self.inner;
            if let Some(t) = i.st.lock().unwrap().typing.remove(&ev.source.chat_id) {
                t.abort();
            }
            match outcome {
                ProcessingOutcome::Success => i.react(ev, Some("✅"), Some("👀")).await,
                ProcessingOutcome::Failure => i.react(ev, Some("❌"), Some("👀")).await,
                ProcessingOutcome::Cancelled => i.react(ev, None, Some("👀")).await,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_name_strips_mentions_and_caps_at_80() {
        assert_eq!(
            derive_thread_name("<@123> <#9>  hello   world", "Hermes"),
            "hello world"
        );
        assert_eq!(derive_thread_name("<@&5>", "Hermes"), "Hermes");
        let long = "x".repeat(90);
        assert_eq!(derive_thread_name(&long, "Hermes").chars().count(), 80);
    }

    #[test]
    fn canonical_command_ignores_unmanaged_noise() {
        let a = json!({"type": 1, "name": "x", "description": "d", "options": [], "id": "1", "version": "2", "dm_permission": true});
        let b = json!({"name": "x", "description": "d"});
        assert_eq!(canonical_command(&a), canonical_command(&b));
        assert_ne!(
            canonical_command(&a),
            canonical_command(&json!({"name": "x", "description": "other"}))
        );
    }
}
