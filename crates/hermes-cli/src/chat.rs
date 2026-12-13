//! The CLI as a client of the profile's owner (upstream `cli_init_mixin.py::_ensure_gateway_session`,
//! `GatewayAgent`): connect (starting an on-demand owner), open or resume a session, submit a turn
//! and follow its events until `message.complete`.

use crate::launch::Launch;
use hermes_gateway::client::{self, ClientError, GatewayClient};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

/// Headless clarify answer for `-q` (`_single_query_clarify_callback` notice).
pub const SINGLE_QUERY_CLARIFY: &str = "single-query mode: no user available to answer. Pick the best choices using your own judgment, or make the most reasonable assumption you can, and continue.";

/// A connected chat session.
pub struct Chat {
    pub client: GatewayClient,
    pub session_id: String,
    pub home: PathBuf,
    /// Last snapshot from `session.create` / `session.resume`.
    pub snapshot: Value,
    /// `--api-key`: re-supplied on resume (an owner restart revoked the launch key).
    pub api_key: Option<String>,
}

/// Connect to (or start) the owner of `home`.
pub async fn connect(home: &Path) -> Result<GatewayClient, ClientError> {
    client::connect(home, true).await
}

/// `session.create` parameters from launch flags.
pub fn create_params(launch: &Launch, cwd: Option<&Path>) -> Value {
    let mut p = Map::new();
    p.insert("source".into(), json!("cli"));
    if let Some(cwd) = cwd {
        p.insert("cwd".into(), json!(cwd.display().to_string()));
    }
    if let Some(m) = &launch.model {
        p.insert("model".into(), json!(m));
    }
    if let Some(pr) = &launch.provider {
        p.insert("provider".into(), json!(pr));
    }
    if !launch.toolsets.is_empty() {
        p.insert("toolsets".into(), json!(launch.toolsets));
    }
    if !launch.skills.is_empty() {
        p.insert("skills".into(), json!(launch.skills));
    }
    if launch.yolo {
        p.insert("yolo".into(), json!(true));
    }
    for (k, v) in &launch.policy {
        p.insert(k.clone(), v.clone());
    }
    Value::Object(p)
}

impl Chat {
    /// Open a new session or resume `launch.resume` (`latest` = most recent CLI session).
    pub async fn open(home: &Path, launch: &Launch) -> Result<Chat, ClientError> {
        let mut chat = Chat {
            client: connect(home).await?,
            session_id: String::new(),
            home: home.to_path_buf(),
            snapshot: Value::Null,
            api_key: launch
                .policy
                .get("api_key")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        match launch.resume.as_deref() {
            Some("latest") => {
                let mut p = json!({"latest": "cli", "source": "cli"});
                if let Some(k) = &chat.api_key {
                    p["api_key"] = json!(k);
                }
                let s = chat.client.rpc("session.resume", p).await?;
                chat.adopt(s);
            }
            Some(id) => chat.resume(id).await?,
            None => chat.new_session(launch, None).await?,
        }
        Ok(chat)
    }

    fn adopt(&mut self, snapshot: Value) {
        self.session_id = snapshot["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        self.snapshot = snapshot;
    }

    /// Start a fresh session on the same connection (`/new`).
    pub async fn new_session(
        &mut self,
        launch: &Launch,
        title: Option<&str>,
    ) -> Result<(), ClientError> {
        let cwd = std::env::current_dir().ok();
        let mut p = create_params(launch, cwd.as_deref());
        if let Some(t) = title {
            p["title"] = json!(t);
        }
        let s = self.client.rpc("session.create", p).await?;
        self.adopt(s);
        Ok(())
    }

    /// Switch to a stored session (`/resume`).
    pub async fn resume(&mut self, id: &str) -> Result<(), ClientError> {
        let id = resolve_resume_target(&self.home, id).unwrap_or_else(|| id.to_string());
        let mut p = json!({"session_id": id, "source": "cli"});
        if let Some(k) = &self.api_key {
            p["api_key"] = json!(k);
        }
        let s = self.client.rpc("session.resume", p).await?;
        self.adopt(s);
        Ok(())
    }

    async fn interrupt(&self, generation: &Value) {
        let _ = self
            .client
            .rpc(
                "session.interrupt",
                json!({"session_id": self.session_id, "execution_generation": generation}),
            )
            .await;
    }

    /// Submit `text` (with image content parts as `attachments`) and follow the turn to its end.
    pub async fn turn(
        &mut self,
        text: &str,
        attachments: Vec<Value>,
        ui: &mut dyn TurnUi,
    ) -> Result<TurnEnd, ClientError> {
        self.turn_with_input(text, attachments, ui, None).await
    }

    async fn submit(&self, text: &str, attachments: Vec<Value>) -> Result<String, ClientError> {
        let mut params = json!({"session_id": self.session_id, "text": text,
            "submission_id": uuid::Uuid::new_v4().to_string()});
        if !attachments.is_empty() {
            params["attachments"] = Value::Array(attachments);
        }
        let receipt = self.client.rpc("prompt.submit", params).await?;
        Ok(receipt["admission_id"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    /// [`Chat::turn`] that also takes lines typed while it runs (`display.busy_input_mode`):
    /// `interrupt` stops the running turn and sends the line next, `queue` sends it after,
    /// `steer` injects it after the next tool call. Follows every admission it submitted and
    /// returns the last one's end.
    pub async fn turn_with_input(
        &mut self,
        text: &str,
        attachments: Vec<Value>,
        ui: &mut dyn TurnUi,
        input: Option<BusyInput>,
    ) -> Result<TurnEnd, ClientError> {
        let mut pending = vec![self.submit(text, attachments).await?];
        let mut generation = Value::Null;
        let mut interrupted = false;
        loop {
            let line = async {
                match &input {
                    Some(b) => b.rx.lock().await.recv().await,
                    None => std::future::pending().await,
                }
            };
            let ev = tokio::select! {
                ev = self.client.next_event() => ev.ok_or(ClientError::Disconnected)?,
                Some(line) = line => {
                    let mode = input.as_ref().map_or(BusyMode::Queue, |b| b.mode);
                    match busy_action(&line, mode) {
                        BusyAction::Interrupt(t) => {
                            pending.push(self.submit(&t, Vec::new()).await?);
                            self.interrupt(&generation).await;
                            ui.notice("⚡ Interrupting — your message runs next.");
                        }
                        BusyAction::Queue(t) => {
                            pending.push(self.submit(&t, Vec::new()).await?);
                            ui.notice(&format!("Queued: {t}"));
                        }
                        BusyAction::Steer(t) => {
                            let r = self.client.rpc("session.steer", json!({"session_id": self.session_id,
                                "execution_generation": generation, "text": t})).await;
                            ui.notice(if r.is_ok() { "↪ Steering the running turn." } else { "Steer failed; the turn may be finishing." });
                        }
                        BusyAction::Stop => {
                            self.interrupt(&generation).await;
                            ui.notice("Interrupted.");
                        }
                        BusyAction::Reject(cmd) => ui.notice(&format!(
                            "⏳ Agent is running — /{cmd} can't run mid-turn. Use /stop first, or wait for it to finish."
                        )),
                        BusyAction::Ignore => {}
                    }
                    continue;
                }
                _ = tokio::signal::ctrl_c(), if !interrupted => {
                    interrupted = true;
                    self.interrupt(&generation).await;
                    ui.notice("Interrupted.");
                    continue;
                }
            };
            if ev["session_id"]
                .as_str()
                .is_some_and(|s| s != self.session_id)
            {
                continue;
            }
            if let Some(g) = ev.get("execution_generation").filter(|g| !g.is_null()) {
                generation = g.clone();
            }
            let ty = ev["type"].as_str().unwrap_or("");
            let payload = &ev["payload"];
            match ty {
                "approval.request" => {
                    let choice = ui.approval(payload).await;
                    let _ = self
                        .client
                        .rpc(
                            "approval.respond",
                            json!({"session_id": self.session_id, "prompt_id": payload["prompt_id"], "choice": choice}),
                        )
                        .await;
                }
                "clarify.request" => {
                    let answer = ui.clarify(payload).await;
                    let _ = self
                        .client
                        .rpc(
                            "clarify.respond",
                            json!({"session_id": self.session_id, "prompt_id": payload["prompt_id"], "answer": answer}),
                        )
                        .await;
                }
                "message.complete" => {
                    ui.event(ty, payload);
                    let id = ev["admission_id"].as_str().unwrap_or("");
                    if id.is_empty() {
                        pending.remove(0);
                    } else if pending.iter().any(|a| a == id) {
                        pending.retain(|a| a != id);
                    } else {
                        continue; // another client's turn in this session
                    }
                    if pending.is_empty() {
                        return Ok(TurnEnd::from_payload(payload));
                    }
                    interrupted = false;
                }
                _ => ui.event(ty, payload),
            }
        }
    }
}

/// `display.busy_input_mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusyMode {
    Interrupt,
    Queue,
    Steer,
}

impl BusyMode {
    /// Config value → mode (unknown → `interrupt`, upstream's default).
    pub fn parse(s: Option<&str>) -> BusyMode {
        match s {
            Some("queue") => BusyMode::Queue,
            Some("steer") => BusyMode::Steer,
            _ => BusyMode::Interrupt,
        }
    }
}

/// Lines typed while a turn runs.
#[derive(Clone)]
pub struct BusyInput {
    pub rx: std::sync::Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>>,
    pub mode: BusyMode,
}

/// What a line typed mid-turn does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusyAction {
    Interrupt(String),
    Queue(String),
    Steer(String),
    Stop,
    /// A command that cannot run mid-turn (`busy_policy: reject`).
    Reject(String),
    Ignore,
}

/// Route a mid-turn line: busy-dispatch slash commands (`/stop`, `/steer`, `/queue`) by name,
/// everything else by `mode`.
pub fn busy_action(line: &str, mode: BusyMode) -> BusyAction {
    let line = line.trim();
    if line.is_empty() {
        return BusyAction::Ignore;
    }
    if let Some(rest) = line.strip_prefix('/') {
        let (cmd, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let args = args.trim().to_string();
        return match crate::slash::resolve(cmd).map(|c| c.name) {
            Some("stop") => BusyAction::Stop,
            Some("steer") if !args.is_empty() => BusyAction::Steer(args),
            Some("queue") if !args.is_empty() => BusyAction::Queue(args),
            _ => BusyAction::Reject(crate::slash::normalize(cmd)),
        };
    }
    match mode {
        BusyMode::Interrupt => BusyAction::Interrupt(line.to_string()),
        BusyMode::Queue => BusyAction::Queue(line.to_string()),
        BusyMode::Steer => BusyAction::Steer(line.to_string()),
    }
}

/// How a turn ended.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnEnd {
    pub text: String,
    pub status: String,
    pub error: Option<String>,
    pub failure_reason: Option<String>,
    pub partial: bool,
}

impl TurnEnd {
    pub fn from_payload(p: &Value) -> Self {
        TurnEnd {
            text: p["text"].as_str().unwrap_or_default().to_string(),
            status: p["status"].as_str().unwrap_or("complete").to_string(),
            error: p["error"].as_str().map(str::to_string),
            failure_reason: p["failure_reason"].as_str().map(str::to_string),
            partial: p["partial"].as_bool().unwrap_or(false),
        }
    }

    /// `turn_exit_code` (non-Kanban): 0 completed, 130 interrupted, 1 failed or partial.
    pub fn exit_code(&self) -> i32 {
        match self.status.as_str() {
            "interrupted" => 130,
            "failed" | "error" => 1,
            _ if self.partial || self.error.is_some() => 1,
            _ => 0,
        }
    }
}

/// What a surface does with a running turn.
pub trait TurnUi: Send {
    /// A streamed event (`message.delta`, `tool.start`, …).
    fn event(&mut self, ty: &str, payload: &Value);
    /// A local notice line.
    fn notice(&mut self, text: &str);
    /// Answer an approval request with one of `payload.choices`.
    fn approval<'a>(&'a mut self, payload: &'a Value) -> futures::future::BoxFuture<'a, String>;
    /// Answer a clarify question.
    fn clarify<'a>(&'a mut self, payload: &'a Value) -> futures::future::BoxFuture<'a, String>;
}

/// A session id, unique id prefix or title (`-c <name>`, `--resume`), read from `state.db`.
pub fn resolve_resume_target(home: &Path, target: &str) -> Option<String> {
    let store = crate::db::open_ro(home)?;
    if let Ok(Some(id)) = store.resolve_session_id(target) {
        return Some(id);
    }
    store.resolve_session_by_title(target).ok().flatten()
}

/// The `--continue` target: a title, else the most recent CLI session.
pub fn continue_target(home: &Path, name: Option<&str>) -> Option<String> {
    match name {
        Some(n) => resolve_resume_target(home, n),
        None => Some("latest".into()),
    }
}

/// `_print_exit_summary` text (after the session ends): goodbye for an empty session, else the
/// resume hint, session id, title, duration and message counts.
pub fn exit_summary(home: &Path, session_id: &str, started: std::time::Instant) -> String {
    use crate::text::t;
    let msgs = crate::db::conversation(home, session_id);
    if msgs.is_empty() {
        let config = hermes_core::Config::load(home).unwrap_or_default();
        return crate::skin::Skin::load(home, &crate::skin::configured_name(&config.tree))
            .goodbye();
    }
    let role = |m: &hermes_state::Record, r: &str| m.get("role").and_then(Value::as_str) == Some(r);
    let user = msgs.iter().filter(|m| role(m, "user")).count();
    let tools = msgs
        .iter()
        .filter(|m| role(m, "tool") || m.get("tool_calls").is_some_and(|v| !v.is_null()))
        .count();
    let secs = started.elapsed().as_secs();
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    let mut dur = t("cli.shared.duration_s", &[("seconds", &s.to_string())]);
    if h > 0 {
        dur = t(
            "cli.shared.duration_hm_rest",
            &[
                ("hours", &h.to_string()),
                ("minutes", &m.to_string()),
                ("rest", &dur),
            ],
        );
    } else if m > 0 {
        dur = t(
            "cli.shared.duration_m_rest",
            &[("minutes", &m.to_string()), ("rest", &dur)],
        );
    }
    let title =
        crate::db::open_ro(home).and_then(|s| s.get_session_title(session_id).ok().flatten());
    let profile = hermes_gateway::service::profile_name_from_home(
        home,
        &hermes_core::home::Resolver::process().default_root(),
    )
    .filter(|p| p != "default" && p != "custom")
    .map(|p| format!(" -p {p}"))
    .unwrap_or_default();
    let mut out = vec![
        t("cli.session.exit_resume_hint", &[]),
        format!("  hermes-rs --resume {session_id}{profile}"),
    ];
    if let Some(tt) = &title {
        out.push(format!("  hermes-rs -c \"{tt}\"{profile}"));
    }
    out.push(String::new());
    out.push(t(
        "cli.session.exit_label_session",
        &[("session_id", session_id)],
    ));
    if let Some(tt) = &title {
        out.push(t("cli.session.exit_label_title", &[("title", tt)]));
    }
    out.push(t("cli.session.exit_label_duration", &[("duration", &dur)]));
    out.push(t(
        "cli.session.exit_label_messages",
        &[
            ("count", &msgs.len().to_string()),
            ("user", &user.to_string()),
            ("tool_calls", &tools.to_string()),
        ],
    ));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_turn_exit_code() {
        let end = |p: Value| TurnEnd::from_payload(&p).exit_code();
        assert_eq!(end(json!({"text": "x", "status": "complete"})), 0);
        assert_eq!(end(json!({"status": "interrupted"})), 130);
        assert_eq!(end(json!({"status": "failed", "error": "boom"})), 1);
        assert_eq!(end(json!({"status": "complete", "partial": true})), 1);
    }

    #[test]
    fn busy_lines_follow_mode_and_commands() {
        assert_eq!(
            busy_action("hi", BusyMode::Queue),
            BusyAction::Queue("hi".into())
        );
        assert_eq!(
            busy_action("hi", BusyMode::Steer),
            BusyAction::Steer("hi".into())
        );
        assert_eq!(
            busy_action("hi", BusyMode::Interrupt),
            BusyAction::Interrupt("hi".into())
        );
        assert_eq!(busy_action("/stop", BusyMode::Queue), BusyAction::Stop);
        assert_eq!(
            busy_action("/s go left", BusyMode::Queue),
            BusyAction::Steer("go left".into())
        );
        assert_eq!(
            busy_action("/q later", BusyMode::Steer),
            BusyAction::Queue("later".into())
        );
        assert_eq!(
            busy_action("/model x", BusyMode::Queue),
            BusyAction::Reject("model".into())
        );
        assert_eq!(busy_action("  ", BusyMode::Queue), BusyAction::Ignore);
        assert_eq!(BusyMode::parse(Some("steer")), BusyMode::Steer);
        assert_eq!(BusyMode::parse(None), BusyMode::Interrupt);
    }

    #[test]
    fn create_params_carry_launch_overrides() {
        let l = Launch {
            model: Some("m".into()),
            provider: Some("custom".into()),
            toolsets: vec!["web".into()],
            yolo: true,
            policy: json!({"reasoning": "high", "max_turns": 0, "base_url": "http://h/v1",
                "api_key": "k", "safe_mode": true, "ignore_rules": true, "ignore_user_config": true,
                "checkpoints": true, "accept_hooks": true, "pass_session_id": true})
            .as_object()
            .cloned()
            .unwrap(),
            ..Default::default()
        };
        let p = create_params(&l, Some(Path::new("/w")));
        assert_eq!(
            p,
            json!({"source": "cli", "cwd": "/w", "model": "m", "provider": "custom", "toolsets": ["web"], "yolo": true,
                "reasoning": "high", "max_turns": 0, "base_url": "http://h/v1", "api_key": "k",
                "safe_mode": true, "ignore_rules": true, "ignore_user_config": true,
                "checkpoints": true, "accept_hooks": true, "pass_session_id": true})
        );
    }
}
