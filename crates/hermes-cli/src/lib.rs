//! Command-line surface of hermes-rs: argument tree, startup (profile, `.env`, Python-owner
//! refusal), the REPL, one-shot chat and every subcommand.

pub mod chat;
pub mod cli;
pub mod cmd;
pub mod db;
pub mod doctor;
pub mod editor;
pub mod history;
pub mod images;
pub mod launch;
pub mod markdown;
pub mod repl;
pub mod setup;
pub mod skin;
pub mod slash;
pub mod text;
pub mod tui;
pub mod version;

use clap::Parser;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Exit with `code` (clamped to a byte).
pub fn exit(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// `-V`/`--version` among the top-level flags (before the subcommand).
fn wants_version(argv: &[String]) -> bool {
    for a in argv {
        if a == "-V" || a == "--version" {
            return true;
        }
        if a == "--" || !a.starts_with('-') {
            return false;
        }
    }
    false
}

/// Publish `.env` (and the managed overlay) into the process environment
/// (`load_hermes_dotenv`). Runs before any thread starts.
fn load_dotenv(home: &Path) {
    let base: std::collections::HashMap<String, String> = std::env::vars().collect();
    let managed = hermes_core::config::managed_dir();
    for (k, v) in hermes_core::dotenv::hermes_dotenv_assignments(home, managed.as_deref(), &base) {
        // SAFETY: single-threaded startup; no other thread reads the environment yet.
        unsafe { std::env::set_var(k, v) };
    }
}

/// Build the tokio runtime (workers = min(available_parallelism, 4)).
pub fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let n = std::thread::available_parallelism().map_or(2, |n| n.get().min(4));
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(n)
        .enable_all()
        .build()
}

/// Run an async command on a fresh runtime.
pub fn block_on<F: Future<Output = i32>>(f: F) -> i32 {
    block_on_value(f)
}

/// Run a future yielding any value on a fresh runtime (exit 1 when no runtime can start).
pub fn block_on_value<T>(f: impl Future<Output = T>) -> T {
    match runtime() {
        Ok(rt) => rt.block_on(f),
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1)
        }
    }
}

/// Refuse with exit 3 when a Python gateway owns `home`.
pub fn python_owner_guard(home: &Path) -> Result<(), i32> {
    hermes_gateway::owner::check_python_owner(home).map_err(|e| {
        eprintln!("{}", e.message);
        e.code
    })
}

/// Process entry (`hermes_cli.main:main`).
pub fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if wants_version(&argv) {
        println!("{}", version::long());
        return ExitCode::SUCCESS;
    }
    let resolver = hermes_core::home::Resolver::process();
    let over = match resolver.apply_profile_override(&argv) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{}", e.stderr);
            return exit(e.code);
        }
    };
    if let Some(w) = &over.warning {
        eprintln!("{w}");
    }
    if let Some(h) = &over.hermes_home {
        // SAFETY: single-threaded startup.
        unsafe { std::env::set_var("HERMES_HOME", h) };
    }
    let mut full = vec!["hermes-rs".to_string()];
    full.extend(over.argv);
    let args = match cli::Cli::try_parse_from(&full) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return exit(if e.use_stderr() { 2 } else { 0 });
        }
    };
    if args.version {
        println!("{}", version::long());
        return ExitCode::SUCCESS;
    }
    let sub = match &args.command {
        Some(cli::Command::Chat(c)) => Some(&c.common),
        _ => None,
    };
    let safe_mode = args.common.safe_mode || sub.is_some_and(|c| c.safe_mode);
    let ignore_cfg = args.common.ignore_user_config || sub.is_some_and(|c| c.ignore_user_config);
    // `_apply_safe_mode` / `_apply_user_config_bypass`.
    let mut bypass_env = Vec::new();
    if safe_mode {
        bypass_env.extend(["HERMES_SAFE_MODE", "HERMES_IGNORE_RULES"]);
    }
    if safe_mode || ignore_cfg {
        bypass_env.push("HERMES_IGNORE_USER_CONFIG");
    }
    for k in bypass_env {
        // SAFETY: single-threaded startup.
        unsafe { std::env::set_var(k, "1") };
    }
    let home = hermes_core::home::Resolver::process().hermes_home_warn();
    load_dotenv(&home);
    exit(dispatch(args, home))
}

fn load_config(home: &Path) -> hermes_core::Config {
    match hermes_core::Config::load(home) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            hermes_core::Config::default()
        }
    }
}

fn dispatch(args: cli::Cli, home: PathBuf) -> i32 {
    use cli::Command as C;
    let Some(command) = args.command else {
        return chat_entry(
            &home,
            &args.common,
            None,
            args.oneshot.as_deref(),
            args.usage_file.as_deref(),
        );
    };
    match command {
        C::Chat(c) => {
            let common = merge_common(&args.common, &c.common);
            chat_entry(&home, &common, Some(&c), None, args.usage_file.as_deref())
        }
        C::Config(a) => cmd::config::run(&home, a),
        C::Memory(a) => cmd::memory::run(&home, a),
        C::Stt(a) => cmd::stt::run(&home, a),
        C::Dashboard(a) => cmd::dashboard::run(&home, a),
        C::Gateway(a) => cmd::gateway::run(&home, a),
        C::Setup(a) => setup::run(&home, a),
        C::Doctor(a) => doctor::run(&home, a),
        C::Status(a) => cmd::status::run(&home, a),
        C::Cron(a) => cmd::cron::run(&home, a),
        C::Webhook(a) => cmd::webhook::run(&home, a),
        C::Hooks(a) => cmd::hooks::run(&home, a),
        C::Pairing(a) => cmd::pairing::run(&home, a),
        C::Skills(a) => cmd::skills::run(&home, a),
        C::Tools(a) => cmd::tools::run(&home, a),
        C::Mcp(a) => cmd::mcp::run(&home, a),
        C::Sessions(a) => cmd::sessions::run(&home, a),
        C::Insights(a) => cmd::insights::run(&home, a),
        C::Profile(a) => cmd::profile::run(&home, a),
        C::Logs(a) => cmd::logs::run(&home, a),
        C::Model(a) => cmd::model::run(&home, a),
    }
}

/// `chat` flags fall back to the top-level ones.
fn merge_common(top: &cli::Common, sub: &cli::Common) -> cli::Common {
    let mut c = sub.clone();
    macro_rules! opt {
        ($($f:ident),*) => {$( if c.$f.is_none() { c.$f = top.$f.clone(); } )*};
    }
    opt!(
        model, provider, reasoning, toolsets, resume, in_dir, continue_
    );
    macro_rules! flag {
        ($($f:ident),*) => {$( c.$f |= top.$f; )*};
    }
    flag!(
        no_restore_cwd,
        worktree,
        accept_hooks,
        yolo,
        pass_session_id,
        checkpoints,
        ignore_user_config,
        ignore_rules,
        safe_mode,
        tui,
        native,
        cli
    );
    if c.skills.is_empty() {
        c.skills = top.skills.clone();
    }
    c
}

/// Launch parameters from the shared flags.
fn launch_from(
    home: &Path,
    c: &cli::Common,
    chat_args: Option<&cli::ChatArgs>,
    env_flags: &[&'static str],
) -> launch::Launch {
    let split = |v: &[String]| -> Vec<String> {
        v.iter()
            .flat_map(|s| s.split(','))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    let resume = c.resume.clone().or_else(|| {
        c.continue_
            .as_deref()
            .and_then(|n| chat::continue_target(home, (!n.is_empty()).then_some(n)))
    });
    // `_requested_policy` + `env_launch_flags`: every `_POLICY` flag the user passed rides
    // `session.create`; `--max-turns 0` is a value, a false flag is absent.
    let mut policy = serde_json::Map::new();
    let mut put = |k: &str, v: serde_json::Value| {
        policy.insert(k.to_string(), v);
    };
    if let Some(r) = &c.reasoning {
        put("reasoning", r.clone().into());
    }
    if let Some(a) = chat_args {
        if let Some(n) = a.max_turns {
            put("max_turns", n.into());
        }
        if let Some(u) = &a.base_url {
            put("base_url", u.clone().into());
        }
        if let Some(k) = &a.api_key {
            put("api_key", k.clone().into());
        }
    }
    for (on, k) in [
        (c.ignore_rules, "ignore_rules"),
        (c.safe_mode, "safe_mode"),
        (c.ignore_user_config, "ignore_user_config"),
        (c.checkpoints, "checkpoints"),
        (c.accept_hooks, "accept_hooks"),
        (c.pass_session_id, "pass_session_id"),
    ] {
        if on {
            put(k, true.into());
        }
    }
    let mut yolo = c.yolo;
    for &k in env_flags {
        if k == "yolo" {
            yolo = true;
        } else {
            put(k, true.into());
        }
    }
    launch::Launch {
        home: home.to_path_buf(),
        resume,
        model: c.model.clone(),
        provider: c.provider.clone(),
        toolsets: split(c.toolsets.as_slice()),
        skills: split(&c.skills),
        yolo,
        policy,
        initial_prompt: None,
    }
}

/// `env_launch_flags`: the documented env equivalents of creation flags. The auto-started owner
/// does not inherit them, so they ride this session's `session.create`.
fn env_launch_flags(get: impl Fn(&str) -> Option<String>) -> Vec<&'static str> {
    [
        ("yolo", "HERMES_YOLO_MODE"),
        ("ignore_rules", "HERMES_IGNORE_RULES"),
        ("safe_mode", "HERMES_SAFE_MODE"),
        ("ignore_user_config", "HERMES_IGNORE_USER_CONFIG"),
        ("accept_hooks", "HERMES_ACCEPT_HOOKS"),
    ]
    .into_iter()
    .filter(|(_, env)| get(env).is_some_and(|v| hermes_tools::approval::context::is_truthy(&v)))
    .map(|(f, _)| f)
    .collect()
}

const SAFE_MODE_EXAMPLE: &str = "hermes-rs chat --safe-mode --provider openrouter --model anthropic/claude-sonnet-4 -q \"hello\"";

/// `gateway_chat.validate_options`: refuse options the owner cannot honour (exit 2) and a bypass
/// launch without an explicit model (exit 1), before connecting.
fn validate_options(
    c: &cli::Common,
    chat_args: Option<&cli::ChatArgs>,
    env_flags: &[&str],
) -> Result<(), (String, i32)> {
    let mut refused: Vec<(&str, &str)> = Vec::new();
    if c.worktree {
        refused.push((
            "--worktree",
            "`git worktree add <dir>`, then `hermes-rs --in <dir>`",
        ));
    }
    if c.no_restore_cwd {
        refused.push((
            "--no-restore-cwd",
            "`--in <dir>` (the gateway keeps the session's frozen cwd)",
        ));
    }
    if chat_args.is_some_and(|a| a.run_budget.is_some()) {
        refused.push(("--run-budget", "`agent.run_budget_seconds` in config.yaml"));
    }
    let titled = c.resume.is_none() && c.continue_.as_deref().is_some_and(|n| !n.is_empty());
    if chat_args.is_some_and(|a| a.create_if_missing) && !titled {
        refused.push((
            "--create-if-missing without -c <name>",
            "`-c <name> --create-if-missing`",
        ));
    }
    if !refused.is_empty() {
        let flags: Vec<&str> = refused.iter().map(|(f, _)| *f).collect();
        let mut msg = format!(
            "Unsupported gateway CLI options: {}. No local fallback or policy changes were made.",
            flags.join(", ")
        );
        for (f, w) in &refused {
            msg.push_str(&format!("\n  {f}: use {w}"));
        }
        return Err((msg, 2));
    }
    let bypass = c.safe_mode
        || c.ignore_user_config
        || env_flags
            .iter()
            .any(|f| matches!(*f, "safe_mode" | "ignore_user_config"));
    let resuming = c.resume.is_some() || c.continue_.is_some();
    if bypass && c.model.is_none() && !resuming {
        return Err((
            format!(
                "--safe-mode / --ignore-user-config (or HERMES_SAFE_MODE / HERMES_IGNORE_USER_CONFIG) \
                 read no profile default: pass --model explicitly.\n  Example: {SAFE_MODE_EXAMPLE}"
            ),
            1,
        ));
    }
    Ok(())
}

/// The log-file redactor (`RedactingFormatter`), unless `security.redact_secrets` is off.
pub(crate) fn log_redactor(config: &hermes_core::Config) -> Option<fn(&str) -> String> {
    fn redact(s: &str) -> String {
        hermes_tools::redact::redact_sensitive_text(
            s,
            hermes_tools::redact::Redact {
                force: true,
                ..Default::default()
            },
        )
    }
    hermes_core::config::redact_enabled(config).then_some(redact as fn(&str) -> String)
}

/// `_resolve_use_tui`: `--cli` > `--tui` > no TTY → classic > `HERMES_TUI=1` > `display.interface`.
pub fn use_tui(
    cli_flag: bool,
    tui_flag: bool,
    tty: bool,
    env_tui: Option<&str>,
    interface: Option<&str>,
) -> bool {
    if cli_flag {
        return false;
    }
    if tui_flag {
        return true;
    }
    if !tty {
        return false;
    }
    if env_tui == Some("1") {
        return true;
    }
    interface == Some("tui")
}

fn chat_entry(
    home: &Path,
    common: &cli::Common,
    chat_args: Option<&cli::ChatArgs>,
    oneshot: Option<&str>,
    usage_file: Option<&str>,
) -> i32 {
    if let Err(code) = python_owner_guard(home) {
        return code;
    }
    let env_flags = env_launch_flags(|k| std::env::var(k).ok());
    if let Err((msg, code)) = validate_options(common, chat_args, &env_flags) {
        eprintln!("Error: {msg}");
        return code;
    }
    let noninteractive =
        oneshot.is_some() || chat_args.is_some_and(|c| c.query.is_some() || c.query_file.is_some());
    if noninteractive && let Err(msg) = hermes_core::config::require_parseable_user_config(home) {
        // `_guard_noninteractive_user_config`: a one-shot run never falls back to defaults.
        eprintln!("Error: {msg}");
        return 2;
    }
    if let Some(dir) = &common.in_dir
        && let Err(e) = std::env::set_current_dir(dir)
    {
        eprintln!("Error: cannot change into {dir}: {e}");
        return 1;
    }
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    // First run without config.yaml: onboarding before the first chat (interactive only).
    if tty
        && oneshot.is_none()
        && chat_args.is_none_or(|c| c.query.is_none() && c.query_file.is_none())
        && !home.join("config.yaml").exists()
    {
        let code = setup::run_wizard(home, &setup::WizardOptions::default());
        if code != 0 {
            return code;
        }
    }
    let config = load_config(home);
    text::init(home, &config);
    let _ = hermes_core::logging::init(
        home,
        &config,
        hermes_core::logging::Mode::Cli,
        &hermes_core::logging::Options {
            verbose: chat_args.is_some_and(|c| c.verbose),
            redact: log_redactor(&config),
            ..Default::default()
        },
    );
    let mut launch = launch_from(home, common, chat_args, &env_flags);
    // `refresh_profile_hooks`: the owner has no TTY, so the first-use shell-hook consent is asked
    // here; a remote gateway or a bypass launch reads no profile hooks.
    let bypass = ["safe_mode", "ignore_user_config"]
        .iter()
        .any(|k| launch.policy.contains_key(*k));
    let remote = std::env::var("HERMES_TUI_GATEWAY_URL").is_ok_and(|u| !u.trim().is_empty());
    if !bypass && !remote {
        let accept = launch.policy.contains_key("accept_hooks");
        hermes_agent::hooks::Hooks::from_config(
            &config,
            home,
            hermes_agent::hooks::HooksOptions {
                accept_hooks: accept,
                interactive: tty,
                safe_worker: false,
            },
        )
        .record_consent_from_config(&config, accept);
    }
    if let Some(prompt) = oneshot {
        return block_on(repl::one_shot(
            launch,
            prompt.to_string(),
            None,
            repl::OneShotMode::Final,
            usage_file.map(PathBuf::from),
        ));
    }
    if let Some(c) = chat_args {
        let query = match (&c.query, &c.query_file) {
            (Some(q), _) => Some(q.clone()),
            (None, Some(f)) if f == "-" => {
                let mut s = String::new();
                let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut s);
                Some(s)
            }
            (None, Some(f)) => match std::fs::read_to_string(f) {
                Ok(s) => Some(s),
                Err(e) => {
                    eprintln!("Error: cannot read {f}: {e}");
                    return 1;
                }
            },
            (None, None) => None,
        };
        if let Some(q) = query {
            let seed = tty && !c.oneshot && !c.quiet && c.format == cli::OutputFormat::Text;
            if !seed {
                let mode = if c.format == cli::OutputFormat::StreamJson {
                    repl::OneShotMode::StreamJson
                } else if c.quiet {
                    repl::OneShotMode::Quiet
                } else {
                    repl::OneShotMode::Verbose
                };
                return block_on(repl::one_shot(
                    launch,
                    q,
                    c.image.clone(),
                    mode,
                    usage_file.map(PathBuf::from),
                ));
            }
            launch.initial_prompt = Some(q);
        }
    }
    let tui = use_tui(
        common.cli,
        common.tui,
        tty,
        std::env::var("HERMES_TUI").ok().as_deref(),
        config.get_str("display.interface"),
    );
    if tui {
        return block_on(async move {
            match tui::run(launch).await {
                Ok(code) => i32::from(code != ExitCode::SUCCESS),
                Err(e) => {
                    eprintln!("Error: {e}");
                    1
                }
            }
        });
    }
    block_on(repl::run(launch, config))
}

/// `display_hermes_home`: `~/…` when under the user's home.
pub fn dhh(home: &Path) -> String {
    let user = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    hermes_core::home::display_hermes_home(home, &user)
}

/// Python `{:,}` thousands grouping.
pub use hermes_agent::compress::text::commas as thousands;

/// Forced secret redaction (exports, `/save … redact`, MCP listings).
pub(crate) fn redact_force(s: &str) -> String {
    hermes_tools::redact::redact_sensitive_text(
        s,
        hermes_tools::redact::Redact {
            force: true,
            ..Default::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_flag_only_at_top_level() {
        let v = |a: &[&str]| wants_version(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(v(&["--version"]));
        assert!(v(&["--yolo", "-V"]));
        assert!(!v(&["chat", "--version"]));
        assert!(!v(&[]));
    }

    /// `_resolve_use_tui` precedence (`test_tui_launch` analogue of Go `tui_test.go`).
    #[test]
    fn tui_precedence() {
        assert!(!use_tui(true, true, true, Some("1"), Some("tui")));
        assert!(use_tui(false, true, false, None, None));
        assert!(!use_tui(false, false, false, Some("1"), Some("tui")));
        assert!(use_tui(false, false, true, Some("1"), Some("cli")));
        assert!(use_tui(false, false, true, None, Some("tui")));
        assert!(!use_tui(false, false, true, None, None));
    }

    fn chat(f: impl FnOnce(&mut cli::ChatArgs)) -> cli::ChatArgs {
        let mut a = cli::ChatArgs::default();
        f(&mut a);
        a
    }

    /// `test_unsupported_launch_options_fail_before_connection` /
    /// `test_refusals_name_the_replacement_and_a_runnable_safe_mode_example`.
    #[test]
    fn unsupported_launch_options_are_refused_with_their_replacement() {
        let c = cli::Common {
            worktree: true,
            ..Default::default()
        };
        let a = chat(|a| a.run_budget = Some(30.0));
        let (msg, code) = validate_options(&c, Some(&a), &[]).unwrap_err();
        assert_eq!(code, 2);
        assert!(msg.starts_with("Unsupported gateway CLI options: --worktree, --run-budget."));
        assert!(msg.contains("\n  --run-budget: use `agent.run_budget_seconds` in config.yaml"));
        let nr = cli::Common {
            no_restore_cwd: true,
            ..Default::default()
        };
        assert_eq!(validate_options(&nr, None, &[]).unwrap_err().1, 2);
        // A nameless --create-if-missing stays refused; `-c <name>` makes it valid.
        let cim = chat(|a| a.create_if_missing = true);
        let (msg, _) = validate_options(&cli::Common::default(), Some(&cim), &[]).unwrap_err();
        assert!(msg.contains("--create-if-missing without -c <name>"));
        let named = cli::Common {
            continue_: Some("work".into()),
            ..Default::default()
        };
        assert!(validate_options(&named, Some(&cim), &[]).is_ok());
    }

    #[test]
    fn bypass_launch_needs_an_explicit_model() {
        let safe = cli::Common {
            safe_mode: true,
            ..Default::default()
        };
        let (msg, code) = validate_options(&safe, None, &[]).unwrap_err();
        assert_eq!(code, 1);
        assert!(
            msg.contains("pass --model explicitly")
                && msg.contains("Example: hermes-rs chat --safe-mode")
        );
        // The env opt-in is a bypass too; resuming or naming a model passes.
        assert!(validate_options(&cli::Common::default(), None, &["ignore_user_config"]).is_err());
        let resumed = cli::Common {
            resume: Some("s".into()),
            ..safe.clone()
        };
        assert!(validate_options(&resumed, None, &[]).is_ok());
        let modelled = cli::Common {
            model: Some("m".into()),
            ..safe
        };
        assert!(validate_options(&modelled, None, &[]).is_ok());
    }

    /// `test_documented_env_opt_ins_ride_the_classic_create_and_bypass_needs_a_model` +
    /// `test_launch_key_flags_are_never_silently_dropped`.
    #[test]
    fn launch_policy_carries_every_flag_and_env_opt_in() {
        let env = env_launch_flags(|k| {
            matches!(
                k,
                "HERMES_YOLO_MODE"
                    | "HERMES_IGNORE_RULES"
                    | "HERMES_SAFE_MODE"
                    | "HERMES_ACCEPT_HOOKS"
            )
            .then(|| "1".to_string())
            .or_else(|| (k == "HERMES_IGNORE_USER_CONFIG").then(|| "true".into()))
        });
        let c = cli::Common {
            reasoning: Some("high".into()),
            checkpoints: true,
            pass_session_id: true,
            ..Default::default()
        };
        let a = chat(|a| {
            a.max_turns = Some(0);
            a.base_url = Some("http://h/v1".into());
            a.api_key = Some("k".into());
        });
        let l = launch_from(Path::new("/h"), &c, Some(&a), &env);
        assert!(l.yolo);
        assert_eq!(
            serde_json::Value::Object(l.policy),
            serde_json::json!({"reasoning": "high", "max_turns": 0, "base_url": "http://h/v1",
                "api_key": "k", "checkpoints": true, "pass_session_id": true, "ignore_rules": true,
                "safe_mode": true, "ignore_user_config": true, "accept_hooks": true})
        );
        assert!(env_launch_flags(|_| Some("0".into())).is_empty());
    }

    /// RevCoreState #1: log files are redacted unless `security.redact_secrets: false`.
    #[test]
    fn log_redactor_follows_security_redact_secrets() {
        let on = hermes_core::Config::default();
        let r = log_redactor(&on).expect("redaction on by default");
        assert!(!r("key sk-proj-abcdefghijklmnopqrstuvwxyz0123").contains("abcdefghijklmnop"));
        let off = hermes_core::Config {
            tree: serde_json::json!({"security": {"redact_secrets": false}}),
        };
        assert!(log_redactor(&off).is_none());
    }

    #[test]
    fn thousands_grouping() {
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(-999), "-999");
    }

    #[test]
    fn chat_flags_inherit_top_level() {
        let top = cli::Common {
            model: Some("top".into()),
            yolo: true,
            ..Default::default()
        };
        let sub = cli::Common {
            provider: Some("p".into()),
            ..Default::default()
        };
        let m = merge_common(&top, &sub);
        assert_eq!(
            (m.model.as_deref(), m.provider.as_deref(), m.yolo),
            (Some("top"), Some("p"), true)
        );
    }
}
