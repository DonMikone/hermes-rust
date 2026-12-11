//! `/review` and `/btw` routing (upstream `agent/review_engine.py::_load_review_credentials_cfg`,
//! `agent/background_review.py::_resolve_review_runtime` for `auxiliary.side_question`) and the
//! session `checkpoints` launch override, against scripted mock providers.

mod common;

use common::{Reply, agent, config, start};
use hermes_agent::{Agent, AgentOptions};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn review_runs_on_auxiliary_review_and_btw_on_auxiliary_side_question() {
    let main = start(vec![Reply::Text("main answer".into())]).await;
    let side = start(vec![
        Reply::Text("side answer".into()),
        Reply::Text("review findings".into()),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let cfg = config(
        &main.url,
        json!({"auxiliary": {
            "title_generation": {"enabled": false}, "background_review": {"enabled": false},
            "side_question": {"provider": "custom", "base_url": side.url, "api_key": "k", "model": "side-model"},
            "review": {"base_url": side.url, "model": "review-model"},
        }}),
    );
    let mut a = agent(home.path(), cfg).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    a.run_turn("hello".into(), tx).await;
    assert_eq!(main.count(), 1);

    // /btw: a routed fork answers on the side_question route with a digest of the history.
    let answer = hermes_agent::side_question::answer_side_question(&a, "what did you say?")
        .await
        .unwrap();
    assert_eq!(answer, "side answer");
    assert_eq!((main.count(), side.count()), (1, 1));
    assert_eq!(side.request(0)["model"], "side-model");

    // /review: the reviewer subagent runs on auxiliary.review (direct endpoint, parent's key).
    let rt = hermes_agent::review_engine::review_runtime(&a)
        .unwrap()
        .unwrap();
    assert_eq!(
        (rt.base_url.as_str(), rt.model.as_str()),
        (side.url.as_str(), "review-model")
    );
    assert_eq!(rt.api_key, "sk-test");
    let (dispatched, run) = hermes_agent::review_engine::start_review(&a, "").unwrap();
    assert_eq!(dispatched["review_model"], "review-model");
    let completion = tokio::time::timeout(std::time::Duration::from_secs(20), run)
        .await
        .expect("the reviewer finishes");
    assert!(completion.starts_with("[ASYNC DELEGATION COMPLETE — deleg_"));
    assert!(completion.contains("review findings"));
    assert_eq!((main.count(), side.count()), (1, 2));
    assert_eq!(side.request(1)["model"], "review-model");
}

#[tokio::test]
async fn unrouted_review_inherits_the_parent_and_checkpoints_follow_the_launch_flag() {
    let main = start(vec![]).await;
    let home = tempfile::tempdir().unwrap();
    let a = agent(home.path(), config(&main.url, json!({}))).await;
    assert!(
        hermes_agent::review_engine::review_runtime(&a)
            .unwrap()
            .is_none()
    );
    let (rt, routed) = hermes_agent::side_question::side_route(&a);
    assert!(!routed);
    assert_eq!(rt.model, "mock-model");

    // `session.create {checkpoints: true}` turns snapshots on over a config that leaves them off.
    if std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    for flag in [None, Some(true)] {
        let tools = start(vec![
            Reply::Tools(vec![(
                "write_file".into(),
                json!({"path": "new.txt", "content": "y"}),
            )]),
            Reply::Text("done".into()),
        ])
        .await;
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        std::fs::write(proj.path().join("f.txt"), "x").unwrap();
        let mut o = AgentOptions::new(
            home.path(),
            Arc::new(config(&tools.url, json!({}))),
            "cli",
            proj.path(),
        );
        o.retry_wait_scale = 0.0;
        o.enabled_toolsets = Some(vec!["file".into()]);
        o.checkpoints = flag;
        let mut a = Agent::new(o).await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        a.run_turn("edit".into(), tx).await;
        assert_eq!(
            std::fs::read_to_string(proj.path().join("new.txt")).unwrap(),
            "y"
        );
        let listed =
            hermes_tools::checkpoint::CheckpointManager::new(home.path(), true, 20, 500, 10)
                .list_checkpoints(proj.path());
        match flag {
            None => assert!(listed.is_empty()),
            Some(_) => assert_eq!(listed[0]["reason"], "before write_file"),
        }
    }
}
