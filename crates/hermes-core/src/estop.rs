//! Global emergency stop (`agent/estop.py`): a resumable pause for NEW work only.
//!
//! `hermes-rs pause` writes a sentinel at `<home>/ESTOP`; `hermes-rs resume` removes it. While it
//! exists the cron scheduler and new gateway turns skip work; in-flight work is never killed. The
//! body is optional JSON `{"engaged_at", "reason"}`; an empty or corrupt file still counts as
//! engaged (fail safe, e.g. `touch ~/.hermes/ESTOP`).

use std::io;
use std::path::{Path, PathBuf};

use crate::i18n::t;

/// File name of the sentinel.
pub const SENTINEL_NAME: &str = "ESTOP";

/// Contents of an engaged sentinel; both fields are `None` for an empty or corrupt file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EstopState {
    /// Operator-supplied reason.
    pub reason: Option<String>,
    /// ISO-8601 UTC timestamp of the engagement.
    pub engaged_at: Option<String>,
}

/// `_candidate_sentinel_paths`: `home/ESTOP`, then `<root>/ESTOP` when the profile root differs,
/// so a profile gateway still honors an operator's root-level pause.
pub fn sentinel_paths(home: &Path) -> Vec<PathBuf> {
    let primary = home.join(SENTINEL_NAME);
    let root = crate::home::profile_layout_root(home).join(SENTINEL_NAME);
    if crate::home::resolve_lenient(&root) == crate::home::resolve_lenient(&primary) {
        vec![primary]
    } else {
        vec![primary, root]
    }
}

/// True if any candidate sentinel exists; fail safe (`true`) on stat errors other than NotFound.
pub fn is_engaged(home: &Path) -> bool {
    let mut stat_error = false;
    for path in sentinel_paths(home) {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => stat_error = true,
        }
    }
    stat_error
}

/// Create the sentinel in `home`. Idempotent; re-engaging rewrites the body. Falls back to an empty
/// file when the JSON write fails (an empty sentinel still pauses).
pub fn engage(home: &Path, reason: Option<&str>) -> io::Result<PathBuf> {
    let path = home.join(SENTINEL_NAME);
    let reason = reason.filter(|r| !r.is_empty());
    let payload = serde_json::json!({
        "engaged_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false),
        "reason": reason,
    });
    let body = serde_json::to_string_pretty(&payload).map_err(io::Error::other)? + "\n";
    std::fs::create_dir_all(home)?;
    if std::fs::write(&path, body).is_err() {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
    }
    Ok(path)
}

/// Remove every candidate sentinel; `Ok(true)` when at least one was removed.
pub fn disengage(home: &Path) -> io::Result<bool> {
    let mut lifted = false;
    for path in sentinel_paths(home) {
        match std::fs::remove_file(&path) {
            Ok(()) => lifted = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(lifted)
}

/// `get_state`: `None` when not engaged; an unreadable or corrupt body reports both fields `None`.
pub fn state(home: &Path) -> Option<EstopState> {
    if !is_engaged(home) {
        return None;
    }
    for path in sentinel_paths(home) {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
        else {
            continue;
        };
        let field = |k: &str| {
            map.get(k)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        return Some(EstopState {
            reason: field("reason"),
            engaged_at: field("engaged_at"),
        });
    }
    Some(EstopState::default())
}

/// Short user-facing notice for a held turn (`paused_reply`), translated into `lang`.
pub fn paused_reply(home: &Path, state: &EstopState, lang: &str) -> String {
    let suffix = state.reason.as_deref().map_or_else(String::new, |r| {
        t(home, lang, "gateway.pause.notice_reason", &[("reason", r)])
    });
    t(home, lang, "gateway.pause.notice", &[("suffix", &suffix)])
}

/// `pause_command`: the reply to `/pause [reason|off|resume|stop|disengage]` on every surface.
pub fn pause_command(home: &Path, lang: &str, args: &str) -> String {
    let args = args.trim();
    if matches!(
        args.to_lowercase().as_str(),
        "off" | "resume" | "stop" | "disengage"
    ) {
        let key = if disengage(home).unwrap_or(false) {
            "gateway.pause.resumed"
        } else {
            "gateway.pause.not_paused"
        };
        return t(home, lang, key, &[]);
    }
    let reason_suffix = |r: &str| t(home, lang, "gateway.pause.reason_suffix", &[("reason", r)]);
    if args.is_empty()
        && let Some(st) = state(home)
    {
        let suffix = st.reason.as_deref().map_or_else(String::new, reason_suffix);
        return t(
            home,
            lang,
            "gateway.pause.already_paused",
            &[("suffix", &suffix)],
        );
    }
    // ponytail: a failed sentinel write still reports "paused"; upstream does the same (best effort).
    let _ = engage(home, (!args.is_empty()).then_some(args));
    let suffix = if args.is_empty() {
        String::new()
    } else {
        reason_suffix(args)
    };
    t(home, lang, "gateway.pause.paused", &[("suffix", &suffix)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engage_state_disengage_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert!(!is_engaged(home));
        assert_eq!(state(home), None);
        let path = engage(home, Some("maintenance")).unwrap();
        assert_eq!(path, home.join("ESTOP"));
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.ends_with("}\n") && body.contains("\n  \"reason\""));
        let st = state(home).unwrap();
        assert_eq!(st.reason.as_deref(), Some("maintenance"));
        assert!(st.engaged_at.unwrap().ends_with("+00:00"));
        // Idempotent re-engage without reason clears it.
        engage(home, None).unwrap();
        assert_eq!(state(home).unwrap().reason, None);
        assert!(disengage(home).unwrap());
        assert!(!is_engaged(home));
        assert!(!disengage(home).unwrap());
    }

    #[test]
    fn corrupt_or_empty_sentinel_is_engaged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ESTOP"), "{not json").unwrap();
        assert!(is_engaged(dir.path()));
        assert_eq!(state(dir.path()), Some(EstopState::default()));
        std::fs::write(dir.path().join("ESTOP"), "").unwrap();
        assert_eq!(state(dir.path()), Some(EstopState::default()));
    }

    #[test]
    fn profile_home_honors_root_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profiles").join("work");
        std::fs::create_dir_all(&profile).unwrap();
        assert_eq!(sentinel_paths(&profile).len(), 2);
        assert_eq!(sentinel_paths(dir.path()).len(), 1);
        engage(dir.path(), Some("fleet")).unwrap();
        assert!(is_engaged(&profile));
        assert_eq!(state(&profile).unwrap().reason.as_deref(), Some("fleet"));
        assert!(disengage(&profile).unwrap());
        assert!(!dir.path().join("ESTOP").exists());
    }

    #[test]
    fn paused_reply_matches_upstream_text() {
        let dir = tempfile::tempdir().unwrap();
        let st = EstopState {
            reason: Some("deploy".into()),
            engaged_at: None,
        };
        assert_eq!(
            paused_reply(dir.path(), &st, "en"),
            "⏸️ Hermes is paused (deploy). New work is on hold; run `hermes resume` to pick things back up."
        );
        assert_eq!(
            paused_reply(dir.path(), &EstopState::default(), "en"),
            "⏸️ Hermes is paused. New work is on hold; run `hermes resume` to pick things back up."
        );
        assert!(paused_reply(dir.path(), &st, "de").contains("pausiert (deploy)"));
    }

    #[test]
    fn pause_command_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert_eq!(pause_command(home, "en", "off"), "Hermes wasn't paused.");
        let r = pause_command(home, "en", "  backup ");
        assert!(r.starts_with("⏸️ Paused (reason: backup)."), "{r}");
        assert_eq!(state(home).unwrap().reason.as_deref(), Some("backup"));
        let r = pause_command(home, "en", "");
        assert!(
            r.starts_with("⏸️ Hermes is already paused (reason: backup)."),
            "{r}"
        );
        assert!(pause_command(home, "en", "RESUME").starts_with("▶️ Resumed"));
        assert!(!is_engaged(home));
    }
}
