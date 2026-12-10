//! Write approval and the pending store (upstream `tests/tools/test_write_approval.py`, gate
//! parts; the memory-tool and `/memory pending` halves live with those verticals).

use hermes_core::Config;
use hermes_memory::{GateDecision, WriteGate};
use hermes_tools::ToolCtx;
use hermes_tools::approval::write_approval as wa;
use hermes_tools::spec::ApprovalPromptFn;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

fn ctx(write_approval: Value, dir: &std::path::Path) -> ToolCtx {
    let mut tree = hermes_core::config::defaults().clone();
    tree["memory"]["write_approval"] = write_approval.clone();
    tree["skills"]["write_approval"] = write_approval;
    ToolCtx::new(Arc::new(Config { tree }), dir.into(), dir.into())
}

fn answering(answer: &'static str, log: Arc<Mutex<Vec<Value>>>) -> ApprovalPromptFn {
    Arc::new(move |req: Value| {
        log.lock().expect("log").push(req);
        Box::pin(async move { answer.to_string() })
    })
}

#[test]
fn test_list_pending_skips_non_dict_record() {
    let dir = tempfile::tempdir().expect("tmp");
    let rec = wa::stage_write(
        dir.path(),
        wa::MEMORY,
        json!({"action": "add", "target": "user", "content": "ok"}),
        " ok ",
        "",
    );
    assert_eq!(rec["summary"], json!("ok"));
    assert_eq!(rec["origin"], json!("foreground"));
    assert_eq!(rec["action"], json!("add"));
    assert_eq!(rec["id"].as_str().map(str::len), Some(8));
    std::fs::write(
        dir.path().join("pending/memory/bad.json"),
        "\"not a record\"",
    )
    .expect("w");
    let records = wa::list_pending(dir.path(), wa::MEMORY);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["payload"]["content"], json!("ok"));
    assert!(wa::get_pending(dir.path(), wa::MEMORY, "bad").is_none());
    let id = rec["id"].as_str().expect("id");
    assert!(wa::get_pending(dir.path(), wa::MEMORY, id).is_some());
    assert_eq!(wa::pending_count(dir.path(), wa::MEMORY), 2);
    assert!(wa::discard_pending(dir.path(), wa::MEMORY, id));
    assert!(!wa::discard_pending(dir.path(), wa::MEMORY, id));
}

#[test]
fn test_normalize_enabled_coerces_values() {
    let dir = tempfile::tempdir().expect("tmp");
    for (v, want) in [
        (json!(true), true),
        (json!(false), false),
        (json!("on"), true),
        (json!(" Approve "), true),
        (json!("true"), true),
        (json!("enabled"), true),
        (json!("off"), false),
        (json!("garbage"), false),
        (Value::Null, false),
        (json!(1), false),
    ] {
        assert_eq!(
            wa::write_approval_enabled(&ctx(v.clone(), dir.path()).config, wa::MEMORY),
            want,
            "{v}"
        );
    }
    assert!(!wa::write_approval_enabled(
        &ctx(json!(true), dir.path()).config,
        "other"
    ));
}

#[test]
fn test_skills_gate_stages_with_the_review_hint() {
    let dir = tempfile::tempdir().expect("tmp");
    let off = ctx(json!(false), dir.path());
    assert!(wa::evaluate_gate(&off.config, dir.path(), "cli", wa::SKILLS, "foreground").allow);
    let on = ctx(json!(true), dir.path());
    let d = wa::evaluate_gate(&on.config, dir.path(), "cli", wa::SKILLS, "foreground");
    assert!(d.stage && !d.allow && !d.blocked);
    assert_eq!(
        d.message,
        "Staged for approval (skills.write_approval is on). Not yet saved — review with /skills pending."
    );
    let d = wa::evaluate_gate(&on.config, dir.path(), "webhook", wa::SKILLS, "foreground");
    assert_eq!(
        d.message,
        format!(
            "Staged for approval (skills.write_approval is on). Not yet saved — pending records live in {} (review from an interactive CLI session with /skills pending).",
            dir.path().join("pending").join("skills").display()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_memory_inline_approve_and_deny() {
    let dir = tempfile::tempdir().expect("tmp");
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut c = ctx(json!(true), dir.path());
    c.interactive = true;
    c.approval_prompt = Some(answering("once", log.clone()));
    let mut gate = wa::memory_write_gate(&c);
    assert_eq!(gate.evaluate("", "approved fact"), GateDecision::Allow);
    let req = log.lock().expect("log")[0].clone();
    assert_eq!(req["command"], json!("approved fact"));
    assert_eq!(req["description"], json!("Save to memory: Save to memory?"));
    assert_eq!(req["title"], json!("Save to memory?"));
    assert_eq!(req["allow_permanent"], json!(false));

    c.approval_prompt = Some(answering("deny", log.clone()));
    let mut gate = wa::memory_write_gate(&c);
    assert_eq!(
        gate.evaluate("s", "d"),
        GateDecision::Blocked("Memory write denied by user. The change was not saved.".into())
    );
    assert_eq!(wa::pending_count(dir.path(), wa::MEMORY), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_headless_memory_write_stages_without_inline_prompt() {
    for context in ["single_query", "cron", "webhook", "background"] {
        let dir = tempfile::tempdir().expect("tmp");
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut c = ctx(json!(true), dir.path());
        c.interactive = true;
        c.approval_prompt = Some(answering("once", log.clone()));
        match context {
            "single_query" => c.unattended = Some("single_query"),
            "cron" => c.unattended = Some("cron"),
            "webhook" => c.platform = "webhook".into(),
            _ => c.background_review = true,
        }
        let mut gate = wa::memory_write_gate(&c);
        assert!(
            matches!(gate.evaluate("s", "headless fact"), GateDecision::Staged(_)),
            "{context}"
        );
        assert!(
            log.lock().expect("log").is_empty(),
            "{context} must not prompt"
        );
        let id = gate
            .stage(&json!({"action": "add", "content": "headless fact"}), "s")
            .expect("staged");
        let rec = wa::get_pending(dir.path(), wa::MEMORY, &id).expect("record");
        assert_eq!(
            rec["origin"],
            json!(if context == "background" {
                "background_review"
            } else {
                "foreground"
            })
        );
    }
}

#[test]
fn test_unanswerable_prompt_stages() {
    // No runtime / no prompt: a missing channel stages instead of dropping the write.
    let dir = tempfile::tempdir().expect("tmp");
    let mut c = ctx(json!("yes"), dir.path());
    c.interactive = true;
    let mut gate = wa::memory_write_gate(&c);
    assert!(matches!(gate.evaluate("s", "d"), GateDecision::Staged(_)));
}
