//! `hermes-rs config …` (upstream `hermes_cli/subcommands/config.py`, `config_show.py`).

use crate::cli::{ConfigArgs, ConfigCmd};
use hermes_core::config::{self as cfg, CmdOutput};
use serde_json::Value;
use std::path::Path;

fn emit(out: CmdOutput) -> i32 {
    for l in &out.stdout {
        println!("{l}");
    }
    for l in &out.stderr {
        eprintln!("{l}");
    }
    out.code
}

const API_KEYS: &[(&str, &str)] = &[
    ("OPENROUTER_API_KEY", "OpenRouter"),
    ("VOICE_TOOLS_OPENAI_KEY", "OpenAI (STT/TTS)"),
    ("EXA_API_KEY", "Exa"),
    ("PARALLEL_API_KEY", "Parallel"),
    ("FIRECRAWL_API_KEY", "Firecrawl"),
    ("TAVILY_API_KEY", "Tavily"),
    ("PERPLEXITY_API_KEY", "Perplexity"),
    ("BROWSERBASE_API_KEY", "Browserbase"),
    ("BROWSER_USE_API_KEY", "Browser Use"),
    ("FAL_KEY", "FAL"),
];

fn env_value(home: &Path, key: &str) -> Option<String> {
    cfg::get_env_value(home, key).filter(|v| !v.is_empty())
}

fn redact_key(v: Option<String>) -> String {
    match v {
        Some(v) => cfg::mask_secret(&v),
        None => "(not set)".into(),
    }
}

/// `show_config` (plain text).
pub(crate) fn show_text(home: &Path) -> String {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    let s = |k: &str, d: &str| {
        config
            .get(k)
            .map(hermes_core::pyjson::py_str)
            .unwrap_or_else(|| d.to_string())
    };
    let on_off = |k: &str, d: bool| {
        if config.get_bool(k).unwrap_or(d) {
            "on"
        } else {
            "off"
        }
    };
    let mut o: Vec<String> = vec![
        String::new(),
        "┌─────────────────────────────────────────────────────────┐".into(),
        "│              ☤ Hermes Configuration                    │".into(),
        "└─────────────────────────────────────────────────────────┘".into(),
    ];
    let section = |o: &mut Vec<String>, t: &str| {
        o.push(String::new());
        o.push(format!("◆ {t}"));
    };
    section(&mut o, "Paths");
    o.push(format!(
        "  Config:       {}",
        cfg::config_path(home).display()
    ));
    o.push(format!("  Secrets:      {}", cfg::env_path(home).display()));
    o.push(format!("  Install:      {}", crate::version::install_dir()));
    section(&mut o, "API Keys");
    for (k, name) in API_KEYS {
        o.push(format!("  {name:<14} {}", redact_key(env_value(home, k))));
    }
    let anthropic =
        env_value(home, "ANTHROPIC_API_KEY").or_else(|| env_value(home, "ANTHROPIC_TOKEN"));
    o.push(format!("  {:<14} {}", "Anthropic", redact_key(anthropic)));
    section(&mut o, "Model");
    o.push(format!(
        "  Model:        {}",
        hermes_core::pyjson::py_str(&cfg::redact_config_value(
            &config
                .get("model")
                .cloned()
                .unwrap_or(Value::String("not set".into()))
        ))
    ));
    o.push(format!("  Max turns:    {}", s("agent.max_turns", "")));
    section(&mut o, "Display");
    let personality = config
        .get_str("display.personality")
        .filter(|p| !p.is_empty())
        .unwrap_or("none");
    o.push(format!("  Personality:  {personality}"));
    o.push(format!(
        "  Reasoning:    {}",
        on_off("display.show_reasoning", true)
    ));
    o.push(format!(
        "  Bell:         complete={}, prompt={}",
        on_off("display.bell_on_complete", false),
        on_off("display.bell_on_prompt", false)
    ));
    o.push(format!(
        "  User preview: first {} line(s), last {} line(s)",
        s("display.user_message_preview.first_lines", "2"),
        s("display.user_message_preview.last_lines", "2")
    ));
    section(&mut o, "Terminal");
    let backend = config
        .get_str("terminal.backend")
        .unwrap_or("local")
        .to_string();
    o.push(format!("  Backend:      {backend}"));
    o.push(format!("  Working dir:  {}", s("terminal.cwd", ".")));
    o.push(format!("  Timeout:      {}s", s("terminal.timeout", "180")));
    if backend == "docker" {
        o.push(format!(
            "  Docker image: {}",
            s("terminal.docker_image", "")
        ));
    }
    section(&mut o, "Timezone");
    let tz = config.get_str("timezone").unwrap_or("");
    o.push(format!(
        "  Timezone:     {}",
        if tz.is_empty() { "(server-local)" } else { tz }
    ));
    section(&mut o, "Context Compression");
    let enabled = config.get_bool("compression.enabled").unwrap_or(true);
    o.push(format!(
        "  Enabled:      {}",
        if enabled { "yes" } else { "no" }
    ));
    if enabled {
        let f = |k: &str, d: f64| config.get(k).and_then(Value::as_f64).unwrap_or(d);
        o.push(format!(
            "  Threshold:    {:.0}%",
            f("compression.threshold", 0.5) * 100.0
        ));
        if let Some(tt) = config
            .get_i64("compression.threshold_tokens")
            .filter(|t| *t > 0)
        {
            o.push(format!(
                "  Token cap:    {} tokens (takes lower of ratio vs absolute)",
                hermes_core::group_thousands(tt)
            ));
        }
        o.push(format!(
            "  Target ratio: {:.0}% of threshold preserved",
            f("compression.target_ratio", 0.2) * 100.0
        ));
        o.push(format!(
            "  Protect last: {} messages",
            s("compression.protect_last_n", "20")
        ));
        o.push(format!(
            "  Protect first: {} non-system head messages",
            s("compression.protect_first_n", "3")
        ));
        let m = config.get_str("auxiliary.compression.model").unwrap_or("");
        o.push(format!(
            "  Model:        {}",
            if m.is_empty() { "(auto)" } else { m }
        ));
        let p = config
            .get_str("auxiliary.compression.provider")
            .unwrap_or("auto");
        if !p.is_empty() && p != "auto" {
            o.push(format!("  Provider:     {p}"));
        }
    }
    section(&mut o, "Messaging Platforms");
    for (label, key) in [
        ("Telegram", "TELEGRAM_BOT_TOKEN"),
        ("Discord", "DISCORD_BOT_TOKEN"),
    ] {
        let st = if env_value(home, key).is_some() {
            "configured"
        } else {
            "not configured"
        };
        o.push(format!("  {:<13} {st}", format!("{label}:")));
    }
    o.push(String::new());
    o.push("─".repeat(60));
    o.push("  hermes-rs config edit     # Edit config file".into());
    o.push("  hermes-rs config set <key> <value>".into());
    o.push("  hermes-rs setup           # Run setup wizard".into());
    o.join("\n")
}

/// `config check`: parse errors, the version stamp and unknown keys.
fn check(home: &Path) -> i32 {
    let path = cfg::config_path(home);
    if !path.exists() {
        println!(
            "No config.yaml at {} — defaults apply. Run 'hermes-rs setup'.",
            path.display()
        );
        return 0;
    }
    let raw = match cfg::read_config_doc(&path) {
        Ok(r) => r.unwrap_or_default(),
        Err(e) => {
            eprintln!("✗ {}: {e:?}", path.display());
            return 1;
        }
    };
    let mut issues = 0;
    if let Some(w) = cfg::version_warning(&raw) {
        println!("⚠ {w}");
        issues += 1;
    }
    for key in raw.keys() {
        if key.starts_with('_') || key == "hermes_rs" {
            continue;
        }
        let (ok, hint) = cfg::validate_config_key(key);
        if !ok {
            println!(
                "⚠ {}",
                hint.unwrap_or_else(|| format!("'{key}' is not a recognized config key"))
            );
            issues += 1;
        }
    }
    if issues == 0 {
        println!(
            "✓ config.yaml is up to date (version {}).",
            cfg::CONFIG_VERSION
        );
    }
    0
}

/// Entry.
pub(crate) fn run(home: &Path, a: ConfigArgs) -> i32 {
    match a.command.unwrap_or(ConfigCmd::Show) {
        ConfigCmd::Show => {
            println!("{}", show_text(home));
            0
        }
        ConfigCmd::Edit => {
            let path = cfg::config_path(home);
            if !path.exists() {
                let _ = hermes_core::home::ensure_hermes_home(home);
                let _ = std::fs::write(&path, "");
            }
            let editor = crate::editor::command();
            let mut parts = editor.split_whitespace();
            let prog = parts.next().unwrap_or("vi");
            match std::process::Command::new(prog)
                .args(parts)
                .arg(&path)
                .status()
            {
                Ok(s) if s.success() => 0,
                Ok(_) => 1,
                Err(e) => {
                    eprintln!("Error: cannot start {prog}: {e}");
                    1
                }
            }
        }
        ConfigCmd::Get { key, json, raw } => match key {
            Some(k) => emit(cfg::get_value(home, &k, json, raw)),
            None => {
                eprintln!("Usage: hermes-rs config get <key>");
                2
            }
        },
        ConfigCmd::Set { key, value, force } => match (key, value) {
            (Some(k), Some(v)) => emit(cfg::set_value(home, &k, &v, force)),
            _ => {
                eprintln!("Usage: hermes-rs config set <key> <value>");
                2
            }
        },
        ConfigCmd::Unset { key } => match key {
            Some(k) => emit(cfg::unset_value(home, &k)),
            None => {
                eprintln!("Usage: hermes-rs config unset <key>");
                2
            }
        },
        ConfigCmd::Path => {
            println!("{}", cfg::config_path(home).display());
            0
        }
        ConfigCmd::EnvPath => {
            println!("{}", cfg::env_path(home).display());
            0
        }
        ConfigCmd::Check => check(home),
        ConfigCmd::Migrate => {
            println!(
                "hermes-rs does not migrate config files: migrate with upstream hermes ('hermes config migrate')."
            );
            0
        }
    }
}
