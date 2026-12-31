//! The messaging gateway (upstream `gateway/run.py` + `run_inbound*.py`, `run_busy.py`,
//! `run_turn*.py`, `platforms/base.py` delivery): inbound messages from platform adapters go
//! through authorization / pairing, voice-note transcription and the mid-run command guard into
//! the session authority; each session's events come back through the stream consumer, approval
//! cards and the ledgered final send.

use crate::Guard;
use crate::agent::AgentFactory;
use crate::authority::{Authority, LiveSession, Viewer};
use crate::authz;
use crate::clarify_text;
use crate::config::{GatewayConfig, HomeChannel};
use crate::hide_dirs::HideDirs;
use crate::ledger::{self, DeliveryLedger};
use crate::media;
use crate::pairing::PairingStore;
use crate::platform::{
    ExecApprovalPrompt, Inbound, InboundSink, Interaction, InteractionReply, MessageEvent,
    MessageType, Metadata, PlatformAdapter, ProcessingOutcome,
};
use crate::routing::RoutingIndex;
use crate::runtime::{OwnerOptions, OwnerRuntime, StartError, start_owner};
use crate::session::{SessionEntry, build_session_key, label_shared_sender};
use crate::status;
use crate::stream::StreamConsumer;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Commands answered by the gateway itself, even mid-run (`busy_policy` dispatch / bypass).
pub const GATEWAY_COMMANDS: &[(&str, &str, &str)] = &[
    ("start", "Start talking to Hermes", ""),
    (
        "new",
        "Start a new session (fresh session ID + history)",
        "[name]",
    ),
    ("reset", "Start a new session (alias of /new)", ""),
    ("stop", "Stop the running agent", ""),
    ("status", "Show session info", ""),
    (
        "approve",
        "Approve a pending dangerous command",
        "[session|always]",
    ),
    ("deny", "Deny a pending dangerous command", "[all] [reason]"),
    ("queue", "Queue a prompt for the next turn", "<prompt>"),
    (
        "steer",
        "Inject a message after the next tool call",
        "<prompt>",
    ),
    (
        "pause",
        "Pause new work globally (emergency stop); '/pause off' resumes",
        "[reason|off]",
    ),
    ("sethome", "Set this chat as the home channel", ""),
    ("help", "Show available commands", ""),
];

/// `resolve_command` over the gateway's commands: an alias to its canonical name.
fn canonical_command(name: &str) -> &str {
    match name {
        "reset" => "new",
        "q" => "queue",
        "s" => "steer",
        other => other,
    }
}

/// `session_end_messages`: a non-empty `str` or `{"message": str}` result, trimmed.
fn session_end_messages(results: &[Value]) -> Vec<String> {
    results
        .iter()
        .filter_map(|r| r.get("message").unwrap_or(r).as_str())
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .collect()
}

/// How a `gateway run` ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    /// Ctrl+C / planned: exit 0.
    Interrupt,
    /// SIGTERM: exit 1 unless a planned stop/takeover marker names this process.
    Terminate,
    /// Idle exit of an on-demand owner.
    Idle,
}

/// A co-hosted service (e.g. the API server) started on the owner's runtime; its task is aborted
/// on drain.
pub type OwnerService = Box<dyn FnOnce(&OwnerRuntime) -> tokio::task::JoinHandle<()> + Send>;

/// `gateway run` options.
pub struct RunOptions {
    pub home: PathBuf,
    pub config: Arc<hermes_core::Config>,
    pub gateway: GatewayConfig,
    pub factory: AgentFactory,
    /// Replace a running owner (`--replace`).
    pub replace: bool,
    /// Exit once idle (a client's on-demand start).
    pub idle_exit: bool,
    /// No messaging platforms and no cron ticker.
    pub sessions_only: bool,
    /// Started after the owner is elected (API server, …).
    pub services: Vec<OwnerService>,
}

/// Wait for Ctrl+C or SIGTERM.
pub async fn wait_for_signal() -> Shutdown {
    #[cfg(unix)]
    {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => {
                    let _ = tokio::signal::ctrl_c().await;
                    return Shutdown::Interrupt;
                }
            };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => Shutdown::Interrupt,
            _ = term.recv() => Shutdown::Terminate,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        Shutdown::Interrupt
    }
}

type CronScheduler = hermes_cron::Scheduler<crate::cron::CronBridge>;

/// The running owner's cron scheduler per home (event-driven fires reach it).
static SCHEDULERS: Mutex<Vec<(PathBuf, std::sync::Weak<CronScheduler>)>> = Mutex::new(Vec::new());

/// `tools.cronjob_tools.execute_job_for_event`: fire existing job `job_ref` of the owner serving
/// `home` now, with `extra_prompt` as per-run context (the stored prompt is never changed).
pub async fn execute_job_for_event(
    home: &std::path::Path,
    job_ref: &str,
    extra_prompt: String,
) -> Result<(), String> {
    let sched = SCHEDULERS
        .guard()
        .iter()
        .find(|(h, _)| h == home)
        .and_then(|(_, w)| w.upgrade())
        .ok_or("no cron runner installed")?;
    match sched.run_now(job_ref, Some(extra_prompt)).await {
        Ok(r) if r.ran => Ok(()),
        Ok(r) => Err(r.message),
        Err(e) => Err(e.to_string()),
    }
}

/// Stop a running owner for `--replace`: takeover marker, SIGTERM, wait, SIGKILL.
pub async fn replace_running_owner(home: &std::path::Path) {
    let Some(pid) = status::get_running_pid(home) else {
        return;
    };
    if pid == std::process::id() as i64 {
        return;
    }
    status::write_takeover_marker(home, pid, home);
    'stop: for (force, polls) in [(false, 100), (true, 50)] {
        let start_time = if force {
            status::process_start_time(pid)
        } else {
            None
        };
        let _ = status::terminate_pid(pid, force, start_time);
        for _ in 0..polls {
            if !status::is_runtime_lock_active(home) {
                break 'stop;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if force {
            return; // still alive after SIGKILL: leave its locks (run_bootstrap.py:147-152)
        }
    }
    // A stopped/killed owner never released its token locks (run_bootstrap.py:165-170).
    let released = status::release_all_scoped_locks(Some(pid));
    if released > 0 {
        tracing::info!("Released {released} stale scoped lock(s) from old gateway.");
    }
}

/// Where a session's replies go.
#[derive(Clone)]
struct Route {
    adapter: Arc<dyn PlatformAdapter>,
    session_key: String,
    event: MessageEvent,
    meta: Metadata,
}

/// A clarify question that a typed message may answer.
struct TypedQuestion {
    prompt_id: String,
    question: String,
    choices: Vec<String>,
    /// The platform shows it already.
    shown: bool,
}

struct AwaitingClarify {
    session_id: String,
    questions: Vec<TypedQuestion>,
}

/// The messaging core shared by inbound handling and delivery tasks.
pub struct Messaging {
    pub home: PathBuf,
    pub gw: GatewayConfig,
    pub authority: Arc<Authority>,
    adapters: HashMap<String, Arc<dyn PlatformAdapter>>,
    routing: RoutingIndex,
    ledger: Option<DeliveryLedger>,
    routes: Mutex<HashMap<String, Route>>,
    watchers: Mutex<HashMap<String, Arc<Viewer>>>,
    busy_acks: Mutex<HashMap<String, Instant>>,
    awaiting_clarify: Mutex<HashMap<String, AwaitingClarify>>,
    lang: String,
    hide: HideDirs,
    pub busy_mode: String,
    /// Multiplexed profiles other than the launch one: routing index per profile.
    indexes: HashMap<String, RoutingIndex>,
    /// Session key → served profile (set when a message is routed).
    key_profile: Mutex<HashMap<String, String>>,
    profile_routes: Vec<crate::multiplex::ProfileRoute>,
    multiplexed: bool,
}

impl Messaging {
    /// Routing index for a session key (its routed profile's, else the launch profile's).
    fn index(&self, key: &str) -> &RoutingIndex {
        let p = self.key_profile.guard().get(key).cloned();
        match p.and_then(|p| self.indexes.get(&p)) {
            Some(i) => i,
            None => self
                .indexes
                .values()
                .find(|i| i.get(key).is_some())
                .unwrap_or(&self.routing),
        }
    }

    /// Authority serving a session key's profile.
    fn auth_key(&self, key: &str) -> Arc<Authority> {
        let p = self.key_profile.guard().get(key).cloned();
        p.and_then(|p| self.authority.for_profile(&p))
            .unwrap_or_else(|| self.authority.clone())
    }
}

fn thread_meta(thread_id: Option<&str>) -> Metadata {
    thread_id
        .map(|t| Metadata::from_iter([("thread_id".to_string(), json!(t))]))
        .unwrap_or_default()
}

/// `<platform>:<user_id>` admission principal.
fn principal(ev: &MessageEvent) -> String {
    let user = ev.source.user_id.as_deref().unwrap_or_default();
    format!("{}:{user}", ev.source.platform)
}

/// Admission id of a platform message: `<platform>:<message id>`, which tells the turn what it
/// answers.
fn request_id(ev: &MessageEvent) -> String {
    match &ev.message_id {
        Some(m) => format!("{}:{m}", ev.source.platform),
        None => uuid::Uuid::new_v4().to_string(),
    }
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

impl Messaging {
    /// Build the core for a running owner.
    pub fn new(
        rt: &OwnerRuntime,
        gw: GatewayConfig,
        adapters: &[Arc<dyn PlatformAdapter>],
        config: &hermes_core::Config,
    ) -> Arc<Self> {
        let ledger_on = config.get_bool("gateway.delivery_ledger").unwrap_or(true);
        let lang = hermes_core::i18n::resolve_language(
            &rt.home,
            std::env::var("HERMES_LANGUAGE").ok().as_deref(),
            config.get_str("display.language"),
        );
        let busy_mode = config
            .get_str("display.busy_input_mode")
            .unwrap_or("interrupt")
            .to_string();
        Arc::new(Messaging {
            home: rt.home.clone(),
            indexes: rt
                .authority
                .served_profiles()
                .into_iter()
                .skip(1)
                .filter_map(|p| {
                    let a = rt.authority.for_profile(&p)?;
                    let idx = RoutingIndex::load(
                        a.store.clone(),
                        a.home.join("sessions"),
                        gw.write_sessions_json,
                    );
                    Some((p, idx))
                })
                .collect(),
            key_profile: Mutex::new(HashMap::new()),
            profile_routes: crate::multiplex::parse_profile_routes(
                config.get("gateway.profile_routes"),
            ),
            multiplexed: rt.authority.served_profiles().len() > 1,
            routing: RoutingIndex::load(
                rt.store.clone(),
                gw.sessions_dir.clone(),
                gw.write_sessions_json,
            ),
            ledger: rt
                .store
                .clone()
                .filter(|_| ledger_on)
                .map(DeliveryLedger::new),
            gw,
            authority: rt.authority.clone(),
            adapters: adapters
                .iter()
                .map(|a| (a.name().to_string(), a.clone()))
                .collect(),
            routes: Mutex::new(HashMap::new()),
            watchers: Mutex::new(HashMap::new()),
            busy_acks: Mutex::new(HashMap::new()),
            awaiting_clarify: Mutex::new(HashMap::new()),
            hide: HideDirs::from_config(config),
            lang,
            busy_mode,
        })
    }

    fn t(&self, key: &str, args: &[(&str, &str)]) -> String {
        hermes_core::i18n::t(&self.home, &self.lang, key, args)
    }

    /// Pause notice for a new inbound message, or `None` when not paused or the message belongs to
    /// work already in flight (running turn or an open prompt it answers), like upstream
    /// `run_inbound.py`.
    fn paused_notice(&self, key: &str) -> Option<String> {
        let authority = self.auth_key(key);
        let state = hermes_core::estop::state(&authority.home)?;
        let live = self
            .index(key)
            .get(key)
            .and_then(|e| authority.find_session(&e.session_id));
        if live.is_some_and(|l| {
            authority.handle_running(&l) || !authority.pending_prompts(&l).is_empty()
        }) {
            return None;
        }
        Some(hermes_core::estop::paused_reply(
            &authority.home,
            &state,
            &self.lang,
        ))
    }

    /// The adapter for a platform.
    pub fn adapter(&self, platform: &str) -> Option<Arc<dyn PlatformAdapter>> {
        self.adapters.get(platform).cloned()
    }

    async fn say(&self, ev: &MessageEvent, text: &str) {
        if let Some(a) = self.adapter(&ev.source.platform) {
            let r = a
                .send(
                    &ev.source.chat_id,
                    &self.hide.text(text),
                    None,
                    &thread_meta(ev.source.thread_id.as_deref()),
                )
                .await;
            if !r.success {
                tracing::warn!(
                    "gateway send failed on {}: {:?}",
                    ev.source.platform,
                    r.error
                );
            }
        }
    }

    /// One inbound frame from an adapter.
    pub async fn handle(self: &Arc<Self>, inbound: Inbound) {
        match inbound {
            Inbound::Message(ev) => self.handle_message(ev).await,
            Inbound::Interaction(i, reply) => {
                let r = self.handle_interaction(i).await;
                let _ = reply.send(r);
            }
        }
    }

    async fn handle_unauthorized(&self, ev: &MessageEvent) {
        let src = &ev.source;
        let uid = src.user_id.clone().unwrap_or_default();
        if src.chat_type != "dm" || uid.is_empty() {
            return;
        }
        let behavior = authz::unauthorized_dm_behavior(&self.gw, &src.platform);
        let Ok(store) = PairingStore::open(&self.home) else {
            return;
        };
        match behavior.as_str() {
            "pair" => match store.generate_code(
                &src.platform,
                &uid,
                src.user_name.as_deref().unwrap_or(""),
            ) {
                Ok(Some(code)) => {
                    let profile =
                        status::profile_label_for_home(&self.home).filter(|p| p != "default");
                    let profile_arg = profile.map(|p| format!("-p {p} ")).unwrap_or_default();
                    let approve_cmd = format!(
                        "hermes {profile_arg}pairing approve {} {code}",
                        src.platform
                    );
                    let validity = self.t("gateway.pairing.validity_hour", &[("hours", "1")]);
                    let text = self.t(
                        "gateway.pairing.code_reply",
                        &[
                            ("code", &code),
                            ("validity", &validity),
                            ("approve_cmd", &approve_cmd),
                        ],
                    );
                    self.say(ev, &text).await;
                }
                Ok(None) => {
                    if !store.is_locked_out(&src.platform) {
                        let text = self.t("gateway.pairing.rate_limited", &[]);
                        self.say(ev, &text).await;
                    }
                }
                Err(e) => tracing::warn!("pairing store unavailable: {e}"),
            },
            "decline" => {
                if !store.has_recent_decline(&src.platform, &uid)
                    && store.record_decline(&src.platform, &uid).is_ok()
                {
                    let msg = self.gw.decline_message().to_string();
                    self.say(ev, &msg).await;
                }
            }
            _ => tracing::warn!(
                "Unauthorized {} user {} ({}) ignored; add them to {}_ALLOWED_USERS or switch to pairing mode",
                src.platform,
                uid,
                src.user_name.as_deref().unwrap_or(""),
                src.platform.to_uppercase()
            ),
        }
    }

    async fn transcribe(&self, ev: &mut MessageEvent) {
        if !self.gw.stt_enabled
            || !matches!(ev.message_type, MessageType::Voice | MessageType::Audio)
        {
            return;
        }
        let Some(path) = ev.media_urls.first().cloned() else {
            return;
        };
        let cfg = match hermes_core::Config::load(&self.home) {
            Ok(c) => c,
            Err(_) => self.authority.config.as_ref().clone(),
        };
        let res =
            hermes_stt::transcriber::transcribe_audio(&cfg, std::path::Path::new(&path), None)
                .await;
        let note = if res.success && !res.transcript.trim().is_empty() {
            if self.gw.stt_echo_transcripts {
                let echo = self.t(
                    "gateway.voice.transcript_echo_short",
                    &[("text", res.transcript.trim())],
                );
                self.say(ev, &echo).await;
            }
            format!("\"{}\"\n[User sent audio: {path}]", res.transcript.trim())
        } else if res.success {
            format!(
                "[The user sent a voice message with no detectable speech; the audio is available at: {path}]"
            )
        } else {
            tracing::warn!(
                "STT failed for {path}: {}",
                res.error.as_deref().unwrap_or("unknown error")
            );
            format!(
                "[voice message could not be transcribed automatically; the audio is available at: {path}]"
            )
        };
        ev.text = if ev.text.trim().is_empty() {
            note
        } else {
            format!("{note}\n\n{}", ev.text)
        };
    }

    fn media_notes(ev: &mut MessageEvent) {
        if matches!(ev.message_type, MessageType::Voice | MessageType::Audio) {
            return;
        }
        let notes: Vec<String> = ev
            .media_urls
            .iter()
            .zip(
                ev.media_types
                    .iter()
                    .map(String::as_str)
                    .chain(std::iter::repeat("")),
            )
            .map(|(p, mime)| {
                let kind = if mime.starts_with("image/") {
                    "image"
                } else if mime.starts_with("video/") {
                    "video"
                } else {
                    "document"
                };
                let name = std::path::Path::new(p)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!("[{kind} '{name}' saved at: {p}]")
            })
            .collect();
        if !notes.is_empty() {
            let body = notes.join("\n");
            ev.text = if ev.text.trim().is_empty() {
                body
            } else {
                format!("{}\n\n{body}", ev.text)
            };
        }
    }

    fn session_key(&self, ev: &MessageEvent) -> String {
        build_session_key(
            &ev.source,
            self.gw.group_sessions_per_user,
            self.gw.thread_sessions_per_user,
            ev.source.profile.as_deref(),
        )
    }

    /// Live session for a route, resuming its stored session.
    fn session_for(
        self: &Arc<Self>,
        key: &str,
        ev: &MessageEvent,
        fresh: bool,
    ) -> Option<Arc<LiveSession>> {
        let existing = if fresh {
            None
        } else {
            self.index(key).get(key).filter(|e| !e.flag("suspended"))
        };
        let platform = ev.source.platform.as_str();
        let authority = self.auth_key(key);
        let open = |id: Option<&str>| {
            let route = Some(key.to_string());
            authority.open_session(id, platform, platform, None, None, None, None, route)
        };
        let live = existing
            .as_ref()
            .and_then(|e| open(Some(&e.session_id)).ok())
            .or_else(|| open(None).ok())?;
        if existing.as_ref().is_none_or(|e| e.session_id != live.id) {
            let mut entry = SessionEntry::new(key, &live.id, Some(ev.source.clone()));
            if let Some(prev) = &existing {
                entry
                    .rest
                    .insert("prev_session_id".into(), json!(prev.session_id));
                entry.rest.insert("is_fresh_reset".into(), json!(fresh));
            }
            self.index(key).put(entry);
        }
        self.watch(&live);
        Some(live)
    }

    fn set_route(&self, live: &LiveSession, key: &str, ev: &MessageEvent) {
        if let Some(adapter) = self.adapter(&ev.source.platform) {
            self.routes.guard().insert(
                live.id.clone(),
                Route {
                    adapter,
                    session_key: key.into(),
                    event: ev.clone(),
                    meta: thread_meta(ev.source.thread_id.as_deref()),
                },
            );
        }
    }

    fn route(&self, sid: &str) -> Option<Route> {
        self.routes.guard().get(sid).cloned()
    }

    /// Takes `text` as the answer to the open clarify questions of a chat. Text that does not
    /// split into one answer per question answers all of them, so that no question stays open
    /// and the model sorts it out. `false` when nothing was open any more.
    fn answer_clarify(&self, key: &str, text: &str) -> bool {
        let Some(awaiting) = self.awaiting_clarify.guard().remove(key) else {
            return false;
        };
        let Some(live) = self.authority.find_session(&awaiting.session_id) else {
            return false;
        };
        let pending = self.authority.pending_prompts(&live);
        let all: Vec<&TypedQuestion> = awaiting.questions.iter().collect();
        let open: Vec<&TypedQuestion> = all
            .iter()
            .copied()
            .filter(|q| pending.iter().any(|p| p["prompt_id"] == q.prompt_id))
            .collect();
        let text = text.trim();
        let (asked, answers) = if let Some(a) = clarify_text::split(text, open.len()) {
            (open, a)
        } else if let Some(a) = clarify_text::split(text, all.len()) {
            (all, a)
        } else {
            let n = open.len();
            (open, vec![text; n])
        };
        let mut resolved = false;
        for (q, a) in asked.iter().zip(answers) {
            let answer = clarify_text::resolve(a, &q.choices);
            resolved |= self
                .authority
                .respond(&live, &q.prompt_id, "clarify", &answer)
                .is_ok_and(|r| r["status"] == "resolved");
        }
        resolved
    }

    async fn handle_message(self: &Arc<Self>, mut ev: MessageEvent) {
        if ev.text.trim().is_empty() && ev.media_urls.is_empty() {
            return;
        }
        if !ev.internal && !authz::is_user_authorized(&self.home, &self.gw, &ev.source) {
            self.handle_unauthorized(&ev).await;
            return;
        }
        // Multi-profile hosting: `source.profile` / `gateway.profile_routes` pick the served
        // profile; a named profile this gateway does not serve is refused (upstream
        // `ProfileRouteRejected`).
        let launch = self.authority.profile_id.clone();
        let served = self.authority.served_profiles();
        let profile = match crate::multiplex::profile_for_source(
            &ev.source,
            &self.profile_routes,
            &served,
            &launch,
            self.multiplexed,
        ) {
            Ok(p) => p,
            Err(p) => {
                tracing::warn!(
                    "Refusing source {}/{}: profile {p:?} is not served by this gateway",
                    ev.source.platform,
                    ev.source.chat_id
                );
                return;
            }
        };
        if profile != launch {
            ev.source.profile = Some(profile.clone());
        }
        let key = self.session_key(&ev);
        self.key_profile.guard().insert(key.clone(), profile);
        if let Some(alias) = ev.command() {
            let cmd = canonical_command(&alias);
            self.fire_pre_command(cmd, &alias, &ev, &key);
            if self.handle_command(cmd, &ev, &key).await {
                return;
            }
        }
        if let Some(notice) = self.paused_notice(&key) {
            self.say(&ev, &notice).await;
            return;
        }
        self.transcribe(&mut ev).await;
        Self::media_notes(&mut ev);
        if ev.command().is_none() && self.answer_clarify(&key, &ev.text) {
            return;
        }
        let text = label_shared_sender(
            &ev.source,
            &ev.text,
            self.gw.group_sessions_per_user,
            self.gw.thread_sessions_per_user,
        );
        let Some(live) = self.session_for(&key, &ev, false) else {
            let t = self.t("gateway.shared.session_db_unavailable", &[]);
            self.say(&ev, &t).await;
            return;
        };
        self.set_route(&live, &key, &ev);
        // run_turn_prepare.py:845: the routing entry's persisted toggle (incl. OFF) is
        // authoritative; `None` leaves launch seeding to the turn.
        let persisted = self
            .index(&key)
            .get(&key)
            .and_then(|e| e.rest.get("yolo_toggle").and_then(Value::as_bool));
        hermes_tools::approval::yolo::restore_gateway_yolo(&key, persisted, false);
        if self.authority.handle_running(&live) {
            match self.busy_mode.as_str() {
                // Only its requester changes a running turn; others wait for the next one.
                "steer" if self.is_requester(&live, &ev) => {
                    if let Ok(ack) = self.authority.correct(
                        &live,
                        self.authority.generation(&live),
                        &text,
                        false,
                    ) && ack["status"] == "queued"
                    {
                        return;
                    }
                }
                "queue" | "steer" => {}
                _ => {
                    let _ = self.authority.interrupt(
                        &live,
                        None,
                        false,
                        Some(crate::authority::REASON_NEW_MESSAGE),
                    );
                }
            }
            self.busy_ack(&ev, &key).await;
        }
        if let Err(e) = self
            .authority
            .submit(&live, &principal(&ev), &request_id(&ev), &text, None)
        {
            tracing::warn!("gateway submit failed: {e:?}");
        }
    }

    async fn busy_ack(&self, ev: &MessageEvent, key: &str) {
        let due = {
            let mut acks = self.busy_acks.guard();
            let due = acks
                .get(key)
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
            if due {
                acks.insert(key.to_string(), Instant::now());
            }
            due
        };
        if due {
            let text = match self.busy_mode.as_str() {
                "queue" => "⏳ Queued — I'll get to this after the current task.",
                "steer" => "⏳ Queued — the current task is still running.",
                _ => "⚡ Interrupting the current task to handle your new message.",
            };
            self.say(ev, text).await;
        }
    }

    /// Gateway-answered commands; `true` when consumed.
    /// Shutdown (run_shutdown.py:1170-1185): `on_session_finalize` for every routed session,
    /// its messages delivered while the adapters are still connected.
    async fn finalize_for_shutdown(&self) {
        let routes: Vec<(String, Route)> = self
            .routes
            .guard()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (id, route) in routes {
            let Some(live) = self.authority.find_session(&id) else {
                continue;
            };
            let sid = self.authority.stored_id(&live);
            let results = self
                .authority
                .owner_of(&id)
                .run_hook(
                    "on_session_finalize",
                    json!({"session_id": sid, "platform": "gateway", "reason": "shutdown"}),
                )
                .await;
            for m in session_end_messages(&results) {
                self.say(&route.event, &m).await;
            }
        }
    }

    /// `/new` boundary (slash_commands_session.py:250-283): `on_session_finalize` for the old
    /// session (its user-facing messages go to the chat), then `on_session_reset` for the new
    /// one; each bounded and failure-tolerant.
    async fn session_boundary_hooks(
        &self,
        ev: &MessageEvent,
        old: Option<(Arc<Authority>, String)>,
        new: Option<(Arc<Authority>, String)>,
    ) {
        let platform = ev.source.platform.clone();
        let new_sid = new.as_ref().map(|(_, s)| s.clone());
        let old_sid = old.as_ref().map(|(_, s)| s.clone());
        if let Some((owner, sid)) = &old {
            let results = owner
                .run_hook(
                    "on_session_finalize",
                    json!({"session_id": sid, "platform": platform, "reason": "new_session",
                        "old_session_id": sid, "new_session_id": new_sid}),
                )
                .await;
            for m in session_end_messages(&results) {
                self.say(ev, &m).await;
            }
        }
        if let Some((owner, sid)) = &new {
            owner
                .run_hook(
                    "on_session_reset",
                    json!({"session_id": sid, "reason": "new_session", "platform": platform,
                        "old_session_id": old_sid, "new_session_id": sid}),
                )
                .await;
        }
    }

    /// `pre_command` (run_inbound_hooks.py:212-225): observer-only, for a recognized command
    /// with its canonical name; never on the running-agent path (control-plane escape hatches).
    fn fire_pre_command(&self, cmd: &str, alias: &str, ev: &MessageEvent, key: &str) {
        if !GATEWAY_COMMANDS.iter().any(|(n, _, _)| *n == cmd) {
            return;
        }
        let live = self
            .index(key)
            .get(key)
            .and_then(|e| self.authority.find_session(&e.session_id));
        if live
            .as_ref()
            .is_some_and(|l| self.authority.handle_running(l))
        {
            return;
        }
        let owner = live.map_or_else(
            || self.authority.clone(),
            |l| self.authority.owner_of(&l.id),
        );
        owner.fire_hook(
            "pre_command",
            json!({"surface": "gateway", "command": cmd, "alias_used": alias,
                "args_raw": ev.command_args().trim(), "session_key": key,
                "platform": ev.source.platform}),
        );
    }

    async fn handle_command(self: &Arc<Self>, cmd: &str, ev: &MessageEvent, key: &str) -> bool {
        let args = ev.command_args();
        let live = self
            .index(key)
            .get(key)
            .and_then(|e| self.authority.find_session(&e.session_id));
        let trigger = format!("/{cmd}");
        if matches!(cmd, "approve" | "deny" | "pause" | "sethome")
            && !self.is_operator(&ev.source.platform, ev.source.user_id.as_deref())
        {
            let t = self.t("gateway.operator.denied", &[]);
            self.say(ev, &t).await;
            return true;
        }
        match cmd {
            _ if self
                .gw
                .reset_triggers
                .iter()
                .any(|t| t.eq_ignore_ascii_case(&trigger)) =>
            {
                let old = live.as_ref().map(|l| {
                    let _ = self.authority.interrupt(
                        l,
                        None,
                        false,
                        Some(crate::authority::REASON_HARD_STOP),
                    );
                    let old = (self.authority.owner_of(&l.id), self.authority.stored_id(l));
                    self.authority.close_session(&l.id);
                    old
                });
                let new = self.session_for(key, ev, true).map(|new| {
                    self.set_route(&new, key, ev);
                    (
                        self.authority.owner_of(&new.id),
                        self.authority.stored_id(&new),
                    )
                });
                self.session_boundary_hooks(ev, old, new).await;
                let t = self.t("gateway.reset.header_default", &[]);
                self.say(ev, &t).await;
                true
            }
            "stop" => {
                let text = match &live {
                    Some(l) if self.authority.handle_running(l) => {
                        let _ = self.authority.interrupt(
                            l,
                            None,
                            true,
                            Some(crate::authority::REASON_HARD_STOP),
                        );
                        self.t("gateway.stop.stopped", &[])
                    }
                    _ => self.t("gateway.stop.no_active", &[]),
                };
                self.say(ev, &text).await;
                true
            }
            "approve" | "deny" => {
                let text = self.typed_approval(cmd, &args, live.as_deref()).await;
                self.say(ev, &text).await;
                true
            }
            "status" => {
                let mut lines = vec![self.t("gateway.status.header", &[])];
                if let Some(l) = &live {
                    lines.push(self.t("gateway.status.session_id", &[("session_id", &l.id)]));
                    let running = self.authority.handle_running(l);
                    let state = self.t(
                        if running {
                            "gateway.status.state_yes"
                        } else {
                            "gateway.status.state_no"
                        },
                        &[],
                    );
                    lines.push(self.t("gateway.status.agent_running", &[("state", &state)]));
                }
                let platforms = self.adapters.keys().cloned().collect::<Vec<_>>().join(", ");
                lines.push(self.t("gateway.status.platforms", &[("platforms", &platforms)]));
                self.say(ev, &lines.join("\n")).await;
                true
            }
            "queue" | "steer" if !args.trim().is_empty() => {
                if let Some(l) = &live {
                    if cmd == "steer" && self.is_requester(l, ev) {
                        let _ =
                            self.authority
                                .correct(l, self.authority.generation(l), &args, false);
                        return true;
                    }
                    self.set_route(l, key, ev);
                    let _ = self
                        .authority
                        .submit(l, &principal(ev), &request_id(ev), &args, None);
                    return true;
                }
                false
            }
            "pause" => {
                let home = &self.auth_key(key).home;
                let text = hermes_core::estop::pause_command(home, &self.lang, &args);
                self.say(ev, &text).await;
                true
            }
            "sethome" => {
                let hc = HomeChannel {
                    platform: ev.source.platform.clone(),
                    chat_id: ev.source.chat_id.clone(),
                    name: ev
                        .source
                        .chat_name
                        .clone()
                        .unwrap_or_else(|| ev.source.chat_id.clone()),
                    thread_id: ev.source.conversation_thread().map(str::to_string),
                    user_id: ev.source.user_id.clone(),
                    scope_id: ev.source.scope_id.clone(),
                };
                let text = match crate::config::persist_home_channel(&self.home, &hc) {
                    Ok(()) => {
                        let env = format!("{}_HOME_CHANNEL", hc.platform.to_uppercase());
                        let _ = hermes_core::dotenv::save_env_value(&self.home, &env, &hc.chat_id);
                        self.t(
                            "gateway.set_home.success",
                            &[("name", &hc.name), ("chat_id", &hc.chat_id)],
                        )
                    }
                    Err(e) => self.t("gateway.set_home.save_failed", &[("error", &e)]),
                };
                self.say(ev, &text).await;
                true
            }
            "help" => {
                let lines: Vec<String> = GATEWAY_COMMANDS
                    .iter()
                    .map(|(n, d, a)| format!("/{n} {a} — {d}").replace("  ", " "))
                    .collect();
                self.say(ev, &lines.join("\n")).await;
                true
            }
            // ponytail: the rest of the slash registry (hermes_cli/commands.py) is dispatched by
            // hermes-cli for CLI/TUI; on messaging platforms unknown commands reach the agent as text.
            _ => false,
        }
    }

    async fn typed_approval(&self, cmd: &str, args: &str, live: Option<&LiveSession>) -> String {
        let no_pending = || {
            let key = if cmd == "approve" {
                "gateway.approve.no_pending"
            } else {
                "gateway.deny.no_pending"
            };
            self.t(key, &[])
        };
        let Some(live) = live else {
            return no_pending();
        };
        let approvals: Vec<Value> = self
            .authority
            .pending_prompts(live)
            .into_iter()
            .filter(|p| p["kind"] == "approval")
            .collect();
        if approvals.is_empty() {
            return no_pending();
        }
        let words: Vec<String> = args.split_whitespace().map(str::to_lowercase).collect();
        let all = words.iter().any(|w| w == "all");
        let choice = if cmd == "deny" {
            "deny"
        } else if words.iter().any(|w| w == "always") {
            "always"
        } else if words.iter().any(|w| w == "session") {
            "session"
        } else {
            "once"
        };
        let targets = if all {
            approvals
        } else {
            approvals.into_iter().take(1).collect()
        };
        let mut n = 0;
        for p in &targets {
            let id = p["prompt_id"].as_str().unwrap_or("");
            if self
                .authority
                .respond(live, id, "approval", choice)
                .is_ok_and(|r| r["status"] == "resolved")
            {
                n += 1;
            }
        }
        if cmd == "deny" {
            return if n > 0 {
                "❌ Command denied.".to_string()
            } else {
                self.t("gateway.deny.stale", &[])
            };
        }
        let count = n.to_string();
        let key = format!(
            "gateway.approve.{choice}_{}",
            if n > 1 { "plural" } else { "singular" }
        );
        self.t(&key, &[("count", &count)])
    }

    async fn handle_interaction(self: &Arc<Self>, i: Interaction) -> InteractionReply {
        match i {
            Interaction::Approval {
                request_id,
                session_key,
                choice,
                actor_id,
                ..
            } => {
                let Some(live) = self
                    .index(&session_key)
                    .get(&session_key)
                    .and_then(|e| self.authority.find_session(&e.session_id))
                else {
                    return InteractionReply::default();
                };
                // `agent:<profile>:<platform>:…` (`build_session_key`)
                let platform = session_key.split(':').nth(2).unwrap_or_default();
                if !self.is_operator(platform, Some(&actor_id)) {
                    return InteractionReply {
                        refusal: Some(self.t("gateway.operator.denied", &[])),
                        ..Default::default()
                    };
                }
                if let Some(refusal) = self.answer_refusal(&live, &actor_id) {
                    return InteractionReply {
                        refusal: Some(refusal),
                        ..Default::default()
                    };
                }
                let Some(id) = request_id.or_else(|| {
                    let prompts = self.authority.pending_prompts(&live);
                    let first = prompts.into_iter().find(|p| p["kind"] == "approval")?;
                    first["prompt_id"].as_str().map(str::to_string)
                }) else {
                    return InteractionReply::default();
                };
                let resolved = self
                    .authority
                    .respond(&live, &id, "approval", &choice)
                    .is_ok_and(|r| r["status"] == "resolved");
                InteractionReply {
                    resolved: usize::from(resolved),
                    ..Default::default()
                }
            }
            Interaction::Clarify {
                clarify_id,
                response,
                index,
                actor_id,
                ..
            } => {
                let sessions: Vec<Arc<LiveSession>> = {
                    let routes = self.routes.guard();
                    routes
                        .keys()
                        .filter_map(|sid| self.authority.find_session(sid))
                        .collect()
                };
                for live in sessions {
                    let Some(prompt) = self
                        .authority
                        .pending_prompts(&live)
                        .into_iter()
                        .find(|p| p["prompt_id"] == clarify_id)
                    else {
                        continue;
                    };
                    // The question goes to whoever the turn works for.
                    if let Some(refusal) = self.not_requester(&live, &actor_id) {
                        return InteractionReply {
                            refusal: Some(refusal),
                            ..Default::default()
                        };
                    }
                    let answer = match (response, index) {
                        (Some(r), _) => r,
                        (None, Some(i)) => prompt["choices"]
                            .get(i)
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("choice {}", i + 1)),
                        (None, None) => {
                            if let Some(route) = self.route(&live.id) {
                                self.awaiting_clarify.guard().insert(
                                    route.session_key,
                                    AwaitingClarify {
                                        session_id: live.id.clone(),
                                        questions: vec![TypedQuestion {
                                            prompt_id: clarify_id.clone(),
                                            question: String::new(),
                                            choices: Vec::new(),
                                            shown: true,
                                        }],
                                    },
                                );
                            }
                            return InteractionReply {
                                resolved: 1,
                                ..Default::default()
                            };
                        }
                    };
                    let ok = self
                        .authority
                        .respond(&live, &clarify_id, "clarify", &answer)
                        .is_ok_and(|r| r["status"] == "resolved");
                    return InteractionReply {
                        resolved: usize::from(ok),
                        ..Default::default()
                    };
                }
                InteractionReply::default()
            }
            Interaction::SlashConfirm { .. } => InteractionReply::default(),
        }
    }

    /// `hermes_rs.gateway.operators` (Rust-only) for a sender on `source_platform`.
    fn is_operator(&self, source_platform: &str, user_id: Option<&str>) -> bool {
        self.authority
            .config
            .is_gateway_operator(source_platform, user_id)
    }

    /// `approval_actor._refusal` (approval_actor.py:63-97): `approvers: ["*"]` (the default)
    /// admits any sender; otherwise the requester (the sender of the turn's message) or a
    /// listed approver.
    fn answer_refusal(&self, live: &LiveSession, actor: &str) -> Option<String> {
        let approvers: Vec<String> = match self.authority.config.get("approvals.approvers") {
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect(),
            _ => vec!["*".into()],
        };
        let requester = self
            .route(&live.id)
            .and_then(|r| r.event.source.user_id)
            .unwrap_or_default();
        let actor = actor.trim();
        let allowed = approvers.iter().any(|a| a == "*")
            || (!actor.is_empty() && (actor == requester || approvers.iter().any(|a| a == actor)));
        (!allowed).then(|| self.t("gateway.exec_approval.not_requester_admins_only", &[]))
    }

    /// The running turn of `live` answers the sender of `ev`.
    fn is_requester(&self, live: &LiveSession, ev: &MessageEvent) -> bool {
        self.authority.running_principal(live) == Some(principal(ev))
    }

    /// Refuses a tap on a clarify choice by anybody but the requester of the running turn.
    fn not_requester(&self, live: &LiveSession, actor: &str) -> Option<String> {
        let requester = self.authority.running_principal(live)?;
        let (_, user) = requester.split_once(':')?;
        (actor.trim() != user).then(|| self.t("gateway.clarify.not_requester", &[]))
    }

    /// Start the per-session delivery watcher (once).
    fn watch(self: &Arc<Self>, live: &Arc<LiveSession>) {
        let mut watchers = self.watchers.guard();
        if watchers.contains_key(&live.id) {
            return;
        }
        let (viewer, rx) = Viewer::new("gateway:messaging", vec!["session:read".into()]);
        let _ = self.authority.attach(&viewer, live, true);
        watchers.insert(live.id.clone(), viewer);
        tokio::spawn(self.clone().deliver_loop(live.id.clone(), rx));
    }

    fn streaming_for(&self, platform: &str) -> bool {
        let over = self
            .authority
            .config
            .get(&format!("display.platforms.{platform}.streaming"))
            .and_then(Value::as_bool);
        self.gw.streaming.enabled_for(over)
    }

    async fn deliver_loop(self: Arc<Self>, sid: String, mut rx: mpsc::Receiver<Value>) {
        let mut stream: Option<StreamConsumer> = None;
        while let Some(frame) = rx.recv().await {
            let p = &frame["params"];
            let ty = p["type"].as_str().unwrap_or("");
            let payload = &p["payload"];
            let Some(route) = self.route(&sid) else {
                continue;
            };
            match ty {
                "session.info" if payload["running"] == true => {
                    route.adapter.on_processing_start(&route.event).await;
                    route
                        .adapter
                        .send_typing(&route.event.source.chat_id, &route.meta)
                        .await;
                    stream = self.streaming_for(route.adapter.name()).then(|| {
                        StreamConsumer::new(
                            route.adapter.clone(),
                            &route.event.source.chat_id,
                            &route.event.source.chat_type,
                            route.meta.clone(),
                            self.gw.streaming.clone(),
                            self.hide.clone(),
                        )
                    });
                }
                "message.delta" => {
                    if let Some(s) = stream.as_mut() {
                        match payload["text"].as_str() {
                            Some(t) => s.on_delta(t).await,
                            None => s.segment_break().await,
                        }
                    }
                }
                "approval.request" => {
                    if let Some(s) = stream.as_mut() {
                        s.segment_break().await;
                    }
                    self.send_approval(&route, payload).await;
                    route.adapter.on_working(&route.event, false).await;
                }
                "clarify.request" => {
                    if let Some(s) = stream.as_mut() {
                        s.segment_break().await;
                    }
                    self.send_clarify(&route, payload).await;
                    route.adapter.on_working(&route.event, false).await;
                }
                "approval.settled" | "clarify.settled" => {
                    let live = self.authority.find_session(&sid);
                    if live.is_some_and(|l| self.authority.pending_prompts(&l).is_empty()) {
                        route.adapter.on_working(&route.event, true).await;
                    }
                }
                "message.complete" => {
                    self.deliver_final(&route, payload, stream.take()).await;
                }
                _ => {}
            }
        }
    }

    async fn send_approval(&self, route: &Route, p: &Value) {
        let source = &route.event.source;
        if !self.is_operator(&source.platform, source.user_id.as_deref()) {
            let text = self.t("gateway.operator.waiting", &[]);
            self.say(&route.event, &text).await;
            return;
        }
        let choices = str_list(&p["choices"]);
        let shown = |k: &str| self.hide.text(p[k].as_str().unwrap_or("")).into_owned();
        let command = shown("command");
        let description = shown("description");
        let reason = if description.is_empty() {
            self.t("gateway.exec_approval.default_reason", &[])
        } else {
            description.clone()
        };
        let heading = self.t("gateway.exec_approval.header", &[]);
        let label = self.t("gateway.exec_approval.reason_label", &[]);
        let mut text = self.t(
            "gateway.exec_approval.text_body",
            &[
                ("heading", &heading),
                ("command", &command),
                ("reason_label", &label),
                ("reason", &reason),
            ],
        );
        let texts: Vec<String> = choices
            .iter()
            .map(|c| {
                self.t(
                    &format!("gateway.exec_approval.text_choice_{c}"),
                    &[("prefix", "/")],
                )
            })
            .collect();
        if let Some((last, head)) = texts.split_last() {
            if head.is_empty() {
                text.push_str(last);
                text.push_str(".\n");
            } else {
                text.push_str(&head.join(&self.t("gateway.exec_approval.text_choice_joiner", &[])));
                text.push_str(&self.t(
                    "gateway.exec_approval.text_choice_last",
                    &[("choice", last)],
                ));
            }
        }
        let actions = choices
            .iter()
            .map(|c| {
                let style = if c == "deny" { "danger" } else { "primary" };
                (
                    self.t(&format!("gateway.exec_approval.action_{c}"), &[]),
                    c.clone(),
                    style.to_string(),
                )
            })
            .collect();
        let prompt = ExecApprovalPrompt {
            chat_id: route.event.source.chat_id.clone(),
            session_key: route.session_key.clone(),
            text: text.clone(),
            actions,
            command,
            description,
            smart_denied: !choices.iter().any(|c| c == "session"),
            request_id: p["prompt_id"].as_str().map(str::to_string),
            timeout_secs: p["timeout_s"].as_u64().unwrap_or(300),
            metadata: route.meta.clone(),
        };
        let r = route.adapter.send_exec_approval_prompt(&prompt).await;
        if !r.success {
            let _ = route
                .adapter
                .send(&route.event.source.chat_id, &text, None, &route.meta)
                .await;
        }
    }

    async fn send_clarify(&self, route: &Route, p: &Value) {
        let question = self
            .hide
            .text(p["question"].as_str().unwrap_or(""))
            .into_owned();
        let choices: Vec<String> = str_list(&p["choices"])
            .iter()
            .map(|c| self.hide.text(c).into_owned())
            .collect();
        let id = p["prompt_id"].as_str().unwrap_or("").to_string();
        let index = p["batch_index"].as_u64().unwrap_or(0);
        let last = index + 1 >= p["batch_size"].as_u64().unwrap_or(1);
        if index == 0 {
            self.awaiting_clarify.guard().remove(&route.session_key);
        }
        let r = route
            .adapter
            .send_clarify(
                &route.event.source.chat_id,
                &question,
                &choices,
                &id,
                &route.session_key,
                &route.meta,
            )
            .await;
        if (!r.success || route.adapter.clarify_takes_text())
            && let Some(session_id) = self
                .index(&route.session_key)
                .get(&route.session_key)
                .map(|e| e.session_id)
        {
            self.awaiting_clarify
                .guard()
                .entry(route.session_key.clone())
                .or_insert_with(|| AwaitingClarify {
                    session_id,
                    questions: Vec::new(),
                })
                .questions
                .push(TypedQuestion {
                    prompt_id: id,
                    question,
                    choices,
                    shown: r.success,
                });
        }
        if !last {
            return;
        }
        let text = self
            .awaiting_clarify
            .guard()
            .get(&route.session_key)
            .and_then(|a| self.clarify_message(&a.questions));
        if let Some(text) = text {
            let _ = route
                .adapter
                .send(&route.event.source.chat_id, &text, None, &route.meta)
                .await;
        }
    }

    /// One message with every question the platform does not show yet.
    fn clarify_message(&self, questions: &[TypedQuestion]) -> Option<String> {
        let ask: Vec<&TypedQuestion> = questions.iter().filter(|q| !q.shown).collect();
        let total = ask.len().to_string();
        let mut parts: Vec<String> = ask
            .iter()
            .enumerate()
            .map(|(i, q)| {
                let mut text = if ask.len() == 1 {
                    format!("❓ {}", q.question)
                } else {
                    self.t(
                        "gateway.clarify.batch_question",
                        &[
                            ("index", &(i + 1).to_string()),
                            ("total", &total),
                            ("question", &q.question),
                        ],
                    )
                };
                for (i, c) in q.choices.iter().enumerate() {
                    text.push_str(&format!("\n{}. {c}", i + 1));
                }
                text
            })
            .collect();
        match parts.len() {
            0 => return None,
            1 => {}
            _ => parts.push(self.t("gateway.clarify.batch_hint", &[])),
        }
        Some(parts.join("\n\n"))
    }

    async fn deliver_final(&self, route: &Route, p: &Value, stream: Option<StreamConsumer>) {
        let status = p["status"].as_str().unwrap_or("complete");
        let mut text = p["text"].as_str().unwrap_or("").to_string();
        if status == "error" && text.trim().is_empty() {
            let err = p["error"].as_str().unwrap_or_default();
            text = if err.is_empty() {
                self.t("gateway.notify.turn_error", &[])
            } else {
                format!("⚠️ {err}")
            };
        }
        let outcome = match status {
            "complete" => ProcessingOutcome::Success,
            "interrupted" => ProcessingOutcome::Cancelled,
            _ => ProcessingOutcome::Failure,
        };
        if status == "interrupted" && text.trim().is_empty() {
            route
                .adapter
                .on_processing_complete(&route.event, outcome)
                .await;
            return;
        }
        let (files, cleaned) = media::extract_media(&text);
        let (images, cleaned) = media::extract_images(&cleaned);
        let cleaned = self.hide.text(&cleaned).into_owned();
        let chat = route.event.source.chat_id.clone();
        let mut streamed = false;
        if let Some(mut s) = stream {
            streamed = s.finish(&cleaned).await;
        }
        if !streamed && !cleaned.trim().is_empty() && cleaned.trim() != "[SILENT]" {
            let reply_mode = self
                .gw
                .platforms
                .get(&route.event.source.platform)
                .map_or("first", |c| c.reply_to_mode.as_str());
            let reply_to = route
                .event
                .message_id
                .as_deref()
                .filter(|_| reply_mode != "off");
            let oid = ledger::compute_obligation_id(
                &route.session_key,
                route.event.message_id.as_deref().unwrap_or(""),
                &cleaned,
            );
            if let Some(l) = &self.ledger {
                let thread = route.event.source.thread_id.as_deref();
                let _ = l.record(
                    &oid,
                    &route.session_key,
                    &route.event.source.platform,
                    &chat,
                    thread,
                    &cleaned,
                    route.event.source.profile.as_deref(),
                );
                let _ = l.mark_attempting(&oid);
            }
            let r = route
                .adapter
                .send(&chat, &cleaned, reply_to, &route.meta)
                .await;
            if let Some(l) = &self.ledger {
                let _ = if r.success {
                    l.mark_delivered(&oid)
                } else {
                    l.mark_failed(&oid, r.error.as_deref().unwrap_or("send failed"))
                };
            }
        }
        for (path, voice) in files {
            match media::validate_media_delivery_path(&path) {
                Some(safe) => {
                    let kind = media::media_kind_for_path(&safe, voice);
                    let r = route
                        .adapter
                        .send_media(&chat, kind, &safe, None, &route.meta)
                        .await;
                    if !r.success {
                        let name = std::path::Path::new(&safe)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let kind_label = self.t("gateway.notify.media_kind.file", &[]);
                        let t = self.t(
                            "gateway.notify.media_delivery_failed_with_name",
                            &[("kind", &kind_label), ("file_name", &name)],
                        );
                        let _ = route.adapter.send(&chat, &t, None, &route.meta).await;
                    }
                }
                None => {
                    tracing::warn!("Skipping MEDIA directive path (not found or denied): {path}")
                }
            }
        }
        for (url, _alt) in images {
            let kind = if url
                .to_lowercase()
                .split('?')
                .next()
                .unwrap_or("")
                .ends_with(".gif")
            {
                crate::platform::MediaKind::Animation
            } else {
                crate::platform::MediaKind::Image
            };
            let _ = route
                .adapter
                .send_media(&chat, kind, &url, None, &route.meta)
                .await;
        }
        route
            .adapter
            .on_processing_complete(&route.event, outcome)
            .await;
    }

    /// Boot sweep: redeliver obligations a dead owner left behind.
    pub async fn recover_deliveries(&self) {
        let Some(l) = &self.ledger else { return };
        let names: Vec<&str> = self.adapters.keys().map(String::as_str).collect();
        let Ok(claimed) = l.sweep_recoverable(&names) else {
            return;
        };
        for c in claimed {
            if c.not_before.is_some() {
                continue;
            }
            let Some(a) = self.adapter(&c.platform) else {
                continue;
            };
            let meta = thread_meta(c.thread_id.as_deref());
            let r = a.send(&c.chat_id, &c.text(), None, &meta).await;
            let _ = if r.success {
                l.mark_delivered(&c.obligation_id)
            } else {
                l.mark_failed(
                    &c.obligation_id,
                    r.error.as_deref().unwrap_or("send failed"),
                )
            };
        }
    }

    /// Send plain text to a platform target (cron delivery, notices).
    pub async fn send_to(
        &self,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        text: &str,
    ) -> Result<(), String> {
        let a = self
            .adapter(platform)
            .ok_or_else(|| format!("platform {platform} is not connected"))?;
        let meta = thread_meta(thread_id);
        let (files, cleaned) = media::extract_media(text);
        if !cleaned.trim().is_empty() {
            let r = a
                .send(chat_id, &self.hide.text(&cleaned), None, &meta)
                .await;
            if !r.success {
                return Err(r.error.unwrap_or_else(|| "send failed".into()));
            }
        }
        for (path, voice) in files {
            if let Some(safe) = media::validate_media_delivery_path(&path) {
                let _ = a
                    .send_media(
                        chat_id,
                        media::media_kind_for_path(&safe, voice),
                        &safe,
                        None,
                        &meta,
                    )
                    .await;
            }
        }
        Ok(())
    }
}

/// `gateway run`: own the profile, connect the adapters, serve sessions and cron until
/// `shutdown` resolves. Returns the process exit code.
pub async fn run_gateway(
    mut opts: RunOptions,
    adapters: Vec<Arc<dyn PlatformAdapter>>,
    shutdown: impl Future<Output = Shutdown>,
) -> Result<i32, StartError> {
    crate::owner::check_python_owner(&opts.home)?;
    if opts.replace {
        replace_running_owner(&opts.home).await;
    }
    media::configure(media::MediaPolicy::from_config(&opts.home, &opts.config));
    let adapters: Vec<Arc<dyn PlatformAdapter>> = if opts.sessions_only {
        Vec::new()
    } else {
        adapters
    };
    let cron_store = Arc::new(hermes_cron::CronStore::open(&opts.home));
    let rt = start_owner(OwnerOptions {
        home: opts.home.clone(),
        config: opts.config.clone(),
        factory: opts.factory.clone(),
        verbs: HashMap::new(),
    })
    .await?;
    hermes_tools::terminal::env::clear_snapshots(&opts.home);
    let service_tasks: Vec<tokio::task::JoinHandle<()>> = std::mem::take(&mut opts.services)
        .into_iter()
        .map(|start| start(&rt))
        .collect();
    let messaging = Messaging::new(&rt, opts.gateway.clone(), &adapters, &opts.config);
    let (tx, mut rx) = mpsc::unbounded_channel::<Inbound>();
    for a in &adapters {
        connect_adapter(&rt, a.clone(), tx.clone()).await;
    }
    let cmds: Vec<(String, String, String)> = GATEWAY_COMMANDS
        .iter()
        .map(|(n, d, a)| (n.to_string(), d.to_string(), a.to_string()))
        .collect();
    for a in &adapters {
        if let Err(e) = a.sync_commands(&cmds).await {
            tracing::warn!("{}: command sync failed: {e}", a.name());
        }
    }
    messaging.recover_deliveries().await;
    let (cron_stop_tx, cron_stop_rx) = tokio::sync::oneshot::channel::<()>();
    let cron_task = (!opts.sessions_only).then(|| {
        let sched = hermes_cron::Scheduler::new(
            cron_store.clone(),
            Arc::new(crate::cron::CronBridge::new(messaging.clone())),
        );
        {
            let mut all = SCHEDULERS.guard();
            all.retain(|(h, w)| w.strong_count() > 0 && *h != messaging.home);
            all.push((messaging.home.clone(), Arc::downgrade(&sched)));
        }
        tokio::spawn(sched.run_until(async move {
            let _ = cron_stop_rx.await;
        }))
    });
    let idle_exit = opts.idle_exit;
    let mut idle_since: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tokio::pin!(shutdown);
    let reason = loop {
        tokio::select! {
            r = &mut shutdown => break r,
            Some(inbound) = rx.recv() => {
                let m = messaging.clone();
                tokio::spawn(async move { m.handle(inbound).await });
            }
            _ = tick.tick() => {
                if idle_exit {
                    let busy = !adapters.is_empty() || rt.authority.active_agents() > 0 || rt.tickets.outstanding();
                    if busy { idle_since = None; } else {
                        let since = *idle_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(300) { break Shutdown::Idle; }
                    }
                }
            }
        }
    };
    let why = match reason {
        Shutdown::Idle => "idle_exit",
        Shutdown::Interrupt => "interrupted",
        Shutdown::Terminate => "terminated",
    };
    rt.drain(why);
    for t in &service_tasks {
        t.abort();
    }
    let _ = cron_stop_tx.send(());
    if let Some(t) = cron_task {
        let _ = tokio::time::timeout(Duration::from_secs(5), t).await;
    }
    messaging.finalize_for_shutdown().await;
    for a in &adapters {
        let _ = tokio::time::timeout(Duration::from_secs(5), a.disconnect()).await;
        set_platform(&rt, a.name(), "disconnected", None, None);
    }
    rt.stopped(Some(why));
    let code = match reason {
        Shutdown::Terminate
            if !status::consume_planned_stop_marker_for_self(&opts.home)
                && !status::consume_takeover_marker_for_self(&opts.home) =>
        {
            1
        }
        _ => 0,
    };
    Ok(code)
}

fn set_platform(
    rt: &OwnerRuntime,
    name: &str,
    state: &str,
    error_code: Option<Option<String>>,
    error_message: Option<Option<String>>,
) {
    let status = status::PlatformStatus {
        state: Some(state.into()),
        error_code,
        error_message,
    };
    let _ = rt.status.update(&[], Some((name, status)));
}

async fn connect_adapter(rt: &OwnerRuntime, a: Arc<dyn PlatformAdapter>, sink: InboundSink) {
    let name = a.name();
    set_platform(rt, name, "connecting", None, None);
    match a.connect(sink, false).await {
        Ok(()) => set_platform(rt, name, "connected", Some(None), Some(None)),
        Err(e) => {
            tracing::error!("{name}: connect failed: {e}");
            let (code, msg) = (Some("connect_failed".into()), Some(e.to_string()));
            set_platform(rt, name, "fatal", Some(code), Some(msg));
        }
    }
}

impl Messaging {
    /// Build a cron job's agent session and run it to completion.
    pub async fn run_detached_turn(
        &self,
        session: &str,
        source: &str,
        text: &str,
        model: Option<String>,
        provider: Option<String>,
    ) -> (String, String, Option<String>) {
        if let Some(store) = &self.authority.store {
            let row = hermes_state::NewSession {
                id: session.into(),
                source: source.into(),
                model: model.clone(),
                ..Default::default()
            };
            if let Err(e) = store.create_session_with_title(&row, None) {
                return (String::new(), "error".into(), Some(e.to_string()));
            }
        }
        let live = match self.authority.open_session(
            Some(session),
            source,
            source,
            None,
            model,
            provider,
            None,
            None,
        ) {
            Ok(l) => l,
            Err(e) => return (String::new(), "error".into(), Some(e.message)),
        };
        let receipt = match self.authority.submit(
            &live,
            "cron-owner",
            &uuid::Uuid::new_v4().to_string(),
            text,
            None,
        ) {
            Ok(r) => r,
            Err(e) => return (live.id.clone(), "error".into(), Some(e.message)),
        };
        let aid = receipt["admission_id"].as_str().unwrap_or("").to_string();
        let (outcome, result) = self
            .authority
            .wait_settled(&live, &aid)
            .await
            .unwrap_or_default();
        self.authority.close_session(&live.id);
        let final_text = result["final_response"].as_str().unwrap_or("").to_string();
        let err = (outcome != "completed").then(|| format!("agent turn {outcome}"));
        (final_text, outcome, err)
    }

    /// Home channel of a platform (config, then env).
    pub fn home_channel(&self, platform: &str) -> Option<HomeChannel> {
        self.gw
            .platforms
            .get(platform)
            .and_then(|p| p.home_channel.clone())
    }
}
