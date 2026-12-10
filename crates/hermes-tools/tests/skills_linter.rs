//! Upstream `tests/tools/test_skill_linter.py` (contract).

use hermes_tools::skills::linter::{ERROR, LintFinding, WARNING, lint_content, lint_skill};
use std::collections::HashSet;
use std::fs;

const LIMIT: usize = 60;

const CLEAN: &str = "---
name: my-skill
description: Search arXiv papers by keyword, author, or ID.
version: 1.0.0
author: Hermes Agent
license: MIT
metadata:
  hermes:
    tags: [arxiv, research]
    related_skills: []
---

# My Skill

## Overview
Does a thing.

## When to Use
- When the user wants X.

## Procedure
1. Use `read_file` to load it.
";

fn rules(f: &[LintFinding]) -> HashSet<&'static str> {
    f.iter().map(|f| f.rule).collect()
}

fn lint(c: &str) -> Vec<LintFinding> {
    lint_content(c, None, LIMIT)
}

#[test]
fn clean_skill_has_no_findings() {
    assert_eq!(lint(CLEAN), vec![]);
}

#[test]
fn description_too_long_is_warning() {
    let f = lint(&CLEAN.replace(
        "Search arXiv papers by keyword, author, or ID.",
        &"x".repeat(80),
    ));
    assert!(rules(&f).contains("description-length"));
    assert!(f.iter().all(|f| f.severity == WARNING));
}

#[test]
fn marketing_words_flagged() {
    let f = lint(&CLEAN.replace(
        "Search arXiv papers by keyword, author, or ID.",
        "A powerful comprehensive tool.",
    ));
    let m = f
        .iter()
        .find(|f| f.rule == "description-marketing")
        .unwrap();
    assert!(
        m.message.contains("['powerful', 'comprehensive']"),
        "{}",
        m.message
    );
}

#[test]
fn shell_utility_reference_in_prose_flagged() {
    let f = lint(&CLEAN.replace("Use `read_file` to load it.", "Use `grep` to find it."));
    assert!(rules(&f).contains("shell-utility-reference"));
}

#[test]
fn shell_utility_inside_code_block_not_flagged() {
    let f = lint(&format!("{CLEAN}\n```bash\ngrep -r foo .\n```\n"));
    assert!(!rules(&f).contains("shell-utility-reference"));
}

#[test]
fn missing_metadata_block_warns() {
    let f = lint(
        "---\nname: bare-skill\ndescription: Does a thing briefly.\n---\n\n# Bare Skill\n\n## When to Use\n- now\n",
    );
    assert!(rules(&f).contains("missing-metadata"));
}

#[test]
fn missing_when_to_use_section_warns() {
    let f = lint(&CLEAN.replace("## When to Use\n- When the user wants X.\n", ""));
    assert!(rules(&f).contains("missing-section"));
}

#[test]
fn bad_name_format_is_error() {
    let f = lint(&CLEAN.replace("name: my-skill", "name: My_Skill!"));
    assert!(rules(&f).contains("name-format"));
    assert!(f.iter().any(|f| f.severity == ERROR));
}

#[test]
fn name_dir_mismatch_is_error() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("actual-dir");
    fs::create_dir(&d).unwrap();
    let f = lint_content(CLEAN, Some(&d), LIMIT);
    assert!(rules(&f).contains("name-dir-mismatch"));
    assert!(f.iter().any(|f| f.severity == ERROR));
}

#[test]
fn dangling_reference_link_flagged_and_present_not() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("my-skill");
    fs::create_dir_all(d.join("references")).unwrap();
    let f = lint_content(
        &format!("{CLEAN}\nSee references/missing.md for detail.\n"),
        Some(&d),
        LIMIT,
    );
    assert!(rules(&f).contains("dangling-reference"));
    fs::write(d.join("references/detail.md"), "x").unwrap();
    let f = lint_content(
        &format!("{CLEAN}\nSee references/detail.md for detail.\n"),
        Some(&d),
        LIMIT,
    );
    assert!(!rules(&f).contains("dangling-reference"));
}

#[test]
fn posix_primitive_needs_platforms() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("my-skill");
    fs::create_dir_all(d.join("scripts")).unwrap();
    fs::write(
        d.join("scripts/run.py"),
        "import fcntl\nfcntl.flock(1, 2)\n",
    )
    .unwrap();
    let f = lint_content(CLEAN, Some(&d), LIMIT);
    let g = f.iter().find(|f| f.rule == "platforms-gating").unwrap();
    assert!(g.message.contains("(run.py: ['fcntl'])"), "{}", g.message);
    let gated = CLEAN.replace(
        "version: 1.0.0",
        "version: 1.0.0\nplatforms: [linux, macos]",
    );
    assert!(!rules(&lint_content(&gated, Some(&d), LIMIT)).contains("platforms-gating"));
}

#[test]
fn forbidden_file_flagged() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("my-skill");
    fs::create_dir(&d).unwrap();
    fs::write(d.join("README.md"), "# readme").unwrap();
    assert!(rules(&lint_content(CLEAN, Some(&d), LIMIT)).contains("forbidden-file"));
}

#[test]
fn invalid_platforms_value_warns() {
    let f = lint(&CLEAN.replace(
        "version: 1.0.0",
        "version: 1.0.0\nplatforms: [linux, solaris]",
    ));
    let p = f.iter().find(|f| f.rule == "platforms-value").unwrap();
    assert_eq!(
        p.message,
        "platforms contains unrecognized value(s) ['solaris']; expected a subset of ['darwin', 'linux', 'macos', 'windows']."
    );
}

#[test]
fn lint_skill_reads_from_disk() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("my-skill");
    fs::create_dir(&d).unwrap();
    fs::write(d.join("SKILL.md"), CLEAN).unwrap();
    assert_eq!(lint_skill(&d.join("SKILL.md"), LIMIT).unwrap(), vec![]);
}

#[test]
fn author_caps_warned() {
    assert!(
        rules(&lint(
            &CLEAN.replace("author: Hermes Agent", "author: hermes agent")
        ))
        .contains("author-caps")
    );
}

#[test]
fn incident_log_shape_flagged_and_rule_shape_not() {
    let log = CLEAN.replace(
        "1. Use `read_file` to load it.",
        "In #12345 the watcher died; #23456 was the same; see PR #34567 and issue #45678 for the fix.",
    );
    let rule = CLEAN.replace(
        "1. Use `read_file` to load it.",
        "Launch the watcher from a directory that outlives the watch; a deleted cwd reads as a stall.",
    );
    assert!(rules(&lint(&log)).contains("incident-log-shape"));
    assert!(!rules(&lint(&rule)).contains("incident-log-shape"));
}

#[test]
fn references_sprawl_flagged_above_cap() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("my-skill");
    fs::create_dir_all(d.join("references")).unwrap();
    for i in 0..=60 {
        fs::write(d.join(format!("references/note-{i}.md")), "x").unwrap();
    }
    fs::write(d.join("SKILL.md"), CLEAN).unwrap();
    assert!(rules(&lint_skill(&d.join("SKILL.md"), LIMIT).unwrap()).contains("references-sprawl"));
    fs::remove_file(d.join("references/note-60.md")).unwrap();
    assert!(!rules(&lint_skill(&d.join("SKILL.md"), LIMIT).unwrap()).contains("references-sprawl"));
}

#[test]
fn oversized_body_flagged_above_budget_and_not_below() {
    let filler = "- Prefer the native tool; the shell path loses the structured result.\n";
    let n = 24_000 / filler.len();
    let over = format!("{CLEAN}{}", filler.repeat(n + 1));
    let under = format!("{CLEAN}{}", filler.repeat(n / 2));
    let found: Vec<_> = lint(&over)
        .into_iter()
        .filter(|f| f.rule == "oversized-body")
        .collect();
    assert!(!found.is_empty() && found[0].severity == WARNING);
    assert!(
        found[0].message.starts_with("SKILL.md body is 24,"),
        "{}",
        found[0].message
    );
    assert!(!rules(&lint(&under)).contains("oversized-body"));
}
