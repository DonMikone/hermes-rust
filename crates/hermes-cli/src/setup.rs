//! `hermes-rs setup`: the hermes-rs onboarding (plan "Onboarding"). Answers become a [`Plan`]
//! (config writes, `.env` writes, follow-up actions) through the pure [`plan`]; the interactive
//! layer only asks questions and applies the plan. Writes only upstream keys plus `hermes_rs.*`.

use crate::cli::SetupArgs;
use serde_json::{Value, json};
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

/// Memory/USER size presets (chars): (label, memory, user).
pub(crate) const SIZE_PRESETS: [(&str, usize, usize); 3] = [
    ("Small", 2200, 1375),
    ("Medium", 4400, 2750),
    ("Large", 8800, 5500),
];

/// Chars per token for the preset estimate.
pub(crate) const CHARS_PER_TOKEN: f64 = 2.75;

/// Env var holding a custom endpoint's key (`model.api_key: ${HERMES_MODEL_API_KEY}`).
// ponytail: upstream derives a per-endpoint `HERMES_CUSTOM_<HOST>_<HASH>_API_KEY`; one shared
// variable covers the single custom endpoint the wizard configures.
pub(crate) const CUSTOM_KEY_ENV: &str = "HERMES_MODEL_API_KEY";

/// A messaging platform answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PlatformAnswer {
    pub(crate) token: String,
    pub(crate) allowed_users: String,
    /// Server URL (Mattermost only).
    pub(crate) url: String,
    /// App-level token `xapp-…` (Slack only).
    pub(crate) app_token: String,
}

/// Every onboarding answer (`None` = question skipped / keep current).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Answers {
    pub(crate) provider: Option<String>,
    pub(crate) api_key: Option<String>,
    pub(crate) model: Option<String>,
    /// `custom` provider endpoint.
    pub(crate) base_url: Option<String>,
    /// `builtin | okf | sqlite`.
    pub(crate) memory_backend: Option<String>,
    /// (memory_char_limit, user_char_limit).
    pub(crate) sizes: Option<(usize, usize)>,
    pub(crate) concise: Option<bool>,
    /// `Some(None)` = disabled; `Some(Some((host, port)))` = enabled.
    pub(crate) webui: Option<Option<(String, u16)>>,
    /// (quant, language).
    pub(crate) stt: Option<(String, String)>,
    pub(crate) telegram: Option<PlatformAnswer>,
    pub(crate) discord: Option<PlatformAnswer>,
    pub(crate) mattermost: Option<PlatformAnswer>,
    pub(crate) slack: Option<PlatformAnswer>,
}

/// What applying the answers changes.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Plan {
    /// Dotted config key → value.
    pub(crate) config: Vec<(String, Value)>,
    /// `.env` key → value.
    pub(crate) env: Vec<(String, String)>,
    /// Switch the memory backend (with import).
    pub(crate) memory_backend: Option<String>,
    /// Run `stt install --quant Q` with this default language.
    pub(crate) stt_install: Option<(String, String)>,
}

/// The `.env` variable a provider's API key goes to.
pub(crate) fn key_env_for(provider: &str) -> Option<String> {
    if provider == "custom" {
        return Some(CUSTOM_KEY_ENV.into());
    }
    hermes_llm::profiles::get(provider).and_then(|p| p.key_env.first().map(|s| s.to_string()))
}

/// Answers → config/env diff (pure).
pub(crate) fn plan(a: &Answers, current_backend: &str) -> Plan {
    let mut p = Plan::default();
    if let Some(provider) = &a.provider {
        p.config.push(("model.provider".into(), json!(provider)));
        if provider == "custom" {
            if let Some(u) = &a.base_url {
                p.config.push(("model.base_url".into(), json!(u)));
            }
            if a.api_key.as_deref().is_some_and(|k| !k.is_empty()) {
                p.config.push((
                    "model.api_key".into(),
                    json!(format!("${{{CUSTOM_KEY_ENV}}}")),
                ));
            }
        }
        if let (Some(k), Some(env)) = (
            a.api_key.as_ref().filter(|k| !k.is_empty()),
            key_env_for(provider),
        ) {
            p.env.push((env, k.clone()));
        }
        if provider != "custom" {
            // `clear_model_endpoint_credentials(clear_base_url=True)`: a built-in provider
            // resolves its own endpoint and key; a stale custom one would capture its traffic.
            for k in [
                "base_url",
                "api_key",
                "api",
                "key_env",
                "api_key_env",
                "api_mode",
            ] {
                p.config.push((format!("model.{k}"), Value::Null));
            }
        }
    }
    if let Some(m) = a.model.as_ref().filter(|m| !m.is_empty()) {
        p.config.push(("model.default".into(), json!(m)));
    }
    if let Some(b) = &a.memory_backend
        && b != current_backend
    {
        p.memory_backend = Some(b.clone());
    }
    if let Some((m, u)) = a.sizes {
        p.config.push(("memory.memory_char_limit".into(), json!(m)));
        p.config.push(("memory.user_char_limit".into(), json!(u)));
    }
    if let Some(c) = a.concise {
        p.config.push(("hermes_rs.agent.concise".into(), json!(c)));
    }
    match &a.webui {
        Some(Some((host, port))) => {
            p.config
                .push(("hermes_rs.webui.enabled".into(), json!(true)));
            p.config.push(("hermes_rs.webui.host".into(), json!(host)));
            p.config.push(("hermes_rs.webui.port".into(), json!(port)));
        }
        Some(None) => p
            .config
            .push(("hermes_rs.webui.enabled".into(), json!(false))),
        None => {}
    }
    if let Some((q, lang)) = &a.stt {
        p.config.push(("hermes_rs.stt.quant".into(), json!(q)));
        p.stt_install = Some((q.clone(), lang.clone()));
    }
    for (name, ans, token_env, users_env) in [
        (
            "telegram",
            &a.telegram,
            "TELEGRAM_BOT_TOKEN",
            "TELEGRAM_ALLOWED_USERS",
        ),
        (
            "discord",
            &a.discord,
            "DISCORD_BOT_TOKEN",
            "DISCORD_ALLOWED_USERS",
        ),
    ] {
        if let Some(ans) = ans.as_ref().filter(|x| !x.token.is_empty()) {
            p.env.push((token_env.into(), ans.token.clone()));
            if !ans.allowed_users.is_empty() {
                p.env.push((users_env.into(), ans.allowed_users.clone()));
            }
            p.config
                .push((format!("platforms.{name}.enabled"), json!(true)));
        }
    }
    if let Some(mm) = a.mattermost.as_ref().filter(|x| !x.token.is_empty()) {
        let url = mm.url.trim_end_matches('/');
        if !url.is_empty() {
            p.env.push(("MATTERMOST_URL".into(), url.into()));
        }
        p.env.push(("MATTERMOST_TOKEN".into(), mm.token.clone()));
        let users = mm.allowed_users.replace(' ', "");
        if !users.is_empty() {
            p.env.push(("MATTERMOST_ALLOWED_USERS".into(), users));
        }
        p.config
            .push(("platforms.mattermost.enabled".into(), json!(true)));
    }
    if let Some(sl) = a.slack.as_ref().filter(|x| !x.token.is_empty()) {
        p.env.push(("SLACK_BOT_TOKEN".into(), sl.token.clone()));
        if !sl.app_token.is_empty() {
            p.env.push(("SLACK_APP_TOKEN".into(), sl.app_token.clone()));
        }
        let users = sl.allowed_users.replace(' ', "");
        if !users.is_empty() {
            p.env.push(("SLACK_ALLOWED_USERS".into(), users));
        }
        p.config
            .push(("platforms.slack.enabled".into(), json!(true)));
    }
    p
}

/// `~N tokens` for a char budget.
pub(crate) fn token_estimate(chars: usize) -> usize {
    (chars as f64 / CHARS_PER_TOKEN).round() as usize
}

/// Apply a plan to `home`.
pub(crate) fn apply(home: &Path, plan: &Plan) -> Result<(), String> {
    for (k, v) in &plan.env {
        hermes_core::dotenv::save_env_value(home, k, v)?;
    }
    for (k, v) in &plan.config {
        // `Null` = unset the key.
        hermes_core::config::write_config_key(home, k, (!v.is_null()).then(|| v.clone()))
            .map_err(|e| e.to_string())?;
    }
    if let Some(b) = &plan.memory_backend
        && crate::cmd::memory::switch(home, b, Some(true)) != 0
    {
        return Err(format!("memory backend switch to {b} failed"));
    }
    if let Some((q, lang)) = &plan.stt_install {
        let lang = (!lang.is_empty()).then_some(lang.as_str());
        if crate::block_on(crate::cmd::stt::install(home, Some(q), lang)) != 0 {
            return Err("local STT install failed (rerun 'hermes-rs stt install')".into());
        }
    }
    Ok(())
}

// ── interactive layer ─────────────────────────────────────────────────────────────────

/// A secret prompt without echo (upstream reads keys and tokens masked). Ctrl-C aborts setup.
fn ask_secret(q: &str) -> String {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
    print!("{q}: ");
    let _ = std::io::stdout().flush();
    if crossterm::terminal::enable_raw_mode().is_err() {
        return ask("", "");
    }
    let mut s = String::new();
    let mut aborted = false;
    while let Ok(ev) = read() {
        let Event::Key(k) = ev else { continue };
        if k.kind == KeyEventKind::Release {
            continue;
        }
        match k.code {
            KeyCode::Enter => break,
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                aborted = true;
                break;
            }
            KeyCode::Backspace => {
                s.pop();
            }
            KeyCode::Char(c) => s.push(c),
            _ => {}
        }
    }
    let _ = crossterm::terminal::disable_raw_mode();
    println!();
    if aborted {
        std::process::exit(130);
    }
    s.trim().to_string()
}

fn ask(q: &str, default: &str) -> String {
    if default.is_empty() {
        print!("{q}: ");
    } else {
        print!("{q} [{default}]: ");
    }
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    if std::io::stdin().lock().read_line(&mut s).unwrap_or(0) == 0 {
        return default.to_string();
    }
    let s = s.trim();
    if s.is_empty() {
        default.to_string()
    } else {
        s.to_string()
    }
}

fn yes_no(q: &str, default: bool) -> bool {
    let a = ask(
        &format!("{q} ({})", if default { "Y/n" } else { "y/N" }),
        "",
    );
    match a.to_lowercase().as_str() {
        "" => default,
        "y" | "yes" | "j" | "ja" => true,
        _ => false,
    }
}

fn choose(q: &str, options: &[String], default: usize) -> usize {
    println!("{q}");
    for (i, o) in options.iter().enumerate() {
        println!("  {}{}. {o}", if i == default { "▸" } else { " " }, i + 1);
    }
    loop {
        let a = ask("Choice", &(default + 1).to_string());
        if let Ok(n) = a.parse::<usize>()
            && (1..=options.len()).contains(&n)
        {
            return n - 1;
        }
        println!("Enter a number between 1 and {}.", options.len());
    }
}

fn providers() -> Vec<(&'static str, &'static str)> {
    let mut v: Vec<(&str, &str)> = hermes_llm::profiles::PROVIDERS
        .iter()
        .filter(|p| p.auth_type == "api_key" && !p.key_env.is_empty() && p.registry)
        .map(|p| (p.name, p.display_name))
        .collect();
    v.push(("custom", "Custom OpenAI-compatible endpoint"));
    v
}

fn q_model(home: &Path, a: &mut Answers, config: &hermes_core::Config) {
    println!("\n◆ Model provider");
    let list = providers();
    let current = config.get_str("model.provider").unwrap_or("openrouter");
    let def = list.iter().position(|(n, _)| *n == current).unwrap_or(0);
    let labels: Vec<String> = list.iter().map(|(n, d)| format!("{d} ({n})")).collect();
    let (name, _) = list[choose("Provider:", &labels, def)];
    a.provider = Some(name.to_string());
    if name == "custom" {
        a.base_url = Some(ask(
            "Base URL (e.g. http://127.0.0.1:8000/v1)",
            config.get_str("model.base_url").unwrap_or(""),
        ));
    }
    if let Some(env) = key_env_for(name) {
        let have = hermes_core::config::get_env_value(home, &env).is_some();
        let k = ask_secret(&format!(
            "API key ({env}){}",
            if have {
                ", Enter keeps the current one"
            } else {
                ""
            }
        ));
        a.api_key = (!k.is_empty()).then_some(k);
    }
    let suggested = hermes_llm::profiles::get(name)
        .and_then(|p| p.fallback_models.first().copied())
        .unwrap_or("");
    let cur = crate::cmd::status::model_label(config);
    let def = if cur == "(not set)" {
        suggested.to_string()
    } else {
        cur
    };
    a.model = Some(ask("Model", &def));
}

fn q_memory(a: &mut Answers, config: &hermes_core::Config) {
    println!("\n◆ Memory backend");
    let opts = [
        "builtin — MEMORY.md / USER.md (upstream format)".to_string(),
        "okf — Markdown wiki bundle (memories/wiki/)".to_string(),
        "sqlite — memories/memory.db with full-text search".to_string(),
    ];
    let names = ["builtin", "okf", "sqlite"];
    let cur = config
        .get_str("hermes_rs.memory.backend")
        .unwrap_or("builtin");
    let i = choose(
        "Backend:",
        &opts,
        names.iter().position(|n| *n == cur).unwrap_or(0),
    );
    a.memory_backend = Some(names[i].into());
    let title = if names[i] == "builtin" {
        "Memory/User size"
    } else {
        "Prompt budget for index/USER"
    };
    let mut labels: Vec<String> = SIZE_PRESETS
        .iter()
        .map(|(l, m, u)| {
            format!(
                "{l}: MEMORY {m} chars (~{} tokens), USER {u} chars (~{} tokens)",
                token_estimate(*m),
                token_estimate(*u)
            )
        })
        .collect();
    labels.push("Custom".into());
    let p = choose(&format!("{title}:"), &labels, 1);
    a.sizes = Some(if p < SIZE_PRESETS.len() {
        (SIZE_PRESETS[p].1, SIZE_PRESETS[p].2)
    } else {
        let m = ask("MEMORY chars", "4400").parse().unwrap_or(4400);
        let u = ask("USER chars", "2750").parse().unwrap_or(2750);
        (m, u)
    });
}

fn q_agent(a: &mut Answers, config: &hermes_core::Config) {
    println!("\n◆ Response style");
    a.concise = Some(yes_no(
        "Concise mode (shortest precise answers, same language as you)?",
        config.concise(),
    ));
}

fn q_webui(a: &mut Answers, config: &hermes_core::Config) {
    println!("\n◆ Web UI");
    if yes_no(
        "Enable the web dashboard (downloaded on first start)?",
        config.webui_enabled(),
    ) {
        let host = ask("Host", config.webui_host());
        let port = ask("Port", &config.webui_port().to_string())
            .parse()
            .unwrap_or(9119);
        a.webui = Some(Some((host, port)));
    } else {
        a.webui = Some(None);
    }
}

fn q_stt(a: &mut Answers, config: &hermes_core::Config) {
    if let Err(e) = hermes_stt::local::ensure_loadable_platform() {
        println!("\n◆ Local speech-to-text: {e}");
        return;
    }
    println!("\n◆ Local speech-to-text (transcribe.cpp, cohere-transcribe-2.0-nano)");
    if !yes_no("Install local STT?", false) {
        return;
    }
    let qs = hermes_stt::QUANTS;
    let labels: Vec<String> = qs
        .iter()
        .map(|q| format!("{} ({} MB)", q.name, q.size / 1_000_000))
        .collect();
    let cur = config
        .get_str("hermes_rs.stt.quant")
        .unwrap_or(hermes_stt::local::DEFAULT_QUANT);
    let i = choose(
        "Quantization:",
        &labels,
        qs.iter().position(|q| q.name == cur).unwrap_or(3),
    );
    println!("Supported languages:");
    for (c, n) in hermes_stt::SUPPORTED_LANGUAGES {
        println!("  {c}  {n}");
    }
    let lang = loop {
        let l = ask(
            "Default language",
            config.get_str("stt.language").unwrap_or("en"),
        );
        if hermes_stt::local::language_hint(&l).is_some() {
            break l;
        }
        println!("Pick one of the codes above.");
    };
    a.stt = Some((qs[i].name.to_string(), lang));
}

/// Upstream `_write_slack_manifest_and_instruct`: the manifest is written before the token
/// prompts because the app has to be created from it first. Non-fatal.
fn write_slack_manifest(home: &Path) {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    let env = std::env::var("HERMES_LANGUAGE").ok();
    let lang = hermes_core::i18n::resolve_language(
        home,
        env.as_deref(),
        config.get_str("display.language"),
    );
    let manifest = hermes_platforms::slack::manifest::build_manifest(
        &hermes_platforms::slack::manifest::ManifestOpts {
            home: home.to_path_buf(),
            lang,
            ..Default::default()
        },
    );
    let target = home.join("slack-manifest.json");
    let payload = serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n";
    match std::fs::create_dir_all(home).and_then(|()| std::fs::write(&target, payload)) {
        Ok(()) => {
            println!("✓ Slack app manifest written to: {}", target.display());
            println!(
                "   Paste it into https://api.slack.com/apps → your app → Features → App Manifest → Edit, then Save.  Slack will prompt to reinstall if scopes or slash commands changed."
            );
            println!(
                "   Re-run `hermes-rs slack manifest --write` anytime to refresh after Hermes adds new commands."
            );
        }
        Err(e) => println!("⚠ Could not write Slack manifest: {e}"),
    }
}

fn q_platforms(home: &Path, a: &mut Answers) {
    println!("\n◆ Messaging (optional)");
    for (name, slot) in [("Telegram", &mut a.telegram), ("Discord", &mut a.discord)] {
        if yes_no(&format!("Connect {name}?"), false) {
            let token = ask_secret(&format!("{name} bot token"));
            let users = ask("Allowed user IDs (comma-separated, empty = pairing)", "");
            *slot = Some(PlatformAnswer {
                token,
                allowed_users: users,
                ..Default::default()
            });
        }
    }
    if yes_no("Connect Mattermost?", false) {
        println!("Works with any self-hosted Mattermost instance.");
        println!("   1. In Mattermost: Integrations → Bot Accounts → Add Bot Account");
        println!("   2. Copy the bot token");
        let url = ask("Mattermost server URL (e.g. https://mm.example.com)", "");
        let token = ask_secret("Bot token");
        let users = ask(
            "Allowed user IDs (comma-separated, leave empty for open access)",
            "",
        );
        a.mattermost = Some(PlatformAnswer {
            token,
            allowed_users: users,
            url,
            ..Default::default()
        });
    }
    if yes_no("Connect Slack?", false) {
        for line in [
            "Steps to create a Slack app:",
            "   1. Go to https://api.slack.com/apps → Create New App",
            "      Pick 'From an app manifest' — we'll generate one for you below.",
            "   2. Enable Socket Mode: Settings → Socket Mode → Enable",
            "      • Create an App-Level Token with 'connections:write' scope",
            "   3. Install to Workspace: Settings → Install App",
            "   4. After installing, invite the bot to channels: /invite @YourBot",
        ] {
            println!("{line}");
        }
        println!();
        write_slack_manifest(home);
        println!();
        let token = ask_secret("Slack Bot Token (xoxb-...)");
        if !token.is_empty() {
            let app_token = ask_secret("Slack App Token (xapp-...)");
            println!(
                "   To find a Member ID: click a user's name → View full profile → ⋮ → Copy member ID"
            );
            let users = ask(
                "Allowed user IDs (comma-separated, leave empty to deny everyone except paired users)",
                "",
            );
            a.slack = Some(PlatformAnswer {
                token,
                allowed_users: users,
                app_token,
                ..Default::default()
            });
        }
    }
}

/// Options of [`run_wizard`].
#[derive(Clone, Debug, Default)]
pub(crate) struct WizardOptions {
    pub(crate) non_interactive: bool,
    pub(crate) reset: bool,
}

/// The full wizard (also the first-run onboarding).
pub(crate) fn run_wizard(home: &Path, o: &WizardOptions) -> i32 {
    let _ = hermes_core::home::ensure_hermes_home(home);
    if o.reset {
        let path = hermes_core::config::config_path(home);
        if path.exists() {
            let _ = hermes_core::config::backup_config(home, &path, "reset");
            let _ = std::fs::remove_file(&path);
        }
        println!("Configuration reset to defaults.");
    }
    if o.non_interactive || !std::io::stdin().is_terminal() {
        // Non-interactive: defaults only (Medium sizes, builtin memory), nothing asked; an
        // existing config keeps the user's limits.
        let fresh = !hermes_core::config::config_path(home).exists();
        let a = Answers {
            sizes: fresh.then_some((SIZE_PRESETS[1].1, SIZE_PRESETS[1].2)),
            ..Default::default()
        };
        return finish(home, &a);
    }
    let config = hermes_core::Config::load(home).unwrap_or_default();
    println!("☤ hermes-rs setup — {}\n", home.display());
    let mut a = Answers::default();
    q_model(home, &mut a, &config);
    q_memory(&mut a, &config);
    q_agent(&mut a, &config);
    q_webui(&mut a, &config);
    q_stt(&mut a, &config);
    q_platforms(home, &mut a);
    finish(home, &a)
}

fn finish(home: &Path, a: &Answers) -> i32 {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    let backend = config
        .get_str("hermes_rs.memory.backend")
        .unwrap_or("builtin")
        .to_string();
    let p = plan(a, &backend);
    if !hermes_core::config::config_path(home).exists() {
        // Seed an empty user file so the first-run check is satisfied even without answers.
        let _ = hermes_core::config::write_config_key(
            home,
            "_config_version",
            Some(json!(hermes_core::config::CONFIG_VERSION)),
        );
    }
    match apply(home, &p) {
        Ok(()) => {
            println!(
                "\n✓ Setup saved to {}",
                hermes_core::config::config_path(home).display()
            );
            println!("  Start chatting: hermes-rs");
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

/// One wizard section (`setup <section>`, `hermes-rs model`, `gateway setup`).
pub(crate) fn run_section(home: &Path, section: &str) -> i32 {
    if !std::io::stdin().is_terminal() {
        eprintln!("Error: setup {section} needs an interactive terminal.");
        return 1;
    }
    let config = hermes_core::Config::load(home).unwrap_or_default();
    let mut a = Answers::default();
    match section {
        "model" => q_model(home, &mut a, &config),
        "memory" => q_memory(&mut a, &config),
        "agent" => q_agent(&mut a, &config),
        "webui" => q_webui(&mut a, &config),
        "stt" => q_stt(&mut a, &config),
        "gateway" => q_platforms(home, &mut a),
        other => {
            eprintln!("Unknown setup section: {other}");
            return 2;
        }
    }
    finish(home, &a)
}

/// Entry.
pub(crate) fn run(home: &Path, a: SetupArgs) -> i32 {
    if let Some(s) = &a.section {
        return run_section(home, s);
    }
    run_wizard(
        home,
        &WizardOptions {
            non_interactive: a.non_interactive,
            reset: a.reset,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(p: &Plan) -> Vec<(&str, &Value)> {
        p.config.iter().map(|(k, v)| (k.as_str(), v)).collect()
    }

    #[test]
    fn full_answers_to_diff() {
        let a = Answers {
            provider: Some("openrouter".into()),
            api_key: Some("sk-or-123".into()),
            model: Some("anthropic/claude-sonnet-4.6".into()),
            memory_backend: Some("okf".into()),
            sizes: Some((4400, 2750)),
            concise: Some(true),
            webui: Some(Some(("127.0.0.1".into(), 9119))),
            stt: Some(("Q8_0".into(), "de".into())),
            telegram: Some(PlatformAnswer {
                token: "123:abc".into(),
                allowed_users: "42".into(),
                ..Default::default()
            }),
            discord: None,
            mattermost: Some(PlatformAnswer {
                token: "mmtok".into(),
                allowed_users: "u1, u2".into(),
                url: "https://mm.example.com/".into(),
                ..Default::default()
            }),
            slack: Some(PlatformAnswer {
                token: "xoxb-1".into(),
                allowed_users: "U01, U02".into(),
                app_token: "xapp-1".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let p = plan(&a, "builtin");
        assert_eq!(
            keys(&p),
            vec![
                ("model.provider", &json!("openrouter")),
                ("model.base_url", &Value::Null),
                ("model.api_key", &Value::Null),
                ("model.api", &Value::Null),
                ("model.key_env", &Value::Null),
                ("model.api_key_env", &Value::Null),
                ("model.api_mode", &Value::Null),
                ("model.default", &json!("anthropic/claude-sonnet-4.6")),
                ("memory.memory_char_limit", &json!(4400)),
                ("memory.user_char_limit", &json!(2750)),
                ("hermes_rs.agent.concise", &json!(true)),
                ("hermes_rs.webui.enabled", &json!(true)),
                ("hermes_rs.webui.host", &json!("127.0.0.1")),
                ("hermes_rs.webui.port", &json!(9119)),
                ("hermes_rs.stt.quant", &json!("Q8_0")),
                ("platforms.telegram.enabled", &json!(true)),
                ("platforms.mattermost.enabled", &json!(true)),
                ("platforms.slack.enabled", &json!(true)),
            ]
        );
        assert_eq!(
            p.env,
            vec![
                ("OPENROUTER_API_KEY".to_string(), "sk-or-123".to_string()),
                ("TELEGRAM_BOT_TOKEN".into(), "123:abc".into()),
                ("TELEGRAM_ALLOWED_USERS".into(), "42".into()),
                ("MATTERMOST_URL".into(), "https://mm.example.com".into()),
                ("MATTERMOST_TOKEN".into(), "mmtok".into()),
                ("MATTERMOST_ALLOWED_USERS".into(), "u1,u2".into()),
                ("SLACK_BOT_TOKEN".into(), "xoxb-1".into()),
                ("SLACK_APP_TOKEN".into(), "xapp-1".into()),
                ("SLACK_ALLOWED_USERS".into(), "U01,U02".into()),
            ]
        );
        assert_eq!(p.memory_backend.as_deref(), Some("okf"));
        assert_eq!(p.stt_install, Some(("Q8_0".into(), "de".into())));
    }

    #[test]
    fn only_upstream_or_hermes_rs_keys() {
        let a = Answers {
            provider: Some("custom".into()),
            base_url: Some("http://127.0.0.1:8000/v1".into()),
            api_key: Some("k".into()),
            webui: Some(None),
            sizes: Some((2200, 1375)),
            ..Default::default()
        };
        let p = plan(&a, "builtin");
        let allowed = ["model.", "memory.", "hermes_rs.", "platforms."];
        assert!(
            p.config
                .iter()
                .all(|(k, _)| allowed.iter().any(|a| k.starts_with(a)))
        );
        assert!(keys(&p).contains(&("model.api_key", &json!("${HERMES_MODEL_API_KEY}"))));
        assert!(keys(&p).contains(&("hermes_rs.webui.enabled", &json!(false))));
        assert_eq!(
            p.env,
            vec![("HERMES_MODEL_API_KEY".to_string(), "k".to_string())]
        );
    }

    /// RevCliPkg #2: switching custom → a built-in provider unsets the stale endpoint
    /// (`clear_model_endpoint_credentials`), applied against a real config.yaml.
    #[test]
    fn switching_to_builtin_provider_clears_custom_endpoint() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.yaml"),
            "model:\n  provider: custom\n  base_url: http://old/v1\n  api_key: ${HERMES_MODEL_API_KEY}\n  key_env: X\n  api_mode: chat_completions\n  default: m\n",
        )
        .unwrap();
        let a = Answers {
            provider: Some("openrouter".into()),
            ..Default::default()
        };
        apply(home.path(), &plan(&a, "builtin")).unwrap();
        let text = std::fs::read_to_string(home.path().join("config.yaml")).unwrap();
        assert!(text.contains("provider: openrouter") && text.contains("default: m"));
        for gone in ["base_url", "api_key", "key_env", "api_mode"] {
            assert!(!text.contains(gone), "{gone} left in {text}");
        }
    }

    #[test]
    fn same_backend_and_empty_answers_change_nothing() {
        let a = Answers {
            memory_backend: Some("builtin".into()),
            ..Default::default()
        };
        assert_eq!(plan(&a, "builtin"), Plan::default());
    }

    #[test]
    fn presets_and_token_estimate() {
        assert_eq!(SIZE_PRESETS[1], ("Medium", 4400, 2750));
        assert_eq!(token_estimate(4400), 1600);
        assert_eq!(token_estimate(2750), 1000);
    }
}
