//! `hermes-rs memory …` (upstream `main_agent_cmds.py::cmd_memory`, `memory_setup.py::cmd_status`)
//! plus the Rust-own `memory backend <builtin|okf|sqlite>` switch.

use crate::cli::{MemoryArgs, MemoryCmd};
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

fn mark(on: bool) -> &'static str {
    if on { "enabled ✓" } else { "disabled ✗" }
}

/// `cmd_status` text (built-in section, provider, hermes-rs backend).
pub(crate) fn status_text(home: &Path, config: &hermes_core::Config) -> String {
    let b = |k: &str| config.get_bool(k).unwrap_or(true);
    let provider = config.get_str("memory.provider").unwrap_or("");
    let backend = config
        .get_str("hermes_rs.memory.backend")
        .unwrap_or("builtin");
    let toolsets_ok = b("memory.memory_enabled") || b("memory.user_profile_enabled");
    let mut o = vec![
        String::new(),
        "Memory status".to_string(),
        "─".repeat(40),
        "  Built-in (MEMORY.md / USER.md):".into(),
        format!(
            "    Memory injection:   {}",
            mark(b("memory.memory_enabled"))
        ),
        format!(
            "    User profile:       {}",
            mark(b("memory.user_profile_enabled"))
        ),
        format!("    Memory tool:        {}", mark(toolsets_ok)),
        format!(
            "  Provider:  {}",
            if provider.is_empty() {
                "(none — built-in only)"
            } else {
                provider
            }
        ),
        format!("  Backend:   {backend} (hermes_rs.memory.backend)"),
    ];
    match backend {
        "okf" => o.push(format!(
            "    Store:   {}",
            home.join("memories/wiki").display()
        )),
        "sqlite" => o.push(format!(
            "    Store:   {}",
            home.join("memories/memory.db").display()
        )),
        _ => {}
    }
    if !provider.is_empty() {
        o.push(String::new());
        o.push("  Plugin:    NOT installed ✗".into());
        o.push("  External memory providers are not available in hermes-rs (Python plugin system is out of scope).".into());
    }
    o.push(String::new());
    o.join("\n")
}

fn off(home: &Path) -> i32 {
    match hermes_core::config::write_config_key(
        home,
        "memory.provider",
        Some(serde_json::json!("")),
    ) {
        Ok(()) => {
            println!("\n  ✓ Memory provider: built-in only");
            println!("  Saved to config.yaml\n");
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

/// `yes` typed at the confirmation prompt (EOF or anything else cancels).
fn confirmed() -> bool {
    print!("\n  Type 'yes' to confirm: ");
    let _ = std::io::stdout().flush();
    let mut ans = String::new();
    if std::io::stdin().lock().read_line(&mut ans).unwrap_or(0) == 0 {
        println!("\n  Cancelled.\n");
        return false;
    }
    if ans.trim().to_lowercase() != "yes" {
        println!("  Cancelled.\n");
        return false;
    }
    true
}

/// `memory reset` on an article backend: `MEMORY.md`/`USER.md` are only mirrors, so the
/// articles themselves are removed (each removal re-mirrors the emptied index).
fn reset_articles(home: &Path, cfg: hermes_memory::MemoryConfig, yes: bool, target: &str) -> i32 {
    use hermes_memory::Target;
    let backend = cfg.backend.as_str();
    let mut cfg = cfg;
    // Reset clears stores even when the prompt has them switched off.
    cfg.memory_enabled = true;
    cfg.user_profile_enabled = true;
    let mut mem = match hermes_memory::ArticleMemory::open(
        &hermes_memory::memories_dir(home),
        cfg.backend,
        cfg,
    ) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    let wanted = |t: Target| match target {
        "memory" => t == Target::Memory,
        "user" => t == Target::User,
        _ => true,
    };
    let doomed: Vec<_> = match mem.articles() {
        Ok(v) => v.into_iter().filter(|a| wanted(a.target)).collect(),
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    if doomed.is_empty() {
        println!("\n  Nothing to reset — no {backend} memory articles found.\n");
        return 0;
    }
    let count = |t: Target| doomed.iter().filter(|a| a.target == t).count();
    println!("\n  This will permanently erase the following {backend} memory articles:");
    for (t, d) in [
        (Target::Memory, "agent notes"),
        (Target::User, "user profile"),
    ] {
        if count(t) > 0 {
            println!(
                "    ◆ {} ({d}) — {} articles",
                t.as_str(),
                hermes_core::group_thousands(count(t) as i64)
            );
        }
    }
    if !yes && !confirmed() {
        return 0;
    }
    for a in &doomed {
        let r = mem.handle(
            &serde_json::json!({"action": "remove", "id": a.id}),
            &mut hermes_memory::NoGate,
        );
        if serde_json::from_str::<serde_json::Value>(&r).is_ok_and(|v| v["success"] == false) {
            eprintln!("  ✗ {}: {r}", a.id);
            return 1;
        }
    }
    println!(
        "  ✓ Removed {} articles",
        hermes_core::group_thousands(doomed.len() as i64)
    );
    println!("\n  Memory reset complete. New sessions will start with a blank slate.\n");
    0
}

fn reset(home: &Path, yes: bool, target: &str) -> i32 {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    match hermes_memory::MemoryConfig::from_config(&config) {
        Ok(cfg) if cfg.backend != hermes_memory::Backend::Builtin => {
            return reset_articles(home, cfg, yes, target);
        }
        Ok(_) => {}
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    }
    let mem = home.join("memories");
    let disp = crate::dhh(home);
    let mut files = Vec::new();
    if matches!(target, "all" | "memory") {
        files.push(("MEMORY.md", "agent notes"));
    }
    if matches!(target, "all" | "user") {
        files.push(("USER.md", "user profile"));
    }
    let existing: Vec<_> = files
        .into_iter()
        .filter(|(f, _)| mem.join(f).exists())
        .collect();
    if existing.is_empty() {
        println!("\n  Nothing to reset — no memory files found in {disp}/memories/\n");
        return 0;
    }
    println!("\n  This will permanently erase the following memory files:");
    for (f, d) in &existing {
        let size = std::fs::metadata(mem.join(f)).map(|m| m.len()).unwrap_or(0);
        println!(
            "    ◆ {f} ({d}) — {} bytes",
            hermes_core::group_thousands(size as i64)
        );
    }
    if !yes && !confirmed() {
        return 0;
    }
    for (f, d) in &existing {
        if let Err(e) = std::fs::remove_file(mem.join(f)) {
            eprintln!("  ✗ {f}: {e}");
            return 1;
        }
        println!("  ✓ Deleted {f} ({d})");
    }
    println!("\n  Memory reset complete. New sessions will start with a blank slate.");
    println!("  Files were in: {disp}/memories/\n");
    0
}

/// Ask `Import existing entries? [Y/n]` (default yes).
fn ask_import() -> bool {
    print!("Import existing entries? [Y/n] ");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().lock().read_line(&mut s);
    !matches!(s.trim().to_lowercase().as_str(), "n" | "no")
}

/// `memory backend <name> [--import|--no-import]`.
pub(crate) fn switch(home: &Path, backend: &str, import: Option<bool>) -> i32 {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    let mcfg = match hermes_memory::MemoryConfig::from_config(&config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    let Some(to) = hermes_memory::Backend::parse(backend) else {
        eprintln!("Error: unknown memory backend '{backend}' (builtin | okf | sqlite)");
        return 2;
    };
    if mcfg.backend == to {
        println!("Memory backend is already {backend}.");
        return 0;
    }
    let import = import.unwrap_or_else(|| !std::io::stdin().is_terminal() || ask_import());
    let report = match hermes_memory::switch::switch_backend(home, &mcfg, to, import) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    if let Err(e) = hermes_core::config::write_config_key(
        home,
        "hermes_rs.memory.backend",
        Some(serde_json::json!(backend)),
    ) {
        eprintln!("Error: {e}");
        return 1;
    }
    println!("✓ Memory backend: {backend}");
    println!(
        "  Backup of previous memory: {}",
        report.backup_dir.display()
    );
    if import {
        println!(
            "  Imported {} entr{}.",
            report.imported,
            if report.imported == 1 { "y" } else { "ies" }
        );
    }
    for w in &report.warnings {
        println!("  ⚠ {w}");
    }
    0
}

/// Entry.
pub(crate) fn run(home: &Path, a: MemoryArgs) -> i32 {
    match a.command.unwrap_or(MemoryCmd::Status) {
        MemoryCmd::Status => {
            let config = hermes_core::Config::load(home).unwrap_or_default();
            println!("{}", status_text(home, &config));
            0
        }
        MemoryCmd::Off => off(home),
        MemoryCmd::Reset { yes, target } => reset(home, yes, &target),
        MemoryCmd::Backend {
            backend,
            import,
            no_import,
        } => switch(
            home,
            &backend,
            import.then_some(true).or(no_import.then_some(false)),
        ),
    }
}
