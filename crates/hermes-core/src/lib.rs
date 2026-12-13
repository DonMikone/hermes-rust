//! Hermes home, profiles, YAML 1.1 config, `.env`, i18n and filesystem helpers.
#![warn(missing_docs)]

pub mod config;
pub mod constants;
pub mod dotenv;
pub mod env_policy;
pub mod env_registry;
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

/// Is `pid` alive? Signal 0 only checks existence; `EPERM` means alive but not ours.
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
    #[cfg(not(unix))]
    {
        // ponytail: no Windows liveness probe; treating every pid as alive fails safe (never
        // rewrites another owner's state). Upgrade path: OpenProcess via windows-sys.
        true
    }
}

#[cfg(test)]
mod tests {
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
