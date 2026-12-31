//! Dangerous-command detection behind the approval gate (`approval/detection/`).
//!
//! Pure command classification: no approval state, config reads or prompting. Host facts the
//! upstream detector reads from the process (user home, HERMES_HOME, the profile name, whether
//! `SUDO_PASSWORD` is configured) come from the [`DetectEnv`] bound with [`with_env`].

pub mod ansi_c;
pub mod applescript;
pub mod budget;
pub mod cli_rules;
pub mod deny_projection;
pub mod env_split;
pub mod fetch_exec;
pub mod grep_spans;
pub mod home_fold;
pub mod lifecycle;
pub mod patterns;
pub mod pystr;
pub mod quoted_args;
pub mod quoted_newlines;
pub mod remote_vcs;
pub mod shell_heredoc;
pub mod shell_tokens;
pub mod shlex;
pub mod sudo_stdin;
pub mod windows_hardline;
pub mod wmic;
pub mod wrappers;

pub use cli_rules::detect_cli_calls;
pub use patterns::{
    CONTENT_RULE_DESCRIPTIONS, PARSER_LIMIT_DESCRIPTION, SCAN_INCOMPLETE_DESCRIPTION,
    SMART_MANUAL_ONLY_DESCRIPTIONS, approval_key_aliases, detect_content_rule_keys,
    detect_dangerous_command, detect_hardline_command, hardline_scan_incomplete,
    normalize_command_for_detection,
};
pub use remote_vcs::detect_remote_writes;
pub use sudo_stdin::{SUDO_STDIN_DESCRIPTION, check_sudo_stdin_guard};

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

/// Host facts the detector folds into its reading of a command.
#[derive(Clone, Debug, Default)]
pub struct DetectEnv {
    /// The user's home (`$HOME` / `expanduser("~")`).
    pub home: String,
    /// The resolved Hermes home of the profile running the command.
    pub hermes_home: String,
    /// Name of the profile running the guard (`current_profile_name`), for the profile-flag
    /// gateway-lifecycle rule.
    pub profile: Option<String>,
    /// `SUDO_PASSWORD` is configured for this profile (switches the sudo stdin guard off).
    pub sudo_password: bool,
    /// `hermes_rs.approvals.cli_rules` is on.
    pub cli_rules: bool,
    pub local_appdata: String,
    pub appdata: String,
    pub userprofile: String,
    /// Basename of the executable hosting the gateway (upstream: the Python interpreter).
    pub host_exe: String,
}

impl DetectEnv {
    /// Facts of this process for the profile at `hermes_home`.
    pub fn from_process(hermes_home: &Path) -> DetectEnv {
        let var = |k: &str| std::env::var(k).unwrap_or_default();
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .or_else(|| std::env::home_dir().map(|p| p.to_string_lossy().into_owned()))
            .unwrap_or_default();
        DetectEnv {
            home,
            hermes_home: hermes_home.to_string_lossy().into_owned(),
            profile: Some(
                hermes_core::home::profile_layout_name(hermes_home)
                    .unwrap_or_else(|| "default".into()),
            ),
            sudo_password: false,
            cli_rules: false,
            local_appdata: var("LOCALAPPDATA"),
            appdata: var("APPDATA"),
            userprofile: var("USERPROFILE"),
            host_exe: std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|f| f.to_string_lossy().to_lowercase()))
                .unwrap_or_default(),
        }
    }
}

/// A bound [`DetectEnv`] with its homes resolved once (`realpath` is a syscall per component).
#[derive(Default)]
pub(crate) struct Bound {
    pub env: DetectEnv,
    pub home_real: String,
    pub hermes_home_real: String,
}

impl std::ops::Deref for Bound {
    type Target = DetectEnv;
    fn deref(&self) -> &DetectEnv {
        &self.env
    }
}

thread_local! {
    static ENV: RefCell<Option<Rc<Bound>>> = const { RefCell::new(None) };
}

/// Run `f` with `env` as the detector's host facts.
pub fn with_env<T>(env: &DetectEnv, f: impl FnOnce() -> T) -> T {
    let bound = Bound {
        env: env.clone(),
        home_real: home_fold::realpath(&env.home),
        hermes_home_real: home_fold::realpath(&env.hermes_home),
    };
    let prev = ENV.with(|e| e.replace(Some(Rc::new(bound))));
    struct Restore(Option<Rc<Bound>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = self.0.take();
            ENV.with(|e| *e.borrow_mut() = prev);
        }
    }
    let _restore = Restore(prev);
    f()
}

/// The bound host facts (an empty set when none is bound: no home folding).
pub(crate) fn env() -> Rc<Bound> {
    ENV.with(|e| e.borrow().clone()).unwrap_or_default()
}
