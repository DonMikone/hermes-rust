//! `/autoprune` (upstream `hermes_cli/prune_advisor.py::run_command`): record the low-disk
//! auto-prune decision (`sessions.auto_prune` in the user's `config.yaml`) or show its state.
//! "later" snoozes the question for a week (`<home>/.auto_prune_prompt.json`).

use hermes_state::now;
use serde_json::{Map, Value, json};
use std::path::Path;

const GIB: u64 = 1024 * 1024 * 1024;
const LOW_FREE_FLOOR: u64 = 2 * GIB;
const LOW_FREE_PERCENT: f64 = 10.0;
const LOW_FREE_HEADROOM: u64 = 20 * GIB;
pub const SNOOZE_SECONDS: f64 = 7.0 * 86400.0;
const SNOOZE_FILE: &str = ".auto_prune_prompt.json";
/// `notification.show` key of the low-disk question.
pub const NOTICE_KEY: &str = "sessions.auto_prune";
const SAVE_FAILED: &str =
    "Could not save sessions.auto_prune; check disk space and config.yaml permissions.";

/// `DiskSnapshot`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskSnapshot {
    pub db_bytes: u64,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

impl DiskSnapshot {
    pub fn low(&self) -> bool {
        if self.total_bytes == 0 {
            return false;
        }
        let pct = self.free_bytes as f64 * 100.0 / self.total_bytes as f64;
        self.free_bytes < LOW_FREE_FLOOR
            || (pct < LOW_FREE_PERCENT && self.free_bytes < LOW_FREE_HEADROOM)
    }
}

/// `disk_snapshot`: `state.db` size plus free/total bytes of its filesystem.
pub fn disk_snapshot(home: &Path) -> Option<DiskSnapshot> {
    let db = home.join("state.db");
    let size = std::fs::metadata(&db).ok()?.len();
    let stats = fs4::statvfs(home).ok()?;
    Some(DiskSnapshot {
        db_bytes: size,
        free_bytes: stats.available_space(),
        total_bytes: stats.total_space(),
    })
}

/// `_effective_sessions`: the user's `sessions:` block (no defaults merged); None when unreadable.
fn effective_sessions(home: &Path) -> Option<Map<String, Value>> {
    let cfg = hermes_core::config::load_user_config_effective(home, true, false).ok()?;
    Some(
        cfg.get("sessions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
    )
}

fn retention_days(sessions: &Map<String, Value>) -> i64 {
    let v = match sessions.get("retention_days") {
        None => Some(90),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse().ok(),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        _ => None,
    };
    v.filter(|d| *d >= 0).unwrap_or(90)
}

/// `undecided`: neither the user nor a managed layer sets `sessions.auto_prune`.
pub fn undecided(home: &Path) -> bool {
    effective_sessions(home).is_some_and(|s| !s.contains_key("auto_prune"))
}

/// `snoozed`.
pub fn snoozed(home: &Path) -> bool {
    std::fs::read_to_string(home.join(SNOOZE_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')).ok())
        .and_then(|v| v.get("snoozed_until").and_then(Value::as_f64))
        .is_some_and(|until| now() < until)
}

/// `snooze`.
pub fn snooze(home: &Path) {
    let body = json!({"snoozed_until": now() + SNOOZE_SECONDS}).to_string();
    let _ = hermes_core::fsutil::atomic_write(
        &home.join(SNOOZE_FILE),
        body.as_bytes(),
        hermes_core::fsutil::Mode::PreserveOr(0o600),
    );
}

/// `answered`: a saved on/off, or a live `later` snooze.
pub fn answered(home: &Path) -> bool {
    !undecided(home) || snoozed(home)
}

/// `managed`: an administrator pins `sessions.auto_prune`.
pub fn managed() -> bool {
    hermes_core::config::managed_config_keys().contains("sessions.auto_prune")
}

/// `decide`: persist an explicit `sessions.auto_prune`; false when the save did not take effect.
pub fn decide(enable: bool, home: &Path) -> bool {
    if managed() {
        return false;
    }
    if let Err(e) = hermes_core::config::write_config_key(
        home,
        "sessions.auto_prune",
        Some(Value::Bool(enable)),
    ) {
        tracing::warn!("Could not save sessions.auto_prune: {e}");
        return false;
    }
    let _ = std::fs::remove_file(home.join(SNOOZE_FILE));
    effective_sessions(home)
        .and_then(|s| s.get("auto_prune").map(hermes_core::config::truthy))
        .is_some_and(|v| v == enable)
}

/// `_gb`: GB at or above 1 GiB, MB below.
fn gb(n: u64) -> String {
    if n >= GIB {
        format!("{:.1} GB", n as f64 / GIB as f64)
    } else {
        format!("{:.0} MB", n as f64 / (1024.0 * 1024.0))
    }
}

/// `run_command`: `/autoprune [on|off|later|status]`.
pub fn run_command(args: &str, home: &Path) -> String {
    let arg = args.trim().to_lowercase();
    let sessions = effective_sessions(home).unwrap_or_default();
    let state = if sessions
        .get("auto_prune")
        .is_some_and(hermes_core::config::truthy)
    {
        "on"
    } else {
        "off"
    };
    let deciding = [
        "on", "off", "enable", "disable", "yes", "no", "later", "snooze",
    ]
    .contains(&arg.as_str());
    if deciding && managed() {
        return format!(
            "Auto-prune is {state}, set by your administrator; it cannot be changed here."
        );
    }
    match arg.as_str() {
        "on" | "enable" | "yes" => {
            return if decide(true, home) {
                "Auto-prune is on: ended sessions inactive past retention_days are deleted once a day.".into()
            } else {
                SAVE_FAILED.into()
            };
        }
        "off" | "disable" | "no" => {
            return if decide(false, home) {
                "Auto-prune is off and you will not be asked again. `hermes sessions prune` still works any time.".into()
            } else {
                SAVE_FAILED.into()
            };
        }
        "later" | "snooze" => {
            snooze(home);
            return "OK, I'll ask again in a week if the disk is still low.".into();
        }
        _ => {}
    }
    let chosen = if managed() {
        "set by your administrator"
    } else if !sessions.contains_key("auto_prune") {
        "default"
    } else {
        "your setting"
    };
    let disk = disk_snapshot(home)
        .map(|d| {
            format!(
                " state.db {}; {} free of {}{}.",
                gb(d.db_bytes),
                gb(d.free_bytes),
                gb(d.total_bytes),
                if d.low() { " (low)" } else { "" }
            )
        })
        .unwrap_or_default();
    format!(
        "Auto-prune is {state} ({chosen}), retention {} days.{disk} Usage: /autoprune on | off | later",
        retention_days(&sessions)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions_persist_and_answer_the_question() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::write(h.join("config.yaml"), "model: x\n").unwrap();
        assert!(!answered(h));
        let status = run_command("", h);
        assert!(status.starts_with("Auto-prune is off (default), retention 90 days."));
        assert!(status.ends_with("Usage: /autoprune on | off | later"));
        assert_eq!(
            run_command("later", h),
            "OK, I'll ask again in a week if the disk is still low."
        );
        assert!(answered(h) && undecided(h));
        assert_eq!(
            run_command("on", h),
            "Auto-prune is on: ended sessions inactive past retention_days are deleted once a day."
        );
        assert!(!h.join(SNOOZE_FILE).exists());
        assert!(
            std::fs::read_to_string(h.join("config.yaml"))
                .unwrap()
                .contains("auto_prune: true")
        );
        assert!(run_command("status", h).starts_with("Auto-prune is on (your setting)"));
    }

    #[test]
    fn low_disk_thresholds() {
        let s = |free, total| DiskSnapshot {
            db_bytes: 0,
            free_bytes: free,
            total_bytes: total,
        };
        assert!(s(GIB, 100 * GIB).low());
        assert!(s(5 * GIB, 100 * GIB).low());
        assert!(!s(30 * GIB, 4000 * GIB).low());
        assert!(!s(0, 0).low());
        assert_eq!(gb(26 * 1024 * 1024), "26 MB");
        assert_eq!(gb(3 * GIB / 2), "1.5 GB");
    }
}
