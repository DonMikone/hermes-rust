//! Plan verification: `hermes_rs.agent.concise: true` puts the response-style block directly after
//! the SOUL section of the stable tier; `false` leaves it out.

use hermes_agent::prompt::{self, CONCISE_BLOCK, Clock, PromptInputs};
use hermes_core::Config;
use serde_json::json;
use std::collections::BTreeSet;

const SOUL: &str = "You are Ferris, a meticulous crab.";

fn build(concise: bool) -> prompt::SystemPrompt {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("SOUL.md"), SOUL).unwrap();
    let config = Config {
        tree: json!({"hermes_rs": {"agent": {"concise": concise}}}),
    };
    let env = |_: &str| None;
    let clock = Clock::current(&config, &env);
    let tools = BTreeSet::new();
    prompt::build(&PromptInputs {
        config: &config,
        home: home.path(),
        context_cwd: None,
        runtime_cwd: home.path(),
        platform: "cli",
        model: "test-model",
        provider: "custom",
        session_id: "20260101_000000_abcdef",
        root_session_id: None,
        pass_session_id: false,
        tools: &tools,
        system_message: None,
        skip_context_files: false,
        load_soul_identity: true,
        oneshot: false,
        context_length: Some(128_000),
        memory_blocks: &[],
        memory_enabled: false,
        user_profile_enabled: false,
        skills_index: "",
        clock: &clock,
        session_start: None,
        env: &env,
    })
}

#[test]
fn concise_block_follows_soul_exactly() {
    let p = build(true);
    assert!(CONCISE_BLOCK.ends_with("Always reply in the language the user writes in."));
    let soul_at = p.stable.find(SOUL).expect("SOUL in stable tier");
    let after_soul = &p.stable[soul_at + SOUL.len()..];
    assert!(
        after_soul.starts_with(&format!("\n\n{CONCISE_BLOCK}")),
        "{after_soul:.200}"
    );
    assert!(!p.context.contains("## Response style") && !p.volatile.contains("## Response style"));
}

#[test]
fn concise_block_absent_when_off() {
    let p = build(false);
    assert!(!p.to_string().contains("## Response style"));
    assert!(p.stable.contains(SOUL));
}
