//! `tests/fixtures/skills_upstream.json` (dumped by `tools/fixtures/dump_skills.py` from upstream
//! `skills_tool` + `prompt_builder` over `skills_home/`) reproduced byte-for-byte, plus the Go
//! port's `internal/skills/skills_test.go`.

use hermes_core::Config;
use hermes_core::pyjson;
use hermes_tools::skills::catalog::{skill_view, skills_list};
use hermes_tools::skills::util::{Env, sys_platform};
use hermes_tools::skills::{IndexOptions, build_skills_system_prompt};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap().flatten() {
        let d = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &d);
        } else {
            fs::copy(e.path(), &d).unwrap();
        }
    }
}

fn env_for(home: &Path) -> Env {
    Env {
        config: Arc::new(Config::load(home).unwrap()),
        home: home.to_path_buf(),
        platform: None,
        cwd: home.to_path_buf(),
        session_id: String::new(),
        task_id: String::new(),
        background_review: false,
        ctx: None,
    }
}

/// The dump's home: `skills.disabled [disabled-one]`, `skills.external_dirs [<home>/ext]`.
fn setup() -> (tempfile::TempDir, PathBuf, Env) {
    let t = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(t.path()).unwrap();
    copy_tree(&fixtures().join("skills_home"), &home);
    fs::write(
        home.join("config.yaml"),
        format!(
            "skills:\n  disabled: [disabled-one]\n  external_dirs: [{:?}]\n",
            home.join("ext").to_string_lossy()
        ),
    )
    .unwrap();
    let env = env_for(&home);
    (t, home, env)
}

fn load() -> Value {
    serde_json::from_slice(&fs::read(fixtures().join("skills_upstream.json")).unwrap()).unwrap()
}

/// The fixture's `mac-only` skill (`platforms: [macos]`) only resolves the same on its platform.
fn same_platform(f: &Value) -> bool {
    let p = f["platform"].as_str().unwrap();
    if p != sys_platform() {
        eprintln!(
            "skipped: fixture recorded on {p}, running on {}",
            sys_platform()
        );
        return false;
    }
    true
}

fn norm(s: &str, home: &Path) -> String {
    s.replace(&*home.to_string_lossy(), "@HOME@")
}

#[test]
fn list_matches_upstream() {
    let f = load();
    if !same_platform(&f) {
        return;
    }
    let (_t, home, env) = setup();
    for case in f["list"].as_array().unwrap() {
        let got = norm(&skills_list(&env, case["category"].as_str()), &home);
        assert_eq!(
            got,
            pyjson::dumps(&case["out"], pyjson::Style::UNICODE),
            "list {:?}",
            case["category"]
        );
    }
}

#[test]
fn view_matches_upstream() {
    let f = load();
    if !same_platform(&f) {
        return;
    }
    let (_t, home, env) = setup();
    for case in f["view"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let got = norm(
            &skill_view(&env, name, case["file_path"].as_str(), false),
            &home,
        );
        assert_eq!(
            got,
            pyjson::dumps(&case["out"], pyjson::Style::UNICODE),
            "view {name} {:?}",
            case["file_path"]
        );
    }
}

#[test]
fn index_matches_upstream() {
    let f = load();
    if !same_platform(&f) {
        return;
    }
    let (_t, home, env) = setup();
    let web: HashSet<String> = ["web_search", "terminal", "skill_view"]
        .map(String::from)
        .into();
    let no_web: HashSet<String> = ["terminal", "skill_view"].map(String::from).into();
    for (label, tools, oneshot) in [
        ("web", &web, false),
        ("no_web", &no_web, false),
        ("oneshot", &web, true),
    ] {
        let o = IndexOptions {
            available_tools: Some(tools),
            oneshot,
            ..Default::default()
        };
        let got = norm(&build_skills_system_prompt(&env, &o), &home);
        assert_eq!(got, f["index"][label].as_str().unwrap(), "index {label}");
    }
}

// Go `TestEmptyCatalog`.
#[test]
fn empty_catalog() {
    let t = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(t.path()).unwrap();
    let env = env_for(&home);
    assert_eq!(
        build_skills_system_prompt(&env, &IndexOptions::default()),
        ""
    );
    assert_eq!(
        skills_list(&env, None),
        r#"{"success": true, "skills": [], "categories": [], "message": "No skills found in skills/ directory."}"#
    );
    fs::remove_dir_all(home.join("skills")).unwrap();
    assert!(skill_view(&env, "x", None, false).contains("Skills directory does not exist yet"));
}

// Go `TestToolsDecodeArgs`: the view tool preprocesses `${HERMES_SESSION_ID}` with the task id.
#[test]
fn view_preprocesses_template_vars() {
    let (_t, home, mut env) = setup();
    env.task_id = "s".into();
    let out: Value = serde_json::from_str(&skill_view(&env, "deploy", None, true)).unwrap();
    let content = out["content"].as_str().unwrap();
    assert!(content.contains("in session s."), "{content}");
    // `${HERMES_SKILL_DIR}` is the host path of the skill directory; the skill text adds `/run.sh`.
    let dir = home.join("skills").join("ops").join("deploy");
    assert!(
        content.contains(&format!("{}/run.sh", dir.display())),
        "{content}"
    );
}

// Upstream `test_skill_view_traversal.py`: names that escape the roots are refused.
#[test]
fn view_rejects_escaping_names() {
    let (_t, _home, env) = setup();
    for (name, msg) in [
        (
            "../../etc/passwd",
            "Skill name cannot contain '..' path traversal components.",
        ),
        (
            "C:\\skills\\x",
            "Skill name must be a relative path within the skills directory.",
        ),
        (
            "/etc/passwd",
            "Skill name must be a relative path within the skills directory.",
        ),
    ] {
        let out: Value = serde_json::from_str(&skill_view(&env, name, None, false)).unwrap();
        assert_eq!(out["error"], msg, "{name}");
    }
    let out: Value = serde_json::from_str(&skill_view(
        &env,
        "code-review",
        Some("references/../../x"),
        false,
    ))
    .unwrap();
    assert_eq!(out["error"], "Path traversal ('..') is not allowed.");
}

// Upstream `test_skill_view_dedup.py`: a repeat view in one task returns the unchanged stub;
// a reset (context compression) serves the full content again.
#[test]
fn repeat_view_dedups_until_reset() {
    let (_t, _home, mut env) = setup();
    env.task_id = format!("dedup-{}", std::process::id());
    let first = hermes_tools::skills::catalog::skill_view_with_bump(&env, "notes", None);
    assert!(first.contains("Notes body."));
    let second: Value = serde_json::from_str(&hermes_tools::skills::catalog::skill_view_with_bump(
        &env, "notes", None,
    ))
    .unwrap();
    assert_eq!(second["status"], "unchanged");
    assert_eq!(second["file"], "SKILL.md");
    hermes_tools::skills::reset_skill_view_dedup(Some(&env.task_id));
    assert!(
        hermes_tools::skills::catalog::skill_view_with_bump(&env, "notes", None)
            .contains("Notes body.")
    );
    // Each served view bumps view_count and use_count in skills/.usage.json.
    let usage: Value =
        serde_json::from_slice(&fs::read(env.skills_dir().join(".usage.json")).unwrap()).unwrap();
    assert_eq!(usage["notes"]["view_count"], 2);
    assert_eq!(usage["notes"]["use_count"], 2);
}

#[test]
fn platform_disabled_and_conditional_hiding() {
    let (_t, home, _) = setup();
    fs::write(
        home.join("config.yaml"),
        format!(
            "skills:\n  disabled: [disabled-one]\n  platform_disabled:\n    telegram: [notes]\n  external_dirs: [{:?}]\n",
            home.join("ext").to_string_lossy()
        ),
    )
    .unwrap();
    let mut env = env_for(&home);
    assert!(skills_list(&env, None).contains("\"notes\""));
    env.platform = Some("telegram".into());
    assert!(!skills_list(&env, None).contains("\"notes\""));
    let out: Value = serde_json::from_str(&skill_view(&env, "notes", None, false)).unwrap();
    assert_eq!(
        out["error"],
        "Skill 'notes' is disabled. Enable it with `hermes skills` or inspect the files directly on disk."
    );
    // No tool info: conditional skills are shown; without web_search the fallback is hidden.
    let idx = build_skills_system_prompt(&env, &IndexOptions::default());
    assert!(idx.contains("needs-web") && !idx.contains("- notes"));
}
