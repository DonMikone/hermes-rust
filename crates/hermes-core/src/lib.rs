//! Hermes home, profiles, YAML 1.1 config, `.env`, i18n and filesystem helpers.
#![warn(missing_docs)]

pub mod config;
pub mod constants;
pub mod dotenv;
pub mod env_policy;
pub mod env_registry;
pub mod estop;
pub mod fnmatch;
pub mod fsutil;
pub mod home;
pub mod i18n;
pub mod logging;
pub mod pyjson;
pub mod yaml11;
pub mod yaml_edit;

pub use config::Config;

/// `time.time()`.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Lowercase hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Lowercase hex SHA-256 of `data`.
pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    use sha2::Digest;
    hex(&sha2::Sha256::digest(data.as_ref()))
}

/// `secrets.token_urlsafe(n)`: `n` OS-random bytes, URL-safe base64 without padding.
pub fn token_urlsafe(n: usize) -> String {
    use base64::Engine;
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("OS random source");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// Constant-time string comparison (`hmac.compare_digest`).
pub fn secrets_match(provided: &str, expected: &str) -> bool {
    let (a, b) = (provided.as_bytes(), expected.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `f"{n:,}"` for an integer.
pub fn group_thousands(n: impl std::fmt::Display) -> String {
    let s = n.to_string();
    let (sign, digits) = s.split_at(usize::from(s.starts_with('-')));
    let mut out = String::with_capacity(s.len() + digits.len() / 3);
    out.push_str(sign);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// An env/config flag string meaning "on": `1`, `true`, `yes` or `on` (trimmed, any case).
pub fn truthy_str(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Is `pid` alive? Unix: signal 0 only checks existence; `EPERM` means alive but not ours.
/// Windows (`win32_pid_exists`): `OpenProcess` + a zero wait; access denied means alive.
pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i64::from(i32::MAX) {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only performs the existence/permission check.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, GetLastError, WAIT_TIMEOUT,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            WaitForSingleObject,
        };
        // SAFETY: plain Win32 calls; the handle is closed before returning.
        unsafe {
            let h = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid as u32,
            );
            if h.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
            CloseHandle(h);
            alive
        }
    }
}

/// Windows process start-time fingerprint: psutil's `create_time()` (creation `FILETIME` as epoch
/// seconds) quantized to centiseconds, like `gateway/status.py::_get_process_start_time`.
#[cfg(windows)]
pub fn windows_process_start_time(pid: i64) -> Option<i64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let pid = u32::try_from(pid).ok().filter(|p| *p > 0)?;
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: plain Win32 calls on writable FILETIMEs; the handle is closed before returning.
    let ok = unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let ok = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user);
        CloseHandle(h);
        ok
    };
    if ok == 0 {
        return None;
    }
    // 100 ns ticks since 1601-01-01 → seconds since the Unix epoch.
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    let secs = (ticks as f64 - 116_444_736_000_000_000.0) / 1e7;
    Some((secs * 100.0).round() as i64)
}

/// Unix: SIGTERM (or SIGKILL when `force`) to `pid`'s process group and to `pid` itself. The
/// group is skipped when it is unknown or this process's own (upstream's `pgid == os.getpgrp()`
/// guard): `killpg` there would end us and everything sharing our group (the owner, a CI runner).
#[cfg(unix)]
pub fn signal_tree(pid: u32, force: bool) {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return;
    };
    if pid <= 0 {
        return;
    }
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: plain signal syscalls on a positive pid and a group other than our own.
    unsafe {
        let pgid = libc::getpgid(pid);
        if pgid > 0 && pgid != libc::getpgrp() {
            libc::killpg(pgid, sig);
        }
        libc::kill(pid, sig);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn signal_tree_never_signals_our_own_group() {
        use std::os::unix::process::ExitStatusExt;
        // Spawned without its own group: it shares ours, so a group signal would end this test.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        // SAFETY: plain getters.
        let (theirs, ours) = unsafe { (libc::getpgid(child.id() as i32), libc::getpgrp()) };
        assert_eq!(theirs, ours);
        super::signal_tree(child.id(), false);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn thousands_grouping() {
        use super::group_thousands;
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(2200), "2,200");
        assert_eq!(group_thousands(1234567), "1,234,567");
        assert_eq!(group_thousands(-999), "-999");
        assert_eq!(group_thousands(-1234_i64), "-1,234");
    }
}
