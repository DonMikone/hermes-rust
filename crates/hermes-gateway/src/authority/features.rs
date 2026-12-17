//! Owner-side session features behind slash commands: `/rollback` + `/diff session`
//! (`rollback.*`, `gateway/session_tui_ops.py::rollback`), `/branch` (`session.branch`,
//! `session.branch_whole`), `/btw` (`prompt.btw`), `/goal` and `/loop` (`command.dispatch`,
//! `tui_gateway/methods_tools.py::_cmd_goal`/`_cmd_loop`, the post-turn judge and the loop
//! wakeup ticker), `/review`, `/bundles` + `/<bundle>`, `/autoprune` (`methods_slash.py`).

use super::{Authority, LiveSession, Rpc, RpcError, Viewer, s, storage_err};
use crate::Guard;
use hermes_agent::goals::{self, GoalEnv, GoalManager};
use hermes_agent::loops::{self, LoopConfig, LoopManager};
use hermes_tools::checkpoint::{CheckpointManager, resolve_checkpoint_ref};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

/// Bytes one `/diff session` frame may carry (`_SESSION_DIFF_BYTES`).
const SESSION_DIFF_BYTES: usize = 4 * 1024 * 1024;
/// How long a branch idempotency key answers the same child (`_IDEMPOTENCY_KEY_TTL`).
const IDEMPOTENCY_KEY_TTL: f64 = 300.0;
/// How often the owner looks for due `/loop` wakeups on live sessions.
const LOOP_TICK: Duration = Duration::from_secs(1);

/// `idempotency_key` → (child session id, last use).
static BRANCH_KEYS: LazyLock<Mutex<HashMap<String, (String, f64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn rpc_err(code: i64, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
        data: Value::Null,
    }
}

fn exec(output: impl Into<String>) -> Rpc {
    Ok(json!({"type": "exec", "output": output.into()}))
}

/// `_wire_bytes`: the JSON-escaped UTF-8 size of `text` inside a frame.
fn wire_bytes(text: &str) -> usize {
    serde_json::to_string(text).map_or(0, |j| j.len().saturating_sub(2))
}

/// `_fit_frame`: the longest whole-line prefix of `text` whose wire size fits `budget`.
fn fit_frame(text: &str, budget: usize) -> String {
    if wire_bytes(text) <= budget {
        return text.to_string();
    }
    let mut used = 0;
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        used += wire_bytes(line);
        if used > budget {
            break;
        }
        out.push_str(line);
    }
    out
}

impl Authority {
    fn session_cwd(&self, live: &LiveSession) -> PathBuf {
        live.st
            .guard()
            .cwd
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
    }

    /// The session's checkpoint policy: config, with `session.create {checkpoints: true}` on top.
    fn checkpoints(&self, live: &LiveSession) -> CheckpointManager {
        let mut m = CheckpointManager::from_config(&self.config, &self.home);
        m.enabled |= live.st.guard().checkpoints;
        m
    }

    // ── rollback ────────────────────────────────────────────────────────────────────────

    /// `rollback.list` / `rollback.restore` / `rollback.diff` / `rollback.session_diff`.
    pub(super) async fn rollback(
        &self,
        viewer: &Viewer,
        method: &str,
        p: &Map<String, Value>,
    ) -> Rpc {
        let live = self.live_for(viewer, p, false)?;
        let mgr = self.checkpoints(&live);
        let cwd = self.session_cwd(&live);
        let refusal = CheckpointManager::unsupported_backend_reason(&self.config);
        match method {
            "rollback.list" => {
                if !mgr.enabled {
                    return Ok(json!({"enabled": false, "checkpoints": []}));
                }
                // ponytail: no `undo_hint` (the /undo changed-files line) on the listing.
                let rows = tokio::task::spawn_blocking(move || mgr.list_checkpoints(&cwd))
                    .await
                    .unwrap_or_default();
                let rows: Vec<Value> = rows
                    .iter()
                    .map(|c| json!({"hash": c["hash"], "timestamp": c["timestamp"], "message": c["reason"]}))
                    .collect();
                Ok(json!({"enabled": true, "checkpoints": rows}))
            }
            "rollback.session_diff" => {
                if !mgr.enabled {
                    return Ok(json!({"enabled": false}));
                }
                if let Some(r) = refusal {
                    return Ok(json!({"enabled": true, "success": false, "error": r}));
                }
                let r = tokio::task::spawn_blocking(move || mgr.session_diff(&cwd))
                    .await
                    .unwrap_or_default();
                if r.get("success") != Some(&Value::Bool(true)) {
                    let e = r.get("error").and_then(Value::as_str).unwrap_or("");
                    return Ok(json!({"enabled": true, "success": false, "error": e}));
                }
                let diff = r.get("diff").and_then(Value::as_str).unwrap_or("");
                let stat = fit_frame(
                    r.get("stat").and_then(Value::as_str).unwrap_or(""),
                    SESSION_DIFF_BYTES,
                );
                let body = fit_frame(diff, SESSION_DIFF_BYTES.saturating_sub(wire_bytes(&stat)));
                Ok(
                    json!({"enabled": true, "success": true, "stat": stat, "diff": body,
                    "diff_lines": diff.lines().count(), "empty": r.get("empty").is_some_and(|v| v == true)}),
                )
            }
            "rollback.diff" => {
                let target = s(p, "hash").unwrap_or_default();
                if target.is_empty() {
                    return Err(rpc_err(4014, "hash required"));
                }
                if let Some(r) = refusal {
                    return Err(rpc_err(5022, r));
                }
                tokio::task::spawn_blocking(move || {
                    let hash = resolve_checkpoint_ref(&mgr.list_checkpoints(&cwd), &target)
                        .map_err(|_| RpcError::refusal("invalid_checkpoint"))?;
                    let r = mgr.diff(&cwd, &hash);
                    let raw: String = r
                        .get("diff")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(4000)
                        .collect();
                    // ponytail: no ANSI `rendered` form; clients render the raw diff themselves.
                    Ok(json!({"stat": r.get("stat").and_then(Value::as_str).unwrap_or(""), "diff": raw}))
                })
                .await
                .unwrap_or_else(|e| Err(rpc_err(5022, e.to_string())))
            }
            _ => {
                let target = s(p, "hash").unwrap_or_default();
                if target.is_empty() {
                    return Err(rpc_err(4014, "hash required"));
                }
                if p.get("all")
                    .is_some_and(|v| !v.is_boolean() && !v.is_null())
                {
                    return Err(RpcError {
                        code: 4001,
                        message: "invalid_params".into(),
                        data: json!({"reason": "invalid_params", "field": "all", "detail": "must be a boolean"}),
                    });
                }
                let file = s(p, "file_path").filter(|f| !f.is_empty());
                if file.is_none() && self.handle_running(&live) {
                    return Err(RpcError::refusal("session_busy"));
                }
                if let Some(r) = refusal {
                    return Ok(json!({"success": false, "error": r}));
                }
                let all = p.get("all").and_then(Value::as_bool) == Some(true);
                let (f2, cwd2) = (file.clone(), cwd.clone());
                let (mut result, taken) = tokio::task::spawn_blocking(move || {
                    let hash = match resolve_checkpoint_ref(&mgr.list_checkpoints(&cwd2), &target) {
                        Ok(h) => h,
                        Err(e) => return (json!({"success": false, "error": e}), None),
                    };
                    let taken = mgr.checkpoint_taken_at(&cwd2, &hash);
                    let r = mgr.restore(&cwd2, &hash, f2.as_deref(), f2.is_none() && !all);
                    (Value::Object(r), taken)
                })
                .await
                .unwrap_or_else(|e| (json!({"success": false, "error": e.to_string()}), None));
                if result["success"] == true && file.is_none() {
                    result["history_removed"] =
                        json!(self.rewind_for_rollback(&live, taken).await?);
                }
                Ok(result)
            }
        }
    }

    /// `_rewind_last_turn`: drop the newest user turn when it made or followed the checkpoint
    /// (`rollback_rewinds_newest_turn`); the session's agent reloads from the store.
    async fn rewind_for_rollback(
        &self,
        live: &Arc<LiveSession>,
        taken: Option<(f64, bool)>,
    ) -> Result<usize, RpcError> {
        let Some(store) = &self.store else {
            return Ok(0);
        };
        let stored = live.st.guard().stored_id.clone();
        let rows = store
            .get_messages(&stored, &hermes_state::GetMessages::default())
            .map_err(storage_err)?;
        let Some(last_user) = rows
            .iter()
            .rposition(|r| s(r, "role").as_deref() == Some("user"))
        else {
            return Ok(0);
        };
        if let Some((when, exact)) = taken {
            let stamps: Vec<Option<f64>> = rows[last_user..]
                .iter()
                .map(|r| r.get("timestamp").and_then(Value::as_f64))
                .collect();
            if stamps.iter().all(Option::is_some) {
                let newest = stamps.iter().flatten().copied().fold(f64::MIN, f64::max);
                let bound = if exact { when } else { when.floor() + 1.0 };
                if newest < bound {
                    return Ok(0);
                }
            }
        }
        let removed = match store.rewind_user_turns(&stored, 1) {
            Ok(n) => n,
            Err(hermes_state::Error::NotFound) => 0,
            Err(e) => {
                return Err(RpcError::refusal(&format!(
                    "checkpoint restored, but session history rewind failed: {e}"
                )));
            }
        };
        // The resident agent holds the old transcript; the next turn rebuilds it from the store.
        *live.agent.lock().await = None;
        live.st.guard().revision += 1;
        Ok(removed)
    }

    // ── branch ──────────────────────────────────────────────────────────────────────────

    /// `session.branch` / `session.branch_whole` (`_branch_live`).
    pub(super) fn branch(&self, viewer: &Arc<Viewer>, p: &Map<String, Value>, whole: bool) -> Rpc {
        let live = self.live_for(viewer, p, false)?;
        let store = self.store.clone().ok_or_else(RpcError::storage)?;
        let key = s(p, "idempotency_key").filter(|k| !k.is_empty());
        if let Some(k) = &key {
            let mut keys = BRANCH_KEYS.guard();
            if let Some((child, ts)) = keys.get(k).cloned() {
                if hermes_core::now() - ts <= IDEMPOTENCY_KEY_TTL
                    && let Some(existing) = self.session(&child)
                {
                    keys.insert(k.clone(), (child.clone(), hermes_core::now()));
                    drop(keys);
                    return self.branch_reply(viewer, &existing, whole);
                }
                keys.remove(k);
            }
        }
        let (parent, source, platform, cwd, model, provider) = {
            let st = live.st.guard();
            (
                st.stored_id.clone(),
                st.source.clone(),
                st.platform.clone(),
                st.cwd.clone(),
                st.model.clone(),
                st.provider.clone(),
            )
        };
        let name = s(p, "name").filter(|n| !n.is_empty());
        let title = match &name {
            Some(n) => n.clone(),
            None => {
                let current = store
                    .get_session_title(&parent)
                    .map_err(storage_err)?
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "branch".into());
                store
                    .get_next_title_in_lineage(&current)
                    .map_err(storage_err)?
            }
        };
        let child = crate::agent::new_session_id();
        let spec = hermes_state::BranchSpec {
            parent: parent.clone(),
            child: child.clone(),
            title,
            title_source: if name.is_some() { "user" } else { "derived" }.into(),
            source: source.clone(),
            cwd: cwd.clone(),
            model: model.clone(),
            count: p.get("count").and_then(Value::as_u64).map(|n| n as usize),
        };
        match store.branch_session(&spec) {
            Ok(_) => {}
            Err(hermes_state::Error::NotFound) => {
                return Err(rpc_err(4008, "nothing to branch — send a message first"));
            }
            Err(e) => return Err(rpc_err(5008, format!("branch failed: {e}"))),
        }
        let branched = self.open_session(
            Some(&child),
            &source,
            &platform,
            cwd,
            model,
            provider,
            None,
            None,
        )?;
        if let Some(k) = key {
            BRANCH_KEYS.guard().insert(k, (child, hermes_core::now()));
        }
        self.branch_reply(viewer, &branched, whole)
    }

    fn branch_reply(&self, viewer: &Arc<Viewer>, child: &Arc<LiveSession>, whole: bool) -> Rpc {
        let snap = self.attach(viewer, child, whole)?;
        let store = self.store.as_ref().ok_or_else(RpcError::storage)?;
        let row = store
            .get_session(&child.id)
            .map_err(storage_err)?
            .unwrap_or_default();
        let messages = self.transcript(&child.id)?;
        let mut r = json!({"session_id": child.id, "stored_session_id": child.id,
            "title": s(&row, "title").unwrap_or_default(), "parent": row.get("parent_session_id"),
            "message_count": messages.len(), "info": snap["info"],
            "subscription_id": snap["subscription_id"]});
        if whole {
            r["messages_omitted"] = json!(true);
        } else {
            r["messages"] = Value::Array(messages);
        }
        Ok(r)
    }

    // ── btw ─────────────────────────────────────────────────────────────────────────────

    /// `prompt.btw`: a side question over the live conversation; the answer lands on the session
    /// as `btw.complete {task_id, question, text}`.
    pub(super) async fn btw(&self, live: &Arc<LiveSession>, text: &str) -> Rpc {
        if text.is_empty() {
            return Err(rpc_err(4012, "text required"));
        }
        let task_id = format!("btw_{}", &uuid::Uuid::new_v4().simple().to_string()[..6]);
        // A running turn holds the agent: answer from the stored transcript instead.
        let fork = match self.idle_agent(live, "btw").await {
            Ok(g) => g.as_ref().and_then(|a| a.side_question(text)),
            Err(_) => None,
        };
        let (me, live2, tid, question) =
            (self.this(), live.clone(), task_id.clone(), text.to_string());
        tokio::spawn(async move {
            let answer = match fork {
                Some(f) => f.await,
                None => {
                    let stored = live2.st.guard().stored_id.clone();
                    let rows = me
                        .store
                        .as_ref()
                        .and_then(|st| st.get_messages(&stored, &Default::default()).ok())
                        .unwrap_or_default();
                    let history = hermes_agent::side_question::history_from_rows(rows);
                    hermes_agent::side_question::answer_via_oneshot(
                        me.config.clone(),
                        me.home.clone(),
                        None,
                        &history,
                        &question,
                    )
                    .await
                }
            };
            let text = answer.unwrap_or_else(|e| format!("error: {e}"));
            me.publish(
                &live2,
                "btw.complete",
                json!({"task_id": tid, "question": question, "text": text}),
            );
        });
        Ok(json!({"task_id": task_id}))
    }

    // ── /review ─────────────────────────────────────────────────────────────────────────

    /// `_format_live_review_output`: dispatch the reviewer; its completion re-enters the session
    /// as a turn.
    pub(super) async fn review(
        &self,
        live: Option<Arc<LiveSession>>,
        principal: &str,
        arg: &str,
    ) -> Rpc {
        let Some(live) = live else {
            return exec("Nothing to review yet — send a message first.");
        };
        if self.handle_running(&live) {
            return exec("session busy — wait for the current turn to finish, then /review");
        }
        let started = {
            let mut g = self.idle_agent(&live, "review").await?;
            g.as_mut().expect("agent").review(arg)
        };
        let (result, run) = match started {
            Ok(r) => r,
            Err(e) => return exec(e),
        };
        let (me, live2, principal) = (self.this(), live.clone(), principal.to_string());
        let did = result["delegation_id"]
            .as_str()
            .unwrap_or("review")
            .to_string();
        tokio::spawn(async move {
            let text = run.await;
            if let Err(e) = me.submit(&live2, &principal, &did, &text, None) {
                tracing::warn!("review completion not delivered: {e:?}");
            }
        });
        exec(hermes_agent::review_engine::format_dispatch_note(
            &result, arg,
        ))
    }

    // ── /goal, /loop ────────────────────────────────────────────────────────────────────

    fn goal_env(&self, live: &LiveSession) -> GoalEnv {
        GoalEnv {
            judge: goals::aux_judge(self.config.clone(), self.home.clone()),
            processes: Some(self.tools.processes.clone()),
            cwd: Some(self.session_cwd(live)),
        }
    }

    fn goal_max_turns(&self) -> i64 {
        match self.config.get("goals.max_turns") {
            Some(Value::Number(n)) => n.as_i64().filter(|v| *v != 0).unwrap_or(20),
            Some(Value::String(t)) => t.trim().parse().ok().filter(|v| *v != 0).unwrap_or(20),
            _ => 20,
        }
    }

    /// `/goal` (`_cmd_goal`).
    pub(super) async fn goal_command(&self, live: Option<Arc<LiveSession>>, arg: &str) -> Rpc {
        let live = live.ok_or_else(|| rpc_err(4001, "no active session"))?;
        let store = self
            .store
            .clone()
            .ok_or_else(|| rpc_err(5030, "goals unavailable: session storage is unavailable"))?;
        let sid = live.st.guard().stored_id.clone();
        let mut mgr = GoalManager::new(
            store.clone(),
            &sid,
            self.goal_max_turns(),
            self.goal_env(&live),
        );
        let last = goals::last_user_message_from_db(&store, &sid);
        let r = goals::dispatch_goal_command(&mut mgr, arg, &|| None, &last).await;
        if r.error {
            return Err(rpc_err(4004, r.output));
        }
        let Some(prompt) = r.prompt else {
            return exec(r.output);
        };
        let mut payload = json!({"type": "send", "notice": r.output, "message": prompt});
        if !r.kickoff {
            payload["notice"] = json!(format!(
                "{}\nContinuing now — taking the next step.",
                r.output
            ));
            payload["display"] = json!("/goal resume");
        }
        Ok(payload)
    }

    /// `/loop` (`_cmd_loop`).
    pub(super) fn loop_command(&self, live: Option<Arc<LiveSession>>, arg: &str) -> Rpc {
        let live = live.ok_or_else(|| rpc_err(4001, "no active session"))?;
        let store = self
            .store
            .clone()
            .ok_or_else(|| rpc_err(5030, "loops unavailable: session storage is unavailable"))?;
        let sid = live.st.guard().stored_id.clone();
        let mut mgr = LoopManager::new(store.clone(), &sid, LoopConfig::from_config(&self.config));
        let (mut output, created) = loops::dispatch_loop_command(&mut mgr, arg);
        if created {
            if loops::goal_blocks_loop_tick(store, &sid, self.goal_env(&live)) {
                output += "\nNote: an active /goal is driving this session — loop wakeups defer until the goal finishes, pauses, or parks.";
            }
            self.ensure_loop_ticker();
        }
        exec(output)
    }

    /// Start the owner's `/loop` wakeup ticker once (it stops with the authority).
    pub(super) fn ensure_loop_ticker(&self) {
        if self.loop_ticker.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            self.loop_ticker.store(false, Ordering::SeqCst);
            return;
        };
        let me = self.me.clone();
        rt.spawn(async move {
            loop {
                tokio::time::sleep(LOOP_TICK).await;
                let Some(a) = me.upgrade() else { return };
                a.fire_due_loops();
            }
        });
    }

    /// `_maybe_fire_tui_loop_tick` for every idle live session with a due loop.
    fn fire_due_loops(&self) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let cfg = LoopConfig::from_config(&self.config);
        let lives: Vec<Arc<LiveSession>> = self.sessions.guard().values().cloned().collect();
        for live in lives {
            let (sid, idle) = {
                let st = live.st.guard();
                (
                    st.stored_id.clone(),
                    !st.running && st.queue.is_empty() && !st.held,
                )
            };
            if !idle {
                continue;
            }
            let mut mgr = LoopManager::new(store.clone(), &sid, cfg);
            if !mgr.is_due(None)
                || loops::goal_blocks_loop_tick(store.clone(), &sid, self.goal_env(&live))
            {
                continue;
            }
            let Some(message) = mgr.fire_tick() else {
                continue;
            };
            let claim = mgr
                .state()
                .map(|s| s.queued_turn.clone())
                .unwrap_or_default();
            if let Err(e) = self.submit(
                &live,
                "system:loop",
                &format!("loop-tick:{claim}"),
                &message,
                None,
            ) {
                tracing::warn!("loop wakeup not admitted: {e:?}");
                mgr.abandon_tick();
            }
        }
    }

    /// Post-turn automation (`_after_complete_turn` + `_goal_followup_after_turn`): complete an
    /// in-flight `/loop` tick, judge an active `/goal` and chain its continuation turn.
    pub(super) async fn after_turn(
        &self,
        live: &Arc<LiveSession>,
        response: Option<&str>,
        status: &str,
    ) {
        let Some(store) = self.store.clone() else {
            return;
        };
        // Pause holds new work: no goal judge, loop tick or continuation while engaged.
        if status != "complete" || hermes_core::estop::is_engaged(&self.home) {
            return;
        }
        let raw = response.unwrap_or("");
        let sid = live.st.guard().stored_id.clone();
        let env = self.goal_env(live);
        let mut lm = LoopManager::new(store.clone(), &sid, LoopConfig::from_config(&self.config));
        if lm.state().is_some_and(|s| s.awaiting_response) {
            let o = lm.complete_tick(raw, &env.judge).await;
            if !o.message.is_empty() {
                self.publish(
                    live,
                    "status.update",
                    json!({"kind": "loop", "text": o.message}),
                );
            }
        }
        if raw.trim().is_empty() {
            return;
        }
        let mut gm = GoalManager::new(store, &sid, self.goal_max_turns(), env.clone());
        if !gm.is_active() {
            return;
        }
        let background = env.background(&sid);
        let d = gm.evaluate_after_turn(raw, &background, 0).await;
        if !d.message.is_empty() {
            self.publish(
                live,
                "status.update",
                json!({"kind": "goal", "text": d.message}),
            );
        }
        let Some(prompt) = d
            .continuation_prompt
            .filter(|p| d.should_continue && !p.is_empty())
        else {
            return;
        };
        {
            // A prompt the user queued meanwhile wins; a held queue (Stop) waits for them.
            let st = live.st.guard();
            if !st.queue.is_empty() || st.held {
                return;
            }
        }
        let req = format!("goal:{}", uuid::Uuid::new_v4().simple());
        if let Err(e) = self.submit(live, "system:goal", &req, &prompt, None) {
            tracing::warn!("goal continuation not admitted: {e:?}");
        }
    }

    /// Carry `/goal` and `/loop` state across a compression rotation of the stored session.
    pub(super) fn migrate_automation(&self, old: &str, new: &str) {
        if let Some(store) = &self.store {
            goals::migrate_goal_to_session(store, old, new);
            loops::migrate_loop_to_session(store, old, new);
        }
    }

    // ── /bundles, /<bundle>, /autoprune ─────────────────────────────────────────────────

    /// `_dispatch_bundle`: `None` when `name` is no installed bundle.
    pub(super) fn bundle_command(
        &self,
        live: Option<&Arc<LiveSession>>,
        name: &str,
        arg: &str,
    ) -> Option<Rpc> {
        let key = hermes_tools::skills::bundles::resolve_bundle_command_key(&self.home, name)?;
        let mut ctx = hermes_tools::ToolCtx::new(
            self.config.clone(),
            self.home.clone(),
            live.map_or_else(
                || std::env::current_dir().unwrap_or_default(),
                |l| self.session_cwd(l),
            ),
        );
        if let Some(l) = live {
            let st = l.st.guard();
            ctx.platform = st.platform.clone();
            ctx.task_id = st.stored_id.clone();
            ctx.session_id = st.stored_id.clone();
        }
        let env = hermes_tools::skills::Env::from_ctx(&ctx);
        Some(
            match hermes_tools::skills::bundles::build_bundle_invocation_message(&env, &key, arg) {
                None => Err(rpc_err(4018, format!("failed to load bundle: {key}"))),
                Some(inv) => {
                    let mut notice = format!(
                        "⚡ Loading bundle: {} ({} skills)",
                        inv.bundle_name,
                        inv.loaded.len()
                    );
                    if !inv.missing.is_empty() {
                        notice += &format!("\nSkipped missing skills: {}", inv.missing.join(", "));
                    }
                    Ok(
                        json!({"type": "send", "message": inv.message, "notice": notice, "display": inv.display}),
                    )
                }
            },
        )
    }

    /// `/autoprune` (worker text + `_mirror_autoprune`: an answered question drops its notice).
    pub(super) fn autoprune(&self, live: Option<&Arc<LiveSession>>, arg: &str) -> Rpc {
        let out = crate::prune_advisor::run_command(arg, &self.home);
        if !arg.trim().is_empty()
            && crate::prune_advisor::answered(&self.home)
            && let Some(l) = live
        {
            self.publish(
                l,
                "notification.clear",
                json!({"key": crate::prune_advisor::NOTICE_KEY}),
            );
        }
        exec(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_cut_at_whole_lines() {
        assert_eq!(fit_frame("a\nb\n", 100), "a\nb\n");
        // `"a\n"` costs 3 wire bytes (the newline escapes to two).
        assert_eq!(fit_frame("a\nb\nc\n", 7), "a\nb\n");
        assert_eq!(wire_bytes("é\"x"), 5);
    }
}
