//! Multi-profile hosting: one owner serves the default root and every live named profile, each
//! with its own lock, control identity and authority; `/p/<profile>/api/ws` and the ticket's
//! profile must agree. Own process: the test pins `HERMES_HOME` and the multiplex switch.
#![cfg(unix)]

use hermes_gateway::agent::{
    AgentControl, AgentFactory, AgentSpec, SessionAgent, TurnOutcome, TurnRequest,
};
use hermes_gateway::client::{self, ClientError, Discovery, GatewayClient};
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

struct Echo(AgentSpec);
impl SessionAgent for Echo {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            // The agent runs in its profile's home (its `.env` secrets and config).
            let reply = format!(
                "{}:{}",
                self.0.home.file_name().unwrap().to_string_lossy(),
                req.text
            );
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
        self.0.session_id.clone().unwrap_or_default()
    }
}

fn factory() -> AgentFactory {
    Arc::new(|spec: AgentSpec| {
        Box::pin(async move { Ok(Box::new(Echo(spec)) as Box<dyn SessionAgent>) })
    })
}

async fn discover(home: std::path::PathBuf) -> client::Endpoint {
    match tokio::task::spawn_blocking(move || client::discover(&home))
        .await
        .unwrap()
    {
        Discovery::Ready(ep) => ep,
        other => panic!("{other:?}"),
    }
}

async fn ticket(ep: &client::Endpoint) -> String {
    let ep = ep.clone();
    tokio::task::spawn_blocking(move || client::session_ticket(&ep, "interactive", None))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiplexed_owner_serves_named_profiles_under_p_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for p in ["work", "parked"] {
        let d = root.join("profiles").join(p);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("config.yaml"), "model: {}\n").unwrap();
    }
    std::fs::write(root.join("profiles/parked/gateway.parked"), "").unwrap();
    // SAFETY: set before any other thread reads the environment in this test binary.
    unsafe {
        std::env::set_var("HERMES_HOME", &root);
        std::env::set_var("GATEWAY_MULTIPLEX_PROFILES", "1");
    }
    let rt = start_owner(OwnerOptions {
        home: root.clone(),
        config: Arc::new(hermes_core::Config::default()),
        factory: factory(),
        verbs: Default::default(),
    })
    .await
    .expect("owner");
    assert_eq!(rt.authority.served_profiles(), ["default", "work"]);
    let work_home = root.join("profiles/work");
    assert!(
        work_home.join("gateway.pid").exists(),
        "named profile is owned too"
    );
    assert!(!root.join("profiles/parked/gateway.pid").exists());

    // The named profile answers on its own control socket with the shared served set.
    let ep = discover(work_home.clone()).await;
    assert_eq!(ep.profile_id, "work");
    assert_eq!(ep.identify["served_profiles"], json!(["default", "work"]));

    // A work ticket is refused under another profile's prefix …
    let t = ticket(&ep).await;
    let (url, protocols) = client::ws_target(&ep, &t);
    let wrong = url.replace("/api/ws", "/p/default/api/ws");
    assert!(matches!(
        GatewayClient::dial(&wrong, &protocols).await,
        Err(ClientError::Connect)
    ));
    // … and admitted under its own.
    let t = ticket(&ep).await;
    let (url, protocols) = client::ws_target(&ep, &t);
    let mut c = GatewayClient::dial(&url.replace("/api/ws", "/p/work/api/ws"), &protocols)
        .await
        .expect("dial");
    let snap = c
        .rpc("session.create", json!({"source": "cli"}))
        .await
        .unwrap();
    let sid = snap["session_id"].as_str().unwrap().to_string();
    let work = rt.authority.for_profile("work").unwrap();
    assert!(work.session(&sid).is_some());
    assert!(
        rt.authority.session(&sid).is_none(),
        "the launch profile does not own it"
    );
    c.rpc(
        "prompt.submit",
        json!({"session_id": sid, "text": "hi", "submission_id": "s1"}),
    )
    .await
    .unwrap();
    loop {
        let ev: Value = tokio::time::timeout(Duration::from_secs(5), c.next_event())
            .await
            .unwrap()
            .unwrap();
        if ev["type"] == "message.complete" {
            assert_eq!(ev["payload"]["text"], "work:hi");
            break;
        }
    }
    // A profile-bound ticket may not name another profile, served or not.
    for other in ["nope", "default"] {
        match c.rpc("session.list", json!({"profile": other})).await {
            Err(ClientError::Rpc { reason, .. }) => assert_eq!(reason, "profile_mismatch"),
            other => panic!("{other:?}"),
        }
    }

    drop(c);
    drop(rt);
    assert!(
        !work_home.join("gateway.pid").exists(),
        "secondary profile released on drop"
    );
}
