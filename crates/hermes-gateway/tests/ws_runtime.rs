//! Owner runtime end to end: control socket discovery, ticket auth at the WebSocket upgrade,
//! canonical session methods, event replay and approval prompts.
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

struct Echo {
    spec: AgentSpec,
}

impl SessionAgent for Echo {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            let ev = |t: &str, p: Value| json!({"type": t, "payload": p});
            let _ = req.events.send(ev("message.start", json!({})));
            let mut reply = format!("echo: {}", req.text);
            if req.text.starts_with("rm ") {
                let approval = self.spec.approval.clone().expect("approval hook");
                let choice =
                    approval(json!({"command": req.text, "description": "delete files"})).await;
                reply = format!("approval={choice}");
            }
            let _ = req.events.send(ev("message.delta", json!({"text": reply})));
            let _ = req.events.send(ev(
                "message.complete",
                json!({"text": reply, "status": "complete"}),
            ));
            TurnOutcome {
                final_response: Some(reply),
                status: "complete".into(),
                session_id: self.spec.session_id.clone().unwrap_or_default(),
                ..Default::default()
            }
        })
    }
    fn control(&self) -> Arc<dyn AgentControl> {
        Arc::new(NoControl)
    }
    fn session_id(&self) -> String {
        self.spec.session_id.clone().unwrap_or_default()
    }
}

fn factory() -> AgentFactory {
    Arc::new(|spec: AgentSpec| {
        Box::pin(async move { Ok(Box::new(Echo { spec }) as Box<dyn SessionAgent>) })
    })
}

async fn until(client: &mut GatewayClient, ty: &str) -> Vec<Value> {
    let mut seen = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), client.next_event())
            .await
            .expect("event")
            .expect("open");
        let done = ev["type"] == ty;
        seen.push(ev);
        if done {
            return seen;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ticket_auth_session_flow_replay_and_approval() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let rt = start_owner(OwnerOptions {
        home: home.clone(),
        config: Arc::new(hermes_core::Config::default()),
        factory: factory(),
        verbs: Default::default(),
    })
    .await
    .expect("owner");
    // A second owner on the same home is refused.
    let second = start_owner(OwnerOptions {
        home: home.clone(),
        config: Arc::new(hermes_core::Config::default()),
        factory: factory(),
        verbs: Default::default(),
    })
    .await;
    assert!(matches!(
        second,
        Err(hermes_gateway::runtime::StartError::Taken(_))
    ));

    let h = home.clone();
    let Discovery::Ready(ep) = tokio::task::spawn_blocking(move || client::discover(&h))
        .await
        .unwrap()
    else {
        panic!("owner not ready")
    };
    assert_eq!(ep.identify["implementation"], "hermes-rs");
    assert_eq!(ep.identify["kind"], "hermes-gateway");

    // Unknown ticket and a missing ticket subprotocol are refused at the upgrade.
    let (url, _) = client::ws_target(&ep, "bogus");
    let bad = GatewayClient::dial(
        &url,
        &[
            "hermes-gateway-v1".into(),
            "hermes-gateway-ticket.bogus".into(),
        ],
    )
    .await;
    assert!(matches!(bad, Err(ClientError::Connect)));
    let bad = GatewayClient::dial(&url, &["hermes-gateway-v1".into()]).await;
    assert!(matches!(bad, Err(ClientError::Connect)));
    // A ticket is single-use.
    let ep2 = ep.clone();
    let ticket =
        tokio::task::spawn_blocking(move || client::session_ticket(&ep2, "interactive", None))
            .await
            .unwrap()
            .unwrap();
    let (url, protos) = client::ws_target(&ep, &ticket);
    let mut c = GatewayClient::dial(&url, &protos).await.expect("dial");
    assert_eq!(c.ready["session_authority"], true);
    assert!(matches!(
        GatewayClient::dial(&url, &protos).await,
        Err(ClientError::Connect)
    ));

    // Errors keep upstream shapes.
    match c.rpc("no.such", json!({})).await {
        Err(ClientError::Rpc { code, reason, .. }) => {
            assert_eq!(code, Some(-32601));
            assert_eq!(
                reason,
                "unknown method: no.such — not available on this Hermes backend"
            );
        }
        other => panic!("{other:?}"),
    }
    match c.rpc("session.create", json!({"bogus": 1})).await {
        Err(ClientError::Rpc { code, reason, data }) => {
            assert_eq!((code, reason.as_str()), (Some(4001), "invalid_params"));
            assert_eq!(data["fields"], json!(["bogus: extra_forbidden"]));
        }
        other => panic!("{other:?}"),
    }

    let snap = c
        .rpc("session.create", json!({"source": "cli"}))
        .await
        .unwrap();
    let sid = snap["session_id"].as_str().unwrap().to_string();
    assert_eq!(snap["running"], false);
    assert_eq!(snap["info"]["desktop_protocol"], "hermes-gateway-v1");
    let receipt = c
        .rpc(
            "prompt.submit",
            json!({"session_id": sid, "text": "hello", "submission_id": "s1"}),
        )
        .await
        .unwrap();
    assert_eq!(receipt["status"], "queued");
    assert_eq!(receipt["ref"]["session_id"], sid);
    let evs = until(&mut c, "message.complete").await;
    let complete = evs.last().unwrap();
    assert_eq!(complete["payload"]["text"], "echo: hello");
    assert_eq!(complete["admission_id"], receipt["admission_id"]);
    assert!(complete["execution_generation"].as_i64().unwrap() >= 1);
    // Idempotent per submission id.
    let again = c
        .rpc(
            "prompt.submit",
            json!({"session_id": sid, "text": "hello", "submission_id": "s1"}),
        )
        .await
        .unwrap();
    assert_eq!(again["admission_id"], receipt["admission_id"]);
    // Settles to terminal/completed.
    let mut r = Value::Null;
    for _ in 0..50 {
        r = c
            .rpc(
                "prompt.receipt",
                json!({"session_id": sid, "admission_id": receipt["admission_id"]}),
            )
            .await
            .unwrap();
        if r["status"] == "terminal" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        (r["status"].as_str(), r["outcome"].as_str()),
        (Some("terminal"), Some("completed"))
    );

    // Replay: a second client resumes from a watermark and sees only later frames.
    let ep3 = ep.clone();
    let t2 = tokio::task::spawn_blocking(move || client::session_ticket(&ep3, "interactive", None))
        .await
        .unwrap()
        .unwrap();
    let (url2, protos2) = client::ws_target(&ep, &t2);
    let c2 = GatewayClient::dial(&url2, &protos2).await.unwrap();
    let all = c2
        .rpc(
            "session.events.since",
            json!({"session_id": sid, "last_sequence": 0}),
        )
        .await
        .unwrap();
    let epoch = all["replay_epoch"].as_str().unwrap().to_string();
    let n = all["count"].as_u64().unwrap();
    assert!(n >= 3, "{all}");
    assert_eq!(all["truncated"], false);
    let seqs: Vec<u64> = all["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1));
    let tail = c2
        .rpc(
            "session.events.since",
            json!({"session_id": sid, "last_sequence": seqs[1], "replay_epoch": epoch}),
        )
        .await
        .unwrap();
    assert_eq!(tail["count"].as_u64().unwrap(), n - 2);
    let gap = c2
        .rpc(
            "session.events.since",
            json!({"session_id": sid, "last_sequence": 1, "replay_epoch": "stale"}),
        )
        .await
        .unwrap();
    assert_eq!(
        (gap["snapshot_required"].as_bool(), gap["count"].as_u64()),
        (Some(true), Some(0))
    );

    // Approval prompts park the turn until approval.respond.
    c.rpc(
        "prompt.submit",
        json!({"session_id": sid, "text": "rm -rf build", "submission_id": "s2"}),
    )
    .await
    .unwrap();
    let evs = until(&mut c, "approval.request").await;
    let req = &evs.last().unwrap()["payload"];
    assert_eq!(req["kind"], "approval");
    assert_eq!(req["choices"], json!(["once", "deny", "session", "always"]));
    let bad = c
        .rpc(
            "approval.respond",
            json!({"session_id": sid, "prompt_id": req["prompt_id"], "choice": "nope",
            "execution_generation": req["execution_generation"]}),
        )
        .await;
    assert!(matches!(
        bad,
        Err(ClientError::Rpc {
            code: Some(4001),
            ..
        })
    ));
    let ok = c
        .rpc(
            "approval.respond",
            json!({"session_id": sid, "prompt_id": req["prompt_id"], "choice": "once",
            "execution_generation": req["execution_generation"]}),
        )
        .await
        .unwrap();
    assert_eq!(ok["status"], "resolved");
    let evs = until(&mut c, "message.complete").await;
    assert!(evs.iter().any(|e| e["type"] == "approval.settled"));
    assert_eq!(evs.last().unwrap()["payload"]["text"], "approval=once");
    let again = c
        .rpc(
            "approval.respond",
            json!({"session_id": sid, "prompt_id": req["prompt_id"], "choice": "once",
            "execution_generation": req["execution_generation"]}),
        )
        .await
        .unwrap();
    assert_eq!(again["status"], "already_resolved");

    // The transcript persisted by the agent is what resume returns (our echo agent persists nothing).
    let resumed = c2
        .rpc("session.resume", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(resumed["session_id"], sid);
    drop(rt);
    assert!(!home.join("gateway.pid").exists());
}
