//! Messaging routing index (upstream `gateway/session_persistence.py`): session key → current
//! session, primary copy in `state.db` `gateway_routing` (scope = resolved `sessions_dir`),
//! mirrored to `<home>/sessions/sessions.json` unless `gateway.write_sessions_json: false`.

use crate::session::SessionEntry;
use hermes_state::Store;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// `_SESSIONS_JSON_README`.
pub const SESSIONS_JSON_README: &str = "LEGACY MIRROR of the gateway routing index (the primary copy lives in the gateway_routing table in ~/.hermes/state.db). Maps messaging session keys (agent:main:<platform>:...) to active session IDs. This is NOT the session list. ALL sessions (CLI, TUI, and gateway) live in ~/.hermes/state.db and are shown by `hermes sessions list` and `/sessions`. Disable this file with `gateway.write_sessions_json: false` in config.yaml.";

/// The loaded routing index.
pub struct RoutingIndex {
    store: Option<Arc<Store>>,
    scope: String,
    sessions_dir: PathBuf,
    write_json: bool,
    entries: Mutex<BTreeMap<String, SessionEntry>>,
}

impl RoutingIndex {
    /// Load from `state.db` (falling back to `sessions.json`).
    pub fn load(store: Option<Arc<Store>>, sessions_dir: PathBuf, write_json: bool) -> Self {
        let scope = std::fs::canonicalize(&sessions_dir)
            .unwrap_or_else(|_| sessions_dir.clone())
            .to_string_lossy()
            .into_owned();
        let mut entries = BTreeMap::new();
        if let Some(st) = &store {
            let sc = scope.clone();
            let rows: Vec<(String, String)> = st
                .read(|c| {
                    let mut stmt = c.prepare(
                        "SELECT session_key, entry_json FROM gateway_routing WHERE scope=?1",
                    )?;
                    let r = stmt
                        .query_map([&sc], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<rusqlite::Result<_>>()?;
                    Ok(r)
                })
                .unwrap_or_default();
            for (k, j) in rows {
                if let Some(e) = serde_json::from_str::<Value>(&j)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .and_then(|m| SessionEntry::from_dict(&m).ok())
                {
                    entries.insert(k, e);
                }
            }
        }
        if entries.is_empty()
            && let Ok(raw) = std::fs::read_to_string(sessions_dir.join("sessions.json"))
            && let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&raw)
        {
            for (k, v) in m.iter().filter(|(k, _)| !k.starts_with('_')) {
                if let Some(e) = v.as_object().and_then(|o| SessionEntry::from_dict(o).ok()) {
                    entries.insert(k.clone(), e);
                }
            }
        }
        RoutingIndex {
            store,
            scope,
            sessions_dir,
            write_json,
            entries: Mutex::new(entries),
        }
    }

    /// Entry for a session key.
    pub fn get(&self, key: &str) -> Option<SessionEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    }

    /// Session key whose entry points at `session_id`.
    pub fn key_for_session(&self, session_id: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(_, e)| e.session_id == session_id)
            .map(|(k, _)| k.clone())
    }

    /// Upsert an entry (stamps `updated_at`) and persist.
    pub fn put(&self, mut entry: SessionEntry) {
        entry.updated_at = crate::status::utc_now_iso();
        let snapshot = {
            let mut e = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            e.insert(entry.session_key.clone(), entry.clone());
            e.clone()
        };
        if let Some(st) = &self.store {
            let json = Value::Object(entry.to_dict()).to_string();
            let (scope, key) = (self.scope.clone(), entry.session_key.clone());
            if let Err(e) = st.write(|c| {
                c.execute(
                    "INSERT INTO gateway_routing(scope,session_key,entry_json,updated_at) VALUES(?1,?2,?3,?4) \
                     ON CONFLICT(scope,session_key) DO UPDATE SET entry_json=excluded.entry_json,updated_at=excluded.updated_at",
                    rusqlite::params![scope, key, json, hermes_state::now()],
                )?;
                Ok(())
            }) {
                tracing::warn!("gateway routing write failed: {e}");
            }
        }
        if self.write_json {
            let mut m = Map::new();
            m.insert("_README".into(), Value::String(SESSIONS_JSON_README.into()));
            for (k, e) in snapshot {
                m.insert(k, Value::Object(e.to_dict()));
            }
            let _ = std::fs::create_dir_all(&self.sessions_dir);
            if let Ok(body) = serde_json::to_string_pretty(&Value::Object(m)) {
                let _ = hermes_core::fsutil::atomic_write(
                    &self.sessions_dir.join("sessions.json"),
                    body.as_bytes(),
                    hermes_core::fsutil::Mode::Force(0o600),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionSource;

    #[test]
    fn index_round_trips_through_db_and_mirror() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(tmp.path().join("state.db"), Default::default()).unwrap());
        let dir = tmp.path().join("sessions");
        let idx = RoutingIndex::load(Some(store.clone()), dir.clone(), true);
        let src = SessionSource::new("telegram", "1", "dm");
        idx.put(SessionEntry::new(
            "agent:main:telegram:dm:1",
            "20260101_000000_abcdef",
            Some(src),
        ));
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("sessions.json")).unwrap())
                .unwrap();
        assert_eq!(raw.as_object().unwrap().keys().next().unwrap(), "_README");
        assert_eq!(
            raw["agent:main:telegram:dm:1"]["session_id"],
            "20260101_000000_abcdef"
        );
        let again = RoutingIndex::load(Some(store), dir, true);
        assert_eq!(
            again.get("agent:main:telegram:dm:1").unwrap().session_id,
            "20260101_000000_abcdef"
        );
        assert_eq!(
            again.key_for_session("20260101_000000_abcdef").as_deref(),
            Some("agent:main:telegram:dm:1")
        );
    }
}
