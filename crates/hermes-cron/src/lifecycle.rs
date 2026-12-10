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
