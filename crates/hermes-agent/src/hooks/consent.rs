//! First-use consent allowlist `<HERMES_HOME>/shell-hooks-allowlist.json`: read, locked
//! read-modify-write (flock on the sibling `.lock`, shared with Python), revoke, introspection.

use std::collections::HashSet;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use hermes_core::fsutil::{self, Mode};
use serde_json::{Map, Value, json};
use tracing::warn;

use super::ALLOWLIST_FILENAME;
use super::spawn::expanduser;
use super::split::split_command_line;

/// `<home>/shell-hooks-allowlist.json`.
pub fn allowlist_path(home: &Path) -> PathBuf {
    home.join(ALLOWLIST_FILENAME)
}

/// Python `datetime.isoformat()` of a UTC instant with `+00:00` → `Z` (microseconds only when non-zero).
pub(crate) fn iso_z(t: DateTime<Utc>) -> String {
    if t.timestamp_subsec_micros() == 0 {
        t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        t.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
    }
}

/// `_utc_now_iso`.
pub(crate) fn utc_now_iso() -> String {
    iso_z(Utc::now())
}

/// `(allowlist, readable)`: a missing file is readable (nothing approved); unreadable, malformed or
/// a non-list `approvals` is not, and yields the empty skeleton. Unknown keys are kept.
pub fn read_allowlist(home: &Path) -> (Map<String, Value>, bool) {
    let skeleton = || {
        let mut m = Map::new();
        m.insert("approvals".into(), json!([]));
        m
    };
    let text = match fsutil::read_utf8_sig(&allowlist_path(home)) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (skeleton(), true),
        Err(_) => return (skeleton(), false),
    };
    let Ok(Value::Object(mut raw)) = serde_json::from_str::<Value>(&text) else {
        return (skeleton(), false);
    };
    let readable = raw.get("approvals").is_some_and(Value::is_array);
    if !readable {
        raw.insert("approvals".into(), json!([]));
    }
    (raw, readable)
}

fn entry_matches(e: &Value, event: Option<&str>, command: &str) -> bool {
    e.is_object()
        && event.is_none_or(|ev| e.get("event").and_then(Value::as_str) == Some(ev))
        && e.get("command").and_then(Value::as_str) == Some(command)
}

/// `(event, command)` pairs approved in `approvals`.
pub(crate) fn approved_pairs(approvals: &[Value]) -> HashSet<(String, String)> {
    approvals
        .iter()
        .filter_map(|e| {
            Some((
                e.get("event")?.as_str()?.to_owned(),
                e.get("command")?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// Approved pairs of the current allowlist.
pub fn allowlisted_pairs(home: &Path) -> HashSet<(String, String)> {
    let (m, _) = read_allowlist(home);
    approved_pairs(m["approvals"].as_array().map_or(&[][..], Vec::as_slice))
}

/// Recursively sorted keys (`json.dump(sort_keys=True)`).
fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Atomic write, sorted keys, indent 2, mode 0600; an I/O failure is logged (approval not saved).
pub fn save_allowlist(home: &Path, data: &Map<String, Value>) {
    let p = allowlist_path(home);
    let body = serde_json::to_string_pretty(&sorted(&Value::Object(data.clone())))
        .expect("JSON values serialize infallibly");
    if let Err(e) = fsutil::atomic_write(&p, body.as_bytes(), Mode::Force(0o600)) {
        warn!(
            "Failed to persist shell hook allowlist to {}: {e}. The approval holds for this process \
             only (a gateway keeps a launch's --accept-hooks until it restarts); a gateway session \
             opened from a CLI prompt skips the hook, and the next run re-prompts.",
            p.display()
        );
    }
}

/// Read-modify-write of the approvals under the cross-process flock Python takes too.
pub fn locked_update<R>(home: &Path, f: impl FnOnce(&mut Vec<Value>) -> R) -> io::Result<R> {
    let p = allowlist_path(home);
    std::fs::create_dir_all(home)?;
    let mut lock_name = p.clone().into_os_string();
    lock_name.push(".lock");
    // Python blocks on LOCK_EX without a deadline; a day is "forever" for a hook approval.
    let _lock = fsutil::lock_exclusive(
        Path::new(&lock_name),
        Duration::from_secs(86_400),
        "timed out waiting for shell-hooks-allowlist.json.lock",
    )?;
    let (mut data, _) = read_allowlist(home);
    let mut approvals = match data.remove("approvals") {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    let r = f(&mut approvals);
    data.insert("approvals".into(), Value::Array(approvals));
    save_allowlist(home, &data);
    Ok(r)
}

/// Record `(event, command)` (replacing any previous record for the pair).
pub fn record_approval(home: &Path, event: &str, command: &str) {
    let entry = json!({
        "event": event, "command": command, "approved_at": utc_now_iso(),
        "script_mtime_at_approval": script_mtime_iso(command),
    });
    if let Err(e) = locked_update(home, |a| {
        a.retain(|e| !entry_matches(e, Some(event), command));
        a.push(entry);
    }) {
        warn!(
            "Failed to persist shell hook allowlist to {}: {e}",
            allowlist_path(home).display()
        );
    }
}

/// Remove every entry for `command`; returns the count removed.
pub fn revoke(home: &Path, command: &str) -> io::Result<usize> {
    locked_update(home, |a| {
        let before = a.len();
        a.retain(|e| !entry_matches(e, None, command));
        before - a.len()
    })
}

/// The allowlist record for a pair, if any.
pub fn allowlist_entry_for(home: &Path, event: &str, command: &str) -> Option<Value> {
    let (m, _) = read_allowlist(home);
    m["approvals"]
        .as_array()?
        .iter()
        .find(|e| entry_matches(e, Some(event), command))
        .cloned()
}

const SCRIPT_EXTENSIONS: [&str; 13] = [
    ".sh", ".bash", ".zsh", ".fish", ".py", ".pyw", ".rb", ".pl", ".lua", ".js", ".mjs", ".cjs",
    ".ts",
];

/// First token with a script extension, else the first path-like token, else the first token.
pub(crate) fn command_script_path(command: &str) -> String {
    let Ok(parts) = split_command_line(command) else {
        return command.to_owned();
    };
    let parts = if parts.is_empty() {
        vec![command.to_owned()]
    } else {
        parts
    };
    parts
        .iter()
        .find(|p| {
            let l = p.to_lowercase();
            SCRIPT_EXTENSIONS.iter().any(|e| l.ends_with(e))
        })
        .or_else(|| parts.iter().find(|p| p.contains('/') || p.starts_with('~')))
        .unwrap_or(&parts[0])
        .clone()
}

/// ISO-8601 mtime of the resolved script path, `None` when missing.
pub fn script_mtime_iso(command: &str) -> Option<String> {
    let path = command_script_path(command);
    if path.is_empty() {
        return None;
    }
    let m: SystemTime = std::fs::metadata(expanduser(&path)).ok()?.modified().ok()?;
    Some(iso_z(m.into()))
}

/// Runnable as configured: a bare script needs X_OK, an interpreter-prefixed one only R_OK.
pub fn script_is_executable(command: &str) -> bool {
    let path = command_script_path(command);
    let expanded = expanduser(&path);
    if path.is_empty() || !Path::new(&expanded).is_file() {
        return false;
    }
    let Ok(argv) = split_command_line(command) else {
        return false;
    };
    let mode = if argv.first() == Some(&path) {
        libc_mode::X_OK
    } else {
        libc_mode::R_OK
    };
    access(&expanded, mode)
}

mod libc_mode {
    pub const R_OK: i32 = 4;
    pub const X_OK: i32 = 1;
}

#[cfg(unix)]
fn access(path: &str, mode: i32) -> bool {
    let Ok(c) = std::ffi::CString::new(path) else {
        return false;
    };
    // SAFETY: valid NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), mode) == 0 }
}

#[cfg(not(unix))]
fn access(path: &str, _mode: i32) -> bool {
    std::fs::File::open(path).is_ok()
}

/// The first-use TTY prompt; true iff the user typed y/yes (and the pair was recorded).
pub(crate) fn prompt_and_record(home: &Path, event: &str, command: &str) -> bool {
    if !io::stdin().is_terminal() {
        return false;
    }
    println!(
        "\n⚠ Hermes is about to register a shell hook that will run a\n  command on your behalf.\n\n    \
         Event:   {event}\n    Command: {command}\n\n  Commands run with your full user credentials.  \
         Only approve\n  commands you trust."
    );
    print!("Allow this hook to run? [y/N]: ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 {
        println!();
        return false;
    }
    let answer = line.trim().to_lowercase();
    let yes = answer == "y" || answer == "yes";
    if yes {
        record_approval(home, event, command);
    }
    yes
}
