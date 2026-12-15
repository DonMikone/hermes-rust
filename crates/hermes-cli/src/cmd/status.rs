//! `hermes-rs status [--full] [--deep]` (upstream `hermes_cli/status.py`).

use crate::cli::StatusArgs;
use serde_json::Value;
use std::path::Path;

fn mark(ok: bool) -> &'static str {
    if ok { "✓" } else { "✗" }
}

fn kv(label: &str, value: impl std::fmt::Display) {
    println!("  {label:<14}{value}");
}

fn section(t: &str) {
    println!("\n◆ {t}");
}

/// `_configured_model_label`.
pub(crate) fn model_label(config: &hermes_core::Config) -> String {
    let m = match config.get("model") {
        Some(Value::Object(o)) => o
            .get("default")
            .or(o.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    if m.trim().is_empty() {
        "(not set)".into()
    } else {
        m.trim().to_string()
    }
}

/// `_effective_provider_label` (requested provider, `custom` for a configured base URL).
pub(crate) fn provider_label(home: &Path, config: &hermes_core::Config) -> String {
    let requested = config
        .get_str("model.provider")
        .map(str::to_string)
        .or_else(|| hermes_core::config::get_env_value(home, "HERMES_INFERENCE_PROVIDER"))
        .unwrap_or_else(|| "auto".into());
    let base = config.get_str("model.base_url").unwrap_or("");
    let eff = if (requested == "openrouter" || requested == "auto") && !base.is_empty() {
        "custom".to_string()
    } else {
        requested
    };
    hermes_llm::profiles::get(&eff)
        .map(|p| p.display_name.to_string())
        .filter(|d| !d.is_empty())
        .unwrap_or(eff)
}

fn cron_summary(home: &Path) -> String {
    let f = home.join("cron/jobs.json");
    if !f.exists() {
        return "0".into();
    }
    match std::fs::read(&f).ok().and_then(|b| {
        serde_json::from_str::<Value>(String::from_utf8_lossy(&b).trim_start_matches('\u{feff}'))
            .ok()
    }) {
        Some(v) => {
            let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
            let active = jobs
                .iter()
                .filter(|j| j.get("enabled").is_none_or(|e| e.as_bool() != Some(false)))
                .count();
            format!("{active} active, {} total", jobs.len())
        }
        None => "(error reading jobs file)".into(),
    }
}

fn gateway_state(home: &Path) -> (bool, String) {
    match hermes_gateway::status::get_running_pid(home) {
        Some(pid) => (true, format!("running (PID {pid})")),
        None => (false, "stopped".into()),
    }
}

fn platforms(home: &Path, config: &hermes_core::Config) -> Vec<String> {
    let gw = hermes_gateway::GatewayConfig::load(home, config, &hermes_platforms::yaml_bridges());
    gw.enabled_platforms()
        .into_iter()
        .map(str::to_string)
        .collect()
}

const API_KEYS: &[(&str, &[&str])] = &[
    ("OpenRouter", &["OPENROUTER_API_KEY"]),
    ("OpenAI", &["OPENAI_API_KEY"]),
    ("Anthropic", &["ANTHROPIC_API_KEY", "ANTHROPIC_TOKEN"]),
    ("Gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
    ("DeepSeek", &["DEEPSEEK_API_KEY"]),
    ("Groq (STT)", &["GROQ_API_KEY"]),
    ("Exa", &["EXA_API_KEY"]),
    ("Firecrawl", &["FIRECRAWL_API_KEY"]),
    ("Tavily", &["TAVILY_API_KEY"]),
];

/// Entry.
pub(crate) fn run(home: &Path, a: StatusArgs) -> i32 {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    println!("\n┌─────────────────────────────────────────────────────────┐");
    println!("│                 ☤ Hermes Agent Status                  │");
    println!("└─────────────────────────────────────────────────────────┘");
    let (running, gw_text) = gateway_state(home);
    let plats = platforms(home, &config);
    if !(a.full || a.deep) {
        println!();
        kv("Model:", model_label(&config));
        kv("Provider:", provider_label(home, &config));
        kv("Gateway:", format!("{} {gw_text}", mark(running)));
        kv(
            "Platforms:",
            if plats.is_empty() {
                "none configured".into()
            } else {
                plats.join(", ")
            },
        );
        kv("Jobs:", cron_summary(home));
        println!("\n  Run 'hermes-rs status --full' for every section\n");
        return 0;
    }
    section("Environment");
    kv("Version:", crate::version::line());
    kv("Home:", home.display());
    kv(
        ".env file:",
        format!(
            "{} {}",
            mark(hermes_core::config::env_path(home).exists()),
            if hermes_core::config::env_path(home).exists() {
                "exists"
            } else {
                "not found"
            }
        ),
    );
    kv("Model:", model_label(&config));
    kv("Provider:", provider_label(home, &config));
    section("API Keys");
    for (label, envs) in API_KEYS {
        let v = envs
            .iter()
            .find_map(|e| hermes_core::config::get_env_value(home, e).filter(|v| !v.is_empty()));
        println!(
            "  {label:<12}  {} {}",
            mark(v.is_some()),
            v.map(|v| hermes_core::config::mask_secret(&v))
                .unwrap_or_else(|| "(not set)".into())
        );
    }
    section("Terminal Backend");
    kv(
        "Backend:",
        config.get_str("terminal.backend").unwrap_or("local"),
    );
    section("Messaging Platforms");
    for p in ["telegram", "discord", "mattermost", "slack", "webhook"] {
        let on = plats.iter().any(|x| x == p);
        println!(
            "  {p:<12}  {} {}",
            mark(on),
            if on { "configured" } else { "not configured" }
        );
    }
    section("Gateway Service");
    kv("Status:", format!("{} {gw_text}", mark(running)));
    let ctx = hermes_gateway::service::ServiceCtx::detect(home);
    kv(
        "Service:",
        if ctx.installed(false) {
            "installed"
        } else {
            "not installed"
        },
    );
    section("Scheduled Jobs");
    kv("Jobs:", cron_summary(home));
    section("Sessions");
    let n = crate::db::open_ro(home)
        .and_then(|s| s.session_count(&hermes_state::ListOptions::default()).ok())
        .unwrap_or(0);
    kv("Stored:", format!("{n} session(s)"));
    section("Memory");
    kv(
        "Backend:",
        config
            .get_str("hermes_rs.memory.backend")
            .unwrap_or("builtin"),
    );
    if a.deep {
        section("Deep Checks");
        let ok = home.join("state.db").exists();
        kv(
            "state.db:",
            format!(
                "{} {}",
                mark(ok),
                if ok {
                    "present"
                } else {
                    "missing (created on first chat)"
                }
            ),
        );
    }
    println!("\n{}", "─".repeat(60));
    println!("  Run 'hermes-rs doctor' for detailed diagnostics");
    println!("  Run 'hermes-rs setup' to configure\n");
    0
}
