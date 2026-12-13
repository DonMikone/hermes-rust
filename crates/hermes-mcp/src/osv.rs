//! OSV malware preflight for `npx`/`uvx`/`pipx` stdio servers (port of the OSV part of
//! `tools/mcp/transport.py`), sharing the `<home>/cache/osv_check.json` disk cache format.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tracing::debug;

use crate::util::{read_json_lenient, write_json_atomic};

const OSV_TIMEOUT: Duration = Duration::from_secs(3);
const DISK_CACHE_VERSION: u64 = 2;
const CACHE_MAX_ENTRIES: usize = 256;
const PINNED_SOFT_TTL: f64 = 86_400.0;
const PINNED_HARD_TTL: f64 = 172_800.0;
const UNPINNED_SOFT_TTL: f64 = 3_600.0;
const UNPINNED_HARD_TTL: f64 = 21_600.0;
const MALWARE_TTL: f64 = 86_400.0;

static CACHE_LOCK: Mutex<()> = Mutex::new(());

fn infer_ecosystem(command: &str) -> Option<&'static str> {
    let base = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .to_lowercase();
    match base.as_str() {
        "npx" | "npx.cmd" => Some("npm"),
        "uvx" | "uvx.cmd" | "uvx.exe" | "pipx" | "pipx.exe" => Some("PyPI"),
        _ => None,
    }
}

fn parse_npm(token: &str) -> (String, Option<String>) {
    if let Some(rest) = token.strip_prefix('@') {
        return match rest.split_once('/') {
            Some((scope, name_ver)) => match name_ver.split_once('@') {
                Some((name, ver)) => (format!("@{scope}/{name}"), Some(ver.to_owned())),
                None => (token.to_owned(), None),
            },
            None => (token.to_owned(), None),
        };
    }
    match token.rsplit_once('@') {
        Some((name, ver)) => (name.to_owned(), (ver != "latest").then(|| ver.to_owned())),
        None => (token.to_owned(), None),
    }
}

fn parse_pypi(token: &str) -> (String, Option<String>) {
    let re = regex::Regex::new(r"^([a-zA-Z0-9._-]+)(?:\[[^\]]*\])?(?:==(.+))?$").expect("regex");
    match re.captures(token) {
        Some(c) => (c[1].to_owned(), c.get(2).map(|m| m.as_str().to_owned())),
        None => (token.to_owned(), None),
    }
}

/// `(ecosystem, package, version)` the check is keyed by (`_osv_cache_key`).
pub fn cache_key(command: &str, args: &[String]) -> Option<(String, String, Option<String>)> {
    let ecosystem = infer_ecosystem(command)?;
    let mut token = None;
    let mut take_next = false;
    for arg in args {
        if take_next {
            token = Some(arg.clone());
            break;
        }
        if arg == "--package" || arg == "-p" {
            take_next = true;
            continue;
        }
        if let Some(p) = arg.strip_prefix("--package=") {
            token = Some(p.to_owned());
            break;
        }
        if !arg.starts_with('-') {
            token = Some(arg.clone());
            break;
        }
    }
    let token = token.filter(|t| !t.is_empty())?;
    let (package, version) = if ecosystem == "npm" {
        parse_npm(&token)
    } else {
        parse_pypi(&token)
    };
    Some((ecosystem.to_owned(), package, version))
}

fn key_string(key: &(String, String, Option<String>)) -> String {
    format!("{}|{}|{}", key.0, key.1, key.2.as_deref().unwrap_or(""))
}

fn format_verdict(ecosystem: &str, package: &str, malware: &[Value]) -> Option<String> {
    if malware.is_empty() {
        return None;
    }
    let ids: Vec<&str> = malware
        .iter()
        .take(3)
        .filter_map(|m| m.get("id").and_then(Value::as_str))
        .collect();
    let summaries: Vec<String> = malware
        .iter()
        .take(3)
        .map(|m| {
            m.get("summary")
                .or_else(|| m.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(100)
                .collect()
        })
        .collect();
    Some(format!(
        "BLOCKED: Package '{package}' ({ecosystem}) has known malware advisories: {}. Details: {}",
        ids.join(", "),
        summaries.join("; ")
    ))
}

/// Fresh cached verdict: `Some(verdict)` (inner `None` = clean), `None` on a miss.
fn cached(home: &Path, key: &str) -> Option<Option<String>> {
    let data = read_json_lenient(&home.join("cache").join("osv_check.json"))?;
    if !matches!(
        data.get("version").and_then(Value::as_u64),
        Some(1 | DISK_CACHE_VERSION)
    ) {
        return None;
    }
    let entry = data.get("entries")?.get(key)?;
    let soft = entry
        .get("soft_expiry")
        .or_else(|| entry.get("expiry"))?
        .as_f64()?;
    if hermes_core::now() >= soft {
        return None;
    }
    Some(
        entry
            .get("result")
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
}

fn store(home: &Path, key: &(String, String, Option<String>), verdict: Option<&str>, started: f64) {
    let _guard = CACHE_LOCK.lock().expect("osv cache");
    let path = home.join("cache").join("osv_check.json");
    let mut entries: Map<String, Value> = read_json_lenient(&path)
        .filter(|d| {
            matches!(
                d.get("version").and_then(Value::as_u64),
                Some(1 | DISK_CACHE_VERSION)
            )
        })
        .and_then(|d| d.get("entries").and_then(Value::as_object).cloned())
        .unwrap_or_default();
    let t = hermes_core::now();
    entries.retain(|_, e| {
        e.get("hard_expiry")
            .and_then(Value::as_f64)
            .is_some_and(|h| h > t)
    });
    if entries.len() + 1 >= CACHE_MAX_ENTRIES {
        entries.clear();
    }
    let (soft, hard) = if verdict.is_some() {
        (MALWARE_TTL, MALWARE_TTL)
    } else if let Some(ttl) = std::env::var("OSV_CHECK_CACHE_TTL")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
    {
        (ttl, ttl)
    } else if key.2.is_some() {
        (PINNED_SOFT_TTL, PINNED_HARD_TTL)
    } else {
        (UNPINNED_SOFT_TTL, UNPINNED_HARD_TTL)
    };
    entries.insert(
        key_string(key),
        json!({"soft_expiry": started + soft, "hard_expiry": started + hard, "result": verdict}),
    );
    if let Err(e) = write_json_atomic(
        &path,
        &json!({"version": DISK_CACHE_VERSION, "entries": entries}),
        hermes_core::fsutil::Mode::PreserveOr(0o644),
    ) {
        debug!("Failed to save OSV disk cache to {}: {e}", path.display());
    }
}

/// `BLOCKED: ...` when OSV lists `MAL-*` advisories for the package; fail-open on network errors.
// ponytail: no stale-while-revalidate background refresh or batch prefetch; a stale entry is
// re-queried inline (bounded by the 3 s request timeout).
pub async fn check_package_for_malware(
    home: &Path,
    command: &str,
    args: &[String],
) -> Option<String> {
    let key = cache_key(command, args)?;
    if let Some(verdict) = cached(home, &key_string(&key)) {
        return verdict;
    }
    let started = hermes_core::now();
    let endpoint =
        std::env::var("OSV_ENDPOINT").unwrap_or_else(|_| "https://api.osv.dev/v1/query".into());
    let mut payload = json!({"package": {"name": key.1, "ecosystem": key.0}});
    if let Some(v) = &key.2 {
        payload["version"] = json!(v);
    }
    let client = reqwest::Client::builder()
        .timeout(OSV_TIMEOUT)
        .user_agent("hermes-agent-osv-check/1.0")
        .build()
        .ok()?;
    let body: Value = match async {
        client
            .post(&endpoint)
            .json(&payload)
            .send()
            .await?
            .json::<Value>()
            .await
    }
    .await
    {
        Ok(b) => b,
        Err(e) => {
            debug!("OSV check failed for {}/{} (allowing): {e}", key.0, key.1);
            return None;
        }
    };
    let malware: Vec<Value> = body
        .get("vulns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|v| {
            v.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with("MAL-"))
        })
        .cloned()
        .collect();
    let verdict = format_verdict(&key.0, &key.1, &malware);
    store(home, &key, verdict.as_deref(), started);
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_keys() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            cache_key("npx", &a(&["-y", "@scope/pkg@1.2.3"])),
            Some(("npm".into(), "@scope/pkg".into(), Some("1.2.3".into())))
        );
        assert_eq!(
            cache_key("/usr/bin/npx", &a(&["pkg@latest"])),
            Some(("npm".into(), "pkg".into(), None))
        );
        assert_eq!(
            cache_key("uvx", &a(&["--package", "mcp-x[cli]==0.3"])),
            Some(("PyPI".into(), "mcp-x".into(), Some("0.3".into())))
        );
        assert_eq!(cache_key("python3", &a(&["server.py"])), None);
        let verdict = format_verdict(
            "npm",
            "evil",
            &[json!({"id": "MAL-1", "summary": "steals keys"})],
        )
        .unwrap();
        assert_eq!(
            verdict,
            "BLOCKED: Package 'evil' (npm) has known malware advisories: MAL-1. Details: steals keys"
        );
    }

    #[tokio::test]
    async fn verdicts_are_cached_on_disk() {
        let home = tempfile::tempdir().unwrap();
        let key = (
            "npm".to_owned(),
            "evil".to_owned(),
            Some("1.0.0".to_owned()),
        );
        store(home.path(), &key, Some("BLOCKED: x"), hermes_core::now());
        let args = vec!["evil@1.0.0".to_owned()];
        assert_eq!(
            check_package_for_malware(home.path(), "npx", &args)
                .await
                .as_deref(),
            Some("BLOCKED: x")
        );
        let raw: Value = serde_json::from_slice(
            &std::fs::read(home.path().join("cache/osv_check.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["version"], 2);
        assert!(
            raw["entries"]["npm|evil|1.0.0"]["hard_expiry"]
                .as_f64()
                .is_some()
        );
    }
}
