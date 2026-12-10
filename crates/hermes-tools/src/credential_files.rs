//! Credential-file mounts for the docker backend (`terminal_backends/credential_files.py`):
//! skill `required_credential_files` and `terminal.credential_files`, contained in the Hermes
//! home, never a master credential store or agent state.

use std::path::Path;

use crate::files::safety::{get_read_block_error, resolve_lenient};
use crate::state::ToolState;

const MOUNTABLE_SERVICE_TOKENS: &[&str] = &["google_token.json", "google_client_secret.json"];
const UNMOUNTABLE: &[&str] = &[
    "state.db",
    "sessions",
    "browser-profile",
    "webapp",
    "mcp-tokens",
    "vault",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
    "config.yaml",
    "soul.md",
    "memories",
    "logs",
    "skills",
    "cron",
];

fn is_agent_state(rel: &str) -> bool {
    let mut parts: Vec<String> = rel
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .map(str::to_lowercase)
        .collect();
    if parts.first().is_some_and(|p| p == "..") {
        return true;
    }
    if parts.len() >= 3 && parts[0] == "profiles" {
        parts.drain(..2);
    }
    let r = parts.join("/");
    r.starts_with("state.db-")
        || UNMOUNTABLE
            .iter()
            .any(|p| r == *p || r.starts_with(&format!("{p}/")))
}

/// Resolve a HERMES_HOME-relative entry; `None` when absolute, escaping, missing or refused.
pub fn contained_mountable(rel: &str, home: &Path) -> Option<std::path::PathBuf> {
    if Path::new(rel).is_absolute() {
        tracing::warn!(
            "credential_files: rejected absolute path '{rel}' (must be relative to HERMES_HOME)"
        );
        return None;
    }
    let home_r = resolve_lenient(home);
    let resolved = resolve_lenient(&home.join(rel));
    if !resolved.starts_with(&home_r) {
        tracing::warn!("credential_files: rejected path traversal '{rel}'");
        return None;
    }
    if !resolved.is_file() {
        return None;
    }
    let denied = get_read_block_error(rel, &resolved, home).is_some();
    let token = resolved.parent() == Some(home_r.as_path())
        && resolved
            .file_name()
            .is_some_and(|n| MOUNTABLE_SERVICE_TOKENS.contains(&n.to_string_lossy().as_ref()));
    if denied && !token {
        tracing::warn!("credential_files: refused '{rel}' — protected credential store");
        return None;
    }
    let rel_resolved = resolved
        .strip_prefix(&home_r)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if is_agent_state(rel) || is_agent_state(&rel_resolved) {
        tracing::warn!(
            "credential_files: refused '{rel}' — Hermes agent state is not a skill credential file"
        );
        return None;
    }
    Some(resolved)
}

/// `register_credential_files` → missing paths.
pub fn register_credential_files(
    state: &ToolState,
    entries: &serde_json::Value,
    home: &Path,
) -> Vec<String> {
    let mut missing = Vec::new();
    let mut reg = state
        .credential_files
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for e in entries.as_array().into_iter().flatten() {
        let rel = match e {
            serde_json::Value::String(s) => s.trim().to_owned(),
            serde_json::Value::Object(o) => o
                .get("path")
                .or_else(|| o.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_owned(),
            _ => continue,
        };
        if rel.is_empty() {
            continue;
        }
        match contained_mountable(&rel, home) {
            Some(r) => {
                reg.insert(
                    format!("/root/.hermes/{rel}"),
                    r.to_string_lossy().into_owned(),
                );
            }
            None => missing.push(rel),
        }
    }
    missing
}

/// Skill-registered + `terminal.credential_files` mounts as (host, container) pairs.
pub fn credential_file_mounts(
    state: &ToolState,
    config: &hermes_core::Config,
    home: &Path,
) -> Vec<(String, String)> {
    let mut mounts: Vec<(String, String)> = state
        .credential_files
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, h)| Path::new(h).is_file())
        .map(|(c, h)| (h.clone(), c.clone()))
        .collect();
    for item in config
        .get("terminal.credential_files")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let Some(rel) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let cp = format!("/root/.hermes/{rel}");
        if mounts.iter().any(|(_, c)| *c == cp) {
            continue;
        }
        if let Some(r) = contained_mountable(rel, home) {
            mounts.push((r.to_string_lossy().into_owned(), cp));
        }
    }
    mounts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_master_stores_and_escapes() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(".env"), "X=1").unwrap();
        std::fs::write(d.path().join("google_token.json"), "{}").unwrap();
        std::fs::create_dir_all(d.path().join("creds")).unwrap();
        std::fs::write(d.path().join("creds/a.json"), "{}").unwrap();
        let st = ToolState::default();
        let missing = register_credential_files(
            &st,
            &serde_json::json!([".env", "google_token.json", {"path": "creds/a.json"}, "/etc/passwd", "../x", "config.yaml"]),
            d.path(),
        );
        assert_eq!(missing, vec![".env", "/etc/passwd", "../x", "config.yaml"]);
        assert_eq!(st.credential_files.lock().unwrap().len(), 2);
    }
}
