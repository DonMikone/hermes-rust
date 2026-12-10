//! Process identity used by cron claims and ledgers: `_machine_id`, `_pid_exists`,
//! `get_process_start_time` and `_claim_owner_is_dead` (`cron/jobs.py`, `gateway/status.py`,
//! `cron/scheduler_ownership.py`).

use std::sync::LazyLock;

use serde_json::{Map, Value};

/// `socket.gethostname()`.
pub fn hostname() -> String {
    static HOST: LazyLock<String> = LazyLock::new(|| {
        #[cfg(unix)]
        {
            let mut buf = [0u8; 256];
            // SAFETY: buf is writable for its full length; gethostname NUL-terminates on success.
            let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
            if rc == 0 {
                let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                return String::from_utf8_lossy(&buf[..end]).into_owned();
            }
            "unknown".into()
        }
        #[cfg(not(unix))]
        {
            std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into())
        }
    });
    HOST.clone()
}

/// `_machine_id()`: `HERMES_MACHINE_ID`, else `hostname:pid`.
pub fn machine_id() -> String {
    match std::env::var("HERMES_MACHINE_ID") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
        _ => format!("{}:{}", hostname(), std::process::id()),
    }
}

/// `_pid_exists`: alive check that never signals the target.
pub fn pid_exists(pid: i64) -> bool {
    if pid <= 0 || pid > i64::from(i32::MAX) {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only performs the existence/permission check.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        // ponytail: no Windows liveness probe; treating every pid as alive fails safe (never
        // rewrites another owner's state). Upgrade path: OpenProcess via windows-sys.
        true
    }
}

/// `get_process_start_time`: Linux `/proc/<pid>/stat` field 22 (clock ticks); macOS the kernel
/// start time in centiseconds (psutil `create_time(monotonic=True)` × 100); `None` elsewhere.
pub fn process_start_time(pid: u32) -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let close = raw.iter().rposition(|&b| b == b')')?;
        let tail = String::from_utf8_lossy(&raw[close + 1..]).into_owned();
        tail.split_whitespace().nth(19)?.parse().ok()
    }
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: info is a properly sized, writable proc_bsdinfo.
        let n = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if n != size {
            return None;
        }
        let secs = info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6;
        Some((secs * 100.0).round() as i64)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// `START_TIME_DRIFT_TOLERANCE`.
pub const START_TIME_DRIFT_TOLERANCE: i64 = 200;

/// `_owner_is_live(pid, started_at)` of the cron ledgers: fail safe (unprovable death = live).
pub fn owner_is_live(pid: i64, started_at: Option<i64>) -> bool {
    if !pid_exists(pid) {
        return false;
    }
    let Some(recorded) = started_at else {
        return pid == i64::from(std::process::id());
    };
    match process_start_time(pid as u32) {
        None => true,
        Some(current) => (current - recorded).abs() <= START_TIME_DRIFT_TOLERANCE,
    }
}

/// Per-process ledger identity (`_PROCESS_ID`): one uuid4 hex per process.
pub fn process_token() -> &'static str {
    static TOKEN: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().simple().to_string());
    &TOKEN
}

/// `_claim_owner_is_dead`: the claim names a pid on THIS host that provably exited.
pub fn claim_owner_is_dead(claim: &Map<String, Value>) -> bool {
    let owner = claim
        .get("adopted_by")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| claim.get("by").and_then(Value::as_str))
        .unwrap_or("");
    let parts: Vec<&str> = owner.split(':').collect();
    if parts.len() < 2 || parts[1].is_empty() || !parts[1].bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if parts[0] != hostname() {
        return false;
    }
    parts[1].parse::<i64>().is_ok_and(|pid| !pid_exists(pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process_is_live_and_dead_claims_release() {
        let me = std::process::id();
        assert!(pid_exists(i64::from(me)));
        assert!(owner_is_live(i64::from(me), process_start_time(me)));
        let mut claim = Map::new();
        claim.insert(
            "by".into(),
            Value::String(format!("{}:{}:tok", hostname(), me)),
        );
        assert!(!claim_owner_is_dead(&claim));
        claim.insert(
            "by".into(),
            Value::String(format!("{}:{}", hostname(), i32::MAX - 7)),
        );
        assert!(claim_owner_is_dead(&claim));
        claim.insert(
            "by".into(),
            Value::String(format!("other-host:{}", i32::MAX - 7)),
        );
        assert!(!claim_owner_is_dead(&claim));
    }
}
