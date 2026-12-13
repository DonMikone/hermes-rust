//! Hermes home and profile resolution, exactly as `hermes_constants.py`, `hermes_cli/profiles.py`
//! and `hermes_cli/main.py::_apply_profile_override`.
//!
//! All environment input goes through a [`Resolver`] snapshot so tests (and the gateway, which
//! evaluates other processes' environments) never mutate the process environment.

use crate::constants::{
    DEFAULT_SOUL_MD, DELETED_PROFILES_DIR, HERMES_HOME_MARKERS, HOME_SUBDIRS,
    PROFILE_IDENTITY_MARKERS, RESERVED_PROFILE_NAMES, TOMBSTONE_DELETED, TOMBSTONE_INCOMPLETE,
    is_legacy_template_soul, is_profile_id,
};
use crate::fsutil;
use crate::pyjson::py_repr;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// A home/profile failure with upstream's user-facing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeError {
    /// Missing, deleted or unfinished profile (upstream `FileNotFoundError`).
    NotFound(String),
    /// Invalid or reserved profile name (upstream `ValueError`).
    Invalid(String),
    /// Home skeleton unavailable (`HomeInitializationError`) or other I/O failure.
    Init(String),
}

impl std::fmt::Display for HomeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HomeError::NotFound(m) | HomeError::Invalid(m) | HomeError::Init(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for HomeError {}

/// Environment snapshot driving home resolution.
#[derive(Debug, Clone)]
pub struct Resolver {
    /// Resolve with Windows rules (`LOCALAPPDATA`, `%VAR%`).
    pub windows: bool,
    /// Environment variables (case-sensitive names).
    pub env: HashMap<String, String>,
    /// The user's home directory (`Path.home()`).
    pub user_home: PathBuf,
}

static FALLBACK_WARNED: AtomicBool = AtomicBool::new(false);

impl Resolver {
    /// Snapshot of this process.
    pub fn process() -> Self {
        let env: HashMap<String, String> = std::env::vars().collect();
        let user_home = env
            .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .or_else(std::env::home_dir)
            .unwrap_or_default();
        Resolver {
            windows: cfg!(windows),
            env,
            user_home,
        }
    }

    fn var(&self, k: &str) -> Option<&str> {
        self.env.get(k).map(String::as_str)
    }

    /// `HERMES_HOME`, stripped; `None` when unset or blank.
    pub fn hermes_home_env(&self) -> Option<&str> {
        self.var("HERMES_HOME")
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }

    /// Platform default home: `~/.hermes<suffix>` or `%LOCALAPPDATA%\hermes<suffix>`.
    pub fn platform_default_home(&self) -> PathBuf {
        let suffix = self.var("HERMES_DATA_DIR_SUFFIX").unwrap_or("");
        if self.windows {
            let base = self
                .var("LOCALAPPDATA")
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| self.user_home.join("AppData").join("Local"));
            return base.join(format!("hermes{suffix}"));
        }
        self.user_home.join(format!(".hermes{suffix}"))
    }

    /// `os.path.expanduser(os.path.expandvars(path))` (`_expand_hermes_home`).
    pub fn expand(&self, raw: &str) -> PathBuf {
        let s = expand_vars(raw, |k| self.var(k).map(str::to_owned), self.windows);
        if s == "~" {
            return self.user_home.clone();
        }
        if let Some(rest) = s.strip_prefix("~/").or_else(|| {
            if self.windows {
                s.strip_prefix("~\\")
            } else {
                None
            }
        }) {
            return self.user_home.join(rest);
        }
        PathBuf::from(s)
    }

    /// Effective home: `HERMES_HOME` (expanded) else the platform default (`get_process_hermes_home`).
    pub fn hermes_home(&self) -> PathBuf {
        match self.hermes_home_env() {
            Some(v) => self.expand(v),
            None => self.platform_default_home(),
        }
    }

    /// [`Resolver::hermes_home`] plus upstream's one-shot `[HERMES_HOME fallback]` stderr warning when
    /// `HERMES_HOME` is unset but a non-default profile is sticky (`get_hermes_home`).
    pub fn hermes_home_warn(&self) -> PathBuf {
        if self.hermes_home_env().is_none()
            && !FALLBACK_WARNED.swap(true, Ordering::Relaxed)
            && let Some(msg) = self.fallback_warning()
        {
            eprintln!("{msg}");
        }
        self.hermes_home()
    }

    /// The `[HERMES_HOME fallback]` text, when it applies (`_warn_profile_fallback_once`).
    pub fn fallback_warning(&self) -> Option<String> {
        let fallback = self.platform_default_home();
        let active = fs::read(fallback.join("active_profile")).ok()?;
        let active = String::from_utf8(active).ok()?;
        let active = active.trim();
        if active.is_empty() || active == "default" {
            return None;
        }
        let r = py_repr(&Value::String(active.to_owned()));
        Some(format!(
            "[HERMES_HOME fallback] HERMES_HOME is unset but active profile is {r}. Falling back to {}, which is the DEFAULT profile — not {r}. Any data this process writes will land in the wrong profile. The subprocess spawner should pass HERMES_HOME explicitly (see issue #18594).",
            fallback.display()
        ))
    }

    /// Root holding the effective home (`get_default_hermes_root`).
    pub fn default_root(&self) -> PathBuf {
        let native = self.platform_default_home();
        let env_path = self.hermes_home_env().map(|v| self.expand(v));
        hermes_root_of(&native, env_path.as_deref())
    }

    /// `<root>/profiles`.
    pub fn profiles_root(&self) -> PathBuf {
        self.default_root().join("profiles")
    }

    /// `default` → root; else `<root>/profiles/<canon>` (regex-validated only, `get_profile_dir`).
    pub fn profile_dir(&self, name: &str) -> Result<PathBuf, HomeError> {
        let canon = normalize_profile_name(name)?;
        if canon == "default" {
            return Ok(self.default_root());
        }
        if !is_profile_id(&canon) {
            return Err(invalid_profile_name(&canon));
        }
        Ok(self.profiles_root().join(canon))
    }

    /// A live named profile, or `default` (`profile_exists`).
    pub fn profile_exists(&self, name: &str) -> bool {
        match normalize_profile_name(name) {
            Ok(c) if c == "default" => true,
            Ok(c) => self
                .profile_dir(&c)
                .is_ok_and(|d| named_profile_is_live(&d)),
            Err(_) => false,
        }
    }

    /// Sticky profile name from `<root>/active_profile` (`get_active_profile`).
    pub fn active_profile(&self) -> String {
        read_active_profile(&self.default_root())
    }

    /// Set the sticky profile (`set_active_profile`): `default` removes the file.
    pub fn set_active_profile(&self, name: &str) -> Result<(), HomeError> {
        let canon = canon_valid(name)?;
        if canon != "default" && !self.profile_exists(&canon) {
            let dir = self.profile_dir(&canon)?;
            return Err(missing_profile_error(&canon, Some(&dir)));
        }
        let root = self.default_root();
        let path = root.join("active_profile");
        let io = |e: io::Error| HomeError::Init(e.to_string());
        fs::create_dir_all(&root).map_err(io)?;
        if canon == "default" {
            match fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io(e)),
                _ => return Ok(()),
            }
        }
        let tmp = root.join("active_profile.tmp");
        fs::write(&tmp, format!("{canon}\n")).map_err(io)?;
        fs::rename(&tmp, &path).map_err(io)
    }

    /// `default` when the home is the root, `<n>` under `profiles/<n>`, else `custom`
    /// (`get_active_profile_name`).
    pub fn active_profile_name(&self) -> String {
        let home = resolve_lenient(&self.hermes_home());
        if home == resolve_lenient(&self.default_root()) {
            return "default".into();
        }
        if let Ok(rel) = home.strip_prefix(resolve_lenient(&self.profiles_root())) {
            let parts: Vec<_> = rel.components().collect();
            if let [Component::Normal(n)] = parts.as_slice()
                && let Some(n) = n.to_str().filter(|n| is_profile_id(n))
            {
                return n.to_owned();
            }
        }
        "custom".into()
    }

    /// `default` + live profile dirs, sorted (`list_profile_names`).
    pub fn list_profile_names(&self) -> Vec<String> {
        let mut names = vec!["default".to_owned()];
        names.extend(
            self.named_profile_dirs(false)
                .into_iter()
                .filter_map(|d| d.file_name()?.to_str().map(str::to_owned)),
        );
        names
    }

    /// Live (or, with `incomplete_only`, unfinished-delete) named profile dirs (`_iter_named_profile_dirs`).
    pub fn named_profile_dirs(&self, incomplete_only: bool) -> Vec<PathBuf> {
        let Ok(rd) = fs::read_dir(self.profiles_root()) else {
            return Vec::new();
        };
        let mut dirs: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n != "default" && is_profile_id(n))
                    && if incomplete_only {
                        named_profile_delete_incomplete(p)
                    } else {
                        named_profile_is_live(p)
                    }
            })
            .collect();
        dirs.sort();
        dirs
    }

    /// Resolve a profile name to its home (`resolve_profile_env`); named profiles must be live.
    pub fn resolve_profile_env(&self, name: &str) -> Result<PathBuf, HomeError> {
        let canon = canon_valid(name)?;
        let root = match self.hermes_home_env() {
            Some(v) => profile_layout_root(Path::new(v)),
            None => self.default_root(),
        };
        if canon == "default" {
            return Ok(root);
        }
        let dir = root.join("profiles").join(&canon);
        if !named_profile_is_live(&dir) {
            return Err(missing_profile_error(&canon, Some(&dir)));
        }
        Ok(dir)
    }

    /// True for a supervisor-launched gateway child (`_under_gateway_supervisor`).
    pub fn under_gateway_supervisor(&self, argv: &[String]) -> bool {
        let set = |k: &str| self.var(k).is_some_and(|v| !v.is_empty());
        if set("HERMES_SUPERVISED_CHILD") || set("HERMES_S6_SUPERVISED_CHILD") {
            return true;
        }
        let gateway_cmd = argv
            .iter()
            .find(|a| !a.starts_with('-'))
            .is_some_and(|a| a == "gateway");
        if gateway_cmd && set("INVOCATION_ID") {
            return true;
        }
        [
            "HERMES_GATEWAY_EXTERNAL_SUPERVISOR",
            "HERMES_GATEWAY_PROFILE_PIN",
        ]
        .iter()
        .any(|k| {
            matches!(
                self.var(k).map(|v| v.trim().to_lowercase()).as_deref(),
                Some("1" | "true" | "yes" | "on")
            )
        })
    }

    /// `sudo hermes -p <name>`: the invoking user's live `~/.hermes/profiles/<name>` (POSIX only).
    pub fn sudo_profile_home(&self, name: &str) -> Option<PathBuf> {
        if name == "default" || self.windows {
            return None;
        }
        let user = self
            .var("SUDO_USER")
            .map(str::trim)
            .filter(|u| !u.is_empty() && *u != "root")?;
        if !running_as_root() {
            return None;
        }
        let candidate = passwd_home(user)?
            .join(".hermes")
            .join("profiles")
            .join(name);
        named_profile_is_live(&candidate).then_some(candidate)
    }

    /// Pre-parse `-p/--profile`, honour `active_profile` and pick the home, like
    /// `_apply_profile_override`. The caller exports `HERMES_HOME` and continues with `argv`.
    pub fn apply_profile_override(&self, argv: &[String]) -> Result<ProfileOverride, ProfileExit> {
        let scan = scan_profile_flag(argv)?;
        let mut out = ProfileOverride {
            hermes_home: None,
            argv: argv.to_vec(),
            explicit_profile: None,
            warning: None,
        };
        let (mut name, consume, index) = match scan {
            Some((n, c, i)) => (Some(n), c, Some(i)),
            None => (None, 0, None),
        };
        if name.is_none()
            && let Some(v) = self.var("HERMES_HOME").filter(|v| !v.is_empty())
            && profile_layout_root(Path::new(v)) != Path::new(v)
        {
            return Ok(out);
        }
        let mut from_sticky = false;
        if name.is_none() && !self.under_gateway_supervisor(argv) {
            let active = self.default_root().join("active_profile");
            if let Ok(s) = fsutil::read_utf8_sig(&active) {
                let s = s.trim();
                if !s.is_empty() && s != "default" {
                    name = Some(s.to_owned());
                    from_sticky = true;
                }
            }
        }
        let Some(name) = name else { return Ok(out) };
        let home = match self.resolve_profile_env(&name) {
            Ok(h) => h,
            Err(HomeError::NotFound(msg)) => match self.sudo_profile_home(&name) {
                Some(h) => h,
                None if from_sticky && is_stale_profile_recovery_command(argv) => {
                    out.warning = Some(format!(
                        "Warning: saved profile '{name}' no longer exists; running this recovery command in the default profile."
                    ));
                    self.resolve_profile_env("default")
                        .map_err(|e| ProfileExit::error(1, &e.to_string()))?
                }
                None if from_sticky => {
                    return Err(ProfileExit::error(
                        1,
                        &format!(
                            "Saved profile '{name}' no longer exists. Switch back with: hermes profile use default"
                        ),
                    ));
                }
                None => return Err(ProfileExit::error(1, &msg)),
            },
            Err(HomeError::Invalid(msg)) => return Err(ProfileExit::error(1, &msg)),
            Err(e) => {
                return Err(ProfileExit::error(
                    1,
                    &format!("profile override failed ({e})"),
                ));
            }
        };
        out.hermes_home = Some(home);
        if consume > 0 {
            out.explicit_profile = Some(name);
            if let Some(i) = index {
                out.argv.drain(i..i + consume);
            }
        }
        Ok(out)
    }

    /// Root a process started with `environ` resolves, or `None` when it depends on anything
    /// outside `environ` (`hermes_root_for_environment`).
    pub fn root_for_environment(
        windows: bool,
        environ: &HashMap<String, String>,
    ) -> Option<PathBuf> {
        let names: HashMap<String, &String> =
            environ.iter().map(|(k, v)| (k.to_uppercase(), v)).collect();
        let profile = names
            .get(if windows { "USERPROFILE" } else { "HOME" })
            .map(|v| v.trim().to_owned())
            .unwrap_or_default();
        let r = Resolver {
            windows,
            env: names
                .iter()
                .map(|(k, v)| (k.clone(), (*v).clone()))
                .collect(),
            user_home: PathBuf::from(&profile),
        };
        let raw = names.get("HERMES_HOME").map(|v| v.trim()).unwrap_or("");
        let local_appdata = r.var("LOCALAPPDATA").is_some_and(|v| !v.trim().is_empty());
        // The native home needs the user profile folder unless Windows has LOCALAPPDATA.
        if profile.is_empty() && !(windows && local_appdata) {
            return None;
        }
        let native = r.platform_default_home();
        if raw.is_empty() {
            return Some(native);
        }
        let mut missing = false;
        let mut expanded = env_reference_sub(raw, |k| {
            let v = names.get(&k.to_uppercase()).map(|v| (*v).clone());
            missing |= v.is_none();
            v
        });
        if missing {
            return None;
        }
        if expanded == "~" || expanded.starts_with("~/") || expanded.starts_with("~\\") {
            if profile.is_empty() {
                return None;
            }
            expanded = format!("{profile}{}", &expanded[1..]);
        }
        let env_path = PathBuf::from(expanded);
        // The rules of the platform being resolved, not of this host.
        let absolute = if windows {
            is_windows_absolute(&env_path)
        } else {
            env_path.to_string_lossy().starts_with('/')
        };
        absolute.then(|| hermes_root_of(&native, Some(&env_path)))
    }
}

/// Outcome of [`Resolver::apply_profile_override`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileOverride {
    /// Home to export as `HERMES_HOME`; `None` leaves the environment as is.
    pub hermes_home: Option<PathBuf>,
    /// argv (without program name) with the consumed `-p` tokens removed.
    pub argv: Vec<String>,
    /// Profile named by a consumed `-p` flag (not the sticky one).
    pub explicit_profile: Option<String>,
    /// stderr warning to print (stale sticky profile under a recovery command).
    pub warning: Option<String>,
}

/// A refusal that ends the process: print `stderr`, exit with `code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileExit {
    /// Process exit code (1 or 2).
    pub code: i32,
    /// Full stderr text (no trailing newline).
    pub stderr: String,
}

impl ProfileExit {
    fn error(code: i32, msg: &str) -> Self {
        ProfileExit {
            code,
            stderr: format!("Error: {msg}"),
        }
    }
}

/// Top-level flags that take a value (`top_level_value_flag_sets`), required then optional.
pub const TOP_LEVEL_VALUE_FLAGS: &[&str] = &[
    "--cpu-profile",
    "--in",
    "--model",
    "--oneshot",
    "--provider",
    "--reasoning",
    "--resume",
    "--skills",
    "--toolsets",
    "--usage-file",
    "-m",
    "-r",
    "-s",
    "-t",
    "-z",
];
/// Top-level flags with an optional value.
pub const TOP_LEVEL_OPTIONAL_VALUE_FLAGS: &[&str] = &["--continue", "-c"];

fn inside_mcp_add_args(argv: &[String], index: usize) -> bool {
    argv[..index]
        .iter()
        .position(|a| a == "mcp")
        .is_some_and(|m| argv[m + 1..index].iter().any(|a| a == "add"))
}

/// Find `-p/--profile/--profile=` (`scan_profile_flag`) → `(name, tokens_consumed, index)`.
/// An invalid value before the first subcommand exits 2 with upstream's message.
pub fn scan_profile_flag(argv: &[String]) -> Result<Option<(String, usize, usize)>, ProfileExit> {
    let mut i = 0;
    let mut saw_subcommand = false;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" || (arg == "--args" && inside_mcp_add_args(argv, i)) {
            break;
        }
        if (arg == "--profile" || arg == "-p") && i + 1 < argv.len() {
            let raw = &argv[i + 1];
            let value = raw.trim().to_lowercase();
            if is_profile_id(&value) {
                return Ok(Some((value, 2, i)));
            }
            if !saw_subcommand && !raw.starts_with('-') && !raw.contains(':') {
                return Err(ProfileExit {
                    code: 2,
                    stderr: format!(
                        "Error: {}\nRun `hermes profile list` to see your profiles.",
                        invalid_profile_name(raw)
                    ),
                });
            }
            break;
        }
        if let Some(v) = arg.strip_prefix("--profile=") {
            return Ok(Some((v.trim().to_lowercase(), 1, i)));
        }
        let takes_value = !arg.contains('=')
            && i + 1 < argv.len()
            && (TOP_LEVEL_VALUE_FLAGS.contains(&arg)
                || (TOP_LEVEL_OPTIONAL_VALUE_FLAGS.contains(&arg)
                    && !argv[i + 1].starts_with('-')));
        if !takes_value && !arg.starts_with('-') {
            saw_subcommand = true;
        }
        i += if takes_value { 2 } else { 1 };
    }
    Ok(None)
}

/// Subcommand and its arguments without top-level flags (`_parser.command_argv`).
pub fn command_argv(argv: &[String]) -> &[String] {
    let mut i = 0;
    while i < argv.len() {
        let t = argv[i].as_str();
        if t == "--" {
            return &argv[i + 1..];
        }
        if !t.starts_with('-') {
            return &argv[i..];
        }
        let value_flag = TOP_LEVEL_VALUE_FLAGS.contains(&t)
            || TOP_LEVEL_OPTIONAL_VALUE_FLAGS.contains(&t)
            || t == "--profile"
            || t == "-p";
        i += if !t.contains('=') && value_flag && i + 1 < argv.len() {
            2
        } else {
            1
        };
    }
    &[]
}

/// `profile list`, `profile use default`, or an `uninstall` that keeps user data
/// (`is_stale_profile_recovery_command`).
pub fn is_stale_profile_recovery_command(argv: &[String]) -> bool {
    let cmd = command_argv(argv);
    match cmd {
        [a, b, ..] if a == "profile" && b == "list" => true,
        [a, b, rest @ ..] if a == "profile" && b == "use" => {
            rest.first().is_some_and(|n| n.to_lowercase() == "default")
        }
        [a, rest @ ..] if a == "uninstall" => !rest.iter().any(|t| {
            let flag = t.split('=').next().unwrap_or(t);
            flag.len() > 2 && ("--data".starts_with(flag) || "--full".starts_with(flag))
        }),
        _ => false,
    }
}

fn invalid_profile_name(name: &str) -> HomeError {
    let lowered = name.trim().to_lowercase();
    let mut cand = String::new();
    let mut in_bad = false;
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
            cand.push(c);
            in_bad = false;
        } else if !in_bad {
            cand.push('-');
            in_bad = true;
        }
    }
    let cand: String = cand.trim_matches(['-', '_']).chars().take(64).collect();
    let suggestion = if is_profile_id(&cand) {
        cand
    } else {
        "my-work".into()
    };
    HomeError::Invalid(format!(
        "{} is not a valid profile name. Use lowercase letters, numbers, '-' or '_', starting with a letter or number, up to 64 characters (for example: {suggestion}). Then run `hermes profile create {suggestion}`.",
        py_repr(&Value::String(name.to_owned()))
    ))
}

/// Canonical id: stripped, lowercased, `default` matched case-insensitively (`normalize_profile_name`).
pub fn normalize_profile_name(name: &str) -> Result<String, HomeError> {
    let s = name.trim();
    if s.is_empty() {
        return Err(HomeError::Invalid("profile name cannot be empty".into()));
    }
    if s.to_lowercase() == "default" {
        return Ok("default".into());
    }
    Ok(s.to_lowercase())
}

/// Valid id and not reserved; `default` passes (`validate_profile_name`).
pub fn validate_profile_name(name: &str) -> Result<(), HomeError> {
    if name == "default" {
        return Ok(());
    }
    if !is_profile_id(name) {
        return Err(invalid_profile_name(name));
    }
    if RESERVED_PROFILE_NAMES.contains(&name) {
        return Err(HomeError::Invalid(format!(
            "Profile name {} is reserved — it collides with either the Hermes installation itself or a common system binary.  Pick a different name.",
            py_repr(&Value::String(name.to_owned()))
        )));
    }
    Ok(())
}

fn canon_valid(name: &str) -> Result<String, HomeError> {
    let c = normalize_profile_name(name)?;
    validate_profile_name(&c)?;
    Ok(c)
}

fn missing_profile_error(canon: &str, dir: Option<&Path>) -> HomeError {
    HomeError::NotFound(delete_incomplete_message(canon, dir).unwrap_or_else(|| {
        format!("Profile '{canon}' does not exist. Create it with: hermes profile create {canon}")
    }))
}

/// The refusal for a profile whose delete did not finish (`delete_incomplete_message`).
pub fn delete_incomplete_message(canon: &str, dir: Option<&Path>) -> Option<String> {
    let dir = dir.filter(|d| named_profile_delete_incomplete(d))?;
    Some(format!(
        "Deletion of profile '{canon}' did not finish: {} still holds its files. Keep it with `hermes profile rename {canon} <new-name>`, or finish deleting it with `hermes profile delete {canon}`.",
        dir.display()
    ))
}

fn read_active_profile(root: &Path) -> String {
    match fsutil::read_utf8_sig(&root.join("active_profile")) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_owned(),
        _ => "default".into(),
    }
}

/// `$NAME`, `${NAME}` (and `%NAME%` on Windows) expansion; unknown names stay verbatim (`os.path.expandvars`).
fn expand_vars(s: &str, get: impl Fn(&str) -> Option<String>, windows: bool) -> String {
    if !s.contains('$') && !(windows && s.contains('%')) {
        return s.to_owned();
    }
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    while i < b.len() {
        let c = b[i];
        if windows && c == b'%' {
            if let Some(end) = s[i + 1..].find('%') {
                let name = &s[i + 1..i + 1 + end];
                if !name.is_empty()
                    && let Some(v) = get(name)
                {
                    out.push_str(&v);
                    i += end + 2;
                    continue;
                }
            }
        } else if c == b'$' && i + 1 < b.len() {
            if b[i + 1] == b'{' {
                if let Some(end) = s[i + 2..].find('}') {
                    let name = &s[i + 2..i + 2 + end];
                    if let Some(v) = get(name) {
                        out.push_str(&v);
                        i += end + 3;
                        continue;
                    }
                }
            } else {
                let mut j = i + 1;
                while j < b.len() && word(b[j]) {
                    j += 1;
                }
                if j > i + 1
                    && let Some(v) = get(&s[i + 1..j])
                {
                    out.push_str(&v);
                    i = j;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap_or_default();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// `%NAME%`, `${NAME}`, `$NAME` (name may contain `-`) substitution (`_ENV_REFERENCE`).
fn env_reference_sub(s: &str, mut get: impl FnMut(&str) -> Option<String>) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let (name, len) = match b[i] {
            b'%' => match s[i + 1..].find('%') {
                Some(e) if e > 0 => (&s[i + 1..i + 1 + e], e + 2),
                _ => ("", 0),
            },
            b'$' if b.get(i + 1) == Some(&b'{') => match s[i + 2..].find('}') {
                Some(e) if e > 0 => (&s[i + 2..i + 2 + e], e + 3),
                _ => ("", 0),
            },
            b'$' => {
                let n = s[i + 1..]
                    .bytes()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
                    .count();
                (&s[i + 1..i + 1 + n], if n > 0 { n + 1 } else { 0 })
            }
            _ => ("", 0),
        };
        if len > 0 {
            out.push_str(&get(name).unwrap_or_default());
            i += len;
        } else {
            let ch = s[i..].chars().next().unwrap_or_default();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_windows_absolute(p: &Path) -> bool {
    let s = p.to_string_lossy();
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || s.starts_with("\\\\")
}

fn has_parent_dir(p: &Path) -> bool {
    p.components().any(|c| c == Component::ParentDir)
}

/// `..` applied the POSIX way: a `..` after a symlink climbs the link's target (`_apply_pardir`).
pub fn apply_pardir(p: &Path) -> PathBuf {
    if cfg!(windows) {
        return lexical_normalize(p);
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut path = PathBuf::from("/");
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                let is_link = fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink());
                let base = if is_link {
                    fs::canonicalize(&path).unwrap_or(path.clone())
                } else {
                    path.clone()
                };
                path = base
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("/"));
            }
            Component::Normal(n) => path.push(n),
            _ => {}
        }
    }
    path
}

fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// `Path.resolve(strict=False)`: canonicalize the longest existing prefix, keep the rest lexically.
pub fn resolve_lenient(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) {
        return c;
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let abs = lexical_normalize(&abs);
    let mut existing = abs.clone();
    let mut tail = Vec::new();
    while !existing.exists() {
        match (
            existing.file_name().map(|n| n.to_os_string()),
            existing.parent(),
        ) {
            (Some(n), Some(parent)) => {
                tail.push(n);
                existing = parent.to_path_buf();
            }
            _ => return abs,
        }
    }
    let mut out = fs::canonicalize(&existing).unwrap_or(existing);
    out.extend(tail.into_iter().rev());
    out
}

fn layout_home(env_path: &Path) -> PathBuf {
    if has_parent_dir(env_path) {
        apply_pardir(env_path)
    } else {
        env_path.to_path_buf()
    }
}

fn parent_named(p: &Path, name: &str) -> bool {
    p.parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == name)
}

/// Strip a `profiles/<name>` suffix (`profile_layout_root`); anything else is returned unchanged.
pub fn profile_layout_root(env_path: &Path) -> PathBuf {
    let home = layout_home(env_path);
    if parent_named(&home, "profiles")
        && let Some(root) = home.parent().and_then(Path::parent)
    {
        return root.to_path_buf();
    }
    env_path.to_path_buf()
}

/// The `<name>` of a `profiles/<name>` suffix (`profile_layout_name`).
pub fn profile_layout_name(env_path: &Path) -> Option<String> {
    let home = layout_home(env_path);
    parent_named(&home, "profiles")
        .then(|| home.file_name()?.to_str().map(str::to_owned))
        .flatten()
}

/// The root holding `env_path` (`_hermes_root_of`): native home, custom root, or `env_path` itself.
pub fn hermes_root_of(native: &Path, env_path: Option<&Path>) -> PathBuf {
    let Some(env_path) = env_path else {
        return native.to_path_buf();
    };
    if resolve_lenient(env_path).starts_with(resolve_lenient(native)) {
        native.to_path_buf()
    } else {
        profile_layout_root(env_path)
    }
}

/// `<home parent>/.deleted/<name>`.
pub fn tombstone_path(profile_home: &Path) -> PathBuf {
    let parent = profile_home.parent().unwrap_or(Path::new(""));
    parent
        .join(DELETED_PROFILES_DIR)
        .join(profile_home.file_name().unwrap_or_default())
}

/// A tombstone exists beside `profile_home`.
pub fn named_profile_is_deleted(profile_home: &Path) -> bool {
    tombstone_path(profile_home).exists()
}

/// Any identity marker present as a file or (dangling) symlink.
pub fn named_profile_has_identity(profile_home: &Path) -> bool {
    PROFILE_IDENTITY_MARKERS.iter().any(|m| {
        let p = profile_home.join(m);
        p.is_file() || fs::symlink_metadata(&p).is_ok_and(|md| md.file_type().is_symlink())
    })
}

/// Dir + identity + no tombstone (`named_profile_is_live`).
pub fn named_profile_is_live(profile_home: &Path) -> bool {
    profile_home.is_dir()
        && named_profile_has_identity(profile_home)
        && !named_profile_is_deleted(profile_home)
}

/// A tombstoned dir left by a delete that did not finish (`named_profile_delete_incomplete`).
pub fn named_profile_delete_incomplete(profile_home: &Path) -> bool {
    if !profile_home.is_dir() || !named_profile_is_deleted(profile_home) {
        return false;
    }
    if named_profile_has_identity(profile_home) {
        return true;
    }
    match fs::read(tombstone_path(profile_home)) {
        Ok(b) => b.trim_ascii() != TOMBSTONE_DELETED.trim_ascii(),
        Err(_) => true,
    }
}

/// Write the tombstone record (`mark_named_profile_deleted`).
pub fn mark_named_profile_deleted(profile_home: &Path, incomplete: bool) -> io::Result<()> {
    let marker = tombstone_path(profile_home);
    if let Some(p) = marker.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(
        marker,
        if incomplete {
            TOMBSTONE_INCOMPLETE
        } else {
            TOMBSTONE_DELETED
        },
    )
}

/// Remove the tombstone (`clear_named_profile_deleted`).
pub fn clear_named_profile_deleted(profile_home: &Path) -> io::Result<()> {
    match fs::remove_file(tombstone_path(profile_home)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn is_hermes_profiles_root(profiles_dir: &Path, default_root: &Path) -> bool {
    let Some(root) = profiles_dir.parent() else {
        return false;
    };
    if root.file_name().is_some_and(|n| n == ".hermes") {
        return true;
    }
    if profiles_dir.join(DELETED_PROFILES_DIR).is_dir()
        || HERMES_HOME_MARKERS.iter().any(|m| root.join(m).exists())
    {
        return true;
    }
    resolve_lenient(root) == resolve_lenient(default_root)
}

/// `<root>/profiles/<name>` owning `path` (`named_profile_home`), `None` for default/custom homes.
pub fn named_profile_home(path: &Path, default_root: &Path) -> Option<PathBuf> {
    let current = if has_parent_dir(path) {
        apply_pardir(path)
    } else {
        path.to_path_buf()
    };
    for cand in current.ancestors() {
        let name = cand.file_name()?.to_string_lossy();
        if parent_named(cand, "profiles")
            && !name.starts_with('.')
            && is_hermes_profiles_root(cand.parent()?, default_root)
        {
            return Some(cand.to_path_buf());
        }
        if name == ".hermes" {
            return None;
        }
    }
    None
}

/// Refuse a missing or tombstoned named home (`assert_named_profile_home_live`).
pub fn assert_named_profile_home_live(
    path: &Path,
    default_root: &Path,
) -> Result<Option<PathBuf>, HomeError> {
    let home = named_profile_home(path, default_root);
    if let Some(h) = &home
        && (named_profile_is_deleted(h) || !h.exists())
    {
        return Err(HomeError::NotFound(format!(
            "Named profile home does not exist: {}. Create the profile explicitly before using it.",
            h.display()
        )));
    }
    Ok(home)
}

/// Create `path` but never materialize a deleted/missing named profile home (`mkdir_under_hermes_home`).
pub fn mkdir_under_hermes_home(path: &Path, default_root: &Path) -> Result<(), HomeError> {
    let target = if has_parent_dir(path) {
        apply_pardir(path)
    } else {
        path.to_path_buf()
    };
    let home = assert_named_profile_home_live(&target, default_root)?;
    let io = |e: io::Error| HomeError::Init(e.to_string());
    match home {
        None => fs::create_dir_all(&target).map_err(io),
        Some(h) if h == target => {
            if h.exists() && !h.is_dir() {
                return Err(HomeError::Init(format!("File exists: '{}'", h.display())));
            }
            Ok(())
        }
        Some(h) => {
            // create below the home only, never the home itself
            let rel = target
                .strip_prefix(&h)
                .map_err(|e| HomeError::Init(e.to_string()))?;
            let mut cur = h;
            for c in rel.components() {
                cur.push(c);
                match fs::create_dir(&cur) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(io(e)),
                    _ => {}
                }
            }
            Ok(())
        }
    }
}

/// `mkdir_under_hermes_home(dir)` against the process root, as an `io::Result`.
pub fn mkdir_under_process_home(dir: &Path) -> io::Result<()> {
    mkdir_under_hermes_home(dir, &Resolver::process().default_root())
        .map_err(|e| io::Error::other(e.to_string()))
}

/// [`mkdir_under_process_home`] for the parent of a file about to be written.
pub fn mkdir_parent_under_hermes_home(path: &Path) -> io::Result<()> {
    match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => mkdir_under_process_home(dir),
        None => Ok(()),
    }
}

static ENSURED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// Ensure the home skeleton and SOUL.md seed (`ensure_hermes_home`), memoized per path.
pub fn ensure_hermes_home(home: &Path) -> Result<(), HomeError> {
    let r = Resolver::process();
    let root = r.default_root();
    assert_named_profile_home_live(home, &root)?;
    if home.is_dir()
        && ENSURED
            .lock()
            .is_ok_and(|g| g.as_ref().is_some_and(|s| s.contains(home)))
    {
        return Ok(());
    }
    initialize_home(home, &root)?;
    if let Ok(mut g) = ENSURED.lock() {
        let set = g.get_or_insert_with(HashSet::new);
        set.insert(home.to_path_buf());
        if let Ok(c) = fs::canonicalize(home) {
            set.insert(c);
        }
    }
    Ok(())
}

fn initialize_home(home: &Path, root: &Path) -> Result<(), HomeError> {
    let managed = fsutil::managed_system(home).is_some();
    ensure_directory(home, !managed, !managed, home, root)?;
    let required: &[&str] = if managed {
        &["cron", "sessions", "logs", "memories"]
    } else {
        HOME_SUBDIRS
    };
    for sub in required {
        ensure_directory(&home.join(sub), !managed, !managed, home, root)?;
    }
    if managed {
        ensure_directory(&home.join("logs").join("curator"), true, false, home, root)?;
    }
    ensure_default_soul_md(home).map_err(|e| {
        HomeError::Init(format!(
            "Cannot initialize Hermes home {}: {e}. Check storage availability and access permissions.",
            home.display()
        ))
    })
}

fn ensure_directory(
    path: &Path,
    create: bool,
    secure: bool,
    home: &Path,
    root: &Path,
) -> Result<(), HomeError> {
    let links: Vec<PathBuf> = path
        .ancestors()
        .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
        .map(Path::to_path_buf)
        .collect();
    let detail = links
        .iter()
        .rev()
        .map(|l| {
            format!(
                "{} -> {}",
                l.display(),
                fs::read_link(l)
                    .map(|t| t.display().to_string())
                    .unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let attempt = || -> Result<(), String> {
        for link in links.iter().rev() {
            if !link.is_dir() {
                return Err(format!("Directory link is unavailable: {}", link.display()));
            }
        }
        if create {
            mkdir_under_hermes_home(path, root).map_err(|e| e.to_string())?;
        } else if !path.is_dir() {
            return Err(format!(
                "Required directory does not exist: {}",
                path.display()
            ));
        }
        if secure && !links.iter().any(|l| l == home || l.starts_with(home)) {
            fsutil::secure_dir(path, home);
        }
        Ok(())
    };
    attempt().map_err(|exc| {
        HomeError::Init(format!(
            "Cannot initialize Hermes directory {}: {exc}. {}Check the directory/link target, mount availability and access permissions; restore the mount or repair the link before retrying. Hermes has not replaced the link or created its missing target.",
            path.display(),
            if detail.is_empty() { String::new() } else { format!("Directory links: {detail}. ") }
        ))
    })
}

/// Seed `DEFAULT_SOUL_MD`, or upgrade a legacy template in place (`_ensure_default_soul_md`).
pub fn ensure_default_soul_md(home: &Path) -> io::Result<()> {
    let soul = home.join("SOUL.md");
    if soul.exists() {
        match fsutil::read_utf8_sig(&soul) {
            Ok(existing) if is_legacy_template_soul(&existing) => {}
            _ => return Ok(()),
        }
    }
    if let Err(e) = fs::write(&soul, DEFAULT_SOUL_MD) {
        if !fs::symlink_metadata(&soul).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(e);
        }
        // A cyclic/dangling link can never hold the file: replace the link, never write through it.
        let tmp = home.join(format!(".SOUL.md.{}.seed", std::process::id()));
        fs::write(&tmp, DEFAULT_SOUL_MD)?;
        if let Err(e) = fs::rename(&tmp, &soul) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    fsutil::secure_file(&soul, home);
    Ok(())
}

/// `~/<relative posix path>` or the absolute path (`display_hermes_home`).
pub fn display_hermes_home(home: &Path, user_home: &Path) -> String {
    match home.strip_prefix(user_home) {
        Ok(rel) => {
            let parts: Vec<_> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            format!("~/{}", parts.join("/"))
        }
        Err(_) => home.display().to_string(),
    }
}

/// `<home>/cache/scratch` (`get_scratch_dir`, without the prune).
pub fn scratch_dir(home: &Path) -> PathBuf {
    home.join("cache").join("scratch")
}

fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .is_ok_and(|o| o.stdout.trim_ascii() == b"0")
    }
    #[cfg(not(unix))]
    false
}

/// ponytail: `/etc/passwd` lookup instead of NSS `getpwnam`; LDAP/sssd users fall back to `/home/<user>`.
pub fn passwd_home(user: &str) -> Option<PathBuf> {
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    passwd
        .lines()
        .find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() >= 6 && f[0] == user).then(|| PathBuf::from(f[5]))
        })
        .or_else(|| Some(PathBuf::from("/home").join(user)))
}

// ── Subprocess HOME (`hermes_constants.py:913-1033`) ─────────────────────

fn norm_home(p: &str) -> PathBuf {
    let p = p.trim();
    if p.is_empty() {
        return PathBuf::new();
    }
    let abs = std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p));
    apply_pardir(&abs)
}

/// The passwd entry's home for the current uid (`pwd.getpwuid(os.getuid()).pw_dir`).
pub fn uid_home() -> Option<String> {
    #[cfg(unix)]
    {
        // SAFETY: getpwuid returns a pointer into static storage or null; we copy immediately.
        unsafe {
            let pw = libc::getpwuid(libc::getuid());
            if pw.is_null() || (*pw).pw_dir.is_null() {
                return None;
            }
            let s = std::ffi::CStr::from_ptr((*pw).pw_dir)
                .to_string_lossy()
                .trim()
                .to_owned();
            (!s.is_empty()).then_some(s)
        }
    }
    #[cfg(not(unix))]
    None
}

fn env_trim(k: &str) -> String {
    std::env::var(k).unwrap_or_default().trim().to_owned()
}

/// `{hermes_home}/home` when that directory exists (`_profile_home_path`).
pub fn profile_home_path(hermes_home: &Path) -> Option<PathBuf> {
    let p = hermes_home.join("home");
    p.is_dir().then_some(p)
}

/// The OS user's real home, skipping the profile home (`get_real_home`).
pub fn get_real_home(hermes_home: &Path) -> PathBuf {
    let profile = profile_home_path(hermes_home).map(|p| norm_home(&p.to_string_lossy()));
    let mut cands = vec![env_trim("HERMES_REAL_HOME"), env_trim("HOME")];
    cands.extend(uid_home());
    cands.push(env_trim("USERPROFILE"));
    let (drive, path) = (env_trim("HOMEDRIVE"), env_trim("HOMEPATH"));
    if !drive.is_empty() && !path.is_empty() {
        cands.push(if path.starts_with(['\\', '/']) {
            format!("{drive}{path}")
        } else {
            Path::new(&drive).join(&path).to_string_lossy().into_owned()
        });
    }
    let mut seen = HashSet::new();
    for c in cands.into_iter().filter(|c| !c.is_empty()) {
        let key = norm_home(&c);
        if !seen.insert(key.clone()) {
            continue;
        }
        if profile.as_ref() != Some(&key) {
            return PathBuf::from(c);
        }
    }
    std::env::temp_dir()
}

/// Subprocess `HOME` override, or `None` (`get_subprocess_home`). `mode` is
/// `TERMINAL_HOME_MODE` / `terminal.home_mode` (`auto` | `real` | `profile` + aliases).
pub fn get_subprocess_home(hermes_home: &Path, mode: &str) -> Option<PathBuf> {
    let mode = mode.trim().to_lowercase();
    let mode = match mode.as_str() {
        "" => "auto",
        "isolated" | "profile_home" | "profile-home" => "profile",
        "host" | "user" | "real_home" | "real-home" => "real",
        m => m,
    };
    let profile = profile_home_path(hermes_home);
    if mode == "profile" {
        return profile;
    }
    let real = get_real_home(hermes_home);
    let current = env_trim("HOME");
    let repaired = (norm_home(&real.to_string_lossy()) != norm_home(&current)).then_some(real);
    if mode == "real" {
        return repaired;
    }
    if profile.is_some() && fsutil::in_container() {
        return profile;
    }
    let is_profile = profile
        .as_ref()
        .is_some_and(|p| norm_home(&p.to_string_lossy()) == norm_home(&current));
    if current.is_empty() || is_profile {
        return repaired;
    }
    None
}

#[cfg(test)]
mod subprocess_home_tests {
    use super::*;

    #[test]
    fn profile_mode_needs_existing_dir() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(get_subprocess_home(t.path(), "isolated"), None);
        fs::create_dir(t.path().join("home")).unwrap();
        assert_eq!(
            get_subprocess_home(t.path(), "profile"),
            Some(t.path().join("home"))
        );
        // The profile home is never reported as the real home.
        assert_ne!(get_real_home(t.path()), t.path().join("home"));
    }
}
