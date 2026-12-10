//! Plan verification: 200 articles (okf and sqlite) at `memory_char_limit` 4400 → the MEMORY index
//! block in the built system prompt stays within the limit and ends with the overflow line.

use hermes_agent::prompt::{self, Clock, PromptInputs};
use hermes_core::Config;
use hermes_memory::{Backend, Memory, MemoryConfig, NoGate};
use serde_json::json;
use std::collections::BTreeSet;

fn build_with(backend: Backend) {
    let home = tempfile::tempdir().unwrap();
    let mcfg = MemoryConfig {
        memory_char_limit: 4400,
        backend,
        ..Default::default()
    };
    let mut mem = Memory::open(home.path(), &mcfg).unwrap();
    for i in 0..200 {
        let out = mem.handle(
            &json!({
                "action": "add",
                "target": "memory",
                "title": format!("Fact number {i}"),
                "description": format!("Detail line for stored fact {i} about the project setup"),
                "content": format!("Body of fact {i}."),
            }),
            &mut NoGate,
        );
        assert!(out.contains("\"success\": true"), "{out}");
    }
    // The prompt snapshot is frozen at open (prefix-cache stability); re-capture it.
    mem.reload().unwrap();
    let blocks = mem.prompt_blocks();
    let index = blocks
        .iter()
        .find(|b| b.contains("more articles"))
        .expect("memory index block");
    let config = Config {
        tree: json!({"memory": {"memory_char_limit": 4400}}),
    };
    let env = |_: &str| None;
    let clock = Clock::current(&config, &env);
    let tools: BTreeSet<String> = ["memory".to_string()].into();
    let p = prompt::build(&PromptInputs {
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
        skip_context_files: true,
        load_soul_identity: false,
        oneshot: false,
        context_length: Some(128_000),
        memory_blocks: &blocks,
        memory_enabled: true,
        user_profile_enabled: true,
        skills_index: "",
        clock: &clock,
        session_start: None,
        env: &env,
    })
    .to_string();
    assert!(
        p.contains(index.as_str()),
        "index block reaches the prompt verbatim"
    );
    let shown = index.lines().filter(|l| l.starts_with("- [")).count();
    assert!(shown > 0 && shown < 200);
    let body_start = index.find("- [").unwrap();
    let body = &index[body_start..];
    assert!(
        body.chars().count() <= 4400,
        "{} chars",
        body.chars().count()
    );
    let last = body.lines().last().unwrap();
    assert_eq!(
        last,
        format!(
            "… {} more articles — use memory(action=\"list\"|\"search\")",
            200 - shown
        )
    );
}

#[test]
fn okf_index_is_truncated_with_overflow_line() {
    build_with(Backend::Okf);
}

#[test]
fn sqlite_index_is_truncated_with_overflow_line() {
    build_with(Backend::Sqlite);
}
