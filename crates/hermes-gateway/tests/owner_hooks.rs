//! Owner-side shell-hook fire sites, through the real messaging runner and authority:
//! upstream `tests/gateway/test_agent_loop_stopped_hook.py`, `tests/hermes_cli/test_pre_command_hook.py`
//! (gateway half), `tests/hermes_cli/test_session_boundary_hooks.py` (gateway `/new` + shutdown)
//! and `tests/gateway/test_session_open_hook.py` (+ `accept_launch_hooks`).
#![cfg(unix)]

use hermes_gateway::agent::{
    AgentControl, AgentFactory, AgentSpec, SessionAgent, TurnOutcome, TurnRequest,
};
use hermes_gateway::authority::{Authority, AuthorityOptions, Viewer};
use hermes_gateway::platform::{
    BoxFut, Inbound, InboundSink, MediaKind, MessageEvent, Metadata, PlatformAdapter, SendResult,
};
use hermes_gateway::runner::{RunOptions, Shutdown, run_gateway};
use hermes_gateway::{GatewayConfig, SessionSource};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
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

struct Echo(AgentSpec);
impl SessionAgent for Echo {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            if req.text == "slow" {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            let reply = format!("echo: {}", req.text);
            let _ = req.events.send(json!({"type": "message.complete",
                "payload": {"text": reply, "status": "complete"}}));
            TurnOutcome {
                final_response: Some(reply),
                status: "complete".into(),
                session_id: self.0.session_id.clone().unwrap_or_default(),
                ..Default::default()
            }
        })
    }
    fn control(&self) -> Arc<dyn AgentControl> {
        Arc::new(NoControl)
    }
    fn session_id(&self) -> String {
        self.0.session_id.clone().unwrap_or_default()
    }
}

fn factory() -> AgentFactory {
    Arc::new(|spec: AgentSpec| {
        Box::pin(async move { Ok(Box::new(Echo(spec)) as Box<dyn SessionAgent>) })
    })
}

#[derive(Default)]
struct Fake {
    sink: Mutex<Option<InboundSink>>,
    sent: Mutex<Vec<String>>,
}

impl PlatformAdapter for Fake {
    fn name(&self) -> &'static str {
        "telegram"
    }
    fn max_message_length(&self) -> usize {
        4096
    }
    fn connect(&self, sink: InboundSink, _: bool) -> BoxFut<'_, anyhow::Result<()>> {
        *self.sink.lock().unwrap() = Some(sink);
        Box::pin(async { Ok(()) })
    }
    fn disconnect(&self) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
    fn send<'a>(
        &'a self,
        _: &'a str,
        text: &'a str,
        _: Option<&'a str>,
        _: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        self.sent.lock().unwrap().push(text.to_string());
        Box::pin(async { SendResult::ok(Some("m".into())) })
    }
    fn send_media<'a>(
        &'a self,
        _: &'a str,
        _: MediaKind,
        _: &'a str,
        _: Option<&'a str>,
        _: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async { SendResult::ok(None) })
    }
}

impl Fake {
    fn inject(&self, text: &str, id: &str) {
        let mut src = SessionSource::new("telegram", "1", "dm");
        src.user_id = Some("1".into());
        let ev = MessageEvent {
            text: text.into(),
            source: src,
            message_id: Some(id.into()),
            ..Default::default()
        };
        let sink = self.sink.lock().unwrap().clone().expect("connected");
        sink.send(Inbound::Message(ev)).unwrap();
    }

    async fn wait_for(&self, needle: &str) {
        for _ in 0..200 {
            if self.sent.lock().unwrap().iter().any(|t| t.contains(needle)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no {needle:?}; sent: {:?}", self.sent.lock().unwrap());
    }
}

fn script(dir: &Path, name: &str, body: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p.to_string_lossy().into_owned()
}

/// Every recorded hook payload (one JSON object per line).
fn fired(log: &Path) -> Vec<Value> {
    // Concurrent hooks may append back to back; a half-written tail is read next time.
    let text = std::fs::read_to_string(log).unwrap_or_default();
    serde_json::Deserializer::from_str(&text)
        .into_iter::<Value>()
        .map_while(Result::ok)
        .collect()
}

fn of<'a>(all: &'a [Value], event: &str) -> Vec<&'a Value> {
    all.iter()
        .filter(|p| p["hook_event_name"] == event)
        .collect()
}

async fn eventually(log: &Path, event: &str, n: usize) -> Vec<Value> {
    for _ in 0..200 {
        let all = fired(log);
        if of(&all, event).len() >= n {
            return all;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{event} fired fewer than {n} times: {:?}", fired(log));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messaging_fire_sites_match_upstream() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let log = home.join("hooks.jsonl");
    let rec = script(
        &home,
        "rec.sh",
        &format!("cat >> {0}; echo >> {0}", log.display()),
    );
    std::fs::write(home.join(".env"), "TELEGRAM_ALLOWED_USERS=1\n").unwrap();
    std::fs::write(
        home.join("config.yaml"),
        format!(
            "hooks_auto_accept: true\nhooks:\n  pre_command: [{{command: {rec}}}]\n  agent_loop_stopped: [{{command: {rec}}}]\n  on_session_reset: [{{command: {rec}}}]\n  on_session_finalize: [{{command: {rec}}}]\n"
        ),
    )
    .unwrap();
    let config = Arc::new(hermes_core::Config::load(&home).unwrap());
    let gateway = GatewayConfig::load(&home, &config, &[]);
    let fake = Arc::new(Fake::default());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let opts = RunOptions {
        home: home.clone(),
        config,
        gateway,
        factory: factory(),
        replace: false,
        idle_exit: false,
        sessions_only: false,
        services: Vec::new(),
    };
    let adapters: Vec<Arc<dyn PlatformAdapter>> = vec![fake.clone()];
    let run = tokio::spawn(run_gateway(opts, adapters, async move {
        let _ = stop_rx.await;
        Shutdown::Interrupt
    }));
    for _ in 0..200 {
        if fake.sink.lock().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Plain text never fires pre_command; no running agent → /stop fires no agent_loop_stopped.
    fake.inject("just a normal message", "1");
    fake.wait_for("echo: just a normal message").await;
    fake.inject("/stop", "2");
    fake.wait_for("No active").await;
    // test_gateway_reports_canonical_name_for_alias: /q is /queue.
    // One pre_command per session key runs at a time (upstream call identity): let it finish.
    eventually(&log, "pre_command", 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake.inject("/q later please", "3");
    let all = eventually(&log, "pre_command", 2).await;
    let pre = of(&all, "pre_command");
    assert_eq!(pre[0]["extra"]["command"], "stop");
    let q = pre[1];
    assert_eq!(
        (
            &q["extra"]["surface"],
            &q["extra"]["command"],
            &q["extra"]["alias_used"],
            &q["extra"]["args_raw"],
            &q["extra"]["platform"],
        ),
        (
            &json!("gateway"),
            &json!("queue"),
            &json!("q"),
            &json!("later please"),
            &json!("telegram")
        )
    );
    assert!(!q["extra"]["session_key"].as_str().unwrap().is_empty());
    fake.wait_for("echo: later please").await;
    assert!(of(&fired(&log), "agent_loop_stopped").is_empty());

    // test_interrupt_fires_agent_loop_stopped_hook; the running-agent /stop is control plane:
    // no pre_command for it.
    fake.inject("slow", "4");
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake.inject("/stop", "5");
    let all = eventually(&log, "agent_loop_stopped", 1).await;
    let stopped = of(&all, "agent_loop_stopped")[0];
    assert_eq!(stopped["extra"]["platform"], "telegram");
    assert!(!stopped["extra"]["session_key"].as_str().unwrap().is_empty());
    assert_eq!(of(&all, "pre_command").len(), 2);

    // test_session_finalize_on_reset: /new finalizes the old session and resets into the new
    // one (user-facing finalize messages are a plugin-only result shape; shell hooks give none).
    fake.wait_for("echo: slow").await;
    fake.inject("/new", "6");
    let all = eventually(&log, "on_session_reset", 1).await;
    let fin = of(&all, "on_session_finalize")[0];
    let reset = of(&all, "on_session_reset")[0];
    assert_eq!(fin["extra"]["reason"], "new_session");
    assert_eq!(reset["extra"]["reason"], "new_session");
    assert_eq!(fin["extra"]["new_session_id"], reset["session_id"]);
    assert_eq!(reset["extra"]["old_session_id"], fin["session_id"]);
    assert_ne!(fin["session_id"], reset["session_id"]);

    // test_session_finalize_on_cleanup: shutdown finalizes the routed session.
    stop_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
    let all = fired(&log);
    let last = *of(&all, "on_session_finalize").last().unwrap();
    assert_eq!(
        (&last["extra"]["reason"], &last["extra"]["platform"]),
        (&json!("shutdown"), &json!("gateway"))
    );
}

/// `accept_launch_hooks`: an unconsented hook registers once a launch opens a session with
/// `accept_hooks`, and that open fires `on_session_open` (`create`); a bypass launch
/// (`ignore_user_config`) consents to nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accept_hooks_on_open_consents_and_session_open_fires() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let log = home.join("hooks.jsonl");
    let rec = script(
        &home,
        "rec.sh",
        &format!("cat >> {0}; echo >> {0}", log.display()),
    );
    std::fs::write(
        home.join("config.yaml"),
        format!("hooks:\n  on_session_open: [{{command: {rec}}}]\n"),
    )
    .unwrap();
    let config = Arc::new(hermes_core::Config::load(&home).unwrap());
    let store =
        Arc::new(hermes_state::Store::open(home.join("state.db"), Default::default()).unwrap());
    let a = Authority::new(AuthorityOptions {
        home: home.clone(),
        profile_id: "default".into(),
        instance_id: "i".into(),
        config,
        store: Some(store),
        factory: factory(),
    });
    assert!(!a.hooks.has("on_session_open"), "not allowlisted yet");
    let (v, _rx) = Viewer::new(
        "uid:1",
        vec!["session:create".into(), "session:read".into()],
    );
    let create = |p: Value| {
        let (a, v) = (a.clone(), v.clone());
        async move {
            a.dispatch(&v, "session.create", p.as_object().unwrap())
                .await
                .unwrap()
        }
    };
    create(json!({"source": "cli", "accept_hooks": true, "ignore_user_config": true})).await;
    assert!(
        !a.hooks.has("on_session_open"),
        "a bypass launch consents to nothing"
    );
    let snap = create(json!({"source": "cli", "accept_hooks": true})).await;
    assert!(a.hooks.has("on_session_open"));
    let all = eventually(&log, "on_session_open", 1).await;
    let open = of(&all, "on_session_open")[0];
    assert_eq!(open["extra"]["platform"], "cli");
    assert_eq!(open["extra"]["reason"], "create");
    assert!(snap["session_id"].is_string());
}
