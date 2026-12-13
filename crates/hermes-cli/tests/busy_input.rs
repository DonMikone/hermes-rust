//! Lines typed while a turn runs (`display.busy_input_mode: queue`) become further admissions,
//! and the turn follows them all.
#![cfg(unix)]

use futures::future::BoxFuture;
use hermes_cli::chat::{BusyInput, BusyMode, Chat, TurnUi};
use hermes_gateway::agent::{
    AgentControl, AgentFactory, AgentSpec, SessionAgent, TurnOutcome, TurnRequest,
};
use hermes_gateway::client::{self, Discovery, GatewayClient};
use hermes_gateway::platform::BoxFut;
use hermes_gateway::runtime::{OwnerOptions, start_owner};
use serde_json::{Value, json};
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

/// Echoes each prompt after a short delay (so a second line can arrive mid-turn).
struct SlowEcho(AgentSpec);

impl SessionAgent for SlowEcho {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let reply = format!("echo: {}", req.text);
            let _ = req.events.send(json!({"type": "message.complete", "payload": {"text": reply, "status": "complete"}}));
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
        Box::pin(async move { Ok(Box::new(SlowEcho(spec)) as Box<dyn SessionAgent>) })
    })
}

#[derive(Default)]
struct Recorder {
    completes: Vec<String>,
    notices: Vec<String>,
}

impl TurnUi for Recorder {
    fn event(&mut self, ty: &str, p: &Value) {
        if ty == "message.complete" {
            self.completes.push(p["text"].as_str().unwrap_or("").into());
        }
    }
    fn notice(&mut self, t: &str) {
        self.notices.push(t.into());
    }
    fn approval<'a>(&'a mut self, _: &'a Value) -> BoxFuture<'a, String> {
        Box::pin(async { "deny".to_string() })
    }
    fn clarify<'a>(&'a mut self, _: &'a Value) -> BoxFuture<'a, String> {
        Box::pin(async { String::new() })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_line_runs_after_the_current_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let _rt = start_owner(OwnerOptions {
        home: home.clone(),
        config: Arc::new(hermes_core::Config::default()),
        factory: factory(),
        verbs: Default::default(),
    })
    .await
    .expect("owner");
    let h = home.clone();
    let Discovery::Ready(ep) = tokio::task::spawn_blocking(move || client::discover(&h))
        .await
        .unwrap()
    else {
        panic!("owner not ready")
    };
    let c: GatewayClient = client::connect_endpoint(&ep, None).await.unwrap();
    let snap = c
        .rpc("session.create", json!({"source": "cli"}))
        .await
        .unwrap();
    let mut chat = Chat {
        client: c,
        session_id: snap["session_id"].as_str().unwrap().to_string(),
        home: home.clone(),
        snapshot: snap,
        api_key: None,
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let busy = BusyInput {
        rx: Arc::new(tokio::sync::Mutex::new(rx)),
        mode: BusyMode::Queue,
    };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = tx.send("second".to_string());
    });
    let mut ui = Recorder::default();
    let end = tokio::time::timeout(
        Duration::from_secs(10),
        chat.turn_with_input("first", Vec::new(), &mut ui, Some(busy)),
    )
    .await
    .expect("turn finished")
    .unwrap();
    assert_eq!(end.text, "echo: second");
    assert_eq!(ui.completes, vec!["echo: first", "echo: second"]);
    assert_eq!(ui.notices, vec!["Queued: second"]);
}
