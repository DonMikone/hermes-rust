//! `skill_manage`: Go `internal/skills/manage_test.go` (expectations follow upstream @ pin), upstream
//! `tests/tools/test_skill_manage_batch.py` and size-limit / gate / ledger contracts.

use hermes_core::Config;
use hermes_tools::skills::manage::{Flags, apply_skill_pending, skill_manage, skill_pending_diff};
use hermes_tools::skills::util::Env;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Home {
    _t: tempfile::TempDir,
    home: PathBuf,
    env: Env,
}

impl Home {
    fn new(config: &str) -> Home {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        fs::create_dir_all(home.join("skills")).unwrap();
        fs::write(home.join("config.yaml"), config).unwrap();
        let env = Env {
            config: Arc::new(Config::load(&home).unwrap()),
            home: home.clone(),
            platform: None,
            cwd: home.clone(),
            session_id: "sess".into(),
            task_id: "task".into(),
            background_review: false,
            ctx: None,
        };
        Home { _t: t, home, env }
    }

    fn skills(&self) -> PathBuf {
        self.home.join("skills")
    }

    fn ops(&self, ops: Value) -> Value {
        serde_json::from_str(&skill_manage(
            &self.env,
            &json!({"operations": ops}),
            Flags::default(),
        ))
        .unwrap()
    }

    fn write_skill(&self, name: &str, body: &str) -> PathBuf {
        let d = self.skills().join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("SKILL.md"), skill_md(name, body)).unwrap();
        d.join("SKILL.md")
    }
}

fn skill_md(name: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: Use when testing {name}.\n---\n\n{body}\n")
}

fn sk(n: &str) -> String {
    format!(
        "---\nname: {n}\ndescription: Use when probing batch ops. Behavior.\n---\n# Probe\nStep 1.\n"
    )
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap()
}

fn err(v: &Value) -> &str {
    v["error"].as_str().unwrap_or("")
}

// Go TestSkillManageCreate
#[test]
fn create_lands_in_profile_category_and_create_dir() {
    let h = Home::new("");
    let r = h.ops(json!([{"action": "create", "name": "deploy-checklist", "content": skill_md("deploy-checklist", "Check the deploy.")}]));
    assert_eq!(r["success"], true, "{r}");
    assert!(read(&h.skills().join("deploy-checklist/SKILL.md")).contains("Check the deploy."));
    let listed = hermes_tools::skills::catalog::skills_list(&h.env, None);
    assert!(listed.contains("\"deploy-checklist\""));
    let r = h.ops(json!([{"action": "create", "name": "release", "category": "devops", "content": skill_md("release", "Release it.")}]));
    assert_eq!(r["success"], true, "{r}");
    assert!(h.skills().join("devops/release/SKILL.md").exists());

    let extra = tempfile::tempdir().unwrap();
    let cd = fs::canonicalize(extra.path()).unwrap().join("extra-skills");
    fs::create_dir_all(&cd).unwrap();
    let h2 = Home::new(&format!(
        "skills:\n  create_dir: {:?}\n",
        cd.to_string_lossy()
    ));
    let r = h2.ops(json!([{"action": "create", "name": "scratch", "content": skill_md("scratch", "Scratch.")}]));
    assert_eq!(r["success"], true, "{r}");
    assert!(cd.join("scratch/SKILL.md").exists());
}

// Go TestSkillManageRejects (messages per upstream)
#[test]
fn rejects_bad_ops_without_touching_disk() {
    for (op, want) in [
        (
            json!({"action": "create", "name": "bare", "content": "just text"}),
            "must start with YAML frontmatter",
        ),
        (
            json!({"action": "create", "name": "nodesc", "content": "---\nname: nodesc\n---\nbody"}),
            "Frontmatter must include 'description' field.",
        ),
        (
            json!({"action": "create", "name": "Bad Name", "content": skill_md("ok", "b")}),
            "Invalid skill name 'Bad Name'",
        ),
        (
            json!({"action": "create", "name": "empty"}),
            "content is required for 'create'",
        ),
        (
            json!({"action": "rename", "name": "x"}),
            "unknown action 'rename'",
        ),
        (
            json!({"action": "patch", "old_string": "a", "new_string": "b"}),
            "needs a 'name'",
        ),
        (
            json!({"action": "patch", "name": "nope", "old_string": "a", "new_string": "b"}),
            "Skill 'nope' not found in active profile",
        ),
    ] {
        let h = Home::new("");
        let r = h.ops(json!([op]));
        assert_eq!(r["success"], false);
        assert!(err(&r).contains(want), "{} !~ {want}", err(&r));
        let left: Vec<_> = fs::read_dir(h.skills())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n != ".locks")
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }
}

// Go TestSkillManagePatch
#[test]
fn patch_replace_all_and_rewrite() {
    let h = Home::new("");
    let md = h.write_skill("deploy", "one\ntwo\nthree");
    let r = h.ops(
        json!([{"action": "patch", "name": "deploy", "old_string": "two", "new_string": "TWO"}]),
    );
    assert_eq!(r["success"], true, "{r}");
    assert!(read(&md).contains("one\nTWO\nthree"));
    let before = read(&md);
    let r = h.ops(
        json!([{"action": "patch", "name": "deploy", "old_string": "absent", "new_string": "x"}]),
    );
    assert_eq!(r["success"], false);
    assert!(r["file_preview"].is_string(), "{r}");
    assert_eq!(read(&md), before);
    fs::write(&md, skill_md("deploy", "twin\ntwin")).unwrap();
    assert_eq!(h.ops(json!([{"action": "patch", "name": "deploy", "old_string": "twin", "new_string": "once"}]))["success"], false);
    let r = h.ops(json!([{"action": "patch", "name": "deploy", "old_string": "twin", "new_string": "once", "replace_all": true}]));
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(read(&md).matches("once").count(), 2);
    let r = h.ops(
        json!([{"action": "patch", "name": "deploy", "content": skill_md("deploy", "rewritten")}]),
    );
    assert_eq!(r["success"], true, "{r}");
    assert!(read(&md).contains("rewritten"));
}

// Go TestSkillManageSupportFiles
#[test]
fn support_files_write_and_remove() {
    let h = Home::new("");
    h.write_skill("deploy", "body");
    let r = h.ops(json!([{"action": "write_file", "name": "deploy", "file_path": "references/api.md", "file_content": "# API"}]));
    assert_eq!(r["success"], true, "{r}");
    let rf = h.skills().join("deploy/references/api.md");
    assert_eq!(read(&rf), "# API");
    for bad in ["../escape.md", "/abs.md", "other/file.md", "references"] {
        let r = h.ops(json!([{"action": "write_file", "name": "deploy", "file_path": bad, "file_content": "x"}]));
        assert_eq!(r["success"], false, "{bad}: {r}");
    }
    assert_eq!(
        h.ops(
            json!([{"action": "remove_file", "name": "deploy", "file_path": "references/api.md"}])
        )["success"],
        true
    );
    assert!(!rf.exists() && !h.skills().join("deploy/references").exists());
    let r = h.ops(
        json!([{"action": "remove_file", "name": "deploy", "file_path": "references/api.md"}]),
    );
    assert_eq!(
        err(&r),
        "operations[0] (remove_file on 'deploy') failed: File 'references/api.md' not found in skill 'deploy'. — batch aborted, all touched skills rolled back."
    );
}

// Go TestSkillManageDelete + upstream test_validation_rules (delete is sole)
#[test]
fn delete_is_sole_op() {
    let h = Home::new("");
    let md = h.write_skill("gone", "body");
    let r = h.ops(json!([{"action": "delete", "name": "gone"}, {"action": "patch", "name": "gone", "old_string": "body", "new_string": "x"}]));
    assert!(err(&r).contains("SOLE"), "{r}");
    assert!(md.exists());
    let r = h.ops(json!([{"action": "delete", "name": "gone"}]));
    assert_eq!(r["message"], "Skill 'gone' deleted.", "{r}");
    assert!(!h.skills().join("gone").exists());
}

// Go TestSkillManageAtomicBatch + upstream test_midbatch_failure_rolls_back_existing_skill
#[test]
fn batch_is_all_or_nothing() {
    let h = Home::new("");
    let r = h.ops(
        json!([{"action": "create", "name": "kept", "content": skill_md("kept", "body")},
        {"action": "patch", "name": "missing", "old_string": "a", "new_string": "b"}]),
    );
    assert_eq!(r["success"], false);
    assert_eq!(r["failed_index"], 1);
    assert!(!h.skills().join("kept").exists());
    h.ops(json!([{"action": "create", "name": "probe", "content": sk("probe")}]));
    let r = h.ops(json!([{"action": "patch", "name": "probe", "old_string": "Step 1.", "new_string": "Step ONE."},
        {"action": "write_file", "name": "probe", "file_path": "bad/nope.md", "file_content": "x"}]));
    assert_eq!(r["failed_index"], 1);
    let c = read(&h.skills().join("probe/SKILL.md"));
    assert!(c.contains("Step 1.") && !c.contains("Step ONE."));
}

// Go TestSkillManageLegacyFlatShape
#[test]
fn legacy_flat_shape() {
    let h = Home::new("");
    let out: Value = serde_json::from_str(&skill_manage(
        &h.env,
        &json!({"action": "create", "name": "flat", "content": skill_md("flat", "body")}),
        Flags::default(),
    ))
    .unwrap();
    assert_eq!(out["success"], true, "{out}");
    assert!(h.skills().join("flat/SKILL.md").exists());
}

#[test]
fn create_plus_files_atomic() {
    let h = Home::new("");
    let r = h.ops(json!([{"action": "create", "name": "probe", "content": sk("probe")},
        {"action": "write_file", "name": "probe", "file_path": "references/a.md", "file_content": "a"},
        {"action": "write_file", "name": "probe", "file_path": "scripts/r.py", "file_content": "pass"}]));
    assert_eq!(r["operations_applied"], 3, "{r}");
    for rel in ["SKILL.md", "references/a.md", "scripts/r.py"] {
        assert!(h.skills().join("probe").join(rel).exists());
    }
}

#[test]
fn advisory_findings_ride_on_the_op_result() {
    let h = Home::new("");
    h.ops(json!([{"action": "create", "name": "probe", "content": sk("probe")}]));
    let r = h.ops(json!([{"action": "patch", "name": "probe", "old_string": "Step 1.", "new_string": "- rule; why.\n".repeat(24_000 / 12 + 1)}]));
    assert_eq!(r["success"], true, "{r}");
    let rules: Vec<&str> = r["results"][0]["lint_warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["rule"].as_str().unwrap())
        .collect();
    assert!(rules.contains(&"oversized-body"), "{rules:?}");
}

#[test]
fn failed_create_batch_removes_partial_skill() {
    let h = Home::new("");
    let r = h.ops(json!([{"action": "create", "name": "fresh", "content": sk("fresh")},
        {"action": "write_file", "name": "fresh", "file_path": "../escape.md", "file_content": "x"}]));
    assert_eq!(r["success"], false);
    assert!(!h.skills().join("fresh").exists());
}

#[test]
fn validation_rules() {
    let h = Home::new("");
    let r = h.ops(json!([{"action": "write_file", "name": "x", "file_path": "references/a.md", "file_content": "a"},
        {"action": "create", "name": "x", "content": sk("x")}]));
    assert!(err(&r).contains("must precede"), "{r}");
    let r = h.ops(json!([{"action": "create", "name": "x", "content": sk("x"), "category": 5}]));
    assert!(err(&r).contains("Category must be a string"), "{r}");
    assert_eq!(
        h.ops(json!([]))["error"],
        "operations must be a non-empty array."
    );
    let r = h.ops(Value::Array(vec![
        json!({"action": "patch", "name": "x"});
        21
    ]));
    assert!(err(&r).contains("capped"));
}

#[test]
fn intra_batch_conflict_guard() {
    let h = Home::new("");
    h.ops(json!([{"action": "create", "name": "probe", "content": sk("probe")}]));
    h.ops(json!([{"action": "write_file", "name": "probe", "file_path": "references/c.md", "file_content": "seed"}]));
    let p = |v: Value| {
        let mut v = v;
        v["name"] = json!("probe");
        v
    };
    for ops in [
        vec![
            json!({"action": "write_file", "file_path": "references/a.md", "file_content": "1"}),
            json!({"action": "write_file", "file_path": "references/a.md", "file_content": "2"}),
        ],
        vec![
            json!({"action": "write_file", "file_path": "references/b.md", "file_content": "x"}),
            json!({"action": "remove_file", "file_path": "references/b.md"}),
        ],
        vec![
            json!({"action": "patch", "file_path": "references/c.md", "old_string": "seed", "new_string": "edited"}),
            json!({"action": "write_file", "file_path": "references/c.md", "file_content": "CLOB"}),
        ],
        vec![
            json!({"action": "write_file", "file_path": "references/d.md", "file_content": "1"}),
            json!({"action": "write_file", "file_path": "./references//d.md", "file_content": "2"}),
        ],
    ] {
        let r = h.ops(Value::Array(ops.into_iter().map(p).collect()));
        assert!(err(&r).contains("discard"), "{r}");
    }
    assert_eq!(read(&h.skills().join("probe/references/c.md")), "seed");
    let r = h.ops(
        json!([{"action": "patch", "name": "probe", "old_string": "Step 1.", "new_string": "P."},
        {"action": "patch", "name": "probe", "content": sk("probe")}]),
    );
    assert!(err(&r).contains("rewrite"), "{r}");
    let r = h.ops(json!([{"action": "patch", "name": "probe", "content": sk("probe").replace("Step 1.", "F.")},
        {"action": "patch", "name": "probe", "old_string": "F.", "new_string": "G."}]));
    assert_eq!(r["success"], true, "{r}");
}

#[test]
fn cross_skill_batch_rollback_keeps_adopted_dir() {
    let h = Home::new("");
    h.ops(json!([{"action": "create", "name": "alpha", "content": sk("alpha")}]));
    let delta = h.skills().join("delta");
    fs::create_dir(&delta).unwrap();
    let r = h.ops(json!([
        {"name": "alpha", "action": "patch", "old_string": "Step 1.", "new_string": "Step A."},
        {"name": "beta", "action": "create", "content": sk("beta")},
        {"name": "delta", "action": "create", "content": sk("delta")},
        {"name": "delta", "action": "write_file", "file_path": "references/a.md", "file_content": "a"},
        {"name": "beta", "action": "write_file", "file_path": "bad/nope.md", "file_content": "x"}]));
    assert_eq!(r["failed_index"], 4, "{r}");
    assert!(read(&h.skills().join("alpha/SKILL.md")).contains("Step 1."));
    assert!(!h.skills().join("beta").exists());
    assert!(!delta.exists());
    assert_eq!(
        h.ops(json!([{"action": "create", "name": "delta", "content": sk("delta")}]))["success"],
        true
    );
}

// upstream test_skill_size_limits.py
#[test]
fn size_limits() {
    let h = Home::new("");
    h.write_skill("big", "body");
    let r = h.ops(json!([{"action": "write_file", "name": "big", "file_path": "references/huge.md", "file_content": "x".repeat(1_048_577)}]));
    assert!(
        err(&r).contains("File content is 1,048,577 bytes (limit: 1,048,576 bytes / 1 MiB)"),
        "{r}"
    );
    let body = "y".repeat(100_001);
    let r =
        h.ops(json!([{"action": "create", "name": "huge", "content": skill_md("huge", &body)}]));
    assert!(err(&r).contains("SKILL.md content is 100,"), "{r}");
    let r = h.ops(json!([{"action": "create", "name": "longdesc", "content": format!("---\nname: longdesc\ndescription: {}\n---\nbody\n", "d".repeat(70))}]));
    assert!(
        err(&r).contains(
            "Description is 70 chars; a skill description must fit the 60-char skill index"
        ),
        "{r}"
    );
}

// approval/write_approval: skills.write_approval stages the whole batch as one pending write
// whose replay (/skills approve) applies it.
#[test]
fn gated_batch_stages_once_and_replays() {
    let h = Home::new("skills:\n  write_approval: true\n");
    let r = h.ops(json!([{"action": "create", "name": "probe", "content": sk("probe")},
        {"action": "write_file", "name": "probe", "file_path": "references/a.md", "file_content": "a"}]));
    assert_eq!(r["staged"], true, "{r}");
    assert!(!h.skills().join("probe").exists());
    let id = r["pending_id"].as_str().unwrap();
    let rec: Value = serde_json::from_slice(
        &fs::read(h.home.join(format!("pending/skills/{id}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(rec["payload"]["action"], "batch");
    assert_eq!(rec["summary"], "batch(2 ops: create, write_file) on probe");
    assert!(
        skill_pending_diff(&h.env, &rec)
            .starts_with("## op 1/2: create 'probe' — Use when probing batch ops. Behavior. (")
    );
    let out: Value =
        serde_json::from_str(&apply_skill_pending(&h.env, &rec["payload"], "foreground")).unwrap();
    assert_eq!(out["operations_applied"], 2, "{out}");
}

// upstream test_skill_ledger.py: every mutation lands one ledger row with before/after blobs.
#[test]
fn mutations_are_ledgered_and_rollbackable() {
    use hermes_tools::skills::ledger;
    let h = Home::new("");
    h.ops(json!([{"action": "create", "name": "probe", "content": sk("probe")}]));
    h.ops(json!([{"action": "patch", "name": "probe", "old_string": "Step 1.", "new_string": "Step 2."}]));
    let rows = ledger::list_entries(&h.env, Some("probe"), None);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["action"], "patch");
    assert_eq!(rows[0]["actor"], "agent");
    assert_eq!(rows[0]["evidence"]["session_id"], "sess");
    assert_eq!(rows[0]["before"].as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["id"].as_str().unwrap().len(), 12);
    let (ok, msg) = ledger::rollback_entry(&h.env, rows[0]["id"].as_str().unwrap());
    assert!(ok, "{msg}");
    assert!(read(&h.skills().join("probe/SKILL.md")).contains("Step 1."));
    let usage: Value =
        serde_json::from_slice(&fs::read(h.skills().join(".usage.json")).unwrap()).unwrap();
    assert_eq!(usage["probe"]["created_by"], "learn");
    assert_eq!(usage["probe"]["patch_count"], 1);
}

// upstream test_skill_ledger_delta.py: unchanged paths are dropped from both sides.
#[test]
fn ledger_delta_drops_unchanged_paths() {
    let a = json!({"path": "/s/a", "sha256": "1"});
    let b1 = json!({"path": "/s/b", "sha256": "2"});
    let b2 = json!({"path": "/s/b", "sha256": "3"});
    let c = json!({"path": "/s/c", "sha256": "4"});
    let (before, after) =
        hermes_tools::skills::ledger::delta(&[a.clone(), b1.clone()], &[a, b2.clone(), c.clone()]);
    assert_eq!(before, vec![b1]);
    assert_eq!(after, vec![b2, c]);
}

// Background-review fork: must skill_view before writing; deletes need curator ownership.
#[test]
fn background_review_guards() {
    let mut h = Home::new("");
    h.write_skill("user-skill", "body");
    h.env.background_review = true;
    let r = h.ops(
        json!([{"action": "patch", "name": "user-skill", "old_string": "body", "new_string": "x"}]),
    );
    assert!(
        err(&r).contains("has not been loaded in this review turn"),
        "{r}"
    );
    hermes_tools::skills::catalog::skill_view(&h.env, "user-skill", None, false);
    let r = h.ops(
        json!([{"action": "patch", "name": "user-skill", "old_string": "body", "new_string": "x"}]),
    );
    assert_eq!(r["success"], true, "{r}");
    let r = h.ops(json!([{"action": "delete", "name": "user-skill", "absorbed_into": "other"}]));
    assert!(
        err(&r).contains("is not curator-managed (no usage record)")
            || err(&r).contains("not curator-managed"),
        "{r}"
    );
}
