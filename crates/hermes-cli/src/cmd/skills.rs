//! `hermes-rs skills list|audit|uninstall|trust|untrust` (local skills only; the hub is out).

use crate::cli::{SkillsArgs, SkillsCmd};
use hermes_tools::skills::{self, Env};
use serde_json::{Value, json};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) fn env(home: &Path) -> Env {
    Env {
        config: Arc::new(hermes_core::Config::load(home).unwrap_or_default()),
        home: home.to_path_buf(),
        platform: None,
        cwd: std::env::current_dir().unwrap_or_default(),
        session_id: String::new(),
        task_id: String::new(),
        background_review: false,
        ctx: None,
    }
}

fn disabled(cfg: &hermes_core::Config) -> Vec<String> {
    hermes_tools::toolsets::parse_config_string_list(
        cfg.get("skills.disabled").unwrap_or(&Value::Null),
    )
}

fn list(home: &Path, source: &str, enabled_only: bool) -> i32 {
    let e = env(home);
    let off = disabled(&e.config);
    let rows = skills::catalog::find_all_skills(&e, false);
    // ponytail: no hub lock file or bundled manifest in hermes-rs, so every installed skill is "local".
    if source == "hub" || source == "builtin" {
        println!("0 hub-installed, 0 builtin, 0 local — 0 enabled, 0 disabled\n");
        return 0;
    }
    let title = if enabled_only {
        "Installed Skills (enabled only)"
    } else {
        "Installed Skills"
    };
    println!("{title}");
    println!(
        "  {:<32} {:<20} {:<8} {:<8} Status",
        "Name", "Category", "Source", "Trust"
    );
    let (mut en, mut dis) = (0, 0);
    for s in &rows {
        let name = s["name"].as_str().unwrap_or("");
        let is_on = !off.iter().any(|d| d == name);
        if enabled_only && !is_on {
            continue;
        }
        if is_on {
            en += 1
        } else {
            dis += 1
        }
        println!(
            "  {name:<32} {:<20} {:<8} {:<8} {}",
            s["category"].as_str().unwrap_or(""),
            "local",
            "local",
            if is_on { "enabled" } else { "disabled" }
        );
    }
    let tail = if enabled_only {
        format!("{en} enabled shown")
    } else {
        format!("{en} enabled, {dis} disabled")
    };
    println!("0 hub-installed, 0 builtin, {} local — {tail}\n", en + dis);
    0
}

fn skill_dir(home: &Path, name: &str) -> Option<PathBuf> {
    let root = home.join("skills");
    let direct = root.join(name);
    if direct.join("SKILL.md").is_file() {
        return Some(direct);
    }
    skills::util::iter_skill_index_files(&root, "SKILL.md")
        .into_iter()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .find(|d| d.file_name().is_some_and(|f| f == name))
}

fn audit(home: &Path, name: Option<&str>) -> i32 {
    let root = home.join("skills");
    let dirs: Vec<PathBuf> = match name {
        Some(n) => match skill_dir(home, n) {
            Some(d) => vec![d],
            None => {
                println!("Skill '{n}' not found.");
                return 1;
            }
        },
        None => skills::util::iter_skill_index_files(&root, "SKILL.md")
            .into_iter()
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect(),
    };
    if dirs.is_empty() {
        println!("No skills to audit.");
        return 0;
    }
    for d in dirs {
        let r = skills::guard::scan_skill(&d, "local", None);
        println!("{}", skills::guard::format_scan_report(&r));
    }
    0
}

fn uninstall(home: &Path, name: &str, yes: bool) -> i32 {
    let Some(dir) = skill_dir(home, name) else {
        println!("Skill '{name}' not found.");
        return 1;
    };
    if !yes && std::io::stdin().is_terminal() {
        print!("Remove skill '{name}' ({})? [y/N] ", dir.display());
        let _ = std::io::stdout().flush();
        let mut s = String::new();
        let _ = std::io::stdin().lock().read_line(&mut s);
        if !matches!(s.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Cancelled.");
            return 0;
        }
    }
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {
            println!("Removed skill '{name}'.");
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn find_project_root() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut cur = std::env::current_dir().ok()?;
    loop {
        if cur.join(".git").exists() {
            return (Some(&cur) != home.as_ref()).then_some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn trust(home: &Path, path: Option<&str>, untrust: bool) -> i32 {
    let root = match path {
        Some(p) => {
            let r = crate::images::resolve_path(p);
            match std::fs::canonicalize(&r) {
                Ok(r) if r.is_dir() => r,
                _ => {
                    println!("Not a directory: {}", r.display());
                    return 0;
                }
            }
        }
        None => match find_project_root() {
            Some(r) => r,
            None => {
                println!(
                    "Not inside a git checkout. Run from a project directory or pass the project root path explicitly."
                );
                return 0;
            }
        },
    };
    let cfg = hermes_core::Config::load(home).unwrap_or_default();
    let trusted = hermes_tools::toolsets::parse_config_string_list(
        cfg.get("skills.trusted_project_dirs")
            .unwrap_or(&Value::Null),
    );
    let same =
        |t: &String| std::fs::canonicalize(crate::images::resolve_path(t)).is_ok_and(|p| p == root);
    let root_s = root.display().to_string();
    let write = |v: Vec<String>| {
        hermes_core::config::write_config_key(home, "skills.trusted_project_dirs", Some(json!(v)))
    };
    if untrust {
        let kept: Vec<String> = trusted.iter().filter(|t| !same(t)).cloned().collect();
        if kept.len() == trusted.len() {
            println!("{root_s} was not trusted.");
            return 0;
        }
        if let Err(e) = write(kept) {
            eprintln!("Error: {e}");
            return 1;
        }
        println!("Untrusted: {root_s}");
        println!("Project skills from this repo will no longer load.");
        return 0;
    }
    if trusted.iter().any(same) {
        println!("Already trusted: {root_s}");
    } else {
        let mut t = trusted.clone();
        t.push(root_s.clone());
        if let Err(e) = write(t) {
            eprintln!("Error: {e}");
            return 1;
        }
        println!("Trusted: {root_s}");
    }
    let subdirs = [".hermes/skills", ".agents/skills"];
    let count: usize = subdirs
        .iter()
        .map(|d| skills::util::iter_skill_index_files(&root.join(d), "SKILL.md").len())
        .sum();
    if count > 0 {
        println!(
            "{count} project skill(s) will load in sessions started inside this repo (they take precedence over same-named profile skills)."
        );
    } else {
        println!(
            "No project skills found yet — add them under {}.",
            subdirs.join(" or ")
        );
    }
    0
}

/// Entry.
pub fn run(home: &Path, a: SkillsArgs) -> i32 {
    match a.command.unwrap_or(SkillsCmd::List {
        source: "all".into(),
        enabled_only: false,
    }) {
        SkillsCmd::List {
            source,
            enabled_only,
        } => list(home, &source, enabled_only),
        SkillsCmd::Audit { name, .. } => audit(home, name.as_deref()),
        SkillsCmd::Uninstall { name, yes } => uninstall(home, &name, yes),
        SkillsCmd::Trust { path } => trust(home, path.as_deref(), false),
        SkillsCmd::Untrust { path } => trust(home, path.as_deref(), true),
    }
}
