//! Owner-side session features behind slash commands, end to end over `hermes-gateway-v1`:
//! `/rollback` + `/diff session` (`rollback.*`), `/branch` (`session.branch[_whole]`), `/btw`
//! (`prompt.btw`), `/goal` and `/loop` (`command.dispatch` + the post-turn judge and the loop
//! ticker), `/review`, `/bundles` + `/<bundle>`, `/autoprune` (`slash.exec`).
#![cfg(unix)]

use hermes_gateway::agent::{
    AgentControl, AgentFactory, AgentSpec, SessionAgent, TurnOutcome, TurnRequest,
};
use hermes_gateway::client::{
    ClientError, Discovery, GatewayClient as Connection, connect_endpoint, discover,
};
use hermes_gateway::platform::BoxFut;
use hermes_gateway::runtime::{OwnerOptions, OwnerRuntime, start_owner};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

struct NoControl;
impl AgentControl for NoControl {
    fn interrupt(&self, _: Option<&str>) {}
    fn steer(&self, _: &str) -> bool {
        false
    }
    fn redirect(&self, _: &str) -> bool {
        false
    }
}

struct Agent;
impl SessionAgent for Agent {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            let reply = format!("did: {}", req.text);
            let _ = req.events.send(
                json!({"type": "message.complete", "payload": {"text": reply, "status": "complete"}}),
            );
            TurnOutcome {
                final_response: Some(reply),
                status: "complete".into(),
                ..Default::default()
            }
        })
    }
    fn control(&self) -> Arc<dyn AgentControl> {
        Arc::new(NoControl)
    }
    fn session_id(&self) -> String {
        String::new()
    }
    fn review(&mut self, focus: &str) -> Result<(Value, BoxFut<'static, String>), String> {
        let text = format!("REVIEW: {focus}");
        Ok((
            json!({"status": "dispatched", "delegation_id": "deleg_1"}),
            Box::pin(async move { text }),
        ))
    }
    fn side_question(&self, q: &str) -> Option<BoxFut<'static, Result<String, String>>> {
        let a = format!("answer: {q}");
        Some(Box::pin(async move { Ok(a) }))
    }
}

async fn owner(home: &Path) -> (OwnerRuntime, Connection) {
    let factory: AgentFactory =
        Arc::new(|_: AgentSpec| Box::pin(async { Ok(Box::new(Agent) as Box<dyn SessionAgent>) }));
    let rt = start_owner(OwnerOptions {
        home: home.to_path_buf(),
        config: Arc::new(hermes_core::Config::load(home).unwrap()),
        factory,
        verbs: Default::default(),
    })
    .await
    .unwrap();
    let h = home.to_path_buf();
    let Discovery::Ready(ep) = tokio::task::spawn_blocking(move || discover(&h))
        .await
        .unwrap()
    else {
        panic!()
    };
    let c = connect_endpoint(&ep, None).await.unwrap();
    (rt, c)
}

async fn create(c: &Connection, cwd: Option<&Path>) -> String {
    let mut p = json!({"source": "cli"});
    if let Some(d) = cwd {
        p["cwd"] = json!(d.to_string_lossy());
    }
    c.rpc("session.create", p).await.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Wait for the first event matching `pred`.
async fn event(c: &mut Connection, pred: impl Fn(&Value) -> bool) -> Value {
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(20), c.next_event())
            .await
            .expect("event in time")
            .expect("connection open");
        if pred(&ev) {
            return ev;
        }
    }
}

fn status_of(kind: &'static str) -> impl Fn(&Value) -> bool {
    move |e| e["type"] == "status.update" && e["payload"]["kind"] == kind
}

fn rpc_code(r: Result<Value, ClientError>) -> (Option<i64>, String) {
    match r {
        Err(ClientError::Rpc { code, reason, .. }) => (code, reason),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn branch_btw_review_bundles_autoprune() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(home.join("skill-bundles")).unwrap();
    std::fs::write(
        home.join("skill-bundles/web.yaml"),
        "name: Web Dev\nskills: [react, ghost]\n",
    )
    .unwrap();
    std::fs::create_dir_all(home.join("skills/react")).unwrap();
    std::fs::write(
        home.join("skills/react/SKILL.md"),
        "---\nname: react\ndescription: React\n---\nUse hooks.\n",
    )
    .unwrap();
    std::fs::write(home.join("config.yaml"), "model: x\n").unwrap();
    let (rt, mut c) = owner(&home).await;
    let sid = create(&c, None).await;
    let store = rt.store.clone().unwrap();

    // /branch: nothing to branch yet, then a copy of the visible transcript.
    let r = c.rpc("session.branch", json!({"session_id": sid})).await;
    assert_eq!(
        rpc_code(r),
        (
            Some(4008),
            "nothing to branch — send a message first".into()
        )
    );
    for (role, text) in [("user", "q"), ("assistant", "a")] {
        let mut m = serde_json::Map::new();
        m.insert("role".into(), json!(role));
        m.insert("content".into(), json!(text));
        store.append_message(&sid, &mut m).unwrap();
    }
    let b = c
        .rpc(
            "session.branch",
            json!({"session_id": sid, "idempotency_key": "k1"}),
        )
        .await
        .unwrap();
    assert_ne!(b["session_id"], sid.as_str());
    assert_eq!(b["parent"], sid.as_str());
    assert_eq!(b["title"], "branch");
    assert_eq!(b["message_count"], 2);
    assert_eq!(b["messages"][1]["text"], "a");
    let again = c
        .rpc(
            "session.branch",
            json!({"session_id": sid, "idempotency_key": "k1"}),
        )
        .await
        .unwrap();
    assert_eq!(again["session_id"], b["session_id"]);
    let whole = c
        .rpc(
            "session.branch_whole",
            json!({"session_id": sid, "name": "Fork"}),
        )
        .await
        .unwrap();
    assert_eq!(
        (whole["title"].as_str(), whole["messages_omitted"].as_bool()),
        (Some("Fork"), Some(true))
    );
    assert!(whole.get("messages").is_none());

    // /btw: the answer arrives as btw.complete.
    let r = c
        .rpc("prompt.btw", json!({"session_id": sid, "text": ""}))
        .await;
    assert_eq!(rpc_code(r), (Some(4012), "text required".into()));
    let t = c
        .rpc("prompt.btw", json!({"session_id": sid, "text": "why?"}))
        .await
        .unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(t.starts_with("btw_"));
    let ev = event(&mut c, |e| e["type"] == "btw.complete").await;
    assert_eq!(
        ev["payload"],
        json!({"task_id": t, "question": "why?", "text": "answer: why?"})
    );

    // /review: dispatched, then the completion re-enters the session as a turn.
    let out = c
        .rpc(
            "slash.exec",
            json!({"session_id": sid, "command": "/review auth"}),
        )
        .await
        .unwrap();
    assert_eq!(out["output"], "Review started. Results will return here.");
    let ev = event(&mut c, |e| e["type"] == "message.complete").await;
    assert_eq!(ev["payload"]["text"], "did: REVIEW: auth");

    // /bundles lists; /<bundle> sends the expanded skills.
    let out = c
        .rpc(
            "slash.exec",
            json!({"session_id": sid, "command": "/bundles"}),
        )
        .await
        .unwrap();
    assert!(
        out["output"]
            .as_str()
            .unwrap()
            .starts_with("Skill Bundles (1 installed):\n/web-dev")
    );
    let d = c
        .rpc(
            "command.dispatch",
            json!({"name": "web_dev", "arg": "x", "session_id": sid}),
        )
        .await
        .unwrap();
    assert_eq!(d["type"], "send");
    assert_eq!(
        d["notice"],
        "⚡ Loading bundle: Web Dev (1 skills)\nSkipped missing skills: ghost"
    );
    assert_eq!(d["display"], "/Web Dev x");
    assert!(d["message"].as_str().unwrap().contains("Use hooks."));

    // /autoprune later answers the low-disk question and clears its notice.
    let out = c
        .rpc(
            "slash.exec",
            json!({"session_id": sid, "command": "/autoprune later"}),
        )
        .await
        .unwrap();
    assert_eq!(
        out["output"],
        "OK, I'll ask again in a week if the disk is still low."
    );
    let ev = event(&mut c, |e| e["type"] == "notification.clear").await;
    assert_eq!(ev["payload"]["key"], "sessions.auto_prune");
    let out = c
        .rpc(
            "slash.exec",
            json!({"session_id": sid, "command": "/autoprune"}),
        )
        .await
        .unwrap();
    assert!(
        out["output"]
            .as_str()
            .unwrap()
            .starts_with("Auto-prune is off (default), retention 90 days.")
    );
}

/// A turn held by Pause (ESTOP) runs no post-turn automation: no judge call, no goal turn spent,
/// no continuation submitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_turn_skips_goal_judge_and_continuation() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    std::fs::write(
        home.join("config.yaml"),
        "goals:\n  max_turns: 2\nauxiliary:\n  goal_judge:\n    provider: custom\n    base_url: http://127.0.0.1:9/v1\n    api_key: k\n    model: m\n    timeout: 2\n",
    )
    .unwrap();
    let (_rt, mut c) = owner(&home).await;
    let sid = create(&c, None).await;
    c.rpc(
        "command.dispatch",
        json!({"name": "goal", "arg": "ship it", "session_id": sid}),
    )
    .await
    .unwrap();
    hermes_core::estop::engage(&home, None).unwrap();
    c.rpc(
        "prompt.submit",
        json!({"session_id": sid, "text": "ship it"}),
    )
    .await
    .unwrap();
    let ev = event(&mut c, |e| e["type"] == "message.complete").await;
    assert!(
        ev["payload"]["text"]
            .as_str()
            .unwrap()
            .starts_with("⏸️ Hermes is paused."),
        "{ev}"
    );
    // The refused judge endpoint answers instantly, so any follow-up would show up well within
    // this window.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
    while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, c.next_event()).await {
        assert!(
            ev["type"] != "message.complete" && !status_of("goal")(&ev),
            "post-turn automation ran while paused: {ev}"
        );
    }
    let status = c
        .rpc(
            "command.dispatch",
            json!({"name": "goal", "arg": "status", "session_id": sid}),
        )
        .await
        .unwrap();
    assert_eq!(status["output"], "⊙ Goal (active, 0/2 turns): ship it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_judges_after_each_turn_and_loop_wakes_up() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    // The judge endpoint refuses connections: judge failures fail open until the budget pauses.
    std::fs::write(
        home.join("config.yaml"),
        "goals:\n  max_turns: 2\nauxiliary:\n  goal_judge:\n    provider: custom\n    base_url: http://127.0.0.1:9/v1\n    api_key: k\n    model: m\n    timeout: 2\n",
    )
    .unwrap();
    let (_rt, mut c) = owner(&home).await;
    let sid = create(&c, None).await;

    let set = c
        .rpc(
            "command.dispatch",
            json!({"name": "goal", "arg": "ship it", "session_id": sid}),
        )
        .await
        .unwrap();
    assert_eq!(set["type"], "send");
    assert_eq!(set["message"], "ship it");
    assert!(
        set["notice"]
            .as_str()
            .unwrap()
            .starts_with("⊙ Goal set (2-turn budget): ship it")
    );
    let status = c
        .rpc(
            "command.dispatch",
            json!({"name": "goal", "arg": "status", "session_id": sid}),
        )
        .await
        .unwrap();
    assert_eq!(status["output"], "⊙ Goal (active, 0/2 turns): ship it");

    c.rpc(
        "prompt.submit",
        json!({"session_id": sid, "text": "ship it"}),
    )
    .await
    .unwrap();
    let ev = event(&mut c, status_of("goal")).await;
    assert!(
        ev["payload"]["text"]
            .as_str()
            .unwrap()
            .starts_with("↻ Continuing toward goal (1/2): judge error")
    );
    let ev = event(&mut c, |e| e["type"] == "message.complete").await;
    assert!(
        ev["payload"]["text"]
            .as_str()
            .unwrap()
            .starts_with("did: [Continuing toward your standing goal]\nGoal: ship it")
    );
    let ev = event(&mut c, status_of("goal")).await;
    assert_eq!(
        ev["payload"]["text"],
        "⏸ Goal paused — 2/2 turns used. Use /goal resume to keep going, or /goal clear to stop."
    );
    let r = c
        .rpc(
            "command.dispatch",
            json!({"name": "goal", "arg": "remove 3", "session_id": sid}),
        )
        .await;
    assert_eq!(
        rpc_code(r),
        (Some(4004), "/goal remove: index out of range (1..0)".into())
    );
    let cleared = c
        .rpc(
            "command.dispatch",
            json!({"name": "goal", "arg": "clear", "session_id": sid}),
        )
        .await
        .unwrap();
    assert_eq!(cleared["output"], "✓ Goal cleared.");

    // /loop: set, the owner fires the wakeup, the finished turn completes the run.
    let sid2 = create(&c, None).await;
    let out = c
        .rpc(
            "command.dispatch",
            json!({"name": "loop", "arg": "30s ping --times 1", "session_id": sid2}),
        )
        .await
        .unwrap();
    assert_eq!(
        out["output"],
        "↻ Loop set (every 30s): ping\nRuns 1 time, then stops.\nFirst wakeup fires now, then on the cadence above. Controls: /loop status · pause · resume · stop."
    );
    let ev = event(&mut c, |e| {
        e["type"] == "message.complete" && e["session_id"] == sid2.as_str()
    })
    .await;
    assert!(
        ev["payload"]["text"]
            .as_str()
            .unwrap()
            .starts_with("did: [/loop wakeup #1, every 30s]\nRecurring task: ping")
    );
    let ev = event(&mut c, status_of("loop")).await;
    assert_eq!(ev["payload"]["text"], "✓ Loop finished — ran 1/1 times.");
    let st = c
        .rpc(
            "command.dispatch",
            json!({"name": "loop", "arg": "", "session_id": sid2}),
        )
        .await
        .unwrap();
    assert_eq!(
        st["output"],
        "✓ Loop finished (1 tick — completed the requested 1 runs): ping"
    );
    let r = c
        .rpc("command.dispatch", json!({"name": "loop", "arg": "x"}))
        .await;
    assert_eq!(rpc_code(r), (Some(4001), "no active session".into()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_lists_diffs_and_restores_checkpoints() {
    if std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let proj = tempfile::tempdir().unwrap();
    let wd = proj.path().canonicalize().unwrap();
    std::fs::write(home.join("config.yaml"), "model: x\n").unwrap();
    let (rt, c) = owner(&home).await;

    // Config leaves checkpoints off; `session.create {checkpoints: true}` turns them on.
    let plain = create(&c, Some(&wd)).await;
    let off = c
        .rpc("rollback.list", json!({"session_id": plain}))
        .await
        .unwrap();
    assert_eq!(off, json!({"enabled": false, "checkpoints": []}));
    let r = c
        .rpc(
            "session.create",
            json!({"source": "cli", "checkpoints": "yes"}),
        )
        .await;
    assert_eq!(rpc_code(r), (Some(4001), "invalid_params".into()));
    let sid = c
        .rpc(
            "session.create",
            json!({"source": "cli", "cwd": wd.to_string_lossy(), "checkpoints": true}),
        )
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let listed = c
        .rpc("rollback.list", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(listed, json!({"enabled": true, "checkpoints": []}));
    let empty = c
        .rpc("rollback.session_diff", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(empty["empty"], true);

    // The agent's file tools take checkpoints; simulate one before an edit.
    std::fs::write(wd.join("a.txt"), "one\n").unwrap();
    let mgr = hermes_tools::checkpoint::CheckpointManager::new(&home, true, 20, 500, 10);
    assert!(mgr.ensure_checkpoint(&wd, "before write_file"));
    std::fs::write(wd.join("a.txt"), "two\n").unwrap();

    let listed = c
        .rpc("rollback.list", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(listed["checkpoints"][0]["message"], "before write_file");
    let diff = c
        .rpc("rollback.diff", json!({"session_id": sid, "hash": "1"}))
        .await
        .unwrap();
    assert!(diff["diff"].as_str().unwrap().contains("+two"));
    let r = c.rpc("rollback.diff", json!({"session_id": sid})).await;
    assert_eq!(rpc_code(r), (Some(4014), "hash required".into()));
    let sd = c
        .rpc("rollback.session_diff", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(
        (sd["success"].as_bool(), sd["empty"].as_bool()),
        (Some(true), Some(false))
    );
    assert!(sd["diff_lines"].as_u64().unwrap() > 0);

    // A file-scoped restore touches disk only.
    let r = c
        .rpc(
            "rollback.restore",
            json!({"session_id": sid, "hash": "1", "file_path": "a.txt"}),
        )
        .await
        .unwrap();
    assert_eq!(
        (r["success"].as_bool(), r["file"].as_str()),
        (Some(true), Some("a.txt"))
    );
    assert_eq!(std::fs::read_to_string(wd.join("a.txt")).unwrap(), "one\n");
    assert!(r.get("history_removed").is_none());

    // A whole-tree restore also rewinds the turn made after the checkpoint.
    std::fs::write(wd.join("a.txt"), "three\n").unwrap();
    let store = rt.store.clone().unwrap();
    let mut m = serde_json::Map::new();
    m.insert("role".into(), json!("user"));
    m.insert("content".into(), json!("edit it"));
    store.append_message(&sid, &mut m).unwrap();
    let first = listed["checkpoints"][0]["hash"]
        .as_str()
        .unwrap()
        .to_string();
    let r = c
        .rpc(
            "rollback.restore",
            json!({"session_id": sid, "hash": first}),
        )
        .await
        .unwrap();
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(r["history_removed"], 1);
    assert_eq!(std::fs::read_to_string(wd.join("a.txt")).unwrap(), "one\n");
    let r = c
        .rpc(
            "rollback.restore",
            json!({"session_id": sid, "hash": "1", "all": "yes"}),
        )
        .await;
    assert_eq!(rpc_code(r).0, Some(4001));
}
