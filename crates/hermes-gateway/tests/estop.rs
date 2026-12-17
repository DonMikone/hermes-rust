//! Pause (ESTOP) holds new turns on every surface (upstream
//! `tests/gateway/test_estop_interactive_turns.py`).
#![cfg(unix)]

use hermes_gateway::agent::{
    AgentControl, AgentFactory, AgentSpec, SessionAgent, TurnOutcome, TurnRequest,
};
use hermes_gateway::authority::{Authority, AuthorityOptions};
use hermes_gateway::platform::{
    BoxFut, Inbound, InboundSink, MediaKind, MessageEvent, Metadata, PlatformAdapter, SendResult,
};
use hermes_gateway::runner::{RunOptions, Shutdown, run_gateway};
use hermes_gateway::{GatewayConfig, SessionSource};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NOTICE: &str =
    "⏸️ Hermes is paused (maint). New work is on hold; run `hermes resume` to pick things back up.";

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

struct Echo(AgentSpec, Arc<AtomicUsize>);
impl SessionAgent for Echo {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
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

fn factory(calls: Arc<AtomicUsize>) -> AgentFactory {
    Arc::new(move |spec: AgentSpec| {
        let calls = calls.clone();
        Box::pin(async move { Ok(Box::new(Echo(spec, calls)) as Box<dyn SessionAgent>) })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engaged_turn_returns_notice_without_model_call() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let a = Authority::new(AuthorityOptions {
        home: home.clone(),
        profile_id: "default".into(),
        instance_id: "i".into(),
        config: Arc::new(hermes_core::Config::load(&home).unwrap()),
        store: None,
        factory: factory(calls.clone()),
    });
    let live = a
        .open_session(None, "api", "api", None, None, None, None, None)
        .unwrap();
    hermes_core::estop::engage(&home, Some("maint")).unwrap();
    let run = |rid: &'static str, text: &'static str| {
        let (a, live) = (a.clone(), live.clone());
        async move {
            let r = a.submit(&live, "p", rid, text, None).unwrap();
            let id = r["admission_id"].as_str().unwrap().to_owned();
            tokio::time::timeout(Duration::from_secs(10), a.wait_settled(&live, &id))
                .await
                .unwrap()
                .unwrap()
        }
    };
    let (outcome, result) = run("r1", "hi").await;
    assert!(result.to_string().contains(NOTICE), "{outcome} {result}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "model must not be called");

    assert!(hermes_core::estop::disengage(&home).unwrap());
    let (_, result) = run("r2", "hi").await;
    assert!(result.to_string().contains("echo: hi"), "{result}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messaging_pause_slash_and_pre_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    std::fs::write(home.join(".env"), "TELEGRAM_ALLOWED_USERS=1\n").unwrap();
    let config = Arc::new(hermes_core::Config::load(&home).unwrap());
    let gateway = GatewayConfig::load(&home, &config, &[]);
    let calls = Arc::new(AtomicUsize::new(0));
    let fake = Arc::new(Fake::default());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let opts = RunOptions {
        home: home.clone(),
        config,
        gateway,
        factory: factory(calls.clone()),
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

    fake.inject("/pause maint", "1");
    fake.wait_for("⏸️ Paused (reason: maint)").await;
    assert!(hermes_core::estop::is_engaged(&home));
    fake.inject("hello", "2");
    fake.wait_for(NOTICE).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "held message reached the model"
    );
    fake.inject("/pause off", "3");
    fake.wait_for("▶️ Resumed").await;
    fake.inject("hello", "4");
    fake.wait_for("echo: hello").await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    stop_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
}
