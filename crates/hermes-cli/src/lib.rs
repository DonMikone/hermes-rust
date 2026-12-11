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
    let chat_overrides = matches!(&args.command,
        Some(cli::Command::Chat(c)) if c.common.ignore_user_config || c.common.safe_mode);
    if args.common.ignore_user_config || args.common.safe_mode || chat_overrides {
        // SAFETY: single-threaded startup.
        unsafe { std::env::set_var("HERMES_IGNORE_USER_CONFIG", "1") };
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
fn launch_from(home: &Path, c: &cli::Common) -> launch::Launch {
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
    launch::Launch {
        home: home.to_path_buf(),
        resume,
        model: c.model.clone(),
        provider: c.provider.clone(),
        toolsets: split(c.toolsets.as_slice()),
        skills: split(&c.skills),
        yolo: c.yolo,
        initial_prompt: None,
    }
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
            ..Default::default()
        },
    );
    let mut launch = launch_from(home, common);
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
