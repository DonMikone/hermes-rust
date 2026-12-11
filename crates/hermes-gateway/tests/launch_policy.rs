//! `session.create` launch policy (`CanonicalCreateParams`): `toolsets` → the agent's enabled
//! toolsets, `skills` → preloaded-skill block in the session's system prompt, `yolo` → the
//! session's approval bypass.
#![cfg(unix)]

use hermes_gateway::agent::{
    AgentControl, AgentFactory, AgentSpec, SessionAgent, TurnOutcome, TurnRequest,
};
use hermes_gateway::client::{ClientError, Discovery, connect_endpoint, discover};
use hermes_gateway::platform::BoxFut;
use hermes_gateway::runtime::{OwnerOptions, start_owner};
use serde_json::{Value, json};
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

struct Done;
impl SessionAgent for Done {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            let _ = req.events.send(json!({"type": "message.complete", "payload": {"text": "ok", "status": "complete"}}));
            TurnOutcome {
                final_response: Some("ok".into()),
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
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_honours_toolsets_skills_and_yolo() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(home.join("skills/dev/review")).unwrap();
    std::fs::write(
        home.join("skills/dev/review/SKILL.md"),
        "Review carefully.\n",
    )
    .unwrap();
    let seen: Arc<Mutex<Vec<AgentSpec>>> = Arc::default();
    let sink = seen.clone();
    let factory: AgentFactory = Arc::new(move |spec: AgentSpec| {
        sink.lock().unwrap().push(spec);
        Box::pin(async { Ok(Box::new(Done) as Box<dyn SessionAgent>) })
    });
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
        panic!("not ready")
    };
    let mut c = connect_endpoint(&ep, None).await.unwrap();

    let snap = c
        .rpc("session.create", json!({"source": "cli", "toolsets": ["web", "file"], "skills": ["review", "missing"], "yolo": true}))
        .await
        .unwrap();
    let sid = snap["session_id"].as_str().unwrap().to_string();
    assert!(hermes_tools::approval::gate::is_session_yolo_enabled(&sid));
    c.rpc(
        "prompt.submit",
        json!({"session_id": sid, "text": "go", "submission_id": "a"}),
    )
    .await
    .unwrap();
    loop {
        let ev: Value = tokio::time::timeout(Duration::from_secs(5), c.next_event())
            .await
            .unwrap()
            .unwrap();
        if ev["type"] == "message.complete" {
            break;
        }
    }
    let spec = seen.lock().unwrap().pop().unwrap();
    assert_eq!(
        spec.enabled_toolsets,
        Some(vec!["web".to_string(), "file".to_string()])
    );
    let prompt = spec.ephemeral_system_prompt.unwrap();
    assert!(prompt.starts_with(
        "[IMPORTANT: The user launched this CLI session with the \"review\" skill preloaded."
    ));
    assert!(prompt.contains("Review carefully."));

    // Every requested skill missing → refused, no session left behind.
    match c
        .rpc(
            "session.create",
            json!({"source": "cli", "skills": ["nope"]}),
        )
        .await
    {
        Err(ClientError::Rpc { reason, .. }) => assert_eq!(reason, "Skill(s) not found: nope"),
        other => panic!("{other:?}"),
    }
}
