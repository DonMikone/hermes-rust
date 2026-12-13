//! `hermes-rs doctor [--fix]` (upstream `hermes_cli/doctor.py` check order, in-scope checks only).
//! `--fix` never migrates config: it prints "migrate with upstream hermes".

use crate::cli::DoctorArgs;
use std::path::Path;

#[derive(Default)]
struct Finding {
    issues: Vec<String>,
    manual: Vec<String>,
    fixed: usize,
}

fn mark(m: &str, t: &str, d: &str) {
    if d.is_empty() {
        println!("  {m} {t}");
    } else {
        println!("  {m} {t} {d}");
    }
}
fn ok(t: &str, d: &str) {
    mark("✓", t, d);
}
fn warn(t: &str, d: &str) {
    mark("⚠", t, d);
}
fn fail(t: &str, d: &str) {
    mark("✗", t, d);
}
fn info(t: &str) {
    println!("    → {t}");
}
fn section(t: &str) {
    println!("\n◆ {t}");
}

fn which(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p)
            .any(|d| d.join(cmd).is_file() || d.join(format!("{cmd}.exe")).is_file())
    })
}

fn ensure_dir(f: &mut Finding, fix: bool, p: &Path, label: &str) {
    if p.exists() {
        ok(&format!("{label} exists"), "");
    } else if fix {
        let _ = std::fs::create_dir_all(p);
        ok(&format!("Created {label}"), "");
        f.fixed += 1;
    } else {
        warn(
            &format!("{label} not found"),
            "(will be created on first use)",
        );
    }
}

/// Entry.
pub(crate) fn run(home: &Path, a: DoctorArgs) -> i32 {
    if let Some(id) = a.ack {
        println!("Unknown advisory ID: '{id}'. Known IDs: (none)");
        return 2;
    }
    let fix = a.fix;
    let dhh = crate::dhh(home);
    let config = hermes_core::Config::load(home).unwrap_or_default();
    let mut f = Finding::default();
    println!("\n┌─────────────────────────────────────────────────────────┐");
    println!("│                 🩺 Hermes Doctor                        │");
    println!("└─────────────────────────────────────────────────────────┘");

    section("MCP Server Security");
    let servers = config
        .get("mcp_servers")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    if servers.is_empty() {
        ok("No MCP servers configured", "");
    }
    for (name, cfg) in &servers {
        match cfg
            .as_object()
            .map(|c| hermes_mcp::validate_mcp_server_entry(name, c))
        {
            Some(p) if p.is_empty() => ok(name, "(entry valid)"),
            other => {
                let why = match other {
                    Some(p) => format!("({})", p.join("; ")),
                    None => "(not a mapping)".into(),
                };
                fail(name, &why);
                f.issues
                    .push(format!("Fix mcp_servers.{name} in {dhh}/config.yaml"));
            }
        }
    }

    section("Runtime");
    ok(&crate::version::line(), "");
    let (ma, mi, pa) = hermes_state::store::sqlite_version();
    ok(&format!("SQLite {ma}.{mi}.{pa}"), "(bundled, FTS5)");

    section("Configuration Files");
    let env = hermes_core::config::env_path(home);
    if env.exists() {
        ok(&format!("{dhh}/.env file exists"), "");
    } else if fix {
        let _ = std::fs::write(&env, "");
        let _ = hermes_core::fsutil::set_mode(&env, 0o600);
        ok(&format!("Created empty {dhh}/.env"), "");
        info("Run 'hermes-rs setup' to configure API keys");
        f.fixed += 1;
    } else {
        fail(&format!("{dhh}/.env file missing"), "");
        info("Run 'hermes-rs setup' to create one");
        f.issues.push("Run 'hermes-rs setup' to create .env".into());
    }
    let has_key = hermes_llm::profiles::PROVIDERS
        .iter()
        .flat_map(|p| p.key_env.iter())
        .chain(["HERMES_MODEL_API_KEY"].iter())
        .any(|k| hermes_core::config::get_env_value(home, k).is_some_and(|v| !v.is_empty()))
        || config
            .get_str("model.base_url")
            .is_some_and(|u| !u.is_empty());
    if has_key {
        ok("API key or custom endpoint configured", "");
    } else {
        warn(
            &format!("No API key found in {dhh}/.env or config.yaml"),
            "",
        );
        f.issues
            .push("Run 'hermes-rs setup' to configure API keys".into());
    }
    let cfg_path = hermes_core::config::config_path(home);
    if cfg_path.exists() {
        ok(&format!("{dhh}/config.yaml exists"), "");
        if let Ok(Some(raw)) = hermes_core::config::read_config_doc(&cfg_path)
            && let Some(w) = hermes_core::config::version_warning(&raw)
        {
            warn(&w, "");
            if fix {
                info("hermes-rs does not migrate config files: migrate with upstream hermes.");
            }
            f.manual
                .push("Migrate config.yaml with upstream hermes ('hermes config migrate')".into());
        }
    } else {
        warn("config.yaml not found", "(using defaults)");
    }

    section("Dashboard Sign-in");
    if !config.webui_enabled() {
        ok("Web UI disabled", "(hermes_rs.webui.enabled: false)");
    } else if config
        .get("dashboard.basic_auth")
        .is_some_and(|v| !v.is_null())
    {
        ok("dashboard.basic_auth configured", "");
    } else {
        warn(
            "Web UI enabled without dashboard.basic_auth",
            "(loopback launch links only)",
        );
        info("Set a password: hermes-rs dashboard password");
    }

    section("Directory Structure");
    ensure_dir(&mut f, fix, home, &dhh);
    for d in hermes_core::constants::HOME_SUBDIRS {
        ensure_dir(&mut f, fix, &home.join(d), &format!("{dhh}/{d}/"));
    }
    if home.join("SOUL.md").is_file() {
        ok(&format!("{dhh}/SOUL.md exists (persona configured)"), "");
    } else if fix {
        let _ = hermes_core::home::ensure_default_soul_md(home);
        ok(&format!("Created {dhh}/SOUL.md with basic template"), "");
        f.fixed += 1;
    } else {
        warn(
            &format!("{dhh}/SOUL.md not found"),
            "(create it to give Hermes a custom personality)",
        );
    }
    match crate::db::open_ro(home) {
        None => info(&format!(
            "{dhh}/state.db not created yet (will be created on first session)"
        )),
        Some(s) => match s.read_only() {
            Some(hermes_state::ReadOnly::Schema(v)) => {
                warn(
                    &format!("{dhh}/state.db schema v{v} differs from supported v35"),
                    "(opened read-only)",
                );
                f.manual
                    .push("Run upstream hermes once to migrate state.db".into());
            }
            _ => ok(&format!("{dhh}/state.db opens (schema v35)"), ""),
        },
    }
    let cron = home.join("cron");
    let probe = cron.join(".doctor-write-probe");
    if std::fs::create_dir_all(&cron)
        .and_then(|_| std::fs::write(&probe, b""))
        .is_ok()
    {
        let _ = std::fs::remove_file(&probe);
        ok(&format!("{dhh}/cron/ store is writable"), "");
    } else {
        warn(
            &format!("{dhh}/cron/ is NOT writable — scheduled cron jobs are being skipped"),
            "",
        );
        f.issues.push(format!("Make {dhh}/cron/ writable"));
    }

    section("Gateway");
    if let Err(e) = hermes_gateway::owner::check_python_owner(home) {
        warn("A Python Hermes gateway owns this profile", "");
        info(&e.message);
    } else if let Some(pid) = hermes_gateway::status::get_running_pid(home) {
        ok(&format!("Gateway running (PID {pid})"), "");
    } else {
        info("Gateway not running (CLI sessions start an on-demand owner)");
    }
    let ctx = hermes_gateway::service::ServiceCtx::detect(home);
    if ctx.installed(false) {
        ok("Gateway service installed", "");
    }

    section("External Tools");
    if which("git") {
        ok("git", "")
    } else {
        warn("git not found", "(optional)")
    }
    if which("rg") {
        ok("ripgrep (rg)", "(faster file search)");
    } else {
        warn("ripgrep (rg) not found", "(optional)");
    }
    let backend = config.get_str("terminal.backend").unwrap_or("local");
    if backend == "docker" {
        if which("docker") || which("podman") {
            ok("docker", "");
        } else {
            fail("Docker/Podman not found", "");
            f.issues
                .push("Install Docker or Podman, or set terminal.backend: local".into());
        }
    }
    if which("ffmpeg") {
        ok("ffmpeg", "(voice notes / STT)")
    } else {
        warn(
            "ffmpeg not found",
            "(optional — needed for voice transcription)",
        )
    }

    section("Memory Provider");
    let mb = config
        .get_str("hermes_rs.memory.backend")
        .unwrap_or("builtin");
    ok(&format!("Memory backend: {mb}"), "");
    if let Some(p) = config.get_str("memory.provider").filter(|p| !p.is_empty()) {
        warn(
            &format!("memory.provider '{p}' is a Python plugin"),
            "(not available in hermes-rs)",
        );
        info("Disable it: hermes-rs memory off");
    }

    section("Local STT");
    match hermes_stt::local::configured_quant(&config) {
        Ok(q) if hermes_stt::local::model_path(home, q).exists() => {
            ok(&format!("cohere-transcribe {} installed", q.name), "")
        }
        Ok(_) => info("Local STT not installed (optional): hermes-rs stt install"),
        Err(e) => {
            fail(&e.to_string(), "");
            f.issues.push("Fix hermes_rs.stt.quant".into());
        }
    }

    section("Profiles");
    let r = hermes_core::home::Resolver::process();
    ok(
        &format!(
            "{} profile(s): {}",
            r.list_profile_names().len(),
            r.list_profile_names().join(", ")
        ),
        "",
    );
    for d in r.named_profile_dirs(true) {
        let canon = d
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        warn(&format!("Profile '{canon}' delete incomplete"), "");
        f.manual.push(format!(
            "Finish deleting profile '{canon}': hermes-rs profile delete {canon} --yes"
        ));
    }

    println!();
    let remaining: Vec<&String> = f.issues.iter().chain(f.manual.iter()).collect();
    let numbered: String = remaining
        .iter()
        .enumerate()
        .map(|(i, s)| format!("  {}. {s}\n", i + 1))
        .collect();
    if fix && f.fixed > 0 {
        println!("{}", "─".repeat(60));
        print!("  Fixed {} issue(s).", f.fixed);
        if !remaining.is_empty() {
            print!(" {} issue(s) require manual intervention.", remaining.len());
        }
        println!("\n");
        print!("{numbered}");
    } else if !remaining.is_empty() {
        println!("{}", "─".repeat(60));
        println!("  Found {} issue(s) to address:\n", remaining.len());
        print!("{numbered}");
        if !fix && !f.issues.is_empty() {
            println!("  Tip: run 'hermes-rs doctor --fix' to auto-fix what's possible.");
        }
    } else {
        println!("{}", "─".repeat(60));
        println!("  All checks passed! 🎉");
    }
    println!();
    i32::from(!remaining.is_empty())
}
