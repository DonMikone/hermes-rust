//! `hermes-rs profile list|use|create|delete|show|rename` (upstream `profile_cmd.py`, `profiles.py`).
// ponytail: no wrapper aliases, distributions, export/import or identity migration; profiles are
// directories with the upstream skeleton, tombstones on delete. Upgrade by porting profiles_remove.py.

use crate::cli::{ProfileArgs, ProfileCmd};
use hermes_core::constants::PROFILE_SKELETON_DIRS;
use hermes_core::home::{self, Resolver};
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

fn model_of(dir: &Path) -> String {
    let cfg = hermes_core::config::read_config_doc(&dir.join("config.yaml"))
        .ok()
        .flatten()
        .unwrap_or_default();
    match cfg.get("model") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Object(m)) => m
            .get("default")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

fn list(r: &Resolver) -> i32 {
    let names = r.list_profile_names();
    if names.is_empty() {
        println!("No profiles found.");
        return 0;
    }
    let active = r.active_profile_name();
    println!(
        "\n {:<16} {:<28} {:<12} {:<12} Distribution",
        "Profile", "Model", "Gateway", "Alias"
    );
    println!(
        " {}    {}    {}    {}    {}",
        "─".repeat(15),
        "─".repeat(27),
        "─".repeat(11),
        "─".repeat(11),
        "─".repeat(20)
    );
    for n in names {
        let dir = r.profile_dir(&n).unwrap_or_default();
        let marker = if n == active { " ◆" } else { "  " };
        let model = model_of(&dir);
        let model: String = if model.is_empty() {
            "—".into()
        } else {
            model.chars().take(26).collect()
        };
        let gw = if hermes_gateway::status::get_running_pid(&dir).is_some() {
            "running"
        } else {
            "stopped"
        };
        println!("{marker}{n:<15} {model:<28} {gw:<12} {:<12} —", "—");
    }
    for dir in r.named_profile_dirs(true) {
        let canon = dir
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        println!("  {canon:<15} {:<28} {:<12}", "—", "delete incomplete");
        if let Some(m) = home::delete_incomplete_message(&canon, Some(&dir)) {
            println!("{m}");
        }
    }
    println!();
    0
}

fn copy_tree(from: &Path, to: &Path, skip: &[&str]) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        let n = name.to_string_lossy();
        if skip.contains(&n.as_ref()) {
            continue;
        }
        let dest = to.join(&name);
        if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &dest, &[])?;
        } else if e.file_type()?.is_file() {
            std::fs::copy(e.path(), dest)?;
        }
    }
    Ok(())
}

fn create(
    r: &Resolver,
    name: &str,
    clone: bool,
    clone_all: bool,
    clone_from: Option<String>,
    no_skills: bool,
    description: Option<String>,
) -> i32 {
    let canon = match home::normalize_profile_name(name)
        .and_then(|n| home::validate_profile_name(&n).map(|_| n))
    {
        Ok(n) => n,
        Err(e) => {
            println!("Error: {e}");
            return 1;
        }
    };
    if canon == "default" || r.profile_exists(&canon) {
        println!("Error: Profile '{canon}' already exists.");
        return 1;
    }
    let dir = match r.profile_dir(&canon) {
        Ok(d) => d,
        Err(e) => {
            println!("Error: {e}");
            return 1;
        }
    };
    let source = clone_from
        .clone()
        .unwrap_or_else(|| r.active_profile_name());
    let src_dir = r.profile_dir(&source).unwrap_or_else(|_| r.default_root());
    let cloning = clone || clone_all || clone_from.is_some();
    if cloning && !src_dir.is_dir() {
        // `_resolve_clone_source`: never report a clone of nothing.
        println!(
            "Error: Source profile '{}' does not exist at {}",
            clone_from.as_deref().unwrap_or("active"),
            src_dir.display()
        );
        return 1;
    }
    let res: std::io::Result<()> = (|| {
        std::fs::create_dir_all(&dir)?;
        let _ = home::clear_named_profile_deleted(&dir);
        for d in PROFILE_SKELETON_DIRS {
            std::fs::create_dir_all(dir.join(d))?;
        }
        if clone_all {
            copy_tree(
                &src_dir,
                &dir,
                &[
                    "profiles",
                    "sessions",
                    "state.db",
                    "state.db-wal",
                    "state.db-shm",
                    "cron",
                    "backups",
                    "logs",
                    "gateway.pid",
                    "gateway.lock",
                    "gateway_state.json",
                    "gateway.sock",
                    "active_profile",
                    ".hermes_history",
                ],
            )?;
        } else if clone || clone_from.is_some() {
            for f in ["config.yaml", ".env", "SOUL.md"] {
                if src_dir.join(f).is_file() {
                    std::fs::copy(src_dir.join(f), dir.join(f))?;
                }
            }
            if src_dir.join("skills").is_dir() && !no_skills {
                copy_tree(&src_dir.join("skills"), &dir.join("skills"), &[])?;
            }
        }
        home::ensure_default_soul_md(&dir)?;
        if no_skills {
            std::fs::write(dir.join(".no-bundled-skills"), "")?;
        }
        if let Some(d) = &description {
            std::fs::write(
                dir.join("profile.yaml"),
                format!("description: {}\n", serde_json::Value::String(d.clone())),
            )?;
        }
        Ok(())
    })();
    if let Err(e) = res {
        println!("Error: {e}");
        return 1;
    }
    println!("\nProfile '{canon}' created at {}", dir.display());
    if clone_all {
        println!(
            "Full copy from {source} (excluding session history, cron jobs, backups, and snapshots)."
        );
    } else if clone || clone_from.is_some() {
        println!("Cloned config, .env, SOUL.md, and skills from {source}.");
    }
    println!("\nNext steps:");
    println!("  hermes-rs -p {canon} setup    Configure API keys and model");
    println!("  hermes-rs -p {canon} chat     Start chatting");
    println!("  hermes-rs -p {canon} gateway start   Start the messaging gateway");
    println!();
    0
}

fn delete(r: &Resolver, name: &str, yes: bool) -> i32 {
    let canon = home::normalize_profile_name(name).unwrap_or_else(|_| name.to_string());
    if canon == "default" {
        println!("Error: Cannot delete the default profile.");
        return 1;
    }
    if !r.profile_exists(&canon) {
        println!("Error: Profile '{canon}' does not exist.");
        return 1;
    }
    let dir = r.profile_dir(&canon).unwrap_or_default();
    if hermes_gateway::status::get_running_pid(&dir).is_some() {
        println!(
            "Error: Profile '{canon}' has a running gateway. Stop it first: hermes-rs -p {canon} gateway stop"
        );
        return 1;
    }
    if !yes {
        if !std::io::stdin().is_terminal() {
            println!("Error: refusing to delete without confirmation; pass --yes.");
            return 1;
        }
        print!(
            "Delete profile '{canon}' and all its data at {}? Type the profile name to confirm: ",
            dir.display()
        );
        let _ = std::io::stdout().flush();
        let mut s = String::new();
        let _ = std::io::stdin().lock().read_line(&mut s);
        if s.trim() != canon {
            println!("Cancelled.");
            return 0;
        }
    }
    let res = home::mark_named_profile_deleted(&dir, true).and_then(|_| {
        for e in std::fs::read_dir(&dir)? {
            let p = e?.path();
            if p.is_dir() {
                std::fs::remove_dir_all(&p)?
            } else {
                std::fs::remove_file(&p)?
            }
        }
        home::mark_named_profile_deleted(&dir, false)
    });
    if r.active_profile() == canon {
        let _ = r.set_active_profile("default");
    }
    match res {
        Ok(()) => {
            println!("Deleted profile '{canon}'.");
            0
        }
        Err(e) => {
            println!("Error: {e}");
            1
        }
    }
}

/// Entry.
pub(crate) fn run(_home: &Path, a: ProfileArgs) -> i32 {
    let r = Resolver::process();
    match a.command.unwrap_or(ProfileCmd::List) {
        ProfileCmd::List => list(&r),
        ProfileCmd::Use { profile_name } => match r.set_active_profile(&profile_name) {
            Ok(()) => {
                if profile_name == "default" {
                    println!("Switched to: default (~/.hermes)");
                } else {
                    println!("Switched to: {profile_name}");
                }
                0
            }
            Err(e) => {
                println!("Error: {e}");
                1
            }
        },
        ProfileCmd::Create {
            profile_name,
            clone,
            clone_all,
            clone_from,
            no_skills,
            description,
            ..
        } => create(
            &r,
            &profile_name,
            clone,
            clone_all,
            clone_from,
            no_skills,
            description,
        ),
        ProfileCmd::Delete { profile_name, yes } => delete(&r, &profile_name, yes),
        ProfileCmd::Show { profile_name } => {
            if !r.profile_exists(&profile_name) {
                println!("Error: Profile '{profile_name}' does not exist.");
                return 1;
            }
            let dir = r.profile_dir(&profile_name).unwrap_or_default();
            let model = model_of(&dir);
            println!("\nProfile: {profile_name}");
            println!("Path:    {}", dir.display());
            println!("Model:   {}", if model.is_empty() { "—" } else { &model });
            println!(
                "Gateway: {}",
                if hermes_gateway::status::get_running_pid(&dir).is_some() {
                    "running"
                } else {
                    "stopped"
                }
            );
            let skills =
                hermes_tools::skills::util::iter_skill_index_files(&dir.join("skills"), "SKILL.md")
                    .len();
            println!("Skills:  {skills} installed\n");
            0
        }
        ProfileCmd::Rename { old_name, new_name } => {
            let (Ok(from), Ok(to)) = (r.profile_dir(&old_name), r.profile_dir(&new_name)) else {
                println!("Error: invalid profile name");
                return 1;
            };
            if old_name == "default" || !r.profile_exists(&old_name) {
                println!("Error: Profile '{old_name}' does not exist or cannot be renamed.");
                return 1;
            }
            if r.profile_exists(&new_name) {
                println!("Error: Profile '{new_name}' already exists.");
                return 1;
            }
            if hermes_gateway::status::get_running_pid(&from).is_some() {
                println!("Error: Profile '{old_name}' has a running gateway. Stop it first.");
                return 1;
            }
            match std::fs::rename(&from, &to) {
                Ok(()) => {
                    if r.active_profile() == old_name {
                        let _ = r.set_active_profile(&new_name);
                    }
                    println!("Renamed profile '{old_name}' → '{new_name}'.");
                    0
                }
                Err(e) => {
                    println!("Error: {e}");
                    1
                }
            }
        }
    }
}
