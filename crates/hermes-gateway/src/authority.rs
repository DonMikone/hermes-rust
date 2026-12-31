//! Session authority (upstream `gateway/session_authority.py`, `session_controls.py`,
//! `session_events.py`, `session_pending_controls.py`): the owner's live sessions, their FIFO of
//! admissions (durable in `state.db` `session_admissions`), per-session event replay rings, and the
//! approval/clarify prompts a running turn parks on the user.
//!
//! Every surface is a viewer of this one runtime: WebSocket clients (`crate::ws`), messaging
//! platforms (`crate::runner`), cron. Canonical `hermes-gateway-v1` methods dispatch through
//! [`Authority::dispatch`].

use crate::Guard;
use crate::agent::{
    AgentControl, AgentFactory, AgentSpec, ApprovalHook, ClarifyHook, ClarifyQuestion,
    ClarifyResponse, SessionAgent, TurnRequest,
};

mod features;
use hermes_core::now;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Notify, mpsc, oneshot};

/// Canonical protocol name.
pub const GATEWAY_PROTOCOL: &str = "hermes-gateway-v1";
/// Upstream interrupt reasons (`agent/control.py`).
pub const REASON_HARD_STOP: &str = "explicit stop requested";
pub const REASON_NEW_MESSAGE: &str = "user sent a new message";

/// Frames kept per session for `session.events.since`.
// ponytail: fixed ring per live session (upstream shares one bounded cache); raise if replays truncate.
const REPLAY_RING: usize = 4096;
/// Activity broadcast depth; a slower consumer lags and resyncs from a snapshot.
const ACTIVITY_CAPACITY: usize = 1024;
/// Session event types mirrored onto the activity feed (hermes-rs extension).
const ACTIVITY_EVENT_TYPES: &[&str] = &[
    "tool.start",
    "tool.complete",
    "message.complete",
    "session.info",
    "session.title",
    "approval.request",
    "approval.settled",
    "clarify.request",
    "clarify.settled",
];
/// Viewer backlog before its subscription overflows into `session.replay_gap`.
pub const VIEWER_BACKLOG: usize = 8192;
/// Display-only token frames (excluded from the durable watermark).
const STREAMING_EVENT_TYPES: &[&str] = &[
    "message.delta",
    "reasoning.delta",
    "thinking.delta",
    "tool.generating",
    "tool.progress",
];
/// Source values `session.create` accepts.
pub const CREATE_SOURCES: &[&str] = &["cli", "tui", "gui", "acp", "tool", "oneshot"];
/// Canonical capabilities this owner serves.
pub const CAPABILITIES: &[&str] = &[
    "session-authority-v1",
    "admissions-v1",
    "replay-v1",
    "prompts-v1",
    "mutate-v1",
];

/// A JSON-RPC error answer.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Value,
}

impl RpcError {
    /// `AuthorityRefusal(reason)` → `4001`.
    pub fn refusal(reason: &str) -> Self {
        RpcError {
            code: 4001,
            message: reason.into(),
            data: json!({"reason": reason}),
        }
    }
    /// Closed key set violated.
    pub fn invalid_params(fields: Vec<String>) -> Self {
        RpcError {
            code: 4001,
            message: "invalid_params".into(),
            data: json!({"reason": "invalid_params", "fields": fields}),
        }
    }
    /// `5001 storage_unavailable`.
    pub fn storage() -> Self {
        RpcError {
            code: 5001,
            message: "storage_unavailable".into(),
            data: json!({"reason": "storage_unavailable"}),
        }
    }
    /// `-32601`.
    pub fn unknown_method(m: &str) -> Self {
        RpcError {
            code: -32601,
            message: format!("unknown method: {m} — not available on this Hermes backend"),
            data: json!({"reason": "unknown_method"}),
        }
    }
}

type Rpc = Result<Value, RpcError>;

/// One attached connection (WebSocket client or in-process viewer).
pub struct Viewer {
    pub id: u64,
    /// Authenticated principal (`uid:501`, `platform:telegram`, …).
    pub principal: String,
    pub capabilities: Vec<String>,
    /// Ticket scope `host`: may address every served profile.
    pub host_scope: bool,
    tx: mpsc::Sender<Value>,
    subs: Mutex<HashMap<String, String>>,
}

static NEXT_VIEWER: AtomicU64 = AtomicU64::new(1);

impl Viewer {
    /// An in-process (host-scoped) viewer whose frames arrive on the returned receiver.
    pub fn new(principal: &str, capabilities: Vec<String>) -> (Arc<Viewer>, mpsc::Receiver<Value>) {
        Self::scoped(principal, capabilities, true)
    }

    /// A viewer admitted by a ticket; `host` is the grant's `scope == "host"`. Profile-bound
    /// viewers never reach sibling profiles (`canonical_hello.py:48-51`).
    pub fn scoped(
        principal: &str,
        capabilities: Vec<String>,
        host: bool,
    ) -> (Arc<Viewer>, mpsc::Receiver<Value>) {
        let (tx, rx) = mpsc::channel(VIEWER_BACKLOG);
        let v = Viewer {
            id: NEXT_VIEWER.fetch_add(1, Ordering::Relaxed),
            principal: principal.to_string(),
            capabilities,
            host_scope: host,
            tx,
            subs: Mutex::new(HashMap::new()),
        };
        (Arc::new(v), rx)
    }

    fn may(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }

    fn subscribed(&self, session_id: &str) -> bool {
        self.subs.guard().values().any(|s| s == session_id)
    }
}

/// One queued/started/settled input.
#[derive(Clone, Debug)]
struct Admission {
    admission_id: String,
    request_id: String,
    principal: String,
    session_id: String,
    text: String,
    content: Option<Value>,
    sequence: i64,
    status: String,
    outcome: Option<String>,
    generation: Option<i64>,
    result: Option<Value>,
    /// Per-turn overrides (in memory only; `api_key` is never persisted).
    overrides: TurnOverrides,
}

struct PendingPrompt {
    payload: Value,
    responder: oneshot::Sender<String>,
}

struct EventLog {
    epoch: String,
    seq: u64,
    durable: u64,
    ring: VecDeque<Value>,
    subs: Vec<(Weak<Viewer>, String)>,
    exec: Map<String, Value>,
}

struct SessState {
    stored_id: String,
    /// Launch policy from `session.create`: `toolsets`, rendered `skills` preload block.
    launch_toolsets: Option<Vec<String>>,
    skills_prompt: Option<String>,
    source: String,
    cwd: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    title: Option<String>,
    started_at: f64,
    running: bool,
    generation: i64,
    revision: i64,
    queue: VecDeque<String>,
    admissions: HashMap<String, Admission>,
    prompts: Vec<(String, PendingPrompt)>,
    held: bool,
    worker: bool,
    current: Option<String>,
    control: Option<Arc<dyn AgentControl>>,
    platform: String,
    route: Option<String>,
    /// `session.create {checkpoints: true}`: `checkpoints.enabled` forced on for this session.
    checkpoints: bool,
    /// Tool the running turn is in: `(name, preview, started_at)` (activity API).
    current_tool: Option<(String, String, f64)>,
    /// Unix time of the last event published by a turn (activity API).
    last_event_at: f64,
}

/// One live session.
pub struct LiveSession {
    pub id: String,
    events: Mutex<EventLog>,
    st: Mutex<SessState>,
    agent: tokio::sync::Mutex<Option<Box<dyn SessionAgent>>>,
    /// Overrides the current agent was built with.
    built_with: Mutex<TurnOverrides>,
    settled: Notify,
}

/// How the owner runs.
pub struct AuthorityOptions {
    pub home: PathBuf,
    pub profile_id: String,
    pub instance_id: String,
    pub config: Arc<hermes_core::Config>,
    pub store: Option<Arc<hermes_state::Store>>,
    pub factory: AgentFactory,
}

/// The owner's session authority for one profile.
pub struct Authority {
    pub home: PathBuf,
    pub profile_id: String,
    pub instance_id: String,
    pub authority_epoch: i64,
    /// Process replay epoch (`gateway.ready.replay_epoch`).
    pub replay_epoch: String,
    pub config: Arc<hermes_core::Config>,
    pub store: Option<Arc<hermes_state::Store>>,
    factory: AgentFactory,
    sessions: Mutex<HashMap<String, Arc<LiveSession>>>,
    me: Weak<Authority>,
    /// Other served profiles' authorities (multiplexed gateway), by profile id.
    siblings: Mutex<HashMap<String, Weak<Authority>>>,
    /// Tool state shared by every agent of this profile (process registry, …).
    tools: Arc<hermes_tools::state::ToolState>,
    /// The `/loop` wakeup ticker runs.
    loop_ticker: AtomicBool,
    /// Activity feed (`/api/activity/stream`): `{type, session_id, payload, ts}`.
    activity: tokio::sync::broadcast::Sender<Value>,
    /// This profile's shell hooks, shared by every agent and owner-side fire site; kept in step
    /// with `config.yaml` on each session open (`refresh_profile_hooks`).
    pub hooks: hermes_agent::hooks::Hooks,
}

fn s(p: &Map<String, Value>, k: &str) -> Option<String> {
    p.get(k).and_then(Value::as_str).map(str::to_string)
}

fn closed_keys(
    p: &Map<String, Value>,
    allowed: &[&str],
    required: &[&str],
) -> Result<(), RpcError> {
    let mut problems: Vec<String> = p
        .keys()
        .filter(|k| !allowed.contains(&k.as_str()) && k.as_str() != "profile")
        .map(|k| format!("{k}: extra_forbidden"))
        .collect();
    problems.extend(
        required
            .iter()
            .filter(|k| !p.contains_key(**k))
            .map(|k| format!("{k}: missing")),
    );
    // Identifier fields are `str` in every declared contract (`session_id: ['s']` is refused,
    // not silently treated as absent).
    problems.extend(
        [
            "session_id",
            "admission_id",
            "request_id",
            "subscription_id",
        ]
        .iter()
        .filter(|k| {
            allowed.contains(*k) && p.get(**k).is_some_and(|v| !v.is_string() && !v.is_null())
        })
        .map(|k| format!("{k}: string_type")),
    );
    if problems.is_empty() {
        Ok(())
    } else {
        Err(RpcError::invalid_params(problems))
    }
}

fn storage_err<E: std::fmt::Display>(e: E) -> RpcError {
    tracing::warn!("session authority storage failure: {e}");
    RpcError::storage()
}

impl Authority {
    /// Open the authority: bump `runtime_epoch`, and mark admissions a previous owner left
    /// `started` as `unknown` (never replayed; `prompt.resolve_unknown`), like upstream
    /// `recover_session_inputs`. Queued admissions stay queued.
    pub fn new(opts: AuthorityOptions) -> Arc<Authority> {
        let mut epoch = 1;
        if let Some(store) = &opts.store {
            let inst = opts.instance_id.clone();
            let r = store.write(|c| {
                let cur: Option<i64> = c
                    .query_row("SELECT epoch FROM runtime_epoch WHERE singleton=1", [], |r| r.get(0))
                    .ok();
                let next = cur.unwrap_or(0) + 1;
                c.execute(
                    "INSERT INTO runtime_epoch(singleton,epoch,instance_id) VALUES(1,?1,?2) \
                     ON CONFLICT(singleton) DO UPDATE SET epoch=excluded.epoch,instance_id=excluded.instance_id",
                    rusqlite::params![next, inst],
                )?;
                // ponytail: upstream's `retire_stale_children` is not ported (no child workers here).
                c.execute(
                    "UPDATE worker_executions SET status='unknown' \
                     WHERE status IN ('registered','running') AND owner_epoch!=?1",
                    [next],
                )?;
                // A steer handed to a lost claim may or may not have reached its agent.
                c.execute(
                    "UPDATE session_admissions SET outcome='interrupted' \
                     WHERE status='terminal' AND outcome='steering' AND owner_epoch!=?1",
                    [next],
                )?;
                c.execute(
                    "UPDATE session_admissions SET status='unknown' WHERE status='started' AND owner_epoch!=?1",
                    [next],
                )?;
                Ok(next)
            });
            match r {
                Ok(e) => epoch = e,
                Err(e) => tracing::warn!("runtime_epoch bump failed: {e}"),
            }
        }
        let hooks = hermes_agent::hooks::Hooks::from_config(
            &opts.config,
            &opts.home,
            hermes_agent::hooks::HooksOptions::default(),
        );
        Arc::new_cyclic(|me| Authority {
            hooks,
            home: opts.home,
            profile_id: opts.profile_id,
            instance_id: opts.instance_id,
            authority_epoch: epoch,
            replay_epoch: uuid::Uuid::new_v4().simple().to_string(),
            config: opts.config,
            store: opts.store,
            factory: opts.factory,
            sessions: Mutex::new(HashMap::new()),
            me: me.clone(),
            siblings: Mutex::new(HashMap::new()),
            tools: Arc::default(),
            loop_ticker: AtomicBool::new(false),
            activity: tokio::sync::broadcast::channel(ACTIVITY_CAPACITY).0,
        })
    }

    fn this(&self) -> Arc<Authority> {
        self.me.upgrade().expect("authority alive")
    }

    /// Link the authorities of one multiplexed gateway so each resolves the others by profile.
    pub fn link(all: &[Arc<Authority>]) {
        for a in all {
            let mut s = a.siblings.guard();
            for b in all.iter().filter(|b| !Arc::ptr_eq(a, b)) {
                s.insert(b.profile_id.clone(), Arc::downgrade(b));
            }
        }
    }

    /// The authority serving `profile` (this one or a linked sibling).
    pub fn for_profile(&self, profile: &str) -> Option<Arc<Authority>> {
        if profile == self.profile_id {
            return self.me.upgrade();
        }
        self.siblings.guard().get(profile).and_then(Weak::upgrade)
    }

    /// Served profile ids (this one first, then siblings sorted).
    pub fn served_profiles(&self) -> Vec<String> {
        let mut v: Vec<String> = self.siblings.guard().keys().cloned().collect();
        v.sort();
        v.insert(0, self.profile_id.clone());
        v
    }

    /// A turn is running on `live`.
    pub fn handle_running(&self, live: &LiveSession) -> bool {
        live.st.guard().running
    }

    /// The principal whose input the running turn of `live` answers.
    pub fn running_principal(&self, live: &LiveSession) -> Option<String> {
        let st = live.st.guard();
        if !st.running {
            return None;
        }
        let a = st.admissions.get(st.current.as_ref()?)?;
        Some(a.principal.clone())
    }

    /// Current execution generation of `live`.
    pub fn generation(&self, live: &LiveSession) -> i64 {
        live.st.guard().generation
    }

    /// The stored (`state.db`) session id behind `live`.
    pub fn stored_id(&self, live: &LiveSession) -> String {
        live.st.guard().stored_id.clone()
    }

    /// Messaging route key of `live` (`None` for CLI/TUI sessions).
    pub fn route_of(&self, live: &LiveSession) -> Option<String> {
        live.st.guard().route.clone()
    }

    /// The linked sibling that owns live session `id` (`None` when it is this authority's or
    /// unknown). Lets any served profile's authority act on any served profile's session.
    fn foreign(&self, id: &str) -> Option<Arc<Authority>> {
        if self.sessions.guard().contains_key(id) {
            return None;
        }
        let sibs: Vec<Arc<Authority>> = self
            .siblings
            .guard()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        sibs.into_iter()
            .find(|a| a.sessions.guard().contains_key(id))
    }

    /// Live session by id (this profile first, then linked siblings).
    pub fn find_session(&self, id: &str) -> Option<Arc<LiveSession>> {
        self.session(id)
            .or_else(|| self.foreign(id).and_then(|a| a.session(id)))
    }

    /// The authority owning live session `id` (this one when local or unknown).
    pub fn owner_of(&self, id: &str) -> Arc<Authority> {
        self.foreign(id).unwrap_or_else(|| self.this())
    }

    /// Live session by id.
    pub fn session(&self, id: &str) -> Option<Arc<LiveSession>> {
        self.sessions.guard().get(id).cloned()
    }

    /// Live sessions currently running a turn.
    pub fn active_agents(&self) -> usize {
        self.sessions
            .guard()
            .values()
            .filter(|s| s.st.guard().running)
            .count()
    }

    fn approval_timeout(&self) -> u64 {
        self.config
            .get_i64("approvals.timeout")
            .filter(|n| *n > 0)
            .map_or(300, |n| n as u64)
    }

    // ── sessions ────────────────────────────────────────────────────────────────────────

    /// Create or adopt a live session. `existing` resumes a stored row; `route` is a messaging
    /// session key.
    #[allow(clippy::too_many_arguments)]
    pub fn open_session(
        &self,
        existing: Option<&str>,
        source: &str,
        platform: &str,
        cwd: Option<String>,
        model: Option<String>,
        provider: Option<String>,
        title: Option<String>,
        route: Option<String>,
    ) -> Result<Arc<LiveSession>, RpcError> {
        if let Some(id) = existing
            && let Some(live) = self.session(id)
        {
            return Ok(live);
        }
        let id = existing
            .map(str::to_string)
            .unwrap_or_else(crate::agent::new_session_id);
        let mut started_at = now();
        let mut stored_title = title.clone();
        let mut model = model;
        if let Some(store) = &self.store {
            match store.get_session(&id).map_err(storage_err)? {
                Some(row) => {
                    started_at = row
                        .get("started_at")
                        .and_then(Value::as_f64)
                        .unwrap_or(started_at);
                    stored_title = stored_title.or_else(|| s(&row, "title"));
                    model = model.or_else(|| s(&row, "model"));
                }
                None if existing.is_some() => return Err(RpcError::refusal("not_found")),
                None => {
                    let ns = hermes_state::NewSession {
                        id: id.clone(),
                        source: source.into(),
                        model: model.clone(),
                        cwd: cwd.clone(),
                        session_key: route.clone(),
                        ..Default::default()
                    };
                    store
                        .create_session_with_title(&ns, title.as_deref())
                        .map_err(storage_err)?;
                }
            }
        }
        let live = Arc::new(LiveSession {
            id: id.clone(),
            events: Mutex::new(EventLog {
                epoch: uuid::Uuid::new_v4().simple().to_string(),
                seq: 0,
                durable: 0,
                ring: VecDeque::new(),
                subs: Vec::new(),
                exec: Map::new(),
            }),
            st: Mutex::new(SessState {
                stored_id: id.clone(),
                launch_toolsets: None,
                skills_prompt: None,
                source: source.into(),
                cwd,
                model,
                provider,
                title: stored_title,
                started_at,
                running: false,
                generation: 0,
                revision: 0,
                queue: VecDeque::new(),
                admissions: HashMap::new(),
                prompts: Vec::new(),
                held: false,
                worker: false,
                current: None,
                control: None,
                platform: platform.into(),
                route,
                checkpoints: false,
                current_tool: None,
                last_event_at: 0.0,
            }),
            agent: tokio::sync::Mutex::new(None),
            built_with: Mutex::new(TurnOverrides::default()),
            settled: Notify::new(),
        });
        let active_loop = self.store.as_ref().is_some_and(|st| {
            st.get_meta(&format!("loop:{id}"))
                .ok()
                .flatten()
                .and_then(|raw| hermes_agent::loops::LoopState::from_json(&raw))
                .is_some_and(|l| l.status == "active")
        });
        self.sessions.guard().insert(id, live.clone());
        if active_loop {
            self.ensure_loop_ticker();
        }
        Ok(live)
    }

    /// Publish one event on a session (stamped with the running execution).
    pub fn publish(&self, live: &LiveSession, event_type: &str, payload: Value) {
        let mut ev = live.events.guard();
        ev.seq += 1;
        if !STREAMING_EVENT_TYPES.contains(&event_type) {
            ev.durable = ev.seq;
        }
        let mut params = ev.exec.clone();
        params.insert("type".into(), json!(event_type));
        params.insert("session_id".into(), json!(live.id));
        params.insert("payload".into(), payload);
        params.insert("replay_epoch".into(), json!(ev.epoch));
        params.insert("seq".into(), json!(ev.seq));
        let params = Value::Object(params);
        ev.ring.push_back(params.clone());
        while ev.ring.len() > REPLAY_RING {
            ev.ring.pop_front();
        }
        if ACTIVITY_EVENT_TYPES.contains(&event_type) && self.activity.receiver_count() > 0 {
            let _ = self
                .activity
                .send(json!({"type": event_type, "session_id": live.id,
                "payload": params["payload"], "ts": now()}));
        }
        let frame = json!({"jsonrpc": "2.0", "method": "event", "params": params});
        let (epoch, latest) = (ev.epoch.clone(), ev.seq);
        ev.subs.retain(|(w, _)| {
            let Some(v) = w.upgrade() else { return false };
            match v.tx.try_send(frame.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Slow viewer: end its subscription with the same gap the client synthesizes.
                    let gap = json!({"jsonrpc": "2.0", "method": "event", "params": {
                        "type": "session.replay_gap", "session_id": live.id,
                        "payload": {"replay_epoch": epoch, "latest_seq": latest}}});
                    let tx = v.tx.clone();
                    tokio::spawn(async move {
                        let _ = tx.send(gap).await;
                    });
                    v.subs.guard().retain(|_, sid| *sid != live.id);
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        });
    }

    /// `session.events.since` window.
    pub fn events_since(&self, live: &LiveSession, epoch: Option<&str>, sequence: u64) -> Value {
        let ev = live.events.guard();
        let first = ev
            .ring
            .front()
            .and_then(|f| f["seq"].as_u64())
            .unwrap_or(ev.seq + 1);
        let truncated_ring = sequence + 1 < first && sequence < ev.seq;
        let missing = epoch.is_some_and(|e| e != ev.epoch) || sequence > ev.seq || truncated_ring;
        let events: Vec<Value> = if missing {
            Vec::new()
        } else {
            ev.ring
                .iter()
                .filter(|f| f["seq"].as_u64().is_some_and(|n| n > sequence))
                .cloned()
                .collect()
        };
        json!({"events": events, "latest_seq": ev.seq, "last_sequence": ev.seq, "epoch": ev.epoch,
            "replay_epoch": ev.epoch, "truncated": missing, "snapshot_required": missing, "count": events.len()})
    }

    fn subscribe(&self, viewer: &Arc<Viewer>, live: &LiveSession) -> (String, String, u64) {
        let sub_id = uuid::Uuid::new_v4().simple().to_string();
        let mut ev = live.events.guard();
        if !ev
            .subs
            .iter()
            .any(|(w, _)| w.upgrade().is_some_and(|v| v.id == viewer.id))
        {
            ev.subs.push((Arc::downgrade(viewer), sub_id.clone()));
        }
        viewer.subs.guard().insert(sub_id.clone(), live.id.clone());
        (sub_id, ev.epoch.clone(), ev.seq)
    }

    /// Attach `viewer` to `live` and return the canonical snapshot.
    pub fn attach(
        &self,
        viewer: &Arc<Viewer>,
        live: &Arc<LiveSession>,
        omit_messages: bool,
    ) -> Rpc {
        if let Some(o) = self.foreign(&live.id) {
            return o.attach(viewer, live, omit_messages);
        }
        let messages = if omit_messages {
            Vec::new()
        } else {
            self.transcript(&live.st.guard().stored_id)?
        };
        let (sub_id, epoch, last) = self.subscribe(viewer, live);
        Ok(self.snapshot(live, messages, sub_id, epoch, last, omit_messages))
    }

    fn transcript(&self, stored_id: &str) -> Result<Vec<Value>, RpcError> {
        let Some(store) = &self.store else {
            return Ok(Vec::new());
        };
        let rows = store
            .get_messages(stored_id, &hermes_state::GetMessages::default())
            .map_err(storage_err)?;
        Ok(rows.iter().map(project_message).collect())
    }

    fn snapshot(
        &self,
        live: &LiveSession,
        messages: Vec<Value>,
        sub_id: String,
        epoch: String,
        last: u64,
        omitted: bool,
    ) -> Value {
        let st = live.st.guard();
        let pending: Vec<Value> = st
            .queue
            .iter()
            .filter_map(|id| st.admissions.get(id))
            .map(|a| {
                let mut v = self.receipt_json(a);
                v["input_id"] = json!(a.request_id);
                v["text"] = json!(a.text);
                v["controls"] = json!(["steer", "replace"]);
                v
            })
            .collect();
        let prompts: Vec<Value> = st.prompts.iter().map(|(_, p)| p.payload.clone()).collect();
        let count = messages.len();
        let mut snap = json!({
            "session_id": live.id, "stored_session_id": st.stored_id, "messages": messages,
            "message_count": count, "running": st.running, "authority_epoch": self.authority_epoch,
            "replay_epoch": epoch, "last_sequence": last, "subscription_id": sub_id,
            "revision": st.revision, "execution_generation": st.generation, "pending": pending,
            "queue_held": st.held, "prompts": prompts, "info": self.info_json(&st),
            "todo_state": null, "open_requests": [],
        });
        if omitted {
            snap["messages_omitted"] = json!(true);
        }
        snap
    }

    fn info_json(&self, st: &SessState) -> Value {
        json!({"desktop_protocol": GATEWAY_PROTOCOL, "source": st.source, "model": st.model,
            "provider": st.provider, "lazy": false, "profile_id": self.profile_id,
            "profile_name": self.profile_id, "cwd": st.cwd, "title": st.title,
            "started_at": st.started_at, "running": st.running,
            "version": env!("CARGO_PKG_VERSION")})
    }

    fn handle_json(&self, live: &LiveSession) -> Value {
        let st = live.st.guard();
        let state = if !st.prompts.is_empty() {
            "waiting"
        } else if st.running {
            "running"
        } else {
            "idle"
        };
        json!({"ref": {"profile_id": self.profile_id, "session_id": live.id}, "instance_id": self.instance_id,
            "authority_epoch": self.authority_epoch, "revision": st.revision,
            "execution_generation": st.generation, "execution_state": state})
    }

    fn receipt_json(&self, a: &Admission) -> Value {
        json!({"admission_id": a.admission_id, "ref": {"profile_id": self.profile_id, "session_id": a.session_id},
            "sequence": a.sequence, "status": a.status, "outcome": a.outcome,
            "authority_epoch": self.authority_epoch, "execution_generation": a.generation})
    }

    // ── admissions ──────────────────────────────────────────────────────────────────────

    fn persist_admission(&self, a: &Admission) -> Result<i64, RpcError> {
        let Some(store) = &self.store else {
            return Ok(a.sequence);
        };
        let payload = json!({"text": a.text}).to_string();
        let digest = hermes_core::hex(&Sha256::digest(payload.as_bytes()));
        let a = a.clone();
        let epoch = self.authority_epoch;
        store
            .write(move |c| {
                c.execute(
                    "INSERT INTO session_admissions(admission_id,request_id,principal_id,target_session_id,lineage_json,\
                     payload_json,payload_digest,intent,status,outcome,owner_epoch,generation) \
                     VALUES(?1,?2,?3,?4,'[]',?5,?6,'queue',?7,?8,?9,?10) \
                     ON CONFLICT(admission_id) DO UPDATE SET status=excluded.status,outcome=excluded.outcome,\
                     owner_epoch=excluded.owner_epoch,generation=excluded.generation",
                    rusqlite::params![
                        a.admission_id,
                        a.request_id,
                        a.principal,
                        a.session_id,
                        payload,
                        digest,
                        a.status,
                        a.outcome,
                        a.generation.map(|_| epoch),
                        a.generation
                    ],
                )?;
                Ok(c.query_row("SELECT seq FROM session_admissions WHERE admission_id=?1", [&a.admission_id], |r| r.get(0))?)
            })
            .map_err(storage_err)
    }

    /// Admit one input into the session FIFO (`prompt.submit`); idempotent per
    /// `(principal, session, request_id)`.
    pub fn submit(
        &self,
        live: &Arc<LiveSession>,
        principal: &str,
        request_id: &str,
        text: &str,
        content: Option<Value>,
    ) -> Rpc {
        self.submit_with(
            live,
            principal,
            request_id,
            text,
            content,
            TurnOverrides::default(),
        )
    }

    /// [`Authority::submit`] with per-turn overrides: an ephemeral system prompt for this turn
    /// only and model routing (`model_routes`); the session's agent is rebuilt before the
    /// admission runs when they differ from what it was built with.
    pub fn submit_with(
        &self,
        live: &Arc<LiveSession>,
        principal: &str,
        request_id: &str,
        text: &str,
        content: Option<Value>,
        overrides: TurnOverrides,
    ) -> Rpc {
        if let Some(o) = self.foreign(&live.id) {
            return o.submit_with(live, principal, request_id, text, content, overrides);
        }
        {
            let st = live.st.guard();
            if let Some(a) = st
                .admissions
                .values()
                .find(|a| a.request_id == request_id && a.principal == principal)
            {
                return Ok(self.receipt_json(a));
            }
        }
        let mut a = Admission {
            admission_id: uuid::Uuid::new_v4().simple().to_string(),
            request_id: request_id.into(),
            principal: principal.into(),
            session_id: live.st.guard().stored_id.clone(),
            text: text.into(),
            content,
            overrides,
            sequence: 0,
            status: "queued".into(),
            outcome: None,
            generation: None,
            result: None,
        };
        a.sequence = self.persist_admission(&a)?;
        let receipt = self.receipt_json(&a);
        let spawn = {
            let mut st = live.st.guard();
            st.held = false;
            st.queue.push_back(a.admission_id.clone());
            st.admissions.insert(a.admission_id.clone(), a);
            st.revision += 1;
            !std::mem::replace(&mut st.worker, true)
        };
        if spawn {
            tokio::spawn(self.this().worker(live.clone()));
        }
        Ok(receipt)
    }

    fn settle(
        &self,
        live: &LiveSession,
        admission_id: &str,
        status: &str,
        outcome: Option<&str>,
    ) -> Option<Admission> {
        let a = {
            let mut st = live.st.guard();
            let a = st.admissions.get_mut(admission_id)?;
            a.status = status.into();
            a.outcome = outcome.map(Into::into);
            a.clone()
        };
        if let Err(e) = self.persist_admission(&a) {
            tracing::warn!("admission settle not persisted: {e:?}");
        }
        live.settled.notify_waiters();
        Some(a)
    }

    async fn worker(self: Arc<Self>, live: Arc<LiveSession>) {
        loop {
            let next = {
                let mut st = live.st.guard();
                let id = if st.held { None } else { st.queue.pop_front() };
                match id {
                    Some(id) => {
                        st.generation += 1;
                        let generation = st.generation;
                        st.running = true;
                        st.current = Some(id.clone());
                        let a = st.admissions.get_mut(&id).expect("queued admission");
                        a.status = "started".into();
                        a.generation = Some(generation);
                        Some(a.clone())
                    }
                    None => {
                        st.worker = false;
                        None
                    }
                }
            };
            let Some(adm) = next else { return };
            let generation = adm.generation.unwrap_or(0);
            let _ = self.persist_admission(&adm);
            {
                let mut ev = live.events.guard();
                ev.exec = Map::from_iter([
                    ("authority_epoch".to_string(), json!(self.authority_epoch)),
                    ("execution_generation".to_string(), json!(generation)),
                    ("admission_id".to_string(), json!(adm.admission_id)),
                ]);
            }
            self.publish(&live, "session.info", json!({"running": true}));
            let outcome = self.run_one(&live, &adm).await;
            let finished = {
                let mut st = live.st.guard();
                st.running = false;
                st.current = None;
                st.control = None;
                st.revision += 1;
                // Prompts of this execution are settled for observers.
                std::mem::take(&mut st.prompts)
            };
            for (pid, p) in finished {
                self.publish_settled(&live, &pid, &p.payload);
            }
            {
                let mut st = live.st.guard();
                if let Some(a) = st.admissions.get_mut(&adm.admission_id) {
                    a.result = Some(json!({"final_response": outcome.0, "status": outcome.1}));
                }
            }
            let out = match outcome.1.as_str() {
                "complete" => "completed",
                "interrupted" => "interrupted",
                _ => "failed",
            };
            self.settle(&live, &adm.admission_id, "terminal", Some(out));
            live.events.guard().exec.clear();
            self.publish(&live, "session.info", json!({"running": false}));
            self.after_turn(&live, outcome.0.as_deref(), &outcome.1)
                .await;
        }
    }

    /// Run one admission; `(final_response, status)`.
    async fn run_one(&self, live: &Arc<LiveSession>, adm: &Admission) -> (Option<String>, String) {
        if let Some(state) = hermes_core::estop::state(&self.home) {
            // Pause (ESTOP): hold every new turn on every surface without calling the model.
            let lang = hermes_core::i18n::resolve_language(
                &self.home,
                std::env::var("HERMES_LANGUAGE").ok().as_deref(),
                self.config.get_str("display.language"),
            );
            let notice = hermes_core::estop::paused_reply(&self.home, &state, &lang);
            self.publish(
                live,
                "message.complete",
                json!({"text": notice, "status": "complete"}),
            );
            return (Some(notice), "complete".into());
        }
        let mut guard = live.agent.lock().await;
        let wanted = adm.overrides.clone();
        if guard.is_some() && *live.built_with.guard() != wanted {
            // ponytail: an override change rebuilds the agent (it resumes from state.db), as
            // upstream does for per-request runtime/ephemeral prompts.
            *guard = None;
        }
        if guard.is_none() {
            let mut spec = self.spec_for(live);
            if wanted.model.is_some() {
                spec.model = wanted.model.clone();
            }
            if wanted.provider.is_some() {
                spec.provider = wanted.provider.clone();
            }
            spec.base_url = wanted.base_url.clone();
            spec.api_key = wanted.api_key.clone();
            let skills = live
                .st
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .skills_prompt
                .clone();
            spec.ephemeral_system_prompt = match (skills, wanted.ephemeral_system_prompt.clone()) {
                (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
                (a, b) => a.or(b),
            };
            *live.built_with.guard() = wanted;
            match (self.factory)(spec).await {
                Ok(a) => *guard = Some(a),
                Err(e) => {
                    self.publish(live, "error", json!({"message": e}));
                    self.publish(
                        live,
                        "message.complete",
                        json!({"text": "", "status": "error", "error": e}),
                    );
                    return (None, "error".into());
                }
            }
        }
        let agent = guard.as_mut().expect("agent");
        // The runner admits a platform message as `<platform>:<message id>`.
        let message_id = {
            let mut st = live.st.guard();
            st.control = Some(agent.control());
            adm.request_id
                .strip_prefix(st.platform.as_str())
                .and_then(|r| r.strip_prefix(':'))
                .map(str::to_string)
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let me = self.this();
        let fwd_live = live.clone();
        let forwarder = tokio::spawn(async move {
            let mut completed = false;
            while let Some(ev) = rx.recv().await {
                let ty = ev
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if ty.is_empty() {
                    continue;
                }
                completed |= ty == "message.complete";
                {
                    let mut st = fwd_live.st.guard();
                    st.last_event_at = now();
                    match ty.as_str() {
                        "tool.start" => {
                            let p = &ev["payload"];
                            let name = p["name"].as_str().unwrap_or("").to_string();
                            let preview = p["preview"].as_str().unwrap_or("").to_string();
                            st.current_tool = Some((name, preview, st.last_event_at));
                        }
                        "tool.complete" => st.current_tool = None,
                        _ => {}
                    }
                }
                if ty == "session.title"
                    && let Some(t) = ev["payload"]["title"].as_str()
                {
                    fwd_live.st.guard().title = Some(t.to_string());
                }
                me.publish(
                    &fwd_live,
                    &ty,
                    ev.get("payload").cloned().unwrap_or(json!({})),
                );
            }
            completed
        });
        let out = agent
            .run_turn(TurnRequest {
                text: adm.text.clone(),
                content: adm.content.clone(),
                message_id,
                events: tx,
            })
            .await;
        let completed = forwarder.await.unwrap_or(false);
        live.st.guard().current_tool = None;
        let sid = agent.session_id();
        drop(guard);
        let rotated = {
            let mut st = live.st.guard();
            (!sid.is_empty() && sid != st.stored_id)
                .then(|| std::mem::replace(&mut st.stored_id, sid))
        };
        if let Some(old) = rotated {
            let new = live.st.guard().stored_id.clone();
            self.migrate_automation(&old, &new);
        }
        let status = if out.status.is_empty() {
            "complete".to_string()
        } else {
            out.status.clone()
        };
        if !completed {
            let mut p =
                json!({"text": out.final_response.clone().unwrap_or_default(), "status": status});
            if let Some(e) = &out.error {
                p["error"] = json!(e);
            }
            self.publish(live, "message.complete", p);
        }
        (out.final_response, status)
    }

    fn spec_for(&self, live: &Arc<LiveSession>) -> AgentSpec {
        let st = live.st.guard();
        let interactive = matches!(st.source.as_str(), "cli" | "tui" | "gui");
        AgentSpec {
            home: self.home.clone(),
            config: self.config.clone(),
            store: self.store.clone(),
            session_id: Some(st.stored_id.clone()),
            platform: st.platform.clone(),
            cwd: st
                .cwd
                .clone()
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
            interactive,
            gateway_session: !interactive,
            unattended: match st.source.as_str() {
                "cron" => Some("cron"),
                "oneshot" => Some("single_query"),
                _ => None,
            },
            model: st.model.clone(),
            provider: st.provider.clone(),
            enabled_toolsets: st.launch_toolsets.clone(),
            approval: Some(self.approval_hook(live)),
            clarify: Some(self.clarify_hook(live)),
            ephemeral_system_prompt: None,
            base_url: None,
            api_key: None,
            tool_state: Some(self.tools.clone()),
            checkpoints: st.checkpoints.then_some(true),
            events: Some(self.session_events(live)),
            hooks: Some(self.hooks.clone()),
        }
    }

    /// A session-level event stream for its agent: what arrives outside a turn is published on
    /// the session (the publisher ends with the agent's last sender).
    fn session_events(&self, live: &Arc<LiveSession>) -> mpsc::UnboundedSender<Value> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let (me, lw) = (self.me.clone(), Arc::downgrade(live));
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let (Some(me), Some(live)) = (me.upgrade(), lw.upgrade()) else {
                    return;
                };
                let ty = ev["type"].as_str().unwrap_or("").to_string();
                if ty.is_empty() {
                    continue;
                }
                if ty == "session.title"
                    && let Some(t) = ev["payload"]["title"].as_str()
                {
                    live.st.guard().title = Some(t.to_string());
                }
                me.publish(&live, &ty, ev.get("payload").cloned().unwrap_or(json!({})));
            }
        });
        tx
    }

    /// The session's agent, built when absent (off-turn slash commands).
    async fn idle_agent<'a>(
        &self,
        live: &'a Arc<LiveSession>,
        what: &str,
    ) -> Result<tokio::sync::MutexGuard<'a, Option<Box<dyn SessionAgent>>>, RpcError> {
        if self.handle_running(live) {
            let mut e = RpcError::refusal("session_busy");
            e.message = format!("session busy — wait for the current turn to finish, then /{what}");
            return Err(e);
        }
        let mut guard = live.agent.lock().await;
        if guard.is_none() {
            let spec = self.spec_for(live);
            let agent = (self.factory)(spec).await.map_err(|m| {
                let mut e = RpcError::refusal("agent_unavailable");
                e.message = m;
                e
            })?;
            *guard = Some(agent);
            *live.built_with.guard() = TurnOverrides::default();
        }
        Ok(guard)
    }

    /// `session.compress` / `/compress [focus]` on an idle session.
    pub async fn compress_session(&self, live: &Arc<LiveSession>, focus: Option<String>) -> Rpc {
        let mut g = self.idle_agent(live, "compress").await?;
        let ok = g
            .as_mut()
            .expect("agent")
            .compress(focus)
            .await
            .map_err(|m| {
                let mut e = RpcError::refusal("compress_failed");
                e.message = m;
                e
            })?;
        Ok(json!({"status": if ok { "compressed" } else { "aborted" }, "compressed": ok}))
    }

    /// `/refine`: background memory/skills review of the idle session.
    pub async fn refine_session(&self, live: &Arc<LiveSession>) -> Rpc {
        let mut g = self.idle_agent(live, "refine").await?;
        g.as_mut().expect("agent").refine().map_err(|m| {
            let mut e = RpcError::refusal("refine_failed");
            e.message = m;
            e
        })?;
        Ok(
            json!({"output": "Reviewing this conversation in the background; lessons will be saved to memory/skills."}),
        )
    }

    /// `agents.list`: the profile's background processes.
    pub fn agents_list(&self) -> Value {
        let rows: Vec<Value> = self
            .tools
            .processes
            .list(None)
            .into_iter()
            .map(|p| {
                json!({"session_id": p["session_id"], "command": p["command"], "status": p["status"],
                       "uptime": p["uptime_seconds"].as_i64().unwrap_or(0)})
            })
            .collect();
        json!({"processes": rows})
    }

    /// `prompt.background`: run `text` on a fresh session; the answer lands on the parent as
    /// `background.complete {task_id, text}`.
    pub fn background(&self, parent: &Arc<LiveSession>, principal: &str, text: &str) -> Rpc {
        let (source, platform, cwd, model, provider) = {
            let st = parent.st.guard();
            (
                st.source.clone(),
                st.platform.clone(),
                st.cwd.clone(),
                st.model.clone(),
                st.provider.clone(),
            )
        };
        let child =
            self.open_session(None, &source, &platform, cwd, model, provider, None, None)?;
        let task_id = format!("bg_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let receipt = self.submit(&child, principal, &task_id, text, None)?;
        let aid = receipt["admission_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let (me, parent, tid) = (self.this(), parent.clone(), task_id.clone());
        tokio::spawn(async move {
            let (outcome, result) = me.wait_settled(&child, &aid).await.unwrap_or_default();
            let answer = result["final_response"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            me.publish(
                &parent,
                "background.complete",
                json!({"task_id": tid, "text": answer, "status": outcome, "session_id": child.id}),
            );
            me.close_session(&child.id);
        });
        Ok(json!({"task_id": task_id}))
    }

    /// `command.dispatch` / `slash.exec`: owner-side slash built-ins.
    async fn slash(
        &self,
        viewer: &Viewer,
        params: &Map<String, Value>,
        name: &str,
        arg: &str,
    ) -> Rpc {
        let live = s(params, "session_id").and_then(|id| {
            if viewer.host_scope {
                self.find_session(&id)
            } else {
                self.session(&id)
            }
        });
        let cwd = live
            .as_ref()
            .and_then(|l| l.st.guard().cwd.clone())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        if let Some(r) = crate::commands::dispatch_prompt(name, arg, &self.config, &cwd) {
            return r.map_err(|m| RpcError {
                code: 4004,
                message: m,
                data: Value::Null,
            });
        }
        let need = |what: &str| {
            live.clone().ok_or_else(|| RpcError {
                code: 4001,
                message: format!("no active session to {what}"),
                data: Value::Null,
            })
        };
        match name {
            "compress" | "compact" => {
                let l = need("compress")?;
                let focus = Some(arg.trim().to_string()).filter(|f| !f.is_empty());
                let r = self.compress_session(&l, focus).await?;
                let out = if r["compressed"] == true {
                    "🗜️ Context compressed."
                } else {
                    "Nothing to compress yet."
                };
                Ok(json!({"type": "exec", "output": out}))
            }
            "refine" => {
                let l = need("refine")?;
                let r = self.refine_session(&l).await?;
                Ok(json!({"type": "exec", "output": r["output"]}))
            }
            "bg" | "background" => {
                let l = need("run in the background")?;
                if arg.trim().is_empty() {
                    return Err(RpcError {
                        code: 4004,
                        message: "usage: /bg <prompt>".into(),
                        data: Value::Null,
                    });
                }
                let r = self.background(&l, &viewer.principal, arg)?;
                Ok(
                    json!({"type": "exec", "output": format!("Started background task {}", r["task_id"].as_str().unwrap_or(""))}),
                )
            }
            "goal" => self.goal_command(live, arg).await,
            "loop" => self.loop_command(live, arg),
            "review" => self.review(live, &viewer.principal, arg).await,
            "bundles" => Ok(
                json!({"type": "exec", "output": hermes_tools::skills::bundles::bundles_listing(&self.home)}),
            ),
            "autoprune" => self.autoprune(live.as_ref(), arg),
            "agents" | "tasks" => {
                let rows = self.agents_list();
                let lines: Vec<String> = rows["processes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| {
                        format!(
                            "{} {} ({}s) {}",
                            p["status"].as_str().unwrap_or(""),
                            p["session_id"].as_str().unwrap_or(""),
                            p["uptime"],
                            p["command"].as_str().unwrap_or("")
                        )
                    })
                    .collect();
                let out = if lines.is_empty() {
                    "No active agents or background processes.".to_string()
                } else {
                    lines.join("\n")
                };
                Ok(json!({"type": "exec", "output": out}))
            }
            _ => self
                .bundle_command(live.as_ref(), name, arg)
                .unwrap_or_else(|| {
                    Err(RpcError {
                        code: 4018,
                        message: format!("not a quick/plugin/bundle/skill command: {name}"),
                        data: Value::Null,
                    })
                }),
        }
    }

    // ── prompts ─────────────────────────────────────────────────────────────────────────

    fn approval_hook(&self, live: &Arc<LiveSession>) -> ApprovalHook {
        let me = self.me.clone();
        let live = Arc::downgrade(live);
        Arc::new(move |data: Value| {
            let me = me.clone();
            let live = live.clone();
            Box::pin(async move {
                let (Some(me), Some(live)) = (me.upgrade(), live.upgrade()) else {
                    return "deny".to_string();
                };
                let prompt_id = data
                    .get("request_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_string());
                let smart = data
                    .get("smart_denied")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut choices = vec!["once", "deny"];
                if data
                    .get("allow_session")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
                    && !smart
                {
                    choices.push("session");
                }
                if data
                    .get("allow_permanent")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
                    && !smart
                {
                    choices.push("always");
                }
                let generation = live.st.guard().generation;
                let timeout = me.approval_timeout();
                let payload = json!({"kind": "approval", "prompt_id": prompt_id, "execution_generation": generation,
                    "command": data.get("command").and_then(Value::as_str).unwrap_or(""),
                    "description": data.get("description").and_then(Value::as_str).unwrap_or(""),
                    "choices": choices, "timeout_s": timeout});
                let answer = me
                    .park_prompt(&live, &prompt_id, payload, Duration::from_secs(timeout))
                    .await;
                answer.unwrap_or_else(|| "deny".into())
            })
        })
    }

    fn clarify_hook(&self, live: &Arc<LiveSession>) -> ClarifyHook {
        let me = self.me.clone();
        let live = Arc::downgrade(live);
        Arc::new(move |questions: Vec<ClarifyQuestion>| {
            let me = me.clone();
            let live = live.clone();
            Box::pin(async move {
                let undelivered = ClarifyResponse {
                    outcome: "undelivered".into(),
                    answers: vec![None; questions.len()],
                };
                let (Some(me), Some(live)) = (me.upgrade(), live.upgrade()) else {
                    return undelivered;
                };
                let generation = live.st.guard().generation;
                let timeout = me
                    .config
                    .get_i64("clarify.timeout")
                    .filter(|n| *n > 0)
                    .map_or(600, |n| n as u64);
                let size = questions.len();
                let waits = questions.iter().enumerate().map(|(index, q)| {
                    let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
                    let payload = json!({"kind": "clarify", "prompt_id": id, "execution_generation": generation,
                        "question": q.question, "choices": q.choices, "multi_select": false, "timeout_s": timeout,
                        "batch_index": index, "batch_size": size});
                    let me = me.clone();
                    let live = live.clone();
                    async move { me.park_prompt(&live, &id, payload, Duration::from_secs(timeout)).await }
                });
                let answers: Vec<Option<String>> = futures::future::join_all(waits).await;
                let outcome = if answers.iter().all(Option::is_some) {
                    "submitted"
                } else {
                    "timed_out"
                };
                ClarifyResponse {
                    outcome: outcome.into(),
                    answers,
                }
            })
        })
    }

    /// Register a prompt, publish its request event, and wait for an answer (None on timeout or
    /// when the execution ends).
    async fn park_prompt(
        &self,
        live: &Arc<LiveSession>,
        prompt_id: &str,
        payload: Value,
        timeout: Duration,
    ) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        let kind = payload["kind"].as_str().unwrap_or("approval").to_string();
        let mut payload = payload;
        payload["created_at"] = json!(now());
        live.st.guard().prompts.push((
            prompt_id.to_string(),
            PendingPrompt {
                payload: payload.clone(),
                responder: tx,
            },
        ));
        self.publish(live, &format!("{kind}.request"), payload);
        let got = tokio::time::timeout(timeout, rx)
            .await
            .ok()
            .and_then(Result::ok);
        let removed = {
            let mut st = live.st.guard();
            let pos = st.prompts.iter().position(|(id, _)| id == prompt_id);
            pos.map(|i| st.prompts.remove(i).1)
        };
        if let Some(p) = removed {
            self.publish_settled(live, prompt_id, &p.payload);
        }
        got
    }

    /// Resolve a parked prompt (`approval.respond` / `clarify.respond`, platform buttons).
    pub fn respond(&self, live: &LiveSession, prompt_id: &str, kind: &str, answer: &str) -> Rpc {
        let entry = {
            let mut st = live.st.guard();
            let Some(pos) = st.prompts.iter().position(|(id, _)| id == prompt_id) else {
                return Ok(json!({"status": "already_resolved", "prompt_id": prompt_id}));
            };
            let p = &st.prompts[pos].1;
            if p.payload["kind"] != kind {
                return Err(RpcError::refusal("invalid_params"));
            }
            if kind == "approval"
                && !p.payload["choices"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|x| x == answer))
            {
                return Err(RpcError::refusal("invalid_params"));
            }
            st.prompts.remove(pos)
        };
        let resolved = entry.1.responder.send(answer.to_string()).is_ok();
        self.publish_settled(live, prompt_id, &entry.1.payload);
        Ok(
            json!({"status": if resolved { "resolved" } else { "already_resolved" }, "prompt_id": prompt_id}),
        )
    }

    /// `<kind>.settled` for a prompt that left the open set.
    fn publish_settled(&self, live: &LiveSession, prompt_id: &str, payload: &Value) {
        let kind = payload["kind"].as_str().unwrap_or("approval");
        let generation = &payload["execution_generation"];
        self.publish(
            live,
            &format!("{kind}.settled"),
            json!({"prompt_id": prompt_id, "execution_generation": generation}),
        );
    }

    /// Open prompts of a session, oldest first.
    pub fn pending_prompts(&self, live: &LiveSession) -> Vec<Value> {
        live.st
            .guard()
            .prompts
            .iter()
            .map(|(_, p)| p.payload.clone())
            .collect()
    }

    // ── activity / approvals API (hermes-rs extension) ──────────────────────────────────

    /// This authority and its linked siblings.
    fn served(&self) -> Vec<Arc<Authority>> {
        let mut v = vec![self.this()];
        v.extend(self.siblings.guard().values().filter_map(Weak::upgrade));
        v
    }

    /// Every live session of every served profile, with its owning authority.
    fn all_sessions(&self) -> Vec<(Arc<Authority>, Arc<LiveSession>)> {
        self.served()
            .into_iter()
            .flat_map(|a| {
                let sessions: Vec<_> = a.sessions.guard().values().cloned().collect();
                sessions.into_iter().map(move |l| (a.clone(), l))
            })
            .collect()
    }

    /// Activity feed receivers of this authority and its siblings.
    pub fn subscribe_activity(&self) -> Vec<tokio::sync::broadcast::Receiver<Value>> {
        self.served()
            .iter()
            .map(|a| a.activity.subscribe())
            .collect()
    }

    /// `GET /api/activity`: pause state plus one row per live session.
    pub fn activity_snapshot(&self) -> Value {
        let paused = match hermes_core::estop::state(&self.home) {
            Some(s) => json!({"engaged": true, "reason": s.reason, "engaged_at": s.engaged_at}),
            None => json!({"engaged": false, "reason": null, "engaged_at": null}),
        };
        let sessions: Vec<Value> = self
            .all_sessions()
            .iter()
            .map(|(_, l)| {
                let st = l.st.guard();
                let state = if !st.prompts.is_empty() {
                    "waiting"
                } else if st.running {
                    "running"
                } else {
                    "idle"
                };
                let tool = st.current_tool.as_ref().map(
                    |(name, preview, at)| json!({"name": name, "preview": preview, "started_at": at}),
                );
                json!({"session_id": l.id, "stored_id": st.stored_id, "source": st.source,
                    "platform": st.platform, "title": st.title, "started_at": st.started_at,
                    "running": st.running, "execution_state": state, "model": st.model,
                    "current_tool": tool, "last_event_at": st.last_event_at})
            })
            .collect();
        json!({"object": "hermes.activity", "paused": paused, "sessions": sessions})
    }

    /// Interrupt running turns (all, or only `session_id`), holding their queues like
    /// `session.interrupt {hold_queue: true}`; returns the interrupted session ids.
    pub fn interrupt_running(&self, session_id: Option<&str>) -> Vec<String> {
        self.all_sessions()
            .into_iter()
            .filter(|(_, l)| session_id.is_none_or(|id| id == l.id) && l.st.guard().running)
            .filter(|(a, l)| a.interrupt(l, None, true, None).is_ok())
            .map(|(_, l)| l.id.clone())
            .collect()
    }

    /// `GET /api/approvals`: every open approval/clarify prompt across served sessions, each
    /// payload plus `session_id`, `platform`, `source`, `title`.
    pub fn open_prompts(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for (_, l) in self.all_sessions() {
            let st = l.st.guard();
            for (_, p) in &st.prompts {
                let mut v = p.payload.clone();
                v["session_id"] = json!(l.id);
                v["platform"] = json!(st.platform);
                v["source"] = json!(st.source);
                v["title"] = json!(st.title);
                out.push(v);
            }
        }
        out.sort_by(|a, b| {
            let t = |v: &Value| v["created_at"].as_f64().unwrap_or(0.0);
            t(a).total_cmp(&t(b))
        });
        out
    }

    /// Answer an open prompt by session and prompt id (`kind` taken from the prompt). An
    /// unknown session is `prompt_not_found`; a prompt no longer open is `already_resolved`;
    /// a bad choice is `invalid_params`.
    pub fn respond_by_id(&self, session_id: &str, prompt_id: &str, answer: &str) -> Rpc {
        let live = self
            .find_session(session_id)
            .ok_or_else(|| RpcError::refusal("prompt_not_found"))?;
        // A prompt that is gone makes `respond` answer `already_resolved` before the kind check.
        let kind = live
            .st
            .guard()
            .prompts
            .iter()
            .find(|(id, _)| id == prompt_id)
            .and_then(|(_, p)| p.payload["kind"].as_str().map(str::to_string))
            .unwrap_or_default();
        self.owner_of(session_id)
            .respond(&live, prompt_id, &kind, answer)
    }

    // ── control ─────────────────────────────────────────────────────────────────────────

    /// Interrupt the running turn (generation-fenced when `generation` is given).
    pub fn interrupt(
        &self,
        live: &LiveSession,
        generation: Option<i64>,
        hold_queue: bool,
        message: Option<&str>,
    ) -> Result<(), RpcError> {
        let (control, cancelled) = {
            let mut st = live.st.guard();
            if generation.is_some_and(|g| g != st.generation) {
                return Err(RpcError::refusal("stale_generation"));
            }
            if hold_queue {
                st.held = true;
            }
            // Upstream `session_pending_controls`: an interrupted turn's parked prompts resolve
            // as cancelled (approval → deny); dropping the responder is the cancel signal.
            if st.running && st.control.is_some() {
                // `agent_loop_stopped` (run_agent_cache.py:573-588): a running agent's turn is
                // gone; the pending setup (no agent yet) stays silent. Failures never break it.
                let kwargs = json!({
                    "session_key": st.route.clone().unwrap_or_else(|| st.stored_id.clone()),
                    "platform": st.platform,
                    "reason": message.unwrap_or_default(),
                    "invalidation_reason": message.unwrap_or_default(),
                });
                self.fire_hook("agent_loop_stopped", kwargs);
            }
            (st.control.clone(), std::mem::take(&mut st.prompts))
        };
        for (id, p) in cancelled {
            drop(p.responder);
            self.publish_settled(live, &id, &p.payload);
        }
        if let Some(c) = control {
            c.interrupt(message);
        }
        Ok(())
    }

    /// Fire `event` on this profile's hooks off the caller (observer: results and failures
    /// are dropped).
    pub fn fire_hook(&self, event: &'static str, kwargs: Value) {
        let Value::Object(kwargs) = kwargs else {
            return;
        };
        if !self.hooks.has(event) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let hooks = self.hooks.clone();
        rt.spawn(async move {
            hooks.fire(event, kwargs).await;
        });
    }

    /// Run `event` on this profile's hooks, bounded like upstream's off-loop session
    /// housekeeping (`_FINALIZE_TIMEOUT_S` = 10 s); returns the hook results (empty on timeout).
    pub async fn run_hook(&self, event: &str, kwargs: Value) -> Vec<Value> {
        let Value::Object(kwargs) = kwargs else {
            return Vec::new();
        };
        if !self.hooks.has(event) {
            return Vec::new();
        }
        match tokio::time::timeout(Duration::from_secs(10), self.hooks.fire(event, kwargs)).await {
            Ok(r) => r,
            Err(_) => {
                tracing::warn!("{event} hooks exceeded 10s; proceeding without them");
                Vec::new()
            }
        }
    }

    /// `on_session_open` (gateway/session_open.py): a client created or opened a local
    /// session; `reason` is `resume` once the conversation has messages, else `create`.
    // ponytail: delivered off the reply without upstream's wait-before-first-turn gate;
    // upgrade = hold the session's next claimed turn on the open's delivery.
    fn fire_session_open(&self, live: &LiveSession) {
        if !self.hooks.has("on_session_open") {
            return;
        }
        let (sid, source) = {
            let st = live.st.guard();
            (st.stored_id.clone(), st.source.clone())
        };
        let platform = match source.as_str() {
            "gui" => "desktop",
            "tool" | "oneshot" => "cli",
            other => other,
        };
        let has_messages = self
            .store
            .as_ref()
            .and_then(|s| s.get_session(&sid).ok().flatten())
            .and_then(|r| r.get("message_count").and_then(Value::as_i64))
            .is_some_and(|n| n > 0);
        let reason = if has_messages { "resume" } else { "create" };
        self.fire_hook(
            "on_session_open",
            json!({"session_id": sid, "platform": platform, "reason": reason}),
        );
    }

    /// `accept_launch_hooks` + `refresh_profile_hooks` (session_policy.py:873-895) for a local
    /// session open: a launch's `accept_hooks` consents to the profile's configured hooks
    /// (unless it bypasses user config), then the shared registry syncs with the live config.
    async fn open_hooks(&self, params: &Map<String, Value>) {
        let accept = params.get("accept_hooks").and_then(Value::as_bool) == Some(true)
            && params.get("ignore_user_config").and_then(Value::as_bool) != Some(true);
        let (hooks, home) = (self.hooks.clone(), self.home.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(cfg) = hermes_core::Config::load(&home) else {
                return;
            };
            if accept {
                hooks.accept_for_launch(&cfg);
            }
            hooks.sync_from_config(&cfg);
        })
        .await;
    }

    /// `session.steer` / `session.redirect`.
    pub fn correct(&self, live: &LiveSession, generation: i64, text: &str, redirect: bool) -> Rpc {
        let control = {
            let st = live.st.guard();
            if generation != st.generation {
                return Err(RpcError::refusal("stale_generation"));
            }
            st.control.clone().filter(|_| st.running)
        };
        let ack = |status: &str| json!({"status": status, "text": text, "execution_generation": generation, "authority_epoch": self.authority_epoch});
        match control {
            None => {
                let mut a = ack("rejected");
                a["delivered"] = json!(false);
                Ok(a)
            }
            Some(c) if redirect => Ok(ack(if c.redirect(text) {
                "redirected"
            } else {
                "rejected"
            })),
            Some(c) => Ok(ack(if c.steer(text) { "queued" } else { "rejected" })),
        }
    }

    /// Wait until `admission_id` is terminal; its `(outcome, result)`.
    pub async fn wait_settled(
        &self,
        live: &LiveSession,
        admission_id: &str,
    ) -> Option<(String, Value)> {
        loop {
            let notified = live.settled.notified();
            {
                let st = live.st.guard();
                let a = st.admissions.get(admission_id)?;
                if a.status == "terminal" {
                    return Some((
                        a.outcome.clone().unwrap_or_default(),
                        a.result.clone().unwrap_or(Value::Null),
                    ));
                }
            }
            notified.await;
        }
    }

    /// Retire a live session (its agent dropped; the stored row stays).
    pub fn close_session(&self, id: &str) -> bool {
        if let Some(o) = self.foreign(id) {
            return o.close_session(id);
        }
        let removed = self.sessions.guard().remove(id);
        if let Some(live) = &removed {
            let _ = self.interrupt(live, None, true, Some("gateway shutdown"));
        }
        removed.is_some()
    }

    /// Interrupt every running turn (shutdown).
    pub fn interrupt_all(&self, message: &str) {
        let all: Vec<_> = self.sessions.guard().values().cloned().collect();
        for live in all {
            let _ = self.interrupt(&live, None, true, Some(message));
        }
    }

    // ── canonical dispatch ──────────────────────────────────────────────────────────────

    fn live_for(
        &self,
        viewer: &Viewer,
        p: &Map<String, Value>,
        need_sub: bool,
    ) -> Result<Arc<LiveSession>, RpcError> {
        let sid = s(p, "session_id")
            .ok_or_else(|| RpcError::invalid_params(vec!["session_id: missing".into()]))?;
        let live = self
            .session(&sid)
            .ok_or_else(|| RpcError::refusal("not_found"))?;
        if need_sub && !viewer.subscribed(&sid) {
            return Err(RpcError::refusal("permission_denied"));
        }
        Ok(live)
    }

    fn require(&self, viewer: &Viewer, cap: &str) -> Result<(), RpcError> {
        if viewer.may(cap) {
            Ok(())
        } else {
            Err(RpcError::refusal("permission_denied"))
        }
    }

    /// `runtime.describe` result.
    pub fn describe(&self) -> Value {
        json!({"instance_id": self.instance_id, "profile_id": self.profile_id,
            "authority_epoch": self.authority_epoch, "capabilities": CAPABILITIES,
            "session_create": {"sources": CREATE_SOURCES, "parameters": CREATE_KEYS}, "skin": null})
    }

    /// Answer one canonical request for `viewer`.
    pub async fn dispatch(
        &self,
        viewer: &Arc<Viewer>,
        method: &str,
        params: &Map<String, Value>,
    ) -> Rpc {
        if let Some(p) = params.get("profile").and_then(Value::as_str)
            && !p.is_empty()
            && p != self.profile_id
        {
            return Err(RpcError::refusal("profile_mismatch"));
        }
        let control = self.require(viewer, "session:control");
        if let Some(r) = crate::maintenance::dispatch(self, method, params, control) {
            return r;
        }
        match method {
            "ping" => Ok(json!({"ok": true})),
            "runtime.describe" => Ok(self.describe()),
            "client.hello" => self.hello(viewer, params),
            "command.dispatch" => {
                let name = s(params, "name").unwrap_or_default();
                let name = name.trim_start_matches('/').to_string();
                let arg = s(params, "arg").unwrap_or_default();
                self.slash(viewer, params, &name, &arg).await
            }
            "slash.exec" => {
                let cmd = s(params, "command").unwrap_or_default();
                let cmd = cmd.trim().trim_start_matches('/');
                let (name, arg) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
                self.slash(viewer, params, &name.to_lowercase(), arg.trim())
                    .await
            }
            "session.compress" => {
                let live = self.live_for(viewer, params, false)?;
                self.compress_session(&live, s(params, "focus_topic")).await
            }
            "prompt.background" => {
                let live = self.live_for(viewer, params, true)?;
                let text = s(params, "text").ok_or_else(|| RpcError::refusal("invalid_params"))?;
                self.background(&live, &viewer.principal, &text)
            }
            "agents.list" => Ok(self.agents_list()),
            "prompt.btw" => {
                let live = self.live_for(viewer, params, true)?;
                self.btw(&live, &s(params, "text").unwrap_or_default())
                    .await
            }
            "session.branch" | "session.branch_whole" => {
                self.branch(viewer, params, method == "session.branch_whole")
            }
            "rollback.list" | "rollback.restore" | "rollback.diff" | "rollback.session_diff" => {
                self.rollback(viewer, method, params).await
            }
            "session.create" => {
                closed_keys(params, CREATE_KEYS, &[])?;
                self.require(viewer, "session:create")?;
                self.open_hooks(params).await;
                if params.get("checkpoints").is_some_and(|v| !v.is_boolean()) {
                    return Err(RpcError {
                        code: 4001,
                        message: "invalid_params".into(),
                        data: json!({"reason": "invalid_params", "field": "checkpoints", "detail": "must be a boolean"}),
                    });
                }
                let source = s(params, "source").unwrap_or_else(|| "cli".into());
                if !CREATE_SOURCES.contains(&source.as_str()) {
                    return Err(RpcError::invalid_params(vec![
                        "source: literal_error".into(),
                    ]));
                }
                let platform = if source == "gui" {
                    "desktop".to_string()
                } else {
                    source.clone()
                };
                let live = self.open_session(
                    None,
                    &source,
                    &platform,
                    s(params, "cwd"),
                    s(params, "model"),
                    s(params, "provider"),
                    s(params, "title"),
                    None,
                )?;
                // Launch policy (`CanonicalCreateParams`): `toolsets`, `skills` (rendered once
                // into the session's system prompt), `yolo` (session approval bypass).
                let toolsets: Option<Vec<String>> =
                    params.get("toolsets").and_then(Value::as_array).map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    });
                let skills: Vec<String> = params
                    .get("skills")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let skills_prompt = if skills.is_empty() {
                    None
                } else {
                    let (prompt, loaded, missing) =
                        crate::cron::build_preloaded_skills_prompt(&self.home, &skills);
                    if loaded.is_empty() {
                        self.close_session(&live.id);
                        let mut e = RpcError::refusal("skills_not_found");
                        e.message = format!("Skill(s) not found: {}", missing.join(", "));
                        return Err(e);
                    }
                    if !missing.is_empty() {
                        tracing::warn!(
                            "Skipping skill(s) not found: {}. Continuing with: {}.",
                            missing.join(", "),
                            loaded.join(", ")
                        );
                    }
                    Some(prompt)
                };
                let stored_id = {
                    let mut st = live.st.lock().unwrap_or_else(|e| e.into_inner());
                    st.launch_toolsets = toolsets;
                    st.skills_prompt = skills_prompt;
                    st.checkpoints =
                        params.get("checkpoints").and_then(Value::as_bool) == Some(true);
                    st.stored_id.clone()
                };
                if params.get("yolo").and_then(Value::as_bool) == Some(true) {
                    hermes_tools::approval::yolo::apply_launch_yolo(&stored_id);
                }
                let snap = self.attach(viewer, &live, false)?;
                self.fire_session_open(&live);
                Ok(snap)
            }
            "session.resume" => {
                closed_keys(params, RESUME_KEYS, &[])?;
                self.require(viewer, "session:read")?;
                self.open_hooks(params).await;
                let sid = match s(params, "session_id").filter(|x| !x.is_empty()) {
                    Some(id) => self.resolve_stored(&id)?,
                    None => self.latest_session(s(params, "latest").as_deref())?,
                };
                // methods_session.py:963: a fresh backend restores the row's persisted YOLO.
                if let Some(store) = &self.store
                    && let Ok(Some(row)) = store.get_session(&sid)
                {
                    let mc = hermes_state::sessions::parse_model_config(
                        row.get("model_config").and_then(Value::as_str),
                    );
                    let on = match mc.get("yolo_mode") {
                        Some(Value::Bool(b)) => *b,
                        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
                        Some(Value::String(s)) => !s.is_empty(),
                        Some(Value::Array(a)) => !a.is_empty(),
                        Some(Value::Object(o)) => !o.is_empty(),
                        _ => false,
                    };
                    hermes_tools::approval::yolo::restore_session_yolo(&sid, on);
                }
                let source = s(params, "source").unwrap_or_else(|| "cli".into());
                let live =
                    self.open_session(Some(&sid), &source, &source, None, None, None, None, None)?;
                let omit = params
                    .get("omit_messages")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let snap = self.attach(viewer, &live, omit)?;
                self.fire_session_open(&live);
                Ok(snap)
            }
            "session.list" => self.list(params),
            "session.info" => {
                closed_keys(params, &["session_id"], &["session_id"])?;
                let live = self.live_for(viewer, params, false)?;
                let st = live.st.guard();
                Ok(self.info_json(&st))
            }
            "session.detach" => {
                closed_keys(
                    params,
                    &["session_id", "subscription_id", "end_reason"],
                    &["session_id", "subscription_id"],
                )?;
                let sid = s(params, "session_id").unwrap_or_default();
                let sub = s(params, "subscription_id").unwrap_or_default();
                let detached = viewer.subs.guard().remove(&sub).is_some();
                if detached && let Some(live) = self.session(&sid) {
                    live.events.guard().subs.retain(|(_, id)| *id != sub);
                }
                Ok(json!({"session_id": sid, "subscription_id": sub, "detached": detached}))
            }
            "session.events.since" => {
                closed_keys(
                    params,
                    &["session_id", "last_sequence", "last_seen", "replay_epoch"],
                    &["session_id"],
                )?;
                self.require(viewer, "session:read")?;
                let live = self.live_for(viewer, params, false)?;
                let seq = params
                    .get("last_sequence")
                    .and_then(Value::as_u64)
                    .or_else(|| params.get("last_seen").and_then(Value::as_u64))
                    .unwrap_or(0);
                let since = self.events_since(
                    &live,
                    params.get("replay_epoch").and_then(Value::as_str),
                    seq,
                );
                if !viewer.subscribed(&live.id) {
                    self.subscribe(viewer, &live);
                }
                Ok(since)
            }
            "prompt.submit" => {
                closed_keys(params, SUBMIT_KEYS, &["session_id", "text"])?;
                self.require(viewer, "session:submit")?;
                let live = self.live_for(viewer, params, true)?;
                let text = s(params, "text").unwrap_or_default();
                let req = s(params, "submission_id")
                    .or_else(|| s(params, "input_id"))
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let api_text = s(params, "api_text");
                // Multimodal input (`/image`, `/paste`, `--image`): OpenAI content parts after
                // the text part.
                let content = match params.get("attachments").and_then(Value::as_array) {
                    Some(parts) if !parts.is_empty() => {
                        let mut all = vec![
                            json!({"type": "text", "text": api_text.as_deref().unwrap_or(&text)}),
                        ];
                        all.extend(parts.iter().cloned());
                        Some(Value::Array(all))
                    }
                    _ => api_text.map(Value::String),
                };
                self.submit(&live, &viewer.principal, &req, &text, content)
            }
            "prompt.receipt" => {
                closed_keys(
                    params,
                    &["session_id", "admission_id", "include_result"],
                    &["session_id", "admission_id"],
                )?;
                let live = self.live_for(viewer, params, false)?;
                let id = s(params, "admission_id").unwrap_or_default();
                let st = live.st.guard();
                let a = st
                    .admissions
                    .get(&id)
                    .ok_or_else(|| RpcError::refusal("not_found"))?;
                let mut r = self.receipt_json(a);
                if params.get("include_result").and_then(Value::as_bool) == Some(true)
                    && a.status == "terminal"
                {
                    r["result"] = a.result.clone().unwrap_or(Value::Null);
                }
                Ok(r)
            }
            "prompt.cancel" => {
                closed_keys(
                    params,
                    &["session_id", "admission_id"],
                    &["session_id", "admission_id"],
                )?;
                self.require(viewer, "session:control")?;
                let live = self.live_for(viewer, params, false)?;
                let id = s(params, "admission_id").unwrap_or_default();
                let (queued, current) = {
                    let mut st = live.st.guard();
                    if !st.admissions.contains_key(&id) {
                        return Err(RpcError::refusal("not_found"));
                    }
                    let before = st.queue.len();
                    st.queue.retain(|q| *q != id);
                    (
                        before != st.queue.len(),
                        st.current.as_deref() == Some(id.as_str()),
                    )
                };
                if queued {
                    self.settle(&live, &id, "terminal", Some("cancelled"));
                } else if current {
                    self.interrupt(&live, None, false, None)?;
                }
                let st = live.st.guard();
                Ok(self.receipt_json(&st.admissions[&id]))
            }
            "prompt.resolve_unknown" => {
                closed_keys(
                    params,
                    &["session_id", "admission_id", "execution_generation"],
                    &["session_id", "admission_id", "execution_generation"],
                )?;
                self.require(viewer, "session:control")?;
                self.resolve_unknown(params)
            }
            "prompt.resume_queue" => {
                closed_keys(params, &["session_id"], &["session_id"])?;
                let live = self.live_for(viewer, params, true)?;
                let spawn = {
                    let mut st = live.st.guard();
                    st.held = false;
                    !st.queue.is_empty() && !std::mem::replace(&mut st.worker, true)
                };
                if spawn {
                    tokio::spawn(self.this().worker(live.clone()));
                }
                Ok(self.handle_json(&live))
            }
            "session.interrupt" => {
                closed_keys(
                    params,
                    &["session_id", "execution_generation", "hold_queue"],
                    &["session_id", "execution_generation"],
                )?;
                self.require(viewer, "session:control")?;
                let live = self.live_for(viewer, params, false)?;
                let g = params.get("execution_generation").and_then(Value::as_i64);
                let hold = params
                    .get("hold_queue")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.interrupt(&live, g, hold, None)?;
                Ok(self.handle_json(&live))
            }
            "session.steer" | "session.redirect" => {
                closed_keys(
                    params,
                    &["session_id", "execution_generation", "text"],
                    &["session_id", "execution_generation", "text"],
                )?;
                self.require(viewer, "session:control")?;
                let live = self.live_for(viewer, params, false)?;
                let g = params
                    .get("execution_generation")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                self.correct(
                    &live,
                    g,
                    &s(params, "text").unwrap_or_default(),
                    method == "session.redirect",
                )
            }
            "approval.respond" | "clarify.respond" => {
                let (kind, field) = if method == "approval.respond" {
                    ("approval", "choice")
                } else {
                    ("clarify", "answer")
                };
                closed_keys(
                    params,
                    &["session_id", "execution_generation", "prompt_id", field],
                    &["session_id", "prompt_id", field],
                )?;
                self.require(
                    viewer,
                    if kind == "approval" {
                        "session:approve"
                    } else {
                        "session:respond"
                    },
                )?;
                let live = self.live_for(viewer, params, false)?;
                let answer = s(params, field).ok_or_else(|| RpcError::refusal("invalid_params"))?;
                self.respond(
                    &live,
                    &s(params, "prompt_id").unwrap_or_default(),
                    kind,
                    &answer,
                )
            }
            "session.mutate" => {
                closed_keys(
                    params,
                    &[
                        "session_id",
                        "request_id",
                        "expected_revision",
                        "operation",
                        "payload",
                        "expected_generation",
                    ],
                    &[
                        "session_id",
                        "request_id",
                        "expected_revision",
                        "operation",
                        "payload",
                    ],
                )?;
                self.require(viewer, "session:control")?;
                self.mutate(params)
            }
            _ => Err(RpcError::unknown_method(method)),
        }
    }

    fn hello(&self, viewer: &Arc<Viewer>, p: &Map<String, Value>) -> Rpc {
        let mut replays = Vec::new();
        if let Some(w) = p.get("watermarks").and_then(Value::as_object) {
            for (sid, seq) in w.iter().take(256) {
                let epoch = p
                    .get("session_epochs")
                    .and_then(|e| e.get(sid))
                    .and_then(Value::as_str);
                let mut r = match self.session(sid) {
                    Some(live) => {
                        if !viewer.subscribed(sid) {
                            self.subscribe(viewer, &live);
                        }
                        self.events_since(&live, epoch, seq.as_u64().unwrap_or(0))
                    }
                    None => {
                        json!({"events": [], "latest_seq": 0, "last_sequence": 0, "epoch": "", "replay_epoch": "",
                        "truncated": true, "snapshot_required": true, "count": 0, "error": "not_found"})
                    }
                };
                r["session_id"] = json!(sid);
                replays.push(r);
            }
        }
        Ok(
            json!({"capabilities_result": {"ok": true}, "skin_etag": "", "per_session_replay": replays, "open_requests": []}),
        )
    }

    fn resolve_stored(&self, id_or_prefix: &str) -> Result<String, RpcError> {
        if self.session(id_or_prefix).is_some() {
            return Ok(id_or_prefix.to_string());
        }
        let Some(store) = &self.store else {
            return Err(RpcError::refusal("not_found"));
        };
        store
            .resolve_session_id(id_or_prefix)
            .map_err(storage_err)?
            .ok_or_else(|| RpcError::refusal("not_found"))
    }

    fn latest_session(&self, family: Option<&str>) -> Result<String, RpcError> {
        let Some(store) = &self.store else {
            return Err(RpcError::refusal("not_found"));
        };
        let mut o = hermes_state::ListOptions {
            limit: 1,
            ..Default::default()
        };
        if let Some(f) = family {
            o.sources = vec![f.to_string()];
        }
        let rows = store.list_sessions_rich(&o).map_err(storage_err)?;
        rows.first()
            .and_then(|r| s(r, "id"))
            .ok_or_else(|| RpcError::refusal("not_found"))
    }

    fn list(&self, p: &Map<String, Value>) -> Rpc {
        closed_keys(
            p,
            &[
                "scope",
                "limit",
                "title",
                "include_hidden",
                "workspace",
                "picker",
                "query",
                "cursor",
            ],
            &[],
        )?;
        let scope = s(p, "scope").unwrap_or_else(|| "live".into());
        let limit = p
            .get("limit")
            .and_then(Value::as_i64)
            .unwrap_or(200)
            .clamp(1, 1000);
        if scope == "live" {
            let all: Vec<_> = self.sessions.guard().values().cloned().collect();
            let rows: Vec<Value> = all
                .iter()
                .take(limit as usize)
                .map(|l| {
                    let st = l.st.guard();
                    json!({"session_id": l.id, "id": st.stored_id, "title": st.title.clone().unwrap_or_default(),
                        "source": st.source, "started_at": st.started_at, "message_count": 0,
                        "running": st.running, "model": st.model})
                })
                .collect();
            return Ok(json!({"sessions": rows, "scope": "live"}));
        }
        let Some(store) = &self.store else {
            return Ok(json!({"sessions": [], "scope": "stored", "next_cursor": null}));
        };
        let offset = s(p, "cursor")
            .and_then(|c| c.parse::<i64>().ok())
            .unwrap_or(0);
        let o = hermes_state::ListOptions {
            limit: limit + 1,
            offset,
            ..Default::default()
        };
        let mut rows = store.list_sessions_rich(&o).map_err(storage_err)?;
        let query = s(p, "query").map(|q| q.to_lowercase());
        if let Some(q) = &query {
            rows.retain(|r| {
                s(r, "title").is_some_and(|t| t.to_lowercase().contains(q))
                    || s(r, "id").is_some_and(|i| i.contains(q.as_str()))
            });
        }
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        let out: Vec<Value> = rows
            .iter()
            .map(|r| {
                let id = s(r, "id").unwrap_or_default();
                let running = self.session(&id).is_some_and(|l| l.st.guard().running);
                json!({"session_id": id, "id": id, "title": s(r, "title").unwrap_or_default(), "source": r.get("source"),
                    "started_at": r.get("started_at"), "message_count": r.get("message_count").and_then(Value::as_i64).unwrap_or(0),
                    "running": running, "model": r.get("model"), "preview": r.get("preview")})
            })
            .collect();
        Ok(
            json!({"sessions": out, "scope": "stored", "next_cursor": if more { json!((offset + limit).to_string()) } else { Value::Null }}),
        )
    }

    fn resolve_unknown(&self, p: &Map<String, Value>) -> Rpc {
        let id = s(p, "admission_id").unwrap_or_default();
        let generation = p.get("execution_generation").and_then(Value::as_i64);
        let Some(store) = &self.store else {
            return Err(RpcError::refusal("not_found"));
        };
        let (aid, g) = (id.clone(), generation);
        let row = store
            .write(move |c| {
                type Row = (String, Option<i64>, String, i64, Option<String>);
                let row: Option<Row> = c
                    .query_row(
                        "SELECT status,generation,target_session_id,seq,outcome FROM session_admissions WHERE admission_id=?1",
                        [&aid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .ok();
                let Some((status, gen_, sid, seq, outcome)) = row else { return Ok(None) };
                if status == "terminal" && gen_ == g && outcome.as_deref() == Some("interrupted") {
                    return Ok(Some((sid, seq, gen_, true)));
                }
                if status != "unknown" || gen_ != g {
                    return Ok(Some((sid, seq, gen_, false)));
                }
                c.execute("UPDATE session_admissions SET status='terminal',outcome='interrupted' WHERE admission_id=?1", [&aid])?;
                Ok(Some((sid, seq, gen_, true)))
            })
            .map_err(storage_err)?;
        match row {
            None => Err(RpcError::refusal("not_found")),
            Some((_, _, _, false)) => Err(RpcError::refusal("stale_generation")),
            Some((sid, seq, g, true)) => Ok(
                json!({"admission_id": id, "ref": {"profile_id": self.profile_id, "session_id": sid},
                "sequence": seq, "status": "terminal", "outcome": "interrupted",
                "authority_epoch": self.authority_epoch, "execution_generation": g}),
            ),
        }
    }

    fn mutate(&self, p: &Map<String, Value>) -> Rpc {
        let sid = s(p, "session_id").unwrap_or_default();
        let op = s(p, "operation").unwrap_or_default();
        let payload = p
            .get("payload")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let expected = p
            .get("expected_revision")
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        let live = self.session(&sid);
        if let Some(l) = &live {
            let st = l.st.guard();
            if st.revision != expected {
                return Err(RpcError::refusal("stale_revision"));
            }
            if matches!(op.as_str(), "delete" | "rewind" | "reset") && st.running {
                return Err(RpcError::refusal("session_busy"));
            }
        }
        let store = self.store.as_ref().ok_or_else(RpcError::storage)?;
        let stored = live
            .as_ref()
            .map_or(sid.clone(), |l| l.st.guard().stored_id.clone());
        let mut result = json!({"session_id": sid, "operation": op});
        match op.as_str() {
            "rename" | "title" => {
                let title = s(&payload, "title");
                store
                    .set_session_title(&stored, title.as_deref())
                    .map_err(|e| match e {
                        hermes_state::Error::Invalid(m) => RpcError {
                            code: 4001,
                            message: "invalid_params".into(),
                            data: json!({"reason": "invalid_params", "detail": m}),
                        },
                        e => storage_err(e),
                    })?;
                if let Some(l) = &live {
                    l.st.guard().title = title.clone();
                    self.publish(
                        l,
                        "session.title",
                        json!({"session_id": sid, "title": title}),
                    );
                }
                result["title"] = json!(title);
            }
            "archive" => {
                let on = payload
                    .get("archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                store
                    .set_session_archived(&stored, on)
                    .map_err(storage_err)?;
                result["archived"] = json!(on);
            }
            "pin" | "sidebar" => {
                let on = payload
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                store.set_session_pinned(&stored, on).map_err(storage_err)?;
                result["pinned"] = json!(on);
            }
            "delete" => {
                self.close_session(&sid);
                store.delete_session(&stored, true).map_err(storage_err)?;
                result["deleted"] = json!(true);
            }
            "rewind" => {
                let n = payload
                    .get("turns")
                    .or(payload.get("n"))
                    .and_then(Value::as_u64)
                    .unwrap_or(1) as usize;
                let removed = store.rewind_user_turns(&stored, n).map_err(storage_err)?;
                result["rewound"] = json!(removed);
            }
            "model" => {
                if let Some(l) = &live {
                    let mut st = l.st.guard();
                    st.model = s(&payload, "model");
                    if let Some(pv) = s(&payload, "provider") {
                        st.provider = Some(pv);
                    }
                    drop(st);
                    // The next turn rebuilds the agent with the new route.
                    if let Ok(mut a) = l.agent.try_lock() {
                        *a = None;
                    }
                }
                result["model"] = payload.get("model").cloned().unwrap_or(Value::Null);
            }
            _ => return Err(RpcError::refusal("unsupported_mutation")),
        }
        if let Some(l) = &live {
            let mut st = l.st.guard();
            st.revision += 1;
            result["revision"] = json!(st.revision);
        }
        Ok(result)
    }
}

const CREATE_KEYS: &[&str] = &[
    "request_id",
    "source",
    "cwd",
    "row_cwd",
    "project_id",
    "model",
    "provider",
    "base_url",
    "api_key",
    "toolsets",
    "reasoning",
    "max_turns",
    "ignore_rules",
    "yolo",
    "safe_mode",
    "ignore_user_config",
    "skills",
    "checkpoints",
    "accept_hooks",
    "pass_session_id",
    "editor",
    "title",
    "hidden",
    "follow_profile_config",
    "service_tier",
    "cwd_explicit",
    "run_budget",
    "verbose",
    "client_env",
    "client",
];
const RESUME_KEYS: &[&str] = &[
    "session_id",
    "title",
    "latest",
    "workspace",
    "source",
    "editor",
    "api_key",
    "defer_history",
    "omit_messages",
    "cols",
    "display_projection",
];
const SUBMIT_KEYS: &[&str] = &[
    "session_id",
    "text",
    "submission_id",
    "input_id",
    "queued",
    "attachments",
    "finite",
    "unattended",
    "hermes_launched",
    "surface",
    "voice_context",
    "interrupted",
    "voice_turn",
    "display_kind",
    "title_preview",
    "turn_author",
    "api_text",
    "model_override",
    "clarify_batch",
];

/// Project a stored message row into a `TranscriptMessage`.
pub fn project_message(row: &hermes_state::Record) -> Value {
    let role = s(row, "role").unwrap_or_default();
    let content = row.get("content").cloned().unwrap_or(Value::Null);
    let text = match &content {
        Value::String(t) => Some(t.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    };
    let mut m = json!({"role": role, "text": text, "timestamp": row.get("timestamp"), "row_id": row.get("id")});
    if role == "tool" {
        m["content"] = content;
        m["tool_call_id"] = row.get("tool_call_id").cloned().unwrap_or(Value::Null);
        m["name"] = row.get("tool_name").cloned().unwrap_or(Value::Null);
    }
    if let Some(r) = row.get("reasoning").filter(|v| !v.is_null()) {
        m["reasoning"] = r.clone();
    }
    if let Some(tc) = row.get("tool_calls").filter(|v| !v.is_null()) {
        m["tool_calls"] = tc.clone();
    }
    m
}

/// Per-turn overrides for [`Authority::submit_with`].
#[derive(Clone, Default, PartialEq)]
pub struct TurnOverrides {
    /// Appended to the system prompt for this turn's API calls only (never persisted).
    pub ephemeral_system_prompt: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    /// Never logged or persisted.
    pub api_key: Option<String>,
}

impl std::fmt::Debug for TurnOverrides {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnOverrides")
            .field(
                "ephemeral_system_prompt",
                &self.ephemeral_system_prompt.as_ref().map(|_| "<set>"),
            )
            .field("model", &self.model)
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}
