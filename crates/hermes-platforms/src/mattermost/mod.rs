//! Mattermost adapter (`plugins/platforms/mattermost/adapter.py`) on REST v4 + the WebSocket event
//! stream: serial `posted` handling, mention/channel gating, reply threads with the broken-root
//! flat fallback, inbound files (image → vision, audio → STT, else document), bot-loop guard,
//! chunked sends with mentions disabled, edits, typing and file/URL media.
//!
//! Rust-only: replies in a thread the bot wrote in need no mention
//! (`thread_require_mention: true` turns that off), and clarify questions and approvals can be
//! answered by tapping an emoji the bot puts below them. Reactions come over the WebSocket;
//! real buttons would need a public callback URL. While a turn runs, the message has 👀 and the
//! thread shows the bot typing.
//!
//! ponytail: not ported (upgrade path = port the named upstream piece): multi-image batching
//! (`send_multiple_images`; the gateway has no batch hook, images go one by one through
//! `send_media`), `_standalone_send` (cron runs in the Owner), `get_chat_info`, interactive setup.

pub mod rest;

use crate::net::{NetError, no_redirect_client, ssrf_get};
use crate::util::{Dedup, Settings, SleepFn, Stop, csv_set, tokio_sleep};
use futures::{SinkExt, StreamExt};
use hermes_gateway::config::GatewayConfig;
use hermes_gateway::platform::{
    BoxFut, ExecApprovalPrompt, Inbound, InboundSink, Interaction, InteractionReply, MediaKind,
    MessageEvent, MessageType, Metadata, PlatformAdapter, ProcessingOutcome, SendResult,
    SessionSource, truncate_message,
};
use rest::{MmError, Rest};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, error, info, warn};

/// Server default is 16383, but 4000 is the practical limit for readable messages.
pub const MAX_POST_LENGTH: usize = 4000;
const RECONNECT_JITTER: f64 = 0.2;
const HEARTBEAT: Duration = Duration::from_secs(30);
const USER_BOT_CACHE_TTL: Duration = Duration::from_secs(60);
const USER_BOT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);
const USER_BOT_FAILURE_TTL: Duration = Duration::from_secs(10);
const USER_BOT_CACHE_SIZE: usize = 4096;
/// Bound of the thread and card maps. ponytail: a full map is emptied (threads are looked up
/// again, taps on old cards do nothing); evict by age if that ever shows.
const MAP_SIZE: usize = 4096;
const INTERACTION_TIMEOUT: Duration = Duration::from_secs(10);
/// Emoji names for the options 1 to 10.
const NUMBERS: [&str; 10] = [
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "keycap_ten",
];
const WORKING: &str = "eyes";
/// Clients hide "is typing" after 5 seconds.
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
/// Ends the typing of a turn whose end never arrives (one hour).
const TYPING_MAX: u32 = 900;
const APPROVE: &str = "white_check_mark";
const DENY: &str = "x";
const POST_WITH_FILE_ERROR: &str = "Failed to post with file";
const THREAD_FALLBACK_WARNING: &str =
    "⚠️ Mattermost thread delivery failed; posting final reply in channel.\n\n";

/// Test seams; production uses [`Default`].
pub struct MattermostOptions {
    pub sleep: SleepFn,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
}

impl Default for MattermostOptions {
    fn default() -> Self {
        MattermostOptions {
            sleep: tokio_sleep(),
            backoff_min: Duration::from_secs(2),
            backoff_max: Duration::from_secs(60),
        }
    }
}

#[derive(Default)]
struct State {
    bot_user_id: String,
    bot_username: String,
    dedup: Dedup,
    /// user id → (expiry, is_bot); `bot_order` keeps insertion order for eviction.
    bot_cache: HashMap<String, (Instant, bool)>,
    bot_order: VecDeque<String>,
    /// Root post id → the bot wrote in this thread.
    threads: HashMap<String, bool>,
    /// Post id → prompt that is answered by a reaction.
    cards: HashMap<String, Card>,
    /// Running turns by conversation.
    working: HashMap<Conversation, Working>,
    fatal: Option<String>,
}

/// Channel and, where it separates conversations, thread.
type Conversation = (String, Option<String>);

fn conversation(source: &SessionSource) -> Conversation {
    let thread = source.conversation_thread().map(String::from);
    (source.chat_id.clone(), thread)
}

#[derive(Default)]
struct Working {
    /// The message with [`WORKING`] below it.
    post_id: Option<String>,
    typing: Option<JoinHandle<()>>,
}

impl Drop for Working {
    fn drop(&mut self) {
        if let Some(t) = &self.typing {
            t.abort();
        }
    }
}

#[derive(Clone)]
struct Card {
    text: String,
    prompt: CardPrompt,
}

#[derive(Clone)]
enum CardPrompt {
    Clarify {
        id: String,
        choices: Vec<String>,
    },
    Approval {
        id: Option<String>,
        session_key: String,
        choices: Vec<String>,
    },
}

/// Inserts into a map of at most [`MAP_SIZE`] entries.
fn remember<V>(map: &mut HashMap<String, V>, key: String, value: V) {
    if map.len() >= MAP_SIZE && !map.contains_key(&key) {
        map.clear();
    }
    map.insert(key, value);
}

pub struct MattermostAdapter {
    inner: Arc<Inner>,
}

struct Inner {
    home: PathBuf,
    lang: String,
    s: Settings,
    config: hermes_core::Config,
    token: String,
    rest: Rest,
    http: reqwest::Client,
    reply_mode: String,
    sleep: SleepFn,
    backoff: (Duration, Duration),
    st: Mutex<State>,
    stop: Stop,
    first_attempt: tokio::sync::Notify,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    sink: Mutex<Option<InboundSink>>,
}

fn chat_type(code: &str) -> &'static str {
    match code {
        "D" => "dm",
        "G" | "P" => "group",
        _ => "channel",
    }
}

/// Python truthiness of a metadata value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `format_message`: Mattermost renders Markdown; `![alt](url)` becomes the bare URL.
fn format_message(content: &str) -> String {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"!\[([^\]]*)\]\(([^)]+)\)").unwrap());
    RE.replace_all(content, "$2").into_owned()
}

/// `_with_mentions_disabled`: merge `disable_mentions` into existing `props`.
fn with_mentions_disabled(mut payload: Value) -> Value {
    match payload.get_mut("props").and_then(Value::as_object_mut) {
        Some(p) => {
            p.insert("disable_mentions".into(), Value::Bool(true));
        }
        None => payload["props"] = json!({"disable_mentions": true}),
    }
    payload
}

/// `_post_result`.
fn post_result(r: Result<Value, MmError>, error: &str) -> SendResult {
    match r.ok().and_then(|v| v.get("id").cloned()) {
        Some(id) => SendResult::ok(Some(hermes_core::pyjson::py_str(&id))),
        None => SendResult::err(error),
    }
}

/// `_last_post_failure_is_broken_thread_root`.
fn is_broken_thread_root(e: &MmError) -> bool {
    let body = e.body.to_lowercase();
    if !matches!(e.status, 400 | 404) || body.is_empty() {
        return false;
    }
    ["root_id", "rootid", "root id", "thread", "post"]
        .iter()
        .any(|m| body.contains(m))
        && ["invalid", "not found", "does not exist", "missing"]
            .iter()
            .any(|m| body.contains(m))
}

fn url_filename(url: &str, fallback: &str) -> String {
    let last = url.rsplit('/').next().unwrap_or("");
    let name = last.split('?').next().unwrap_or("");
    if name.is_empty() {
        fallback.to_string()
    } else {
        name.to_string()
    }
}

/// `mimetypes.guess_type` over the gateway's media tables.
fn guess_mime(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    match ext.as_str() {
        ".jpg" | ".jpeg" => return "image/jpeg",
        ".png" => return "image/png",
        ".gif" => return "image/gif",
        ".webp" => return "image/webp",
        ".mp4" => return "video/mp4",
        _ => {}
    }
    hermes_gateway::media::AUDIO_MIME_TYPES
        .iter()
        .chain(hermes_gateway::media::SUPPORTED_DOCUMENT_TYPES)
        .find(|(e, _)| *e == ext)
        .map_or("application/octet-stream", |(_, m)| m)
}

impl MattermostAdapter {
    /// Adapter for `platforms.mattermost`; `None` without a token or server URL
    /// (`validate_mattermost_config`).
    pub fn new(
        home: &Path,
        lang: &str,
        gw: Arc<GatewayConfig>,
        opts: MattermostOptions,
    ) -> Option<Self> {
        let pc = gw.platforms.get("mattermost")?.clone();
        let s = Settings { gw, pc };
        let url =
            s.pc.extra
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
                .map(String::from)
                .or_else(|| s.env("MATTERMOST_URL"))
                .unwrap_or_default();
        let token =
            s.pc.token
                .clone()
                .filter(|t| !t.is_empty())
                .or_else(|| s.env("MATTERMOST_TOKEN"))
                .unwrap_or_default();
        if token.trim().is_empty() {
            debug!("Mattermost: MATTERMOST_TOKEN not set");
            return None;
        }
        if url.trim().is_empty() {
            warn!("Mattermost: MATTERMOST_URL not set");
            return None;
        }
        let reply_mode =
            s.pc.extra
                .get("reply_mode")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .map(String::from)
                .or_else(|| s.env("MATTERMOST_REPLY_MODE"))
                .unwrap_or_else(|| "off".into())
                .to_lowercase();
        Some(MattermostAdapter {
            inner: Arc::new(Inner {
                home: home.to_path_buf(),
                lang: lang.to_string(),
                config: hermes_core::Config::load(home).unwrap_or_default(),
                rest: Rest::new(&url, &token),
                http: no_redirect_client(),
                token,
                reply_mode,
                sleep: opts.sleep,
                backoff: (opts.backoff_min, opts.backoff_max),
                s,
                st: Mutex::new(State::default()),
                stop: Stop::new(),
                first_attempt: tokio::sync::Notify::new(),
                tasks: Mutex::new(Vec::new()),
                sink: Mutex::new(None),
            }),
        })
    }
}

impl Inner {
    fn bot(&self) -> (String, String) {
        let st = self.st.lock().unwrap();
        (st.bot_user_id.clone(), st.bot_username.clone())
    }

    // ---- connect / websocket ------------------------------------------------------------------

    async fn connect(self: &Arc<Self>, sink: InboundSink) -> anyhow::Result<()> {
        let me = match self.rest.get("users/me").await {
            Ok(v) if v.get("id").is_some() => v,
            _ => {
                error!(
                    "Mattermost: failed to authenticate — check MATTERMOST_TOKEN and MATTERMOST_URL"
                );
                anyhow::bail!(
                    "Mattermost: failed to authenticate — check MATTERMOST_TOKEN and MATTERMOST_URL"
                );
            }
        };
        let id = hermes_core::pyjson::py_str(&me["id"]);
        let username = me
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        info!(
            "Mattermost: authenticated as @{username} ({id}) on {}",
            self.rest.base()
        );
        {
            let mut st = self.st.lock().unwrap();
            st.bot_user_id = id;
            st.bot_username = username;
            st.fatal = None;
        }
        *self.sink.lock().unwrap() = Some(sink);
        self.stop.reset();
        // Wait for the first WebSocket attempt so an auth rejection fails the connect (fatal).
        let first = self.first_attempt.notified();
        tokio::pin!(first);
        first.as_mut().enable();
        let h = tokio::spawn(self.clone().ws_loop());
        self.tasks.lock().unwrap().push(h);
        let _ = tokio::time::timeout(Duration::from_secs(30), first).await;
        let fatal = self.st.lock().unwrap().fatal.clone();
        if let Some(f) = fatal {
            self.disconnect().await;
            anyhow::bail!("mattermost_auth_error: {f}");
        }
        Ok(())
    }

    async fn disconnect(&self) {
        let running: Vec<_> = self.st.lock().unwrap().working.keys().cloned().collect();
        for key in running {
            self.stop_working(&key).await;
        }
        self.stop.fire();
        let tasks: Vec<_> = std::mem::take(&mut *self.tasks.lock().unwrap());
        for t in tasks {
            let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
        }
        *self.sink.lock().unwrap() = None;
        info!("Mattermost: disconnected");
    }

    /// `_ws_loop`: reconnect with jittered exponential backoff; 401/403 handshakes are fatal.
    async fn ws_loop(self: Arc<Self>) {
        let mut delay = self.backoff.0;
        while !self.stop.is_set() {
            match self.ws_session().await {
                Ok(()) => delay = self.backoff.0,
                Err(WsErr::Auth(status)) => {
                    error!("Mattermost WS auth failed (HTTP {status}) — stopping reconnect");
                    self.st.lock().unwrap().fatal = Some(format!(
                        "Mattermost WebSocket authentication rejected (HTTP {status}). The bot token is \
                         invalid, revoked, or lacks permission — check MATTERMOST_TOKEN and the bot account in \
                         the System Console."
                    ));
                    self.first_attempt.notify_waiters();
                    return;
                }
                Err(WsErr::Other(e)) => {
                    if self.stop.is_set() {
                        return;
                    }
                    warn!(
                        "Mattermost WS error: {e} — reconnecting in {:.0}s",
                        delay.as_secs_f64()
                    );
                }
            }
            self.first_attempt.notify_waiters();
            if self.stop.is_set() {
                return;
            }
            let jitter = (uuid::Uuid::new_v4().as_u128() % 1000) as f64 / 1000.0;
            let wait = delay + delay.mul_f64(RECONNECT_JITTER * jitter);
            tokio::select! { _ = (self.sleep)(wait) => {}, _ = self.stop.wait() => return }
            delay = (delay * 2).min(self.backoff.1);
        }
    }

    /// `_ws_connect_and_listen`: one session; `Ok` = the socket closed cleanly.
    async fn ws_session(self: &Arc<Self>) -> Result<(), WsErr> {
        let base = self.rest.base();
        let ws_url = match base.strip_prefix("http") {
            Some(rest) => format!("ws{rest}/api/v4/websocket"),
            None => format!("{base}/api/v4/websocket"),
        };
        info!("Mattermost: connecting to {ws_url}");
        let (mut ws, _) = match tokio_tungstenite::connect_async(ws_url.as_str()).await {
            Ok(c) => c,
            Err(tokio_tungstenite::tungstenite::Error::Http(resp))
                if matches!(resp.status().as_u16(), 401 | 403) =>
            {
                return Err(WsErr::Auth(resp.status().as_u16()));
            }
            Err(e) => return Err(WsErr::Other(e.to_string())),
        };
        let auth =
            json!({"seq": 1, "action": "authentication_challenge", "data": {"token": self.token}});
        ws.send(WsMessage::text(auth.to_string()))
            .await
            .map_err(|e| WsErr::Other(e.to_string()))?;
        info!("Mattermost: WebSocket connected and authenticated");
        self.first_attempt.notify_waiters();
        let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + HEARTBEAT, HEARTBEAT);
        loop {
            let frame = tokio::select! {
                f = ws.next() => f,
                _ = beat.tick() => {
                    if ws.send(WsMessage::Ping(Default::default())).await.is_err() {
                        info!("Mattermost: WebSocket closed (ERROR)");
                        return Ok(());
                    }
                    continue;
                }
                _ = self.stop.wait() => {
                    let _ = ws.close(None).await;
                    return Ok(());
                }
            };
            let text = match frame {
                Some(Ok(WsMessage::Text(t))) => t.to_string(),
                Some(Ok(WsMessage::Binary(b))) => String::from_utf8_lossy(&b).into_owned(),
                Some(Ok(WsMessage::Close(_))) | None => {
                    info!("Mattermost: WebSocket closed (CLOSE)");
                    return Ok(());
                }
                Some(Err(e)) => {
                    info!("Mattermost: WebSocket closed (ERROR: {e})");
                    return Ok(());
                }
                Some(Ok(_)) => continue,
            };
            if self.stop.is_set() {
                return Ok(());
            }
            if let Ok(event) = serde_json::from_str::<Value>(&text) {
                self.handle_ws_event(event).await;
            }
        }
    }

    // ---- inbound ------------------------------------------------------------------------------

    fn t(&self, key: &str, args: &[(&str, &str)]) -> String {
        hermes_core::i18n::t(&self.home, &self.lang, key, args)
    }

    /// Whether a post without a mention continues a conversation with the bot: a reply in a
    /// thread it wrote in, unless the text starts by addressing somebody else. Posts another
    /// program wrote for the bot (`props.hermes_guest`) do not make it part of the thread.
    async fn follows_thread(&self, root_id: &str, text: &str) -> bool {
        let gated = self
            .s
            .raw(
                "thread_require_mention",
                "MATTERMOST_THREAD_REQUIRE_MENTION",
            )
            .map(|v| hermes_core::pyjson::py_str(&v).to_lowercase());
        if root_id.is_empty()
            || text.trim_start().starts_with('@')
            || matches!(gated.as_deref(), Some("true" | "1" | "yes" | "on"))
        {
            return false;
        }
        let known = self.st.lock().unwrap().threads.get(root_id).copied();
        if let Some(wrote) = known {
            return wrote;
        }
        let Ok(thread) = self.rest.get(&format!("posts/{root_id}/thread")).await else {
            return false;
        };
        let (bot_id, _) = self.bot();
        let wrote = thread
            .get("posts")
            .and_then(Value::as_object)
            .is_some_and(|posts| {
                posts.values().any(|p| {
                    p.get("user_id").and_then(Value::as_str) == Some(bot_id.as_str())
                        && p.pointer("/props/hermes_guest") != Some(&Value::Bool(true))
                })
            });
        let mut st = self.st.lock().unwrap();
        // The bot may have written while the thread was read.
        let wrote = wrote || st.threads.get(root_id).copied().unwrap_or(false);
        remember(&mut st.threads, root_id.to_string(), wrote);
        wrote
    }

    /// `_apply_channel_gating`: the cleaned text, or `None` to ignore the post.
    async fn apply_channel_gating(
        &self,
        channel_id: &str,
        root_id: &str,
        text: &str,
    ) -> Option<String> {
        let allowed = csv_set(
            self.s
                .raw("allowed_channels", "MATTERMOST_ALLOWED_CHANNELS")
                .as_ref(),
        );
        if !allowed.is_empty() && !allowed.contains(channel_id) {
            debug!("Mattermost: ignoring message in non-allowed channel: {channel_id}");
            return None;
        }
        let require_mention = !matches!(
            self.s
                .raw("require_mention", "MATTERMOST_REQUIRE_MENTION")
                .map(|v| hermes_core::pyjson::py_str(&v).to_lowercase())
                .as_deref(),
            Some("false" | "0" | "no")
        );
        let free = csv_set(
            self.s
                .raw(
                    "free_response_channels",
                    "MATTERMOST_FREE_RESPONSE_CHANNELS",
                )
                .as_ref(),
        );
        let (id, username) = self.bot();
        let patterns = [format!("@{username}"), format!("@{id}")];
        let lower = text.to_lowercase();
        let has_mention = patterns.iter().any(|p| lower.contains(&p.to_lowercase()));
        if require_mention
            && !free.contains(channel_id)
            && !has_mention
            && !self.follows_thread(root_id, text).await
        {
            debug!("Mattermost: skipping non-DM message without @mention (channel={channel_id})");
            return None;
        }
        let mut out = text.to_string();
        if has_mention {
            for p in &patterns {
                let re = regex::RegexBuilder::new(&regex::escape(p))
                    .case_insensitive(true)
                    .build()
                    .expect("escaped pattern");
                out = re.replace_all(&out, "").trim().to_string();
            }
        }
        Some(out)
    }

    /// `_sender_is_bot`: account identity via `GET users/{id}`, cached.
    async fn sender_is_bot(&self, user_id: &str) -> bool {
        if user_id.is_empty() {
            return false;
        }
        if let Some((exp, b)) = self.st.lock().unwrap().bot_cache.get(user_id)
            && Instant::now() < *exp
        {
            return *b;
        }
        let path = format!(
            "users/{}",
            form_urlencoded::byte_serialize(user_id.as_bytes()).collect::<String>()
        );
        let user = tokio::time::timeout(USER_BOT_LOOKUP_TIMEOUT, self.rest.get(&path))
            .await
            .ok()
            .and_then(Result::ok);
        let is_bot = user
            .filter(|u| u.get("id").and_then(Value::as_str) == Some(user_id))
            .map(|u| u.get("is_bot").and_then(Value::as_bool).unwrap_or(false));
        let ttl = if is_bot.is_some() {
            USER_BOT_CACHE_TTL
        } else {
            USER_BOT_FAILURE_TTL
        };
        let mut st = self.st.lock().unwrap();
        if !st.bot_cache.contains_key(user_id) {
            if st.bot_cache.len() >= USER_BOT_CACHE_SIZE
                && let Some(old) = st.bot_order.pop_front()
            {
                st.bot_cache.remove(&old);
            }
            st.bot_order.push_back(user_id.to_string());
        }
        st.bot_cache.insert(
            user_id.to_string(),
            (Instant::now() + ttl, is_bot == Some(true)),
        );
        is_bot == Some(true)
    }

    fn authorized(&self, src: &SessionSource) -> bool {
        hermes_gateway::authz::is_user_authorized(&self.home, &self.s.gw, src)
    }

    /// `_download_attachments`: cache every file now (downstream tools lack the auth header).
    async fn download_attachments(&self, file_ids: &[String]) -> (Vec<String>, Vec<String>) {
        let max = hermes_gateway::media::max_inbound_media_bytes(&self.config);
        let (mut urls, mut types) = (Vec::new(), Vec::new());
        for fid in file_ids {
            let info = self
                .rest
                .get(&format!("files/{fid}/info"))
                .await
                .unwrap_or(Value::Null);
            let fname = info
                .get("name")
                .and_then(Value::as_str)
                .map_or_else(|| format!("file_{fid}"), String::from);
            let mime = info
                .get("mime_type")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_string();
            let data = match self.rest.download(fid, max).await {
                Ok(d) => d,
                Err(e) if e.starts_with("HTTP ") => {
                    warn!("Mattermost: failed to download file {fid}: {e}");
                    continue;
                }
                Err(e) => {
                    warn!("Mattermost: error downloading file {fid}: {e}");
                    continue;
                }
            };
            let suffix = Path::new(&fname)
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()));
            let home = &self.home;
            let cached = if mime.starts_with("image/") {
                hermes_gateway::media::cache_image_from_bytes(
                    home,
                    &data,
                    suffix.as_deref().unwrap_or(".png"),
                )
            } else if mime.starts_with("audio/") {
                hermes_gateway::media::cache_audio_from_bytes(
                    home,
                    &data,
                    suffix.as_deref().unwrap_or(".ogg"),
                )
            } else {
                hermes_gateway::media::cache_document_from_bytes(home, &data, &fname)
            };
            match cached {
                Ok(p) => {
                    urls.push(p.to_string_lossy().into_owned());
                    types.push(mime);
                }
                Err(e) => warn!("Mattermost: error downloading file {fid}: {e}"),
            }
        }
        (urls, types)
    }

    /// "is typing", below `root` or in the channel.
    async fn typing(&self, channel_id: &str, root: Option<&str>) {
        let (bot, _) = self.bot();
        let mut body = json!({"channel_id": channel_id});
        if let Some(root) = root.filter(|r| !r.is_empty() && self.reply_mode == "thread") {
            body["parent_id"] = json!(root);
        }
        let _ = self.rest.post(&format!("users/{bot}/typing"), &body).await;
    }

    /// Starts or stops the typing of the running turn of a conversation.
    fn set_typing(self: &Arc<Self>, source: &SessionSource, on: bool) {
        let mut st = self.st.lock().unwrap();
        let Some(w) = st.working.get_mut(&conversation(source)) else {
            return;
        };
        if let Some(t) = w.typing.take() {
            t.abort();
        }
        if on {
            let me = self.clone();
            let (channel, root) = (source.chat_id.clone(), source.thread_id.clone());
            w.typing = Some(tokio::spawn(async move {
                for _ in 0..TYPING_MAX {
                    me.typing(&channel, root.as_deref()).await;
                    tokio::time::sleep(TYPING_INTERVAL).await;
                }
            }));
        }
    }

    async fn start_working(self: &Arc<Self>, ev: &MessageEvent) {
        let key = conversation(&ev.source);
        let marked = self
            .st
            .lock()
            .unwrap()
            .working
            .get(&key)
            .map(|w| w.post_id == ev.message_id);
        match marked {
            Some(true) => return, // reported again during the turn
            Some(false) => self.stop_working(&key).await,
            None => {}
        }
        self.st.lock().unwrap().working.insert(
            key,
            Working {
                post_id: ev.message_id.clone(),
                typing: None,
            },
        );
        self.set_typing(&ev.source, true);
        if let Some(post_id) = &ev.message_id {
            let (bot_id, _) = self.bot();
            let body = json!({"user_id": bot_id, "post_id": post_id, "emoji_name": WORKING});
            let _ = self.rest.post("reactions", &body).await;
        }
    }

    /// The turn may have started with an earlier message than the latest one of the source.
    async fn stop_working(&self, key: &Conversation) {
        let working = self.st.lock().unwrap().working.remove(key);
        if let Some(post_id) = working.and_then(|mut w| w.post_id.take()) {
            let (bot_id, _) = self.bot();
            let path = format!("users/{bot_id}/posts/{post_id}/reactions/{WORKING}");
            let _ = self.rest.delete(&path).await;
        }
    }

    /// Posts a prompt and puts one emoji per answer below it. The card is known before the
    /// emojis appear, so an early tap counts. Without the emojis it still takes typed answers.
    async fn send_card(
        &self,
        chat_id: &str,
        card: Card,
        emojis: &[&str],
        meta: &Metadata,
    ) -> SendResult {
        let text = format_message(&card.text);
        if text.chars().count() > MAX_POST_LENGTH {
            return SendResult::unsupported(); // sent as plain text in several posts
        }
        let sent = post_result(
            self.post_message(chat_id, &text, None, meta, None).await,
            "Failed to create post",
        );
        let Some(post_id) = sent.message_id.clone().filter(|_| sent.success) else {
            return sent;
        };
        remember(
            &mut self.st.lock().unwrap().cards,
            post_id.clone(),
            Card { text, ..card },
        );
        let (bot_id, _) = self.bot();
        for emoji in emojis {
            let body = json!({"user_id": bot_id, "post_id": post_id, "emoji_name": emoji});
            if let Err(e) = self.rest.post("reactions", &body).await {
                warn!("Mattermost: adding reaction {emoji} failed: {}", e.body);
                break;
            }
        }
        sent
    }

    /// `reaction_added`: a tap on a card of [`Self::send_card`].
    async fn handle_reaction(&self, event: &Value) {
        let Some(reaction) = event
            .pointer("/data/reaction")
            .and_then(Value::as_str)
            .and_then(|r| serde_json::from_str::<Value>(r).ok())
        else {
            return;
        };
        let get = |k: &str| reaction.get(k).and_then(Value::as_str).unwrap_or_default();
        let (user, post_id, emoji) = (get("user_id"), get("post_id"), get("emoji_name"));
        let (bot_id, _) = self.bot();
        if user.is_empty() || user == bot_id {
            return;
        }
        let Some(card) = self.st.lock().unwrap().cards.get(post_id).cloned() else {
            return;
        };
        let channel_id = event
            .pointer("/broadcast/channel_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut source = SessionSource::new("mattermost", channel_id, "channel");
        source.user_id = Some(user.to_string());
        if !self.authorized(&source) {
            return;
        }
        let (interaction, done, expired) = match card.prompt {
            CardPrompt::Clarify { id, choices } => {
                let Some(index) = NUMBERS.iter().position(|n| *n == emoji) else {
                    return;
                };
                let Some(choice) = choices.get(index) else {
                    return;
                };
                (
                    Interaction::Clarify {
                        clarify_id: id,
                        response: Some(choice.clone()),
                        index: Some(index),
                        actor_id: user.to_string(),
                        user_name: user.to_string(),
                    },
                    self.t("gateway.clarify.answered", &[("response", choice)]),
                    self.t("gateway.clarify.expired", &[]),
                )
            }
            CardPrompt::Approval {
                id,
                session_key,
                choices,
            } => {
                let (choice, done) = match emoji {
                    APPROVE => ("once", "platform.whatsapp.approved"),
                    DENY => ("deny", "platform.whatsapp.denied"),
                    _ => return,
                };
                if !choices.iter().any(|c| c == choice) {
                    return;
                }
                (
                    Interaction::Approval {
                        request_id: id,
                        session_key,
                        choice: choice.into(),
                        actor_id: user.to_string(),
                        user_name: user.to_string(),
                    },
                    self.t(done, &[]),
                    self.t("platform.whatsapp.approval_expired", &[]),
                )
            }
        };
        let (tx, rx) = tokio::sync::oneshot::channel::<InteractionReply>();
        let sent = self
            .sink
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.send(Inbound::Interaction(interaction, tx)).is_ok());
        if !sent {
            return;
        }
        let Ok(Ok(reply)) = tokio::time::timeout(INTERACTION_TIMEOUT, rx).await else {
            return;
        };
        // The outcome goes into the post itself; a refused tap leaves the prompt open.
        let (note, settled) = match reply.refusal {
            Some(refusal) => (refusal, false),
            None if reply.resolved > 0 => (done, true),
            None => (expired, true),
        };
        if settled {
            self.st.lock().unwrap().cards.remove(post_id);
        }
        let message = format!("{}\n\n{note}", card.text);
        let payload = with_mentions_disabled(json!({"message": message}));
        if let Err(e) = self
            .rest
            .put(&format!("posts/{post_id}/patch"), &payload)
            .await
        {
            warn!("Mattermost: updating an answered prompt failed: {}", e.body);
        }
    }

    /// `_handle_ws_event`: one `posted` event, end to end (serial receive loop).
    async fn handle_ws_event(&self, event: Value) {
        match event.get("event").and_then(Value::as_str) {
            Some("posted") => {}
            Some("reaction_added") => {
                self.handle_reaction(&event).await;
                return;
            }
            _ => return,
        }
        let data = event.get("data").cloned().unwrap_or(Value::Null);
        let Some(post) = data
            .get("post")
            .and_then(Value::as_str)
            .and_then(|p| serde_json::from_str::<Value>(p).ok())
        else {
            return;
        };
        let get = |v: &Value, k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let (sender_id, post_id) = (get(&post, "user_id"), get(&post, "id"));
        let (bot_id, _) = self.bot();
        if sender_id == bot_id
            || !get(&post, "type").is_empty()
            || self.st.lock().unwrap().dedup.is_duplicate(&post_id)
        {
            return;
        }
        let channel_id = get(&post, "channel_id");
        let channel_type = data
            .get("channel_type")
            .and_then(Value::as_str)
            .unwrap_or("O")
            .to_string();
        let is_dm = channel_type == "D";
        let mut text = get(&post, "message");
        if !is_dm {
            match self
                .apply_channel_gating(&channel_id, &get(&post, "root_id"), &text)
                .await
            {
                Some(t) => text = t,
                None => return,
            }
        }
        let mut thread_id = Some(get(&post, "root_id")).filter(|r| !r.is_empty());
        if thread_id.is_none() && self.reply_mode == "thread" && !post_id.is_empty() {
            thread_id = Some(post_id.clone());
        }
        if text.starts_with(char::is_whitespace) && text.trim_start().starts_with('/') {
            text = text.trim_start().to_string();
        }
        let ct = chat_type(&channel_type);
        let sender_name = get(&data, "sender_name");
        let mut source = SessionSource::new("mattermost", &channel_id, ct);
        source.user_id = Some(sender_id.clone());
        source.user_name = Some(
            Some(sender_name.trim_start_matches('@'))
                .filter(|n| !n.is_empty())
                .unwrap_or(&sender_id)
                .to_string(),
        );
        source.thread_id = thread_id;
        source.message_id = Some(post_id.clone());
        source.is_bot = csv_set(
            self.s
                .env("MATTERMOST_BOT_USERS")
                .map(Value::String)
                .as_ref(),
        )
        .contains(&sender_id);
        let mode = self
            .s
            .raw("allow_bots", "MATTERMOST_ALLOW_BOTS")
            .map(|v| hermes_core::pyjson::py_str(&v))
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "none".into());
        // A post hint may request verification; it never establishes account identity.
        let bot_hint = post
            .pointer("/props/from_bot")
            .is_some_and(|v| hermes_core::pyjson::py_str(v).to_lowercase() == "true");
        let bot_admission = matches!(mode.trim().to_lowercase().as_str(), "all" | "mentions");
        if !source.is_bot && (bot_hint || bot_admission) {
            let admitted = self.authorized(&source);
            if (admitted && bot_hint) || (!admitted && bot_admission) {
                source.is_bot = self.sender_is_bot(&sender_id).await;
            }
        }
        // The fetch spends the bot's token and disk on a sender-chosen file: only an authorized
        // sender may trigger it. The post still dispatches so the runner applies denial/pairing.
        let file_ids: Vec<String> = post
            .get("file_ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(hermes_core::pyjson::py_str).collect())
            .unwrap_or_default();
        let (media_urls, media_types) = if !file_ids.is_empty() && self.authorized(&source) {
            self.download_attachments(&file_ids).await
        } else {
            (Vec::new(), Vec::new())
        };
        let message_type = if text.starts_with('/') {
            MessageType::Command
        } else if media_types.is_empty() {
            MessageType::Text
        } else if media_types.iter().any(|m| m.starts_with("image/")) {
            MessageType::Photo
        } else if media_types.iter().any(|m| m.starts_with("audio/")) {
            MessageType::Voice
        } else {
            MessageType::Document
        };
        let ev = MessageEvent {
            text,
            message_type,
            source,
            message_id: Some(post_id),
            media_urls,
            media_types,
            channel_prompt: crate::util::channel_prompt(self.s.extra(), None, &channel_id),
            ..Default::default()
        };
        if let Some(sink) = self.sink.lock().unwrap().as_ref() {
            let _ = sink.send(Inbound::Message(ev));
        }
    }

    // ---- outbound -----------------------------------------------------------------------------

    /// `_resolve_root_id`: a reply's own id is not a valid root ("Invalid RootId parameter").
    async fn resolve_root_id(&self, post_id: &str) -> String {
        if post_id.is_empty() {
            return String::new();
        }
        match self.rest.get(&format!("posts/{post_id}")).await {
            Ok(v) => v
                .get("root_id")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
                .unwrap_or(post_id)
                .to_string(),
            Err(_) => post_id.to_string(),
        }
    }

    /// `_post_message` + `_post_preserving_thread`.
    async fn post_message(
        &self,
        chat_id: &str,
        message: &str,
        reply_to: Option<&str>,
        meta: &Metadata,
        file_ids: Option<Vec<String>>,
    ) -> Result<Value, MmError> {
        let mut payload = json!({"channel_id": chat_id, "message": message});
        if let Some(f) = file_ids {
            payload["file_ids"] = json!(f);
        }
        let mut payload = with_mentions_disabled(payload);
        if self.reply_mode == "thread" {
            let candidate = reply_to
                .filter(|r| !r.is_empty())
                .map(String::from)
                .or_else(|| {
                    ["thread_id", "root_id"]
                        .iter()
                        .find_map(|k| meta.get(*k).filter(|v| truthy(Some(v))))
                        .map(hermes_core::pyjson::py_str)
                });
            if let Some(c) = candidate {
                payload["root_id"] = Value::String(self.resolve_root_id(&c).await);
            }
        }
        let res = self.rest.post("posts", &payload).await;
        let Err(e) = &res else {
            if let Some(root) = payload.get("root_id").and_then(Value::as_str) {
                let mut st = self.st.lock().unwrap();
                remember(&mut st.threads, root.to_string(), true);
            }
            return res;
        };
        if payload.get("root_id").is_none()
            || !truthy(meta.get("notify"))
            || !is_broken_thread_root(e)
        {
            return res;
        }
        let mut flat = payload;
        if let Some(o) = flat.as_object_mut() {
            o.remove("root_id");
        }
        let body = flat
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        flat["message"] = Value::String(
            format!("{THREAD_FALLBACK_WARNING}{body}")
                .trim()
                .to_string(),
        );
        warn!(
            "Mattermost: falling back to flat channel delivery for notify-worthy post in {chat_id}"
        );
        self.rest.post("posts", &flat).await
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        meta: &Metadata,
    ) -> SendResult {
        if content.is_empty() {
            return SendResult::ok(None);
        }
        let mut result = SendResult::ok(None);
        for chunk in truncate_message(&format_message(content), MAX_POST_LENGTH, None) {
            result = post_result(
                self.post_message(chat_id, &chunk, reply_to, meta, None)
                    .await,
                "Failed to create post",
            );
            if !result.success {
                break;
            }
        }
        result
    }

    async fn post_with_file(
        &self,
        chat_id: &str,
        file_id: String,
        caption: Option<&str>,
        meta: &Metadata,
    ) -> SendResult {
        post_result(
            self.post_message(
                chat_id,
                caption.unwrap_or(""),
                None,
                meta,
                Some(vec![file_id]),
            )
            .await,
            POST_WITH_FILE_ERROR,
        )
    }

    /// `_send_local_file`.
    async fn send_local_file(
        &self,
        chat_id: &str,
        path: &str,
        caption: Option<&str>,
        meta: &Metadata,
    ) -> SendResult {
        let Ok(bytes) = tokio::fs::read(path).await else {
            warn!("Mattermost: local file not found, skipping: {path}");
            return SendResult::ok(None);
        };
        let fname = Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        match self
            .rest
            .upload(chat_id, bytes, &fname, guess_mime(&fname))
            .await
        {
            Some(fid) => self.post_with_file(chat_id, fid, caption, meta).await,
            None => SendResult::err("File upload failed"),
        }
    }

    /// `_send_url_as_file`: SSRF-checked download + upload; the caption and URL as text on failure.
    async fn send_url_as_file(
        &self,
        chat_id: &str,
        url: &str,
        caption: Option<&str>,
        kind: &str,
        meta: &Metadata,
    ) -> SendResult {
        let fallback = || async {
            let text = format!("{}\n{url}", caption.unwrap_or(""));
            self.send(chat_id, text.trim(), None, meta).await
        };
        if !hermes_tools::web::is_safe_url_with(&self.config, url).await {
            warn!("Mattermost: blocked unsafe URL (SSRF protection)");
            return fallback().await;
        }
        let max = hermes_gateway::media::max_inbound_media_bytes(&self.config);
        let short: String = url.chars().take(80).collect();
        let mut got = None;
        for attempt in 0..3u32 {
            match ssrf_get(
                &self.http,
                &self.config,
                url,
                None,
                false,
                max,
                Duration::from_secs(30),
            )
            .await
            {
                Ok((status, _, _)) if (status >= 500 || status == 429) && attempt < 2 => {
                    debug!(
                        "Mattermost download retry {}/2 for {short} (status {status})",
                        attempt + 1
                    );
                }
                Ok((status, _, _)) if status >= 400 => break,
                Ok((_, ct, body)) => {
                    got = Some((
                        body,
                        ct.unwrap_or_else(|| "application/octet-stream".into()),
                    ));
                    break;
                }
                Err(NetError::Refused(e)) => {
                    warn!("Mattermost: refusing {short}: {e}");
                    return fallback().await;
                }
                Err(NetError::Transient(e)) => {
                    if attempt == 2 {
                        warn!(
                            "Mattermost: failed to download {url} after {} attempts: {e}",
                            attempt + 1
                        );
                        return fallback().await;
                    }
                }
            }
            (self.sleep)(Duration::from_secs_f64(1.5 * f64::from(attempt + 1))).await;
        }
        let Some((data, ct)) = got else {
            return fallback().await;
        };
        let name = url_filename(url, &format!("{kind}.png"));
        match self.rest.upload(chat_id, data, &name, &ct).await {
            Some(fid) => self.post_with_file(chat_id, fid, caption, meta).await,
            None => fallback().await,
        }
    }
}

enum WsErr {
    Auth(u16),
    Other(String),
}

impl PlatformAdapter for MattermostAdapter {
    fn name(&self) -> &'static str {
        "mattermost"
    }
    fn max_message_length(&self) -> usize {
        MAX_POST_LENGTH
    }
    fn connect(&self, sink: InboundSink, _is_reconnect: bool) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move { self.inner.connect(sink).await })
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
        Box::pin(self.inner.send(chat_id, content, reply_to, meta))
    }
    fn send_media<'a>(
        &'a self,
        chat_id: &'a str,
        kind: MediaKind,
        path_or_url: &'a str,
        caption: Option<&'a str>,
        meta: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
                let label = if kind == MediaKind::Image {
                    "image"
                } else {
                    "file"
                };
                self.inner
                    .send_url_as_file(chat_id, path_or_url, caption, label, meta)
                    .await
            } else {
                self.inner
                    .send_local_file(chat_id, path_or_url, caption, meta)
                    .await
            }
        })
    }
    fn edit_message<'a>(
        &'a self,
        _chat_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        _finalize: bool,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let payload = with_mentions_disabled(json!({"message": format_message(content)}));
            post_result(
                self.inner
                    .rest
                    .put(&format!("posts/{message_id}/patch"), &payload)
                    .await,
                "Failed to edit post",
            )
        })
    }
    fn send_exec_approval_prompt<'a>(
        &'a self,
        p: &'a ExecApprovalPrompt,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async move {
            let choices = p.choices();
            let emojis: Vec<&str> = [(APPROVE, "once"), (DENY, "deny")]
                .into_iter()
                .filter(|(_, c)| choices.iter().any(|x| x == c))
                .map(|(e, _)| e)
                .collect();
            let hint = self.inner.t("platform.mattermost.tap_approval", &[]);
            let card = Card {
                text: format!("{}\n\n{hint}", p.text.trim_end()),
                prompt: CardPrompt::Approval {
                    id: p.request_id.clone(),
                    session_key: p.session_key.clone(),
                    choices,
                },
            };
            self.inner
                .send_card(&p.chat_id, card, &emojis, &p.metadata)
                .await
        })
    }
    fn clarify_takes_text(&self) -> bool {
        true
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
            let mut text = format!("❓ {question}");
            for (i, c) in choices.iter().enumerate() {
                text.push_str(&format!("\n{}. {c}", i + 1));
            }
            let card = Card {
                text,
                prompt: CardPrompt::Clarify {
                    id: clarify_id.to_string(),
                    choices: choices.to_vec(),
                },
            };
            let emojis = &NUMBERS[..choices.len().min(NUMBERS.len())];
            self.inner.send_card(chat_id, card, emojis, meta).await
        })
    }
    fn send_typing<'a>(&'a self, chat_id: &'a str, meta: &'a Metadata) -> BoxFut<'a, ()> {
        let root = meta.get("thread_id").and_then(Value::as_str);
        Box::pin(self.inner.typing(chat_id, root))
    }
    fn on_processing_start<'a>(&'a self, ev: &'a MessageEvent) -> BoxFut<'a, ()> {
        Box::pin(self.inner.start_working(ev))
    }
    fn on_working<'a>(&'a self, ev: &'a MessageEvent, working: bool) -> BoxFut<'a, ()> {
        self.inner.set_typing(&ev.source, working);
        Box::pin(async {})
    }
    fn on_processing_complete<'a>(
        &'a self,
        ev: &'a MessageEvent,
        _outcome: ProcessingOutcome,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.inner.stop_working(&conversation(&ev.source)).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broken_root_needs_status_and_both_markers() {
        let e = |status, body: &str| MmError {
            status,
            body: body.into(),
        };
        assert!(is_broken_thread_root(&e(400, "Invalid RootId parameter")));
        assert!(is_broken_thread_root(&e(404, "root post not found")));
        assert!(!is_broken_thread_root(&e(500, "root_id not found")));
        assert!(!is_broken_thread_root(&e(400, "rate limited")));
        assert!(!is_broken_thread_root(&e(400, "")));
    }

    #[test]
    fn format_and_props_merge() {
        assert_eq!(
            format_message("see ![a](http://x/y.png) ok"),
            "see http://x/y.png ok"
        );
        let p = with_mentions_disabled(json!({"props": {"k": 1}}));
        assert_eq!(p["props"], json!({"k": 1, "disable_mentions": true}));
        assert_eq!(url_filename("https://h/a/b.png?x=1", "f"), "b.png");
        assert_eq!(url_filename("https://h/", "f"), "f");
    }
}
