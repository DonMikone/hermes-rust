//! Create-time guards on a job's payload (`cron/lifecycle_guard.py`, `cron/jobs_invariants.py`):
//! a cron job must never stop/restart the gateway that runs it, and `script` names a file under
//! `<home>/scripts/`, never a shell command line.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use fancy_regex::Regex;

use crate::{CronError, Result};

/// Max bytes of a referenced script the guard reads (`_MAX_REFERENCED_SCRIPT_BYTES`).
const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;

static LIFECYCLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)",
        r"(?:(?<![/\w.\-])hermes(?:\.(?:exe|cmd|bat|com|ps1))?\s+gateway\s+(?:restart|stop|uninstall)\b)",
        r"|(?:launchctl\s+(?:kickstart|unload|load|stop|restart|submit|bootstrap|bootout|remove|disable)\b[^\n]*\bhermes[.\-]?gateway)",
        r"|(?:systemctl\s+(?:-\S+\s+)*(?:restart|stop|start)\b[^\n]*\bhermes[.\-]?gateway)",
        r"|(?:\b(?:p?kill|taskkill|stop-process)\b[^\n]*\bhermes\b[^\n]*\bgateway)",
        r"|(?:\b(?:p?kill|taskkill|stop-process)\b[^\n]*\bgateway\b[^\n]*\bhermes)",
    ))
    .unwrap()
});
static PROFILE_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)hermes\s+(?:-\S+(?:\s+(?!-\S)\S+)?\s+)*",
        r"(?:--profile=([^\s]+)|(?:-p|--profile)\s+([^\s]+))",
        r"(?:\s+-\S+(?:\s+(?!-\S)\S+)?)*\s+gateway\s+(?:restart|stop)",
    ))
    .unwrap()
});
static LAUNCHCTL_VERB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\blaunchctl\s+(?:kickstart|unload|load|stop|restart|bootout|kill|disable|remove)\b",
    )
    .unwrap()
});
static GATEWAY_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bhermes[.\-]?gateway\b").unwrap());
static LINE_CONT: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\\\r?\n[ \t]*").unwrap());

fn is_match(re: &Regex, text: &str) -> bool {
    re.is_match(text).unwrap_or(true)
}

/// The profile a home belongs to: `<root>/profiles/<name>` → `name`, else `default`.
pub fn profile_name_for_home(home: &Path) -> String {
    match (home.parent(), home.file_name()) {
        (Some(p), Some(n)) if p.file_name().is_some_and(|f| f == "profiles") => {
            n.to_string_lossy().into_owned()
        }
        _ => "default".into(),
    }
}

/// `contains_gateway_lifecycle_command`.
/// ponytail: raw-text and profile-flag passes plus the order-independent launchctl pass only;
/// the heredoc data exemption, the shell-tokenized splice pass and the interpreter-kill branch
/// are not ported. Upgrade path: port `lifecycle_guard.py`'s token walk.
pub fn contains_gateway_lifecycle_command(text: &str, current_profile: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let normalized = LINE_CONT.replace_all(text, " ");
    if is_match(&LIFECYCLE, &normalized) {
        return true;
    }
    if let Ok(Some(c)) = PROFILE_FLAG.captures(normalized.as_ref()) {
        let named = c
            .get(1)
            .or_else(|| c.get(2))
            .map(|m| m.as_str())
            .unwrap_or("");
        let named = named.trim().trim_matches(['"', '\'']);
        if !named.is_empty() && named.to_lowercase() == current_profile.trim().to_lowercase() {
            return true;
        }
    }
    is_match(&LAUNCHCTL_VERB, &normalized) && is_match(&GATEWAY_LABEL, &normalized)
}

/// `_resolve_script_path`: relative scripts live under `<home>/scripts/`.
pub fn resolve_script_path(home: &Path, script: &str) -> Option<PathBuf> {
    if script.is_empty() || script.contains('\0') {
        return None;
    }
    let raw = expand_user(script);
    Some(if raw.is_absolute() {
        raw
    } else {
        home.join("scripts").join(raw)
    })
}

/// `scheduler_script._resolve_script_path`: the script a job may run. It MUST resolve (symlinks
/// included) inside `<home>/scripts/`, exist and be a file; `Err` is the message for the model.
pub fn resolve_runnable_script(home: &Path, script: &str) -> std::result::Result<PathBuf, String> {
    let scripts_dir = home.join("scripts");
    let _ = std::fs::create_dir_all(&scripts_dir);
    let scripts_resolved = std::fs::canonicalize(&scripts_dir).unwrap_or(scripts_dir.clone());
    if script.contains('\0') {
        return Err(format!(
            "Blocked: script path contains a NUL byte: {}",
            crate::schedule::py_repr_str(script)
        ));
    }
    let raw = expand_user(script);
    let joined = if raw.is_absolute() {
        raw
    } else {
        scripts_dir.join(raw)
    };
    // `Path.resolve()` is non-strict: resolve the existing prefix, keep the rest lexically.
    let joined = lexical_normalize(&joined);
    let path = std::fs::canonicalize(&joined).unwrap_or_else(|_| {
        match (
            joined.parent().map(std::fs::canonicalize),
            joined.file_name(),
        ) {
            (Some(Ok(p)), Some(n)) => p.join(n),
            _ => joined.clone(),
        }
    });
    if !path.starts_with(&scripts_resolved) {
        return Err(format!(
            "Blocked: script path resolves outside the scripts directory ({}): {}",
            scripts_resolved.display(),
            crate::schedule::py_repr_str(script)
        ));
    }
    if !path.exists() {
        return Err(format!(
            "Script not found: {}. Cron scripts are looked up only in this profile's folder ({}); if the job was copied from another profile, copy the script there too, or edit the job with `hermes cron edit`.",
            path.display(),
            scripts_resolved.display()
        ));
    }
    if !path.is_file() {
        return Err(format!("Script path is not a file: {}", path.display()));
    }
    Ok(path)
}

fn lexical_normalize(p: &Path) -> PathBuf {
    use std::path::Component;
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

/// `lifecycle_guard._INTERPRETER_IMAGE_RE` minus `pythonw`.
fn is_python_image(name: &str) -> bool {
    let n = name.strip_suffix(".exe").unwrap_or(name);
    let Some(ver) = n.strip_prefix("python") else {
        return false;
    };
    ver.is_empty()
        || ver
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// `_resolve_cron_interpreter`: a job's `interpreter` must be an absolute (or `~`) path to an
/// executable Python; bare names change meaning with PATH and a non-Python would run an
/// unscanned `.py` body.
pub fn resolve_cron_interpreter(interpreter: &str) -> std::result::Result<PathBuf, String> {
    let raw = interpreter.trim();
    let resolved = expand_user(raw);
    if !resolved.is_absolute() {
        return Err(format!(
            "Interpreter must be an absolute or ~-prefixed path (got {}). Bare names like 'python3' are not stable across PATH changes.",
            crate::schedule::py_repr_str(raw)
        ));
    }
    let meta = match std::fs::metadata(&resolved) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("Interpreter not found: {raw}"));
        }
        Err(e) => {
            return Err(format!(
                "Unable to resolve interpreter path {}: {e}",
                crate::schedule::py_repr_str(raw)
            ));
        }
    };
    if !meta.is_file() {
        return Err(format!(
            "Interpreter path is not a file: {}",
            resolved.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "Interpreter is not executable: {}",
                resolved.display()
            ));
        }
    }
    let name = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    };
    let target = std::fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
    if ![name(&resolved), name(&target)]
        .iter()
        .all(|n| is_python_image(n))
    {
        return Err(format!(
            "Interpreter must be a Python executable (python, python3, python3.12, ...): {}",
            resolved.display()
        ));
    }
    Ok(resolved)
}

pub(crate) fn expand_user(p: &str) -> PathBuf {
    let home =
        || std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    if p == "~" {
        return home().unwrap_or_else(|| PathBuf::from(p));
    }
    if let Some(rest) = p.strip_prefix("~/")
        && let Some(h) = home()
    {
        return h.join(rest);
    }
    PathBuf::from(p)
}

/// `_script_is_command_line`: whitespace and no such file means `echo hi`, not a path.
pub fn script_is_command_line(home: &Path, script: &str) -> bool {
    if !script.trim().chars().any(char::is_whitespace) {
        return false;
    }
    resolve_script_path(home, script).is_none_or(|p| !p.is_file())
}

/// `check_gateway_lifecycle`: refuse a job whose prompt or script stops/restarts the gateway.
pub fn check_gateway_lifecycle(home: &Path, prompt: &str, script: Option<&str>) -> Result<()> {
    let mut combined = prompt.to_owned();
    let mut refusal = None;
    if let Some(script) = script.filter(|s| !s.is_empty())
        && let Some(path) = resolve_script_path(home, script)
    {
        if path.components().any(|c| {
            let s = c.as_os_str().to_string_lossy();
            s == "Mobile Documents" || s == "CloudStorage"
        }) {
            return Err(CronError::Invalid(
                    "Blocked: the cron script lives on a cloud-synced path (iCloud Drive / ~/Library/CloudStorage). Opening an evicted FileProvider placeholder can hang the guard's preflight scan indefinitely, so it is refused without being read. Move the script to a local, non-cloud path (e.g. ~/.hermes/scripts/) and recreate the job.".into(),
                ));
        }
        match std::fs::metadata(&path) {
            Ok(m) if !m.is_file() => {
                refusal = Some(format!("{} is not a regular file", path.display()))
            }
            Ok(m) if m.len() > MAX_SCRIPT_BYTES => {
                refusal = Some(format!("{} is larger than 1 MiB", path.display()))
            }
            Ok(_) => {
                if let Ok(bytes) = std::fs::read(&path) {
                    combined.push('\n');
                    combined.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
            Err(_) => {}
        }
    }
    if let Some(r) = refusal {
        return Err(CronError::Invalid(format!(
            "Blocked: the lifecycle guard could not scan this cron job or referenced script: {r}. Nothing in the job is known to contain a gateway lifecycle command, but a script the job executes must be scannable (a regular text file under 1 MiB) before it can run."
        )));
    }
    if contains_gateway_lifecycle_command(&combined, &profile_name_for_home(home)) {
        return Err(CronError::Invalid(
            "Blocked: cron job contains a gateway lifecycle command or persistent launchctl submit operation. This is blocked to prevent agent-driven SIGTERM-respawn loops under launchd/systemd supervision (#30719). Run `hermes gateway restart` from a shell outside the running gateway instead.".into(),
        ));
    }
    Ok(())
}

pub const NO_AGENT_WITHOUT_SCRIPT_ERROR: &str = "no_agent=True requires a script — with no agent and no script there is nothing for the job to run.";

/// `_validate_job_mode_invariants` (shared by create and update).
pub fn validate_job_mode_invariants(
    home: &Path,
    display_home: &str,
    monitor_script: Option<&str>,
    monitor_url: Option<&str>,
    no_agent: bool,
    script: Option<&str>,
) -> Result<()> {
    let (ms, mu) = (
        monitor_script.filter(|s| !s.is_empty()),
        monitor_url.filter(|s| !s.is_empty()),
    );
    let script = script.filter(|s| !s.is_empty());
    if ms.is_some() && mu.is_some() {
        return Err(CronError::Invalid(
            "monitor_script and monitor_url are mutually exclusive — a job can only have one monitor source.".into(),
        ));
    }
    if (ms.is_some() || mu.is_some()) && no_agent {
        return Err(CronError::Invalid(
            "monitor_script/monitor_url cannot be combined with no_agent=True — the whole point of a monitor job is to suppress or wake the AGENT based on source changes. Use a plain no_agent script job instead.".into(),
        ));
    }
    if no_agent && script.is_none() {
        return Err(CronError::Invalid(NO_AGENT_WITHOUT_SCRIPT_ERROR.into()));
    }
    if let Some(s) = script
        && script_is_command_line(home, s)
    {
        return Err(CronError::Invalid(format!(
            "script must name a file under {display_home}/scripts/ (e.g. 'watchdog.sh'), not a shell command line: {} has no such file. Write the command into a script there and pass its filename.",
            crate::schedule::py_repr_str(s)
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runnable_script_is_confined_to_scripts_dir() {
        let home = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let outside = out.path().join("x.sh");
        std::fs::write(&outside, "echo pwned").unwrap();
        let err = resolve_runnable_script(home.path(), outside.to_str().unwrap()).unwrap_err();
        assert!(
            err.starts_with("Blocked: script path resolves outside"),
            "{err}"
        );
        let err = resolve_runnable_script(home.path(), "../../x.sh").unwrap_err();
        assert!(err.starts_with("Blocked:"), "{err}");
        assert!(resolve_runnable_script(home.path(), "echo hi && rm -rf ~").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, home.path().join("scripts/link.sh")).unwrap();
            assert!(
                resolve_runnable_script(home.path(), "link.sh")
                    .unwrap_err()
                    .starts_with("Blocked:")
            );
        }
        std::fs::write(home.path().join("scripts/ok.py"), "print(1)").unwrap();
        assert!(resolve_runnable_script(home.path(), "ok.py").is_ok());
        assert!(
            resolve_runnable_script(home.path(), "missing.py")
                .unwrap_err()
                .starts_with("Script not found:")
        );
    }

    #[test]
    fn cron_interpreter_must_be_absolute_python() {
        assert!(
            resolve_cron_interpreter("python3")
                .unwrap_err()
                .starts_with("Interpreter must be an absolute")
        );
        assert!(
            resolve_cron_interpreter("/nonexistent/python3")
                .unwrap_err()
                .starts_with("Interpreter not found")
        );
        #[cfg(unix)]
        assert!(
            resolve_cron_interpreter("/bin/sh")
                .unwrap_err()
                .starts_with("Interpreter must be a Python")
        );
        assert!(
            is_python_image("python3.12")
                && is_python_image("python.exe")
                && !is_python_image("pythonw")
                && !is_python_image("bash")
        );
    }

    #[test]
    fn lifecycle_commands_are_detected() {
        for t in [
            "then run hermes gateway restart",
            "hermes.exe gateway stop",
            "launchctl kickstart -k gui/501/ai.hermes.gateway",
            "systemctl --user restart hermes-gateway",
            "pkill -f 'hermes gateway'",
            "label=ai.hermes.gateway; launchctl bootout gui/501/$label",
            "hermes -p coder gateway restart",
            "hermes \\\n gateway restart",
        ] {
            assert!(contains_gateway_lifecycle_command(t, "coder"), "{t}");
        }
        for t in [
            "read /docs/hermes gateway restart-notes.md",
            "hermes gateway start",
            "hermes -p other gateway restart",
            "skill gateway hermes",
            "summarize the news",
        ] {
            assert!(!contains_gateway_lifecycle_command(t, "coder"), "{t}");
        }
    }

    #[test]
    fn script_command_lines() {
        let dir = tempfile::tempdir().unwrap();
        assert!(script_is_command_line(dir.path(), "echo hi"));
        assert!(!script_is_command_line(dir.path(), "missing.sh"));
        std::fs::create_dir_all(dir.path().join("scripts")).unwrap();
        std::fs::write(dir.path().join("scripts/my job.sh"), "echo").unwrap();
        assert!(!script_is_command_line(dir.path(), "my job.sh"));
    }
}
