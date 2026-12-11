//! Owner-side slash commands: `command.dispatch` prompt built-ins, `slash.exec` compress/refine,
//! `prompt.background` and `agents.list`.
#![cfg(unix)]

use hermes_gateway::agent::{
    AgentControl, AgentFactory, AgentSpec, SessionAgent, TurnOutcome, TurnRequest,
};
use hermes_gateway::client::{ClientError, Discovery, connect_endpoint, discover};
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

struct Agent;
impl SessionAgent for Agent {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            let reply = format!("did: {}", req.text);
            let _ = req.events.send(json!({"type": "message.complete", "payload": {"text": reply, "status": "complete"}}));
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
    fn compress(&mut self, focus: Option<String>) -> BoxFut<'_, Result<bool, String>> {
        Box::pin(async move { Ok(focus.as_deref() == Some("auth")) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_slash_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let factory: AgentFactory =
        Arc::new(|_: AgentSpec| Box::pin(async { Ok(Box::new(Agent) as Box<dyn SessionAgent>) }));
    let _rt = start_owner(OwnerOptions {
        home: home.clone(),
        config: Arc::new(hermes_core::Config::default()),
        factory,
        verbs: Default::default(),
    })
    .await
    .unwrap();
    let h = home.clone();
    let Discovery::Ready(ep) = tokio::task::spawn_blocking(move || discover(&h))
        .await
        .unwrap()
    else {
        panic!()
    };
    let mut c = connect_endpoint(&ep, None).await.unwrap();
    let sid = c
        .rpc("session.create", json!({"source": "cli"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let plan = c
        .rpc(
            "command.dispatch",
            json!({"name": "plan", "arg": "ship it", "session_id": sid}),
        )
        .await
        .unwrap();
    assert_eq!(plan["type"], "send");
    assert!(
        plan["message"]
            .as_str()
            .unwrap()
            .starts_with("[/plan — plan mode]")
    );
    match c.rpc("command.dispatch", json!({"name": "nope"})).await {
        Err(ClientError::Rpc { code, .. }) => assert_eq!(code, Some(4018)),
        other => panic!("{other:?}"),
    }

    let out = c
        .rpc(
            "slash.exec",
            json!({"session_id": sid, "command": "/compress auth"}),
        )
        .await
        .unwrap();
    assert_eq!(out["output"], "🗜️ Context compressed.");
    let r = c
        .rpc("session.compress", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(r["compressed"], false);
    // The fake agent has no /refine: the default refusal text comes through.
    match c
        .rpc(
            "slash.exec",
            json!({"session_id": sid, "command": "/refine"}),
        )
        .await
    {
        Err(ClientError::Rpc { reason, .. }) => {
            assert_eq!(reason, "/refine is not available for this agent")
        }
        other => panic!("{other:?}"),
    }

    let bg = c
        .rpc(
            "prompt.background",
            json!({"session_id": sid, "text": "side task"}),
        )
        .await
        .unwrap();
    let task = bg["task_id"].as_str().unwrap().to_string();
    loop {
        let ev: Value = tokio::time::timeout(Duration::from_secs(5), c.next_event())
            .await
            .unwrap()
            .unwrap();
        if ev["type"] == "background.complete" {
            assert_eq!(ev["payload"]["task_id"], task.as_str());
            assert_eq!(ev["payload"]["text"], "did: side task");
            break;
        }
    }
    assert_eq!(
        c.rpc("agents.list", json!({})).await.unwrap(),
        json!({"processes": []})
    );
}
